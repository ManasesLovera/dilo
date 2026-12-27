//! The GNOME implementation of the desktop interface; see [`crate::backend`].
//!
//! One task owns the bus connection and reads every incoming message from one stream.
//! That keeps replies, signals and owner changes in the order in which the bus sent
//! them, and a reply that nobody waits for any more is recognized by its serial.

use std::{
    collections::HashMap,
    num::NonZeroU32,
    sync::mpsc::SyncSender,
    thread,
    time::{Duration, Instant as StdInstant},
};

use futures_util::StreamExt as _;
use serde::Serialize;
use tokio::{
    sync::mpsc::{UnboundedReceiver, unbounded_channel},
    time::{Instant, sleep, sleep_until, timeout},
};
use zbus::{
    Connection, Message, MessageStream,
    fdo::RequestNameFlags,
    message::{Flags, Type},
    zvariant::{DynamicType, OwnedValue, Value},
};

use super::{
    EXTENSION_UUID,
    protocol::{
        DILO_NAME, EXTENSION_INTERFACE, EXTENSION_NAME, EXTENSION_PATH, GNOME_SHELL_NAME, KeyPress,
        VERSION, WireWindow, chord_key, command_key, error_code, hello_problem, language_code,
        missing_problem, no_window, scroll_steps, status_code, text_parts, typing_time,
        window_info, wire_labels,
    },
};
use crate::{
    backend::{Events, Link, TabKeys, tab_keys},
    config::Config,
    core::Generation,
    desktop,
    labels::Rect,
    messages::{ActiveWindowInfo, DesktopEvent, DesktopRequest, Input, Notice, Spoken},
    metrics::CommandId,
    widget::WidgetStatus,
};

/// GNOME uses Super+Space for the next input source, so the default differs from X11.
const HOTKEY: &str = "<Super><Alt>space";
const BUS_NAME: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const OWNER_RULE: &str = "type='signal',sender='org.freedesktop.DBus',\
     path='/org/freedesktop/DBus',interface='org.freedesktop.DBus',\
     member='NameOwnerChanged',arg0='com.manaseslovera.Dilo.Shell'";

/// Connecting to the bus and taking Dilo's name.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Handing a message to the bus. It only takes long if the bus is stuck.
const SEND_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the extension may take to appear at startup.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
const HELLO_RETRY: Duration = Duration::from_secs(2);
const CALL_TIMEOUT: Duration = Duration::from_secs(1);
const INPUT_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a pending call looks for a cancellation.
const GENERATION_POLL: Duration = Duration::from_millis(5);
/// Timeouts in a row after which the extension counts as stalled.
const MAX_TIMEOUTS: u32 = 2;

/// Why the backend stops.
enum Exit {
    /// The runtime closed the request channel.
    Quit,
    Failed(String),
}

impl Exit {
    fn bus_lost() -> Self {
        Self::Failed("lost the connection to the session bus".to_owned())
    }
}

/// A call whose reply is still expected.
#[derive(Clone, Copy)]
struct Call {
    serial: NonZeroU32,
    deadline: Instant,
}

/// The connection to the extension. `owner` is always a unique bus name.
enum Peer {
    /// Nobody usable owns the extension's name; wait until its owner changes.
    Waiting,
    /// Asking the bus who owns the extension's name.
    Locating(Call),
    /// Asking the bus whether GNOME Shell is that owner.
    Checking {
        owner: String,
        call: Call,
    },
    /// `Hello` was sent.
    Greeting {
        owner: String,
        call: Call,
    },
    /// `Hello` timed out and is repeated at `at`.
    Retrying {
        owner: String,
        at: Instant,
    },
    Connected {
        owner: String,
    },
}

struct Gnome {
    connection: Connection,
    messages: MessageStream,
    requests: UnboundedReceiver<DesktopRequest>,
    events: Events,
    generation: Generation,
    config: Config,
    /// Taken by the first successful `Hello`; until then requests wait.
    ready: Option<SyncSender<Result<(), String>>>,
    startup_deadline: Instant,
    /// Why there is no session, for the startup error.
    problem: Option<String>,
    peer: Peer,
    active: ActiveWindowInfo,
    /// The primary monitor, known once no window had focus.
    monitor: Rect,
    /// The typed box opened last, until it closes.
    typed_box: Option<u64>,
    status: WidgetStatus,
    status_due: bool,
    /// The request that still needs its one answer.
    unanswered: Option<CommandId>,
    cancelling: Option<Call>,
    timeouts: u32,
    /// A `NoSession` error already caused a `Hello`, with no success since.
    greeted_again: bool,
}

