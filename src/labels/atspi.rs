//! Single-window AT-SPI scanning with bulk discovery and an event-fed cache.
//!
//! All D-Bus work is async and every cold scan shares one 120 ms deadline. Element
//! extents are requested concurrently; when the deadline expires, completed extents
//! are returned instead of waiting for an unresponsive application. A dedicated task
//! continuously consumes accessibility events so noisy applications cannot fill the
//! zbus queue and starve method replies.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use atspi::{
    AccessibilityConnection, AtspiError, CacheItem, CoordType, Interface, InterfaceSet,
    LegacyCacheItem, MatchType, ObjectMatchRule, ObjectRefOwned, Role, SortOrder, State, StateSet,
    events::{
        CacheEvents, Event,
        object::{
            BoundsChangedEvent, ChildrenChangedEvent, ColumnDeletedEvent, ColumnInsertedEvent,
            ColumnReorderedEvent, ModelChangedEvent, RowDeletedEvent, RowInsertedEvent,
            RowReorderedEvent, StateChangedEvent, VisibleDataChangedEvent,
        },
    },
    proxy::{
        accessible::AccessibleProxy, cache::CacheProxy, collection::CollectionProxy,
        component::ComponentProxy,
    },
    zbus::{self, names::BusName},
};
use futures_util::{Stream, StreamExt, stream::FuturesUnordered};

use super::{Element, Label, Rect, Surface, clickable_roles, make_labels};

/// The hard deadline for one cold scan, including application discovery.
pub const SCAN_TIMEOUT: Duration = Duration::from_millis(120);

type EventResult = Result<Event, AtspiError>;
type EventStream = Pin<Box<dyn Stream<Item = EventResult> + Send>>;
type Shared = Arc<Mutex<SharedState>>;
type Revision = (u64, u64);

/// Plain active-window data supplied by the desktop backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveWindow {
    pub pid: u32,
    pub class: String,
    /// Desktop coordinates and dimensions of the active window.
    pub geometry: Rect,
    /// How the application's coordinates map to the desktop. `None` if they start at
    /// `geometry` and have the same scale, as on X11.
    pub surface: Option<Surface>,
}

/// A surface and the desktop position of the application's (0, 0).
#[derive(Clone, Copy)]
struct Placement {
    surface: Surface,
    origin: (i32, i32),
}

