//! Single-window AT-SPI scanning with a bulk metadata query and an event-fed cache.
//!
//! All D-Bus work is async and every cold scan shares one 120 ms deadline. Element
//! extents are requested concurrently; when the deadline expires, completed extents
//! are returned instead of waiting for an unresponsive application.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    time::{Duration, Instant},
};

use atspi::{
    AccessibilityConnection, AtspiError, CacheItem, CoordType, Interface, LegacyCacheItem,
    ObjectRefOwned, Role, State,
    events::{CacheEvents, Event, ObjectEvents},
    proxy::{cache::CacheProxy, component::ComponentProxy},
    zbus::{self, names::BusName},
};
use futures_util::{FutureExt, Stream, StreamExt, stream::FuturesUnordered};

use super::{Element, Label, Rect, clickable_role, make_labels};

/// The hard deadline for one cold scan, including application discovery.
pub const SCAN_TIMEOUT: Duration = Duration::from_millis(120);
const MAX_QUEUED_EVENTS: usize = 64;

type EventResult = Result<Event, AtspiError>;
type EventStream = Pin<Box<dyn Stream<Item = EventResult>>>;

/// Plain active-window data supplied by the X11 module.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ActiveWindow {
    pub pid: u32,
    pub class: String,
    /// X11 root coordinates and dimensions of the active window.
    pub geometry: Rect,
}

/// Whether a result came from the event-maintained cache or a new bulk query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanSource {
    Warm,
    Cold,
}

/// A scan always has a result, even when the application is unavailable or frozen.
#[derive(Debug)]
pub struct ScanResult {
    pub labels: Vec<Label>,
    pub source: ScanSource,
    pub timed_out: bool,
    pub elapsed: Duration,
    /// Contains protocol diagnostics only; accessible names and text are never stored.
    pub error: Option<String>,
}

struct WindowCache {
    window: ActiveWindow,
    application: ObjectRefOwned,
    items: HashMap<ObjectRefOwned, CacheItem>,
    elements: Vec<Element>,
    dirty: bool,
}

/// An AT-SPI connection and its cache. Use this on a current-thread Tokio runtime.
pub struct AtspiScanner {
    connection: AccessibilityConnection,
    events: EventStream,
    cache: Option<WindowCache>,
}

impl AtspiScanner {
    /// Connect to the accessibility bus and subscribe before taking the event stream.
    pub async fn connect() -> Result<Self, AtspiError> {
        let connection = AccessibilityConnection::new().await?;
        connection.register_event::<CacheEvents>().await?;
        connection.register_event::<ObjectEvents>().await?;
        connection
            .register_event::<atspi::events::WindowEvents>()
            .await?;
        connection
            .register_event::<atspi::events::FocusEvents>()
            .await?;
        let events = Box::pin(connection.event_stream());
        Ok(Self {
            connection,
            events,
            cache: None,
        })
    }

    /// Drop the warm cache after an X11 focus, close, move or scroll notification.
    pub fn invalidate(&mut self) {
        self.cache = None;
    }

    /// Scan only the accessible window belonging to `window.pid`.
    ///
    /// A valid warm cache does no D-Bus work. A cold scan never waits past
    /// [`SCAN_TIMEOUT`] for more data and returns all element extents completed so far.
    pub async fn scan(&mut self, window: ActiveWindow) -> ScanResult {
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + SCAN_TIMEOUT;
        self.drain_events();

        if self
            .cache
            .as_ref()
            .is_some_and(|cache| cache.window != window)
        {
            self.cache = None;
        }
        if let Some(cache) = self.cache.as_ref().filter(|cache| !cache.dirty) {
            return ScanResult {
                labels: make_labels(window.geometry, cache.elements.clone()),
                source: ScanSource::Warm,
                timed_out: false,
                elapsed: started.elapsed(),
                error: None,
            };
        }

        let (cache, timed_out, changed) = match self.cold_scan(&window, deadline).await {
            Ok(result) => result,
            Err(ScanFailure::Timeout) => {
                return ScanResult {
                    labels: Vec::new(),
                    source: ScanSource::Cold,
                    timed_out: true,
                    elapsed: started.elapsed(),
                    error: None,
                };
            }
            Err(ScanFailure::Error(error)) => {
                return ScanResult {
                    labels: Vec::new(),
                    source: ScanSource::Cold,
                    timed_out: false,
                    elapsed: started.elapsed(),
                    error: Some(error.to_string()),
                };
            }
        };

        let labels = make_labels(window.geometry, cache.elements.clone());
        self.cache = Some(WindowCache {
            dirty: timed_out || changed,
            ..cache
        });
        ScanResult {
            labels,
            source: ScanSource::Cold,
            timed_out,
            elapsed: started.elapsed(),
            error: None,
        }
    }