/// Runs the GNOME thread until the request channel closes or the bus is lost.
pub(crate) fn run(link: Link) {
    let Link {
        requests,
        events,
        generation,
        config,
        ready,
    } = link;
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(format!("cannot start the GNOME runtime: {error}")));
            return;
        }
    };
    // The runtime's channel is blocking, so a thread hands its requests over. It ends
    // when that channel closes.
    let (forward, forwarded) = unbounded_channel();
    let forwarder = thread::Builder::new()
        .name("dilo-gnome-in".into())
        .spawn(move || {
            while let Ok(request) = requests.recv() {
                if forward.send(request).is_err() {
                    break;
                }
            }
        });
    if let Err(error) = forwarder {
        let _ = ready.send(Err(format!(
            "cannot spawn the GNOME request thread: {error}"
        )));
        return;
    }
    runtime.block_on(async move {
        let connected = match timeout(CONNECT_TIMEOUT, connect()).await {
            Ok(connected) => connected,
            Err(_) => Err("the session bus does not answer".to_owned()),
        };
        let (connection, messages) = match connected {
            Ok(connected) => connected,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let mut gnome = Gnome {
            connection,
            messages,
            requests: forwarded,
            events,
            generation,
            config,
            ready: Some(ready),
            startup_deadline: Instant::now() + STARTUP_TIMEOUT,
            problem: None,
            peer: Peer::Waiting,
            active: no_window(Rect::default()),
            monitor: Rect::default(),
            typed_box: None,
            status: WidgetStatus::Idle,
            status_due: false,
            unanswered: None,
            cancelling: None,
            timeouts: 0,
            greeted_again: false,
        };
        if let Exit::Failed(error) = gnome.run().await {
            match gnome.ready.take() {
                Some(ready) => {
                    let _ = ready.send(Err(error));
                }
                None => {
                    eprintln!("dilo: {error}");
                    gnome.events.quit();
                }
            }
        }
    });
}

/// Connects to the session bus, takes Dilo's name and subscribes to the owner of the
/// extension's name. The extension's own signals are unicast and need no match rule.
async fn connect() -> Result<(Connection, MessageStream), String> {
    let failed = |error: zbus::Error| format!("cannot use the session bus: {error}");
    let connection = Connection::session().await.map_err(failed)?;
    match connection
        .request_name_with_flags(DILO_NAME, RequestNameFlags::DoNotQueue.into())
        .await
    {
        Ok(_) => {}
        Err(zbus::Error::NameTaken) => return Err("already running".to_owned()),
        Err(error) => return Err(failed(error)),
    }
    connection
        .call_method(
            Some(BUS_NAME),
            BUS_PATH,
            Some(BUS_NAME),
            "AddMatch",
            &OWNER_RULE,
        )
        .await
        .map_err(failed)?;
    let messages = MessageStream::from(&connection);
    Ok((connection, messages))
}