fn placed_labels(
    window: Rect,
    placement: Option<Placement>,
    mut elements: Vec<Element>,
) -> Vec<Label> {
    if let Some(Placement { surface, origin }) = placement {
        for element in &mut elements {
            let rect = surface.to_desktop(origin, element.rect);
            element.rect = Rect {
                x: rect.x.saturating_sub(window.x),
                y: rect.y.saturating_sub(window.y),
                ..rect
            };
        }
    }
    make_labels(window, elements)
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Dirty {
    #[default]
    Clean,
    /// Only element bounds changed; refresh their extents from the cached ids.
    Bounds,
    /// Structure, visibility or the event stream changed; do a full scan.
    Full,
}

struct WindowCache {
    window: ActiveWindow,
    application: ObjectRefOwned,
    placement: Option<Placement>,
    /// In the application's coordinates.
    elements: Vec<Element>,
    dirty: Dirty,
}

impl WindowCache {
    fn mark_dirty(&mut self, level: Dirty) {
        if level == Dirty::Full || self.dirty == Dirty::Clean {
            self.dirty = level;
        }
    }
}

#[derive(Default)]
struct SharedState {
    cache: Option<WindowCache>,
    /// Revisions exist even before the first cache entry, so events received during
    /// an initial or invalidated scan cannot be lost.
    revisions: HashMap<String, u64>,
    stream_errors: u64,
}

impl SharedState {
    fn revision(&self, application: &ObjectRefOwned) -> Revision {
        let application = application
            .name_as_str()
            .and_then(|name| self.revisions.get(name))
            .copied()
            .unwrap_or(0);
        (application, self.stream_errors)
    }

    fn apply_event(&mut self, event: EventResult) {
        let Ok(event) = event else {
            self.stream_errors = self.stream_errors.saturating_add(1);
            if let Some(cache) = &mut self.cache {
                cache.mark_dirty(Dirty::Full);
            }
            return;
        };
        let Some(sender) = event_sender(&event) else {
            return;
        };
        let revision = self.revisions.entry(sender.clone()).or_default();
        *revision = revision.saturating_add(1);

        let Some(cache) = &mut self.cache else {
            return;
        };
        if cache.application.name_as_str() != Some(sender.as_str()) {
            return;
        }
        match event {
            // Includes move, resize, deactivate, close and destroy. Cache/object
            // events cover added controls, state changes and scrolling bounds.
            Event::Window(_) => self.cache = None,
            // Focus moving between widgets (or to/from a window) does not change
            // which controls are visible, enabled or where they are. A different
            // active window is handled by `scan` comparing `ActiveWindow`.
            Event::Focus(_) => {}
            // A bounds change only moves existing elements; their ids and states are
            // still valid, so `scan` refreshes just their extents.
            Event::Object(atspi::events::ObjectEvents::BoundsChanged(_)) => {
                cache.mark_dirty(Dirty::Bounds);
            }
            // Pressed/focused/checked changes do not affect labels; only the states
            // used for filtering and window selection do.
            Event::Object(atspi::events::ObjectEvents::StateChanged(state)) => {
                if matches!(
                    state.state,
                    State::Visible
                        | State::Showing
                        | State::Enabled
                        | State::Sensitive
                        | State::Editable
                        | State::Focusable
                        | State::Active
                ) {
                    cache.mark_dirty(Dirty::Full);
                }
            }
            _ => cache.mark_dirty(Dirty::Full),
        }
    }

    fn stream_closed(&mut self) {
        self.stream_errors = self.stream_errors.saturating_add(1);
        if let Some(cache) = &mut self.cache {
            cache.mark_dirty(Dirty::Full);
        }
    }
}

/// An AT-SPI connection and its cache. Use this on a current-thread Tokio runtime.
pub struct AtspiScanner {
    connection: AccessibilityConnection,
    shared: Shared,
    event_task: tokio::task::JoinHandle<()>,
}

impl AtspiScanner {
    /// Connect to the accessibility bus and start continuous event consumption.
    pub async fn connect() -> Result<Self, AtspiError> {
        let connection = AccessibilityConnection::new().await?;
        connection.register_event::<CacheEvents>().await?;
        connection.register_event::<BoundsChangedEvent>().await?;
        connection.register_event::<StateChangedEvent>().await?;
        connection.register_event::<ChildrenChangedEvent>().await?;
        connection
            .register_event::<VisibleDataChangedEvent>()
            .await?;
        connection.register_event::<ModelChangedEvent>().await?;
        connection.register_event::<RowInsertedEvent>().await?;
        connection.register_event::<RowReorderedEvent>().await?;
        connection.register_event::<RowDeletedEvent>().await?;
        connection.register_event::<ColumnInsertedEvent>().await?;
        connection.register_event::<ColumnReorderedEvent>().await?;
        connection.register_event::<ColumnDeletedEvent>().await?;
        connection
            .register_event::<atspi::events::WindowEvents>()
            .await?;
        connection
            .register_event::<atspi::events::FocusEvents>()
            .await?;

        let mut events: EventStream = Box::pin(connection.event_stream());
        let shared = Shared::default();
        let task_shared = Arc::clone(&shared);
        let event_task = tokio::spawn(async move {
            while let Some(event) = events.next().await {
                lock(&task_shared).apply_event(event);
            }
            lock(&task_shared).stream_closed();
        });
        Ok(Self {
            connection,
            shared,
            event_task,
        })
    }

    /// Drop the warm cache after an X11 focus, close, move or scroll notification.
    pub fn invalidate(&mut self) {
        lock(&self.shared).cache = None;
    }

    /// Scan only the accessible window belonging to `window.pid`.
    ///
    /// A valid warm cache does no D-Bus work. A cold scan never waits past
    /// [`SCAN_TIMEOUT`] for more data and returns all element extents completed so far.
    pub async fn scan(&mut self, window: ActiveWindow) -> ScanResult {
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + SCAN_TIMEOUT;
        let refresh = {
            let mut shared = lock(&self.shared);
            if shared
                .cache
                .as_ref()
                .is_some_and(|cache| cache.window != window)
            {
                shared.cache = None;
            }
            match shared.cache.as_ref() {
                Some(cache) if cache.dirty == Dirty::Clean => {
                    return ScanResult {
                        labels: placed_labels(
                            window.geometry,
                            cache.placement,
                            cache.elements.clone(),
                        ),
                        source: ScanSource::Warm,
                        timed_out: false,
                        elapsed: started.elapsed(),
                        error: None,
                    };
                }
                Some(cache) if cache.dirty == Dirty::Bounds && !cache.elements.is_empty() => {
                    let revision = shared.revision(&cache.application);
                    Some((
                        cache.elements.clone(),
                        cache.application.clone(),
                        cache.placement,
                        revision,
                    ))
                }
                _ => None,
            }
        };
        if let Some(refresh) = refresh {
            return self
                .refresh_bounds(window, refresh, deadline, started)
                .await;
        }

        let (cache, timed_out, revision) = match self.cold_scan(&window, deadline).await {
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

        let labels = placed_labels(window.geometry, cache.placement, cache.elements.clone());
        let changed = lock(&self.shared).revision(&cache.application) != revision;
        lock(&self.shared).cache = Some(WindowCache {
            dirty: if timed_out || changed {
                Dirty::Full
            } else {
                Dirty::Clean
            },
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

    async fn refresh_bounds(
        &self,
        window: ActiveWindow,
        (elements, application, placement, revision): (
            Vec<Element>,
            ObjectRefOwned,
            Option<Placement>,
            Revision,
        ),
        deadline: tokio::time::Instant,
        started: Instant,
    ) -> ScanResult {
        let connection = self.connection.connection().clone();
        let mut queries = elements
            .into_iter()
            .map(|element| {
                let connection = connection.clone();
                async move { refresh_element_bounds(&connection, element).await }
            })
            .collect::<FuturesUnordered<_>>();
        let mut refreshed = Vec::new();
        loop {
            if queries.is_empty() {
                break;
            }
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    return ScanResult {
                        labels: Vec::new(),
                        source: ScanSource::Warm,
                        timed_out: true,
                        elapsed: started.elapsed(),
                        error: None,
                    };
                }
                result = queries.next() => {
                    if let Some(Ok(element)) = result {
                        refreshed.push(element);
                    }
                }
            }
        }
        let labels = placed_labels(window.geometry, placement, refreshed.clone());
        let mut shared = lock(&self.shared);
        let changed = shared.revision(&application) != revision;
        if let Some(cache) = shared.cache.as_mut()
            && cache.application == application
            && cache.window == window
        {
            cache.elements = refreshed;
            cache.dirty = if changed { Dirty::Full } else { Dirty::Clean };
        }
        ScanResult {
            labels,
            source: ScanSource::Warm,
            timed_out: false,
            elapsed: started.elapsed(),
            error: None,
        }
    }

    async fn cold_scan(
        &self,
        window: &ActiveWindow,
        deadline: tokio::time::Instant,
    ) -> Result<(WindowCache, bool, Revision), ScanFailure> {
        if window.pid == 0 {
            return Err(ScanFailure::message("the active window has no PID"));
        }
        let application = within(deadline, self.application_for_pid(window.pid)).await??;
        let revision = lock(&self.shared).revision(&application);
        let items = within(deadline, self.bulk_items(&application)).await??;
        let accessible_window = select_active_window(&application, &items)
            .ok_or_else(|| ScanFailure::message("no unambiguous active accessible window"))?;
        let placement = match window.surface {
            Some(surface) => {
                let extents = window_extents(self.connection.connection(), &accessible_window);
                let (_, _, width, height) = within(deadline, extents).await??;
                let origin = match surface.origin(window.geometry, width, height) {
                    Some(origin) => origin,
                    // With several windows, a size that does not fit means that this
                    // may be another window than the one the desktop reported.
                    None if top_level_windows(&application, &items).len() > 1 => {
                        return Err(ScanFailure::message(
                            "the accessible window does not match the active window",
                        ));
                    }
                    None => (window.geometry.x, window.geometry.y),
                };
                Some(Placement { surface, origin })
            }
            None => None,
        };
        let candidates = self
            .discover_candidates(&application, &accessible_window, &items, deadline)
            .await?;

        let connection = self.connection.connection().clone();
        let mut queries = candidates
            .into_iter()
            .map(|candidate| {
                let connection = connection.clone();
                async move { query_element(&connection, candidate).await }
            })
            .collect::<FuturesUnordered<_>>();
        let mut elements = Vec::new();

        loop {
            if queries.is_empty() {
                let cache = WindowCache {
                    window: window.clone(),
                    application,
                    placement,
                    elements,
                    dirty: Dirty::Clean,
                };
                return Ok((cache, false, revision));
            }
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    let cache = WindowCache {
                        window: window.clone(),
                        application,
                        placement,
                        elements,
                        dirty: Dirty::Full,
                    };
                    return Ok((cache, true, revision));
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

    async fn discover_candidates(
        &self,
        application: &ObjectRefOwned,
        window: &ObjectRefOwned,
        items: &HashMap<ObjectRefOwned, CacheItem>,
        deadline: tokio::time::Instant,
    ) -> Result<Vec<Candidate>, ScanFailure> {
        let connection = self.connection.connection().clone();
        let collection = within(deadline, collection_matches(&connection, window)).await?;
        match collection {
            Ok(references) if !references.is_empty() => {
                candidates_from_refs(
                    &connection,
                    references,
                    application,
                    window,
                    items,
                    deadline,
                )
                .await
            }
            // Collection is optional and some toolkits/versions return an empty
            // result for valid windows. The fallback queries each tree level
            // concurrently and uses the same overall deadline.
            _ => tree_candidates(&connection, window, deadline).await,
        }
    }
}

impl Drop for AtspiScanner {
    fn drop(&mut self) {
        self.event_task.abort();
    }
}

#[derive(Clone)]
struct Candidate {
    object: ObjectRefOwned,
    role: Role,
    states: StateSet,
}

impl Candidate {
    fn from_item(item: &CacheItem) -> Self {
        Self {
            object: item.object.clone(),
            role: item.role,
            // Collection checked these states at query time even if Cache is stale.
            states: item.states | required_states(),
        }
    }
}

fn required_states() -> StateSet {
    StateSet::new(State::Visible | State::Showing | State::Enabled | State::Sensitive)
}

async fn collection_matches(
    connection: &zbus::Connection,
    window: &ObjectRefOwned,
) -> Result<Vec<ObjectRefOwned>, AtspiError> {
    let collection = CollectionProxy::builder(connection)
        .destination(window.name().ok_or(AtspiError::MissingName)?.clone())?
        .path(window.path().clone())?
        .build()
        .await?;
    let rule = ObjectMatchRule::builder()
        .roles(clickable_roles(), MatchType::Any)
        .states(required_states(), MatchType::All)
        .build();
    collection
        .get_matches(rule, SortOrder::Canonical, 0, false)
        .await
        .map_err(Into::into)
}

async fn candidates_from_refs(
    connection: &zbus::Connection,
    references: Vec<ObjectRefOwned>,
    application: &ObjectRefOwned,
    window: &ObjectRefOwned,
    items: &HashMap<ObjectRefOwned, CacheItem>,
    deadline: tokio::time::Instant,
) -> Result<Vec<Candidate>, ScanFailure> {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    let mut queries = FuturesUnordered::new();
    for reference in references
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
    {
        match items.get(&reference) {
            Some(item)
                if item.role != Role::Text && belongs_to_window(&item.object, window, items) =>
            {
                candidates.push(Candidate::from_item(item));
            }
            // Text needs its current Editable/Focusable state. Unknown objects also
            // need fresh metadata and an ancestry check because Cache can be stale.
            _ => queries.push(query_candidate(
                connection,
                reference,
                application,
                window,
                items,
            )),
        }
    }
    drain_candidates(&mut queries, &mut candidates, deadline).await?;
    Ok(candidates)
}

async fn query_candidate(
    connection: &zbus::Connection,
    object: ObjectRefOwned,
    application: &ObjectRefOwned,
    window: &ObjectRefOwned,
    items: &HashMap<ObjectRefOwned, CacheItem>,
) -> Result<Option<Candidate>, AtspiError> {
    let accessible = accessible_proxy(connection, &object).await?;
    let (role, states, parent) = tokio::join!(
        accessible.get_role(),
        accessible.get_state(),
        accessible.parent()
    );
    let candidate = Candidate {
        object,
        role: role?,
        states: states?,
    };
    let mut parent = parent?;
    for _ in 0..=items.len().saturating_add(1_024) {
        if &parent == window {
            return Ok(Some(candidate));
        }
        if &parent == application || parent.is_null() {
            return Ok(None);
        }
        if let Some(item) = items.get(&parent) {
            parent = item.parent.clone();
        } else {
            // A newly added container may also be absent from Cache.
            parent = accessible_proxy(connection, &parent)
                .await?
                .parent()
                .await?;
        }
    }
    Ok(None)
}

async fn drain_candidates(
    queries: &mut FuturesUnordered<impl Future<Output = Result<Option<Candidate>, AtspiError>>>,
    candidates: &mut Vec<Candidate>,
    deadline: tokio::time::Instant,
) -> Result<(), ScanFailure> {
    while !queries.is_empty() {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => return Err(ScanFailure::Timeout),
            result = queries.next() => {
                if let Some(Ok(Some(candidate))) = result {
                    candidates.push(candidate);
                }
            }
        }
    }
    Ok(())
}

fn belongs_to_window(
    object: &ObjectRefOwned,
    window: &ObjectRefOwned,
    items: &HashMap<ObjectRefOwned, CacheItem>,
) -> bool {
    let mut current = object;
    for _ in 0..=items.len() {
        if current == window {
            return true;
        }
        let Some(item) = items.get(current) else {
            return false;
        };
        if item.parent.is_null() || item.parent == *current {
            return false;
        }
        current = &item.parent;
    }
    false
}

async fn tree_candidates(
    connection: &zbus::Connection,
    window: &ObjectRefOwned,
    deadline: tokio::time::Instant,
) -> Result<Vec<Candidate>, ScanFailure> {
    let mut candidates = Vec::new();
    let mut visited = HashSet::from([window.clone()]);
    let mut queries = FuturesUnordered::from_iter([walk_node(connection, window.clone())]);
    while !queries.is_empty() {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => return Err(ScanFailure::Timeout),
            result = queries.next() => {
                if let Some(Ok(node)) = result {
                    if node.interfaces.contains(Interface::Component)
                        && super::visible_and_enabled(node.candidate.role, &node.candidate.states)
                    {
                        candidates.push(node.candidate);
                    }
                    for child in node.children {
                        if visited.insert(child.clone()) {
                            queries.push(walk_node(connection, child));
                        }
                    }
                }
            }
        }
    }
    Ok(candidates)
}

struct WalkedNode {
    candidate: Candidate,
    interfaces: InterfaceSet,
    children: Vec<ObjectRefOwned>,
}

async fn walk_node(
    connection: &zbus::Connection,
    object: ObjectRefOwned,
) -> Result<WalkedNode, AtspiError> {
    let accessible = accessible_proxy(connection, &object).await?;
    let (children, role, states, interfaces) = tokio::join!(
        accessible.get_children(),
        accessible.get_role(),
        accessible.get_state(),
        accessible.get_interfaces()
    );
    Ok(WalkedNode {
        candidate: Candidate {
            object,
            role: role?,
            states: states?,
        },
        interfaces: interfaces?,
        children: children?,
    })
}

async fn accessible_proxy<'a>(
    connection: &'a zbus::Connection,
    object: &ObjectRefOwned,
) -> Result<AccessibleProxy<'a>, AtspiError> {
    AccessibleProxy::builder(connection)
        .destination(object.name().ok_or(AtspiError::MissingName)?.clone())?
        .path(object.path().clone())?
        .build()
        .await
        .map_err(Into::into)
}

async fn query_element(
    connection: &zbus::Connection,
    candidate: Candidate,
) -> Result<Element, AtspiError> {
    let component = ComponentProxy::builder(connection)
        .destination(
            candidate
                .object
                .name()
                .ok_or(AtspiError::MissingName)?
                .clone(),
        )?
        .path(candidate.object.path().clone())?
        .build()
        .await?;
    let (x, y, width, height) = component.get_extents(CoordType::Window).await?;
    Ok(Element {
        id: candidate.object,
        role: candidate.role,
        states: candidate.states,
        rect: Rect {
            x,
            y,
            width: u32::try_from(width).unwrap_or(0),
            height: u32::try_from(height).unwrap_or(0),
        },
    })
}

async fn window_extents(
    connection: &zbus::Connection,
    object: &ObjectRefOwned,
) -> Result<(i32, i32, i32, i32), AtspiError> {
    let component = ComponentProxy::builder(connection)
        .destination(object.name().ok_or(AtspiError::MissingName)?.clone())?
        .path(object.path().clone())?
        .build()
        .await?;
    Ok(component.get_extents(CoordType::Window).await?)
}

async fn refresh_element_bounds(
    connection: &zbus::Connection,
    mut element: Element,
) -> Result<Element, AtspiError> {
    let component = ComponentProxy::builder(connection)
        .destination(element.id.name().ok_or(AtspiError::MissingName)?.clone())?
        .path(element.id.path().clone())?
        .build()
        .await?;
    let (x, y, width, height) = component.get_extents(CoordType::Window).await?;
    element.rect = Rect {
        x,
        y,
        width: u32::try_from(width).unwrap_or(0),
        height: u32::try_from(height).unwrap_or(0),
    };
    Ok(element)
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

fn top_level_windows<'a>(
    application: &ObjectRefOwned,
    items: &'a HashMap<ObjectRefOwned, CacheItem>,
) -> Vec<&'a CacheItem> {
    items
        .values()
        .filter(|item| {
            matches!(
                item.role,
                Role::Frame | Role::Window | Role::Dialog | Role::Alert
            ) && &item.parent == application
        })
        .collect()
}