    async fn cold_scan(
        &mut self,
        window: &ActiveWindow,
        deadline: tokio::time::Instant,
    ) -> Result<(WindowCache, bool, bool), ScanFailure> {
        let application = within(deadline, self.application_for_pid(window.pid)).await??;
        let items = within(deadline, self.bulk_items(&application)).await??;
        let accessible_window = select_active_window(&application, &items)
            .ok_or_else(|| ScanFailure::message("no unambiguous active accessible window"))?;
        let candidates = items
            .values()
            .filter(|item| belongs_to_window(item, &accessible_window, &items))
            .filter(|item| {
                item.ifaces.contains(Interface::Component)
                    && clickable_role(item.role, &item.states)
            })
            .cloned()
            .collect::<Vec<_>>();

        let connection = self.connection.connection().clone();
        let mut queries = candidates
            .into_iter()
            .map(|item| {
                let connection = connection.clone();
                async move { query_element(&connection, item).await }
            })
            .collect::<FuturesUnordered<_>>();
        let mut elements = Vec::new();
        let mut changed = false;

        loop {
            if queries.is_empty() {
                let cache = WindowCache {
                    window: window.clone(),
                    application,
                    items,
                    elements,
                    dirty: changed,
                };
                return Ok((cache, false, changed));
            }
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    let cache = WindowCache {
                        window: window.clone(),
                        application,
                        items,
                        elements,
                        dirty: true,
                    };
                    return Ok((cache, true, changed));
                }
                event = self.events.next() => {
                    if let Some(event) = event {
                        changed |= self.apply_event_result(event);
                    } else {
                        changed = true;
                    }
                }
                result = queries.next() => {
                    // A single stale or unsupported node must not discard the others.
                    if let Some(Ok(element)) = result {
                        elements.push(element);
                    }
                }
            }
        }
    }

    async fn application_for_pid(&self, pid: u32) -> Result<ObjectRefOwned, AtspiError> {
        let registry = self.connection.root_accessible_on_registry().await?;
        let applications = registry.get_children().await?;
        let dbus = zbus::fdo::DBusProxy::new(self.connection.connection()).await?;
        for application in applications {
            let Some(name) = application.name() else {
                continue;
            };
            // The bus daemon answers from peer credentials; a frozen application is
            // not asked to report its own PID.
            if dbus
                .get_connection_unix_process_id(BusName::Unique(name.clone()))
                .await
                .is_ok_and(|found| found == pid)
            {
                return Ok(application);
            }
        }
        Err(AtspiError::Owned(format!(
            "no accessible application has PID {pid}"
        )))
    }

    async fn bulk_items(
        &self,
        application: &ObjectRefOwned,
    ) -> Result<HashMap<ObjectRefOwned, CacheItem>, AtspiError> {
        let name = application.name().ok_or(AtspiError::MissingName)?.clone();
        let cache = CacheProxy::new(self.connection.connection(), name).await?;
        match cache.get_items().await {
            Ok(items) => Ok(items
                .into_iter()
                .map(|item| (item.object.clone(), item))
                .collect()),
            // Qt and older registry implementations use the legacy wire format.
            Err(modern_error) => match cache.get_legacy_items().await {
                Ok(items) => Ok(items
                    .into_iter()
                    .map(|item| {
                        let item = legacy_item(item);
                        (item.object.clone(), item)
                    })
                    .collect()),
                Err(_) => Err(modern_error.into()),
            },
        }
    }

    fn drain_events(&mut self) {
        for _ in 0..MAX_QUEUED_EVENTS {
            let Some(next) = self.events.next().now_or_never() else {
                break;
            };
            let Some(event) = next else {
                self.cache = None;
                break;
            };
            self.apply_event_result(event);
        }
    }

    /// Apply one event to the cached application. Returns whether a scan in progress
    /// should be considered stale as well.
    fn apply_event_result(&mut self, event: EventResult) -> bool {
        let Ok(event) = event else {
            if let Some(cache) = &mut self.cache {
                cache.dirty = true;
            }
            return true;
        };
        let sender = event_sender(&event);
        let Some(cache) = &mut self.cache else {
            return false;
        };
        if sender.as_deref() != cache.application.name_as_str() {
            return false;
        }

        match event {
            Event::Cache(CacheEvents::Add(event)) => {
                let old = cache
                    .items
                    .insert(event.node_added.object.clone(), event.node_added.clone());
                if old.as_ref() != Some(&event.node_added) {
                    cache.dirty = true;
                }
            }
            Event::Cache(CacheEvents::LegacyAdd(event)) => {
                let item = legacy_item(event.node_added);
                let old = cache.items.insert(item.object.clone(), item.clone());
                if old.as_ref() != Some(&item) {
                    cache.dirty = true;
                }
            }
            Event::Cache(CacheEvents::Remove(event)) => {
                if cache.items.remove(&event.node_removed).is_some() {
                    cache
                        .elements
                        .retain(|element| element.id != event.node_removed);
                    cache.dirty = true;
                }
            }
            Event::Object(event) if changes_labels(&event) => cache.dirty = true,
            // Includes move, resize, deactivate, close and destroy. Focus changes and
            // scroll-driven bounds/visible-data changes are deliberately not warm hits.
            Event::Window(_) | Event::Focus(_) => {
                self.cache = None;
                return true;
            }
            _ => return false,
        }
        true
    }
}