fn method_call<B>(
    destination: &str,
    path: &str,
    interface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<Message>
where
    B: Serialize + DynamicType,
{
    Message::method_call(path, method)?
        .destination(destination)?
        .interface(interface)?
        .with_flags(Flags::NoAutoStart)?
        .build(body)
}

/// The serial that `message` answers, if it is a reply from `owner`.
fn reply_serial(message: &Message, owner: &str) -> Option<NonZeroU32> {
    let header = message.header();
    let from_owner = header
        .sender()
        .is_some_and(|sender| sender.as_str() == owner);
    let reply = matches!(message.message_type(), Type::MethodReturn | Type::Error);
    if from_owner && reply {
        header.reply_serial()
    } else {
        None
    }
}

/// The contract's error name, if `message` is an error.
fn message_error(message: &Message) -> Option<String> {
    if message.message_type() != Type::Error {
        return None;
    }
    let header = message.header();
    let name = header.error_name().map_or("", |name| name.as_str());
    Some(error_code(name).to_owned())
}

/// The single string in the body of `message`.
fn message_text(message: &Message) -> Option<String> {
    message.body().deserialize::<String>().ok()
}

async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn extension_installed() -> bool {
    desktop::default_extensions_dir()
        .is_ok_and(|dir| dir.join(EXTENSION_UUID).join("metadata.json").is_file())
}

impl Gnome {
    async fn run(&mut self) -> Exit {
        if let Err(exit) = self.locate().await {
            return exit;
        }
        loop {
            if let Err(exit) = self.step().await {
                return exit;
            }
        }
    }

    async fn step(&mut self) -> Result<(), Exit> {
        if self.status_due && matches!(self.peer, Peer::Connected { .. }) {
            self.status_due = false;
            return self.send_status().await;
        }
        let timer = self.next_timer();
        tokio::select! {
            biased;
            message = self.messages.next() => match message {
                Some(Ok(message)) => self.receive(&message).await,
                _ => Err(Exit::bus_lost()),
            },
            request = self.requests.recv(), if self.ready.is_none() => match request {
                Some(request) => self.serve(request).await,
                None => Err(Exit::Quit),
            },
            () = wait_until(timer) => self.on_timer().await,
        }
    }

    // -----------------------------------------------------------------------
    // Session

    async fn send<B>(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
    ) -> Result<NonZeroU32, Exit>
    where
        B: Serialize + DynamicType,
    {
        let message = method_call(destination, path, interface, method, body)
            .map_err(|_| Exit::Failed(format!("cannot build the D-Bus call {method}")))?;
        match timeout(SEND_TIMEOUT, self.connection.send(&message)).await {
            Ok(Ok(())) => Ok(message.primary_header().serial_num()),
            // A send that was given up may have written half a message.
            _ => Err(Exit::bus_lost()),
        }
    }

    async fn ask_owner(&self, name: &str) -> Result<Call, Exit> {
        let serial = self
            .send(BUS_NAME, BUS_PATH, BUS_NAME, "GetNameOwner", &name)
            .await?;
        Ok(Call {
            serial,
            deadline: Instant::now() + CALL_TIMEOUT,
        })
    }

    async fn locate(&mut self) -> Result<(), Exit> {
        self.peer = Peer::Locating(self.ask_owner(EXTENSION_NAME).await?);
        Ok(())
    }

    /// Starts a session with `owner`, after checking that it is GNOME Shell: dictated
    /// text goes to whoever answers.
    async fn check(&mut self, owner: String) -> Result<(), Exit> {
        let call = self.ask_owner(GNOME_SHELL_NAME).await?;
        self.peer = Peer::Checking { owner, call };
        Ok(())
    }

    async fn greet(&mut self, owner: String) -> Result<(), Exit> {
        let options: HashMap<&str, Value<'_>> = HashMap::from([
            ("client-version", Value::from(env!("CARGO_PKG_VERSION"))),
            ("generation", Value::from(self.generation.current())),
            ("hotkey", Value::from(HOTKEY)),
            ("logo", Value::from(self.config.floating_logo)),
            ("logo-scale", Value::from(self.config.floating_logo_scale)),
            (
                "language",
                Value::from(language_code(self.config.primary_language)),
            ),
        ]);
        let serial = self
            .send(
                &owner,
                EXTENSION_PATH,
                EXTENSION_INTERFACE,
                "Hello",
                &(VERSION, VERSION, options),
            )
            .await?;
        let call = Call {
            serial,
            deadline: Instant::now() + HELLO_TIMEOUT,
        };
        self.peer = Peer::Greeting { owner, call };
        Ok(())
    }

    fn greeted(&mut self, owner: String, message: &Message) {
        let body = message.body();
        let reply = body.deserialize::<(u32, HashMap<String, OwnedValue>, WireWindow)>();
        let (info, window) = match reply {
            Ok((VERSION, info, window)) => (info, window),
            _ => {
                return self.give_up("the GNOME extension gave an unexpected answer".to_owned());
            }
        };
        self.peer = Peer::Connected { owner };
        self.problem = None;
        self.timeouts = 0;
        self.cancelling = None;
        self.status_due = true;
        self.set_active(window);
        let hotkey = info.get("hotkey-bound").map(bool::try_from);
        if matches!(hotkey, Some(Ok(false))) {
            eprintln!(
                "dilo: the hotkey does not work in this session; use the wake word, the logo or \
                 `dilo box`"
            );
        }
        match self.ready.take() {
            Some(ready) => {
                let _ = ready.send(Ok(()));
            }
            None => eprintln!("dilo: connected to the GNOME extension again"),
        }
    }

    /// Waits for another owner of the extension's name.
    fn give_up(&mut self, problem: String) {
        if self.ready.is_none() {
            eprintln!("dilo: {problem}");
        }
        self.problem = Some(problem);
        self.peer = Peer::Waiting;
    }

    /// Ends the session on Dilo's side and tells the core.
    fn lose_session(&mut self, reason: &str) {
        self.typed_box = None;
        self.cancelling = None;
        self.timeouts = 0;
        self.cancel_request();
        if !matches!(self.peer, Peer::Connected { .. }) {
            return;
        }
        eprintln!("dilo: {reason}; waiting for it");
        self.peer = Peer::Waiting;
        self.active = no_window(self.monitor);
        self.events.send(DesktopEvent::Stop);
        self.events
            .send(DesktopEvent::ActiveWindow(self.active.clone()));
    }

    fn next_timer(&self) -> Option<Instant> {
        let peer = match &self.peer {
            Peer::Waiting | Peer::Connected { .. } => None,
            Peer::Locating(call) | Peer::Checking { call, .. } | Peer::Greeting { call, .. } => {
                Some(call.deadline)
            }
            Peer::Retrying { at, .. } => Some(*at),
        };
        let startup = self.ready.as_ref().map(|_| self.startup_deadline);
        let cancelling = self.cancelling.map(|call| call.deadline);
        [peer, startup, cancelling].into_iter().flatten().min()
    }

    async fn on_timer(&mut self) -> Result<(), Exit> {
        let now = Instant::now();
        if self.ready.is_some() && now >= self.startup_deadline {
            let problem = self.problem.take();
            return Err(Exit::Failed(
                problem.unwrap_or_else(|| missing_problem(extension_installed())),
            ));
        }
        self.expire_cancel();
        self.check_stall().await?;
        match &self.peer {
            Peer::Locating(call) if now >= call.deadline => self.locate().await,
            Peer::Checking { owner, call } if now >= call.deadline => {
                let owner = owner.clone();
                self.check(owner).await
            }
            Peer::Greeting { owner, call } if now >= call.deadline => {
                self.problem = Some("the GNOME extension does not answer".to_owned());
                self.peer = Peer::Retrying {
                    owner: owner.clone(),
                    at: now + HELLO_RETRY,
                };
                Ok(())
            }
            Peer::Retrying { owner, at } if now >= *at => {
                let owner = owner.clone();
                self.check(owner).await
            }
            _ => Ok(()),
        }
    }

    // -----------------------------------------------------------------------
    // Incoming messages

    /// Handles any message that is not the reply of a pending call.
    async fn receive(&mut self, message: &Message) -> Result<(), Exit> {
        match message.message_type() {
            Type::MethodReturn | Type::Error => self.on_reply(message).await,
            Type::Signal => self.on_signal(message).await,
            Type::MethodCall => Ok(()),
        }
    }

    async fn on_reply(&mut self, message: &Message) -> Result<(), Exit> {
        let error = message_error(message);
        match &self.peer {
            Peer::Locating(call) if reply_serial(message, BUS_NAME) == Some(call.serial) => {
                match message_text(message) {
                    Some(owner) if error.is_none() => self.check(owner).await,
                    _ => {
                        self.peer = Peer::Waiting;
                        Ok(())
                    }
                }
            }
            Peer::Checking { owner, call }
                if reply_serial(message, BUS_NAME) == Some(call.serial) =>
            {
                let owner = owner.clone();
                if error.is_none() && message_text(message).as_deref() == Some(owner.as_str()) {
                    self.greet(owner).await
                } else {
                    self.give_up(
                        "a program other than GNOME Shell uses the bus name of the Dilo extension"
                            .to_owned(),
                    );
                    Ok(())
                }
            }
            Peer::Greeting { owner, call } if reply_serial(message, owner) == Some(call.serial) => {
                let owner = owner.clone();
                let Some(code) = error else {
                    self.greeted(owner, message);
                    return Ok(());
                };
                let detail = message_text(message).unwrap_or_default();
                let problem = hello_problem(&code, &detail);
                let fatal = matches!(code.as_str(), "NotAuthorized" | "UnsupportedVersion");
                if fatal && self.ready.is_some() {
                    return Err(Exit::Failed(problem));
                }
                self.give_up(problem);
                Ok(())
            }
            Peer::Connected { owner } => {
                if let Some(serial) = reply_serial(message, owner) {
                    self.timeouts = 0;
                    if self.cancelling.is_some_and(|call| call.serial == serial) {
                        self.cancelling = None;
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn on_signal(&mut self, message: &Message) -> Result<(), Exit> {
        let header = message.header();
        let sender = header.sender().map_or("", |name| name.as_str());
        let interface = header.interface().map_or("", |name| name.as_str());
        let member = header.member().map_or("", |name| name.as_str());
        if sender == BUS_NAME {
            if interface == BUS_NAME && member == "NameOwnerChanged" {
                let body = message.body();
                if let Ok((name, _, owner)) = body.deserialize::<(String, String, String)>()
                    && name == EXTENSION_NAME
                {
                    return self.on_owner_changed(owner).await;
                }
            }
            return Ok(());
        }
        let from_extension = matches!(&self.peer, Peer::Connected { owner } if owner == sender)
            && interface == EXTENSION_INTERFACE
            && header
                .path()
                .is_some_and(|path| path.as_str() == EXTENSION_PATH);
        if from_extension {
            self.on_extension_signal(member, message);
        }
        Ok(())
    }

    async fn on_owner_changed(&mut self, owner: String) -> Result<(), Exit> {
        self.lose_session(
            "the GNOME extension stopped (screen locked, extension disabled or updated)",
        );
        self.problem = None;
        self.greeted_again = false;
        self.peer = Peer::Waiting;
        if owner.is_empty() {
            Ok(())
        } else {
            self.check(owner).await
        }
    }

    /// Malformed signals are ignored.
    fn on_extension_signal(&mut self, member: &str, message: &Message) {
        let body = message.body();
        match member {
            "ActiveWindowChanged" => {
                if let Ok(window) = body.deserialize::<WireWindow>() {
                    self.set_active(window);
                    self.events.send(DesktopEvent::WindowChanged);
                }
            }
            "WindowInteracted" => self.events.send(DesktopEvent::WindowChanged),
            "HotkeyPressed" => self.events.send(DesktopEvent::Hotkey),
            "StopRequested" => self.events.send(DesktopEvent::Stop),
            "BoxSubmitted" => {
                if let Ok((id, text)) = body.deserialize::<(u64, String)>()
                    && self.typed_box == Some(id)
                {
                    self.typed_box = None;
                    if !text.trim().is_empty() {
                        self.events.send(DesktopEvent::Typed {
                            id: CommandId::next(),
                            text: Spoken(text),
                        });
                    }
                }
            }
            "BoxCancelled" => {
                if let Ok(id) = body.deserialize::<u64>()
                    && self.typed_box == Some(id)
                {
                    self.typed_box = None;
                    self.events.send(DesktopEvent::TypedBox { open: false });
                }
            }
            _ => {}
        }
    }

    fn set_active(&mut self, window: WireWindow) {
        self.active = window_info(window);
        if self.active.window == 0 {
            self.monitor = self.active.geometry;
        }
        self.events
            .send(DesktopEvent::ActiveWindow(self.active.clone()));
    }

    // -----------------------------------------------------------------------
    // Calls

    /// Calls a method of the extension and waits for its reply while handling every
    /// other message. `None` means that the request must be cancelled; the reason has
    /// been dealt with here.
    ///
    /// `generation` belongs to the request. If the shared one moves on during the
    /// call, `Cancel` is sent at once. `input` marks the input methods.
    async fn call<B>(
        &mut self,
        method: &str,
        body: &B,
        wait: Duration,
        generation: Option<u64>,
        input: bool,
    ) -> Result<Option<Message>, Exit>
    where
        B: Serialize + DynamicType,
    {
        let Peer::Connected { owner } = &self.peer else {
            return Ok(None);
        };
        let owner = owner.clone();
        let mut seen = self.generation.current();
        if generation.is_some_and(|generation| generation != seen) {
            return Ok(None);
        }
        let serial = self
            .send(&owner, EXTENSION_PATH, EXTENSION_INTERFACE, method, body)
            .await?;
        let mut deadline = Instant::now() + wait;
        let mut cancelled = false;
        loop {
            if self.requests.is_closed() {
                return Err(Exit::Quit);
            }
            let current = self.generation.current();
            if current != seen {
                seen = current;
                self.send_cancel(&owner, current).await?;
                if !cancelled {
                    cancelled = true;
                    deadline = deadline.min(Instant::now() + CALL_TIMEOUT);
                }
            }
            let message = tokio::select! {
                biased;
                message = self.messages.next() => match message {
                    Some(Ok(message)) => Some(message),
                    _ => return Err(Exit::bus_lost()),
                },
                () = sleep(GENERATION_POLL) => None,
            };
            if let Some(message) = message {
                if reply_serial(&message, &owner) == Some(serial) {
                    self.timeouts = 0;
                    let Some(code) = message_error(&message) else {
                        self.greeted_again = false;
                        return Ok(Some(message));
                    };
                    self.on_call_error(method, &code, owner).await?;
                    return Ok(None);
                }
                self.receive(&message).await?;
                if !matches!(&self.peer, Peer::Connected { owner: now } if *now == owner) {
                    return Ok(None);
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }

        // Never repeated, because it may still have happened.
        eprintln!("dilo: the GNOME extension did not answer {method} in time");
        self.timeouts += 1;
        if input && !cancelled {
            self.generation.cancel();
            self.send_cancel(&owner, self.generation.current()).await?;
            self.cancel_request();
            // The core's own state belongs to the generation that just ended.
            self.events.send(DesktopEvent::Stop);
        }
        self.expire_cancel();
        self.check_stall().await?;
        Ok(None)
    }

    async fn send_cancel(&mut self, owner: &str, generation: u64) -> Result<(), Exit> {
        let serial = self
            .send(
                owner,
                EXTENSION_PATH,
                EXTENSION_INTERFACE,
                "Cancel",
                &generation,
            )
            .await?;
        self.cancelling = Some(Call {
            serial,
            deadline: Instant::now() + CALL_TIMEOUT,
        });
        Ok(())
    }

    fn expire_cancel(&mut self) {
        if self
            .cancelling
            .is_some_and(|call| Instant::now() >= call.deadline)
        {
            self.cancelling = None;
            self.timeouts += 1;
        }
    }

    /// Starts over after too many timeouts in a row.
    async fn check_stall(&mut self) -> Result<(), Exit> {
        if self.timeouts < MAX_TIMEOUTS {
            return Ok(());
        }
        let Peer::Connected { owner } = &self.peer else {
            return Ok(());
        };
        let owner = owner.clone();
        self.lose_session("the GNOME extension does not answer");
        self.check(owner).await
    }

    async fn on_call_error(&mut self, method: &str, code: &str, owner: String) -> Result<(), Exit> {
        match code {
            "NoSession" => {
                self.lose_session("the GNOME extension ended the session");
                if !self.greeted_again {
                    self.greeted_again = true;
                    return self.check(owner).await;
                }
            }
            "NotAuthorized" => self.lose_session("the GNOME extension no longer accepts Dilo"),
            "Stale" | "Cancelled" | "InputBlocked" | "WindowMismatch" | "PointBlocked" => {}
            _ => eprintln!("dilo: the GNOME extension refused {method}: {code}"),
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Requests from the core

    /// Sends the answer of the current request, unless it already got one.
    fn answer(&mut self, event: DesktopEvent) {
        if self.unanswered.take().is_some() {
            self.events.send(event);
        }
    }

    fn cancel_request(&mut self) {
        if let Some(id) = self.unanswered.take() {
            self.events.send(DesktopEvent::Cancelled { id });
        }
    }

    fn finish_request(&mut self, id: CommandId, done: bool) {
        if done {
            self.answer(DesktopEvent::Done {
                id,
                at: StdInstant::now(),
            });
        } else {
            self.cancel_request();
        }
    }

    async fn send_status(&mut self) -> Result<(), Exit> {
        let status = status_code(self.status);
        self.call("SetStatus", &status, CALL_TIMEOUT, None, false)
            .await?;
        Ok(())
    }

    async fn serve(&mut self, request: DesktopRequest) -> Result<(), Exit> {
        match request {
            DesktopRequest::WidgetStatus(status) => {
                self.status = status;
                self.send_status().await?;
            }
            DesktopRequest::HideLabels => {
                self.typed_box = None;
                self.call("HideOverlay", &(), CALL_TIMEOUT, None, false)
                    .await?;
            }
            DesktopRequest::ShowLabels {
                id,
                generation,
                labels,
                notice,
            } => {
                self.unanswered = Some(id);
                let window = if labels.is_empty() {
                    0
                } else {
                    self.active.window
                };
                let notice = notice.map_or("", Notice::text);
                let body = (generation, window, wire_labels(&labels), notice);
                let reply = self
                    .call("ShowOverlay", &body, CALL_TIMEOUT, Some(generation), false)
                    .await?;
                self.finish_request(id, reply.is_some());
            }
            DesktopRequest::OpenBox { id, generation } => {
                self.unanswered = Some(id);
                let reply = self
                    .call(
                        "OpenBox",
                        &generation,
                        CALL_TIMEOUT,
                        Some(generation),
                        false,
                    )
                    .await?;
                let typed_box = reply.and_then(|reply| reply.body().deserialize::<u64>().ok());
                if typed_box.is_some() {
                    self.typed_box = typed_box;
                }
                self.finish_request(id, typed_box.is_some());
            }
            DesktopRequest::Perform {
                id,
                generation,
                window,
                input,
            } => {
                self.unanswered = Some(id);
                let done = match window {
                    Some(window) => self.perform(id, generation, window, input).await?,
                    None => false,
                };
                self.finish_request(id, done);
            }
        }
        Ok(())
    }

    /// Whether the input was sent and confirmed. Tab commands for herdr answer the
    /// request themselves.
    async fn perform(
        &mut self,
        id: CommandId,
        generation: u64,
        window: u64,
        input: Input,
    ) -> Result<bool, Exit> {
        let press = match input {
            Input::Click { x, y } => {
                let body = (generation, window, x, y);
                return self.input("Click", &body, INPUT_TIMEOUT, generation).await;
            }
            Input::Scroll(scroll) => {
                let body = (generation, window, scroll_steps(scroll));
                return self.input("Scroll", &body, INPUT_TIMEOUT, generation).await;
            }
            Input::Type(text) => return self.type_text(generation, window, &text).await,
            Input::TypeInWindow { text, window } => {
                return match window {
                    Some(window) => self.type_text(generation, window, &text).await,
                    None => Ok(false),
                };
            }
            Input::Press(key) => Some(command_key(key)),
            // These depend on the application, so it has to be the expected one.
            Input::DeleteWord | Input::Tab(_) if self.active.window != window => None,
            Input::DeleteWord => chord_key(&self.config.keys_for(&self.active.class).delete_word),
            Input::Tab(tab) => match tab_keys(&self.config, &self.active, tab) {
                TabKeys::Chord(chord) => chord_key(&chord),
                TabKeys::UseHerdr => {
                    self.answer(DesktopEvent::UseHerdr {
                        id,
                        generation,
                        tab,
                    });
                    None
                }
                TabKeys::Notice(notice) => {
                    self.answer(DesktopEvent::Notice {
                        id,
                        generation,
                        notice,
                    });
                    None
                }
            },
        };
        match press {
            Some(KeyPress { modifiers, keysym }) if window != 0 => {
                let body = (generation, window, modifiers, keysym);
                self.input("PressKeys", &body, INPUT_TIMEOUT, generation)
                    .await
            }
            _ => Ok(false),
        }
    }

    async fn input<B>(
        &mut self,
        method: &str,
        body: &B,
        wait: Duration,
        generation: u64,
    ) -> Result<bool, Exit>
    where
        B: Serialize + DynamicType,
    {
        let reply = self
            .call(method, body, wait, Some(generation), true)
            .await?;
        Ok(reply.is_some())
    }

    async fn type_text(
        &mut self,
        generation: u64,
        window: u64,
        text: &Spoken,
    ) -> Result<bool, Exit> {
        let parts = text_parts(&text.0);
        if window == 0 || parts.is_empty() {
            return Ok(false);
        }
        for part in &parts {
            let body = (generation, window, part.as_str());
            if !self
                .input("TypeText", &body, typing_time(part), generation)
                .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