fn select_active_window(
    application: &ObjectRefOwned,
    items: &HashMap<ObjectRefOwned, CacheItem>,
) -> Option<ObjectRefOwned> {
    let mut windows = top_level_windows(application, items);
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

fn event_sender(event: &Event) -> Option<String> {
    match event {
        Event::Cache(CacheEvents::Add(event)) => event.item.name_as_str().map(str::to_owned),
        Event::Cache(CacheEvents::LegacyAdd(event)) => event.item.name_as_str().map(str::to_owned),
        Event::Cache(CacheEvents::Remove(event)) => event.item.name_as_str().map(str::to_owned),
        _ => {
            use atspi::EventProperties;
            Some(event.sender().as_str().to_owned())
        }
    }
}

fn lock(shared: &Shared) -> MutexGuard<'_, SharedState> {
    shared.lock().unwrap_or_else(|error| error.into_inner())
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
    fn active_window_is_selected_without_guessing_between_multiple_active_windows() {
        let app = reference("/app");
        let mut first = item("/first", &app, Role::Frame);
        let second = item("/second", &app, Role::Frame);
        first.states = StateSet::new(State::Active);
        let items = [first.clone(), second]
            .into_iter()
            .map(|item| (item.object.clone(), item))
            .collect();
        assert_eq!(select_active_window(&app, &items), Some(first.object));

        let mut first_active = item("/first", &app, Role::Frame);
        let mut second_active = item("/second", &app, Role::Dialog);
        first_active.states = StateSet::new(State::Active);
        second_active.states = StateSet::new(State::Active);
        let items = [first_active, second_active]
            .into_iter()
            .map(|item| (item.object.clone(), item))
            .collect();
        assert_eq!(select_active_window(&app, &items), None);
    }

    #[test]
    fn events_are_revised_before_a_cache_exists_and_other_apps_are_isolated() {
        let application = reference("/app");
        let other = ObjectRefOwned::from_static_str_unchecked(":1.10", "/other");
        let mut shared = SharedState::default();
        assert_eq!(shared.revision(&application), (0, 0));
        shared
            .revisions
            .insert(application.name_as_str().unwrap().to_owned(), 4);
        assert_eq!(shared.revision(&application), (4, 0));
        assert_eq!(shared.revision(&other), (0, 0));
    }

    #[test]
    fn labels_of_a_scaled_surface_are_clipped_to_the_visible_window() {
        let element = |path: &'static str, x: i32| Element {
            id: reference(path),
            role: Role::Button,
            states: required_states(),
            rect: Rect {
                x,
                y: 20,
                width: 40,
                height: 10,
            },
        };
        let window = Rect {
            x: 120,
            y: 110,
            width: 200,
            height: 100,
        };
        let surface = Surface {
            buffer: Rect {
                x: 100,
                y: 100,
                width: 240,
                height: 140,
            },
            scale: 2.0,
        };
        let placement = Placement {
            surface,
            origin: surface.origin(window, 120, 70).unwrap(),
        };
        let elements = vec![element("/shadow", 5), element("/inside", 60)];
        let labels = placed_labels(window, Some(placement), elements);
        let rects: Vec<Rect> = labels.iter().map(|label| label.rect).collect();
        let expected = |x, width| Rect {
            x,
            y: 140,
            width,
            height: 20,
        };
        assert_eq!(rects, [expected(120, 70), expected(220, 80)]);
    }
}