fn event_sender(event: &Event) -> Option<String> {
    match event {
        Event::Cache(CacheEvents::Add(event)) => event.item.name_as_str().map(str::to_owned),
        Event::Cache(CacheEvents::LegacyAdd(event)) => event.item.name_as_str().map(str::to_owned),
        Event::Cache(CacheEvents::Remove(event)) => event.item.name_as_str().map(str::to_owned),
        _ => {
            use atspi::EventProperties;
            // All non-cache variants used here carry their sender in the header.
            Some(event.sender().as_str().to_owned())
        }
    }
}

fn changes_labels(event: &ObjectEvents) -> bool {
    matches!(
        event,
        ObjectEvents::PropertyChange(_)
            | ObjectEvents::BoundsChanged(_)
            | ObjectEvents::StateChanged(_)
            | ObjectEvents::ChildrenChanged(_)
            | ObjectEvents::VisibleDataChanged(_)
            | ObjectEvents::ModelChanged(_)
            | ObjectEvents::ActiveDescendantChanged(_)
            | ObjectEvents::RowInserted(_)
            | ObjectEvents::RowReordered(_)
            | ObjectEvents::RowDeleted(_)
            | ObjectEvents::ColumnInserted(_)
            | ObjectEvents::ColumnReordered(_)
            | ObjectEvents::ColumnDeleted(_)
            | ObjectEvents::TextBoundsChanged(_)
    )
}

async fn query_element(
    connection: &zbus::Connection,
    item: CacheItem,
) -> Result<Element, AtspiError> {
    let component = ComponentProxy::builder(connection)
        .destination(item.object.name().ok_or(AtspiError::MissingName)?.clone())?
        .path(item.object.path().clone())?
        .build()
        .await?;
    let (x, y, width, height) = component.get_extents(CoordType::Window).await?;
    Ok(Element {
        id: item.object,
        role: item.role,
        states: item.states,
        rect: Rect {
            x,
            y,
            width: u32::try_from(width).unwrap_or(0),
            height: u32::try_from(height).unwrap_or(0),
        },
    })
}

fn legacy_item(item: LegacyCacheItem) -> CacheItem {
    CacheItem {
        object: item.object,
        app: item.app,
        parent: item.parent,
        index: 0,
        children: i32::try_from(item.children.len()).unwrap_or(i32::MAX),
        ifaces: item.ifaces,
        short_name: item.short_name,
        role: item.role,
        name: item.name,
        states: item.states,
    }
}

fn select_active_window(
    application: &ObjectRefOwned,
    items: &HashMap<ObjectRefOwned, CacheItem>,
) -> Option<ObjectRefOwned> {
    let mut windows = items
        .values()
        .filter(|item| {
            matches!(
                item.role,
                Role::Frame | Role::Window | Role::Dialog | Role::Alert
            ) && &item.parent == application
        })
        .collect::<Vec<_>>();
    windows.sort_by_key(|item| item.object.path_as_str());
    let mut active = windows
        .iter()
        .filter(|item| item.states.contains(State::Active));
    let first = active.next();
    if let Some(first) = first {
        return (active.next().is_none()).then(|| first.object.clone());
    }
    (windows.len() == 1).then(|| windows[0].object.clone())
}

fn belongs_to_window(
    item: &CacheItem,
    window: &ObjectRefOwned,
    items: &HashMap<ObjectRefOwned, CacheItem>,
) -> bool {
    let mut current = &item.object;
    for _ in 0..=items.len() {
        if current == window {
            return true;
        }
        let Some(parent) = items.get(current).map(|item| &item.parent) else {
            return false;
        };
        if parent.is_null() || parent == current {
            return false;
        }
        current = parent;
    }
    false
}

enum ScanFailure {
    Timeout,
    Error(AtspiError),
}

impl ScanFailure {
    fn message(message: &str) -> Self {
        Self::Error(AtspiError::Owned(message.to_owned()))
    }
}

impl From<AtspiError> for ScanFailure {
    fn from(error: AtspiError) -> Self {
        Self::Error(error)
    }
}

async fn within<F>(deadline: tokio::time::Instant, future: F) -> Result<F::Output, ScanFailure>
where
    F: Future,
{
    tokio::time::timeout_at(deadline, future)
        .await
        .map_err(|_| ScanFailure::Timeout)
}

#[cfg(test)]
mod tests {
    use atspi::{InterfaceSet, StateSet};

    use super::*;

    fn reference(path: &'static str) -> ObjectRefOwned {
        ObjectRefOwned::from_static_str_unchecked(":1.9", path)
    }

    fn item(path: &'static str, parent: &ObjectRefOwned, role: Role) -> CacheItem {
        CacheItem {
            object: reference(path),
            app: reference("/app"),
            parent: parent.clone(),
            index: 0,
            children: 0,
            ifaces: InterfaceSet::new(Interface::Component),
            short_name: String::new(),
            role,
            name: String::new(),
            states: StateSet::new(State::Visible | State::Showing),
        }
    }

    #[test]
    fn active_window_scope_excludes_other_application_windows() {
        let app = reference("/app");
        let active = item("/active", &app, Role::Frame);
        let mut active_with_state = active.clone();
        active_with_state.states = StateSet::new(State::Active);
        let other = item("/other", &app, Role::Frame);
        let child = item("/child", &active.object, Role::Button);
        let other_child = item("/other-child", &other.object, Role::Button);
        let items = [
            active_with_state.clone(),
            other,
            child.clone(),
            other_child.clone(),
        ]
        .into_iter()
        .map(|item| (item.object.clone(), item))
        .collect();

        let selected = select_active_window(&app, &items).unwrap();
        assert_eq!(selected, active.object);
        assert!(belongs_to_window(&child, &selected, &items));
        assert!(!belongs_to_window(&other_child, &selected, &items));
    }

    #[test]
    fn multiple_active_windows_are_not_guessed() {
        let app = reference("/app");
        let mut first = item("/first", &app, Role::Frame);
        let mut second = item("/second", &app, Role::Dialog);
        first.states = StateSet::new(State::Active);
        second.states = StateSet::new(State::Active);
        let items = [first, second]
            .into_iter()
            .map(|item| (item.object.clone(), item))
            .collect();
        assert_eq!(select_active_window(&app, &items), None);
    }
}
