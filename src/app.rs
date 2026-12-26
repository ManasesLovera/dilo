//! The running application: X11, IO, STT and audio threads, the core event loop,
//! the typed-command socket, the tray and clean shutdown.

use std::{
    collections::{HashMap, VecDeque},
    env,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, Sender, SyncSender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use signal_hook::{
    consts::signal::{SIGINT, SIGTERM},
    iterator::Signals,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener as TokioUnixListener,
    sync::{mpsc as tokio_mpsc, oneshot},
};
use x11rb::{
    CURRENT_TIME,
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GrabMode, GrabStatus},
    },
};

use crate::{
    audio::{Capture, Status as AudioStatus},
    browser,
    command::Tab,
    config::{Chord, Config},
    core::{Core, Generation},
    herdr,
    ipc::{self, Reply, Request},
    labels::{Label, Target, atspi::AtspiScanner, grid},
    messages::{
        Action, ActiveWindowInfo, Event as CoreEvent, Input, IoEvent, IoRequest, Notice, Outcome,
        Spoken, SttEvent, SttRequest, X11Event, X11Request,
    },
    metrics::{CommandId, Metrics, Step},
    stt::{
        self, Listener,
        openrouter::{OpenRouterClient, OpenRouterConfig, OpenRouterError},
    },
    tray,
    typed::{self, KeyLayout},
    x11::{
        self, X11,
        input::Input as X11Input,
        overlay::Overlay,
        widget::{FloatingLogo, WidgetClick},
    },
};

/// Why the event loop woke up.
enum Incoming {
    Core(CoreEvent),
    Quit,
}

/// A pending typed command, for client replies and after-the-fact outcomes.
struct Pending {
    kind: &'static str,
    outcome: Option<Outcome>,
}

struct SocketGuard {
    path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Runs Dilo until SIGINT, SIGTERM or the tray's quit item.
pub fn run(config: Config) -> ExitCode {
    match run_inner(config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("dilo: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_inner(config: Config) -> Result<(), String> {
    let runtime_dir = ipc::runtime_dir().map_err(|error| error.to_string())?;
    let listener = ipc::bind_command_socket(&runtime_dir).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AddrInUse {
            "already running".to_owned()
        } else {
            format!("cannot bind command socket: {error}")
        }
    })?;
    let _socket_guard = SocketGuard {
        path: ipc::command_socket_path(&runtime_dir),
    };

    let browser_connected = Arc::new(AtomicBool::new(false));
    let (browser_tx, browser_rx) = mpsc::channel::<BrowserTask>();
    let browser_server = match browser::Server::bind(&runtime_dir) {
        Ok(server) => Some(server),
        Err(error) => {
            eprintln!("dilo: browser link unavailable: {error}");
            None
        }
    };

    // The runtime handles SIGINT/SIGTERM and restores the keyboard map when the
    // X11 thread drops its Input.
    x11::input::defer_signal_exit();

    let generation = Generation::default();
    let (incoming_tx, incoming_rx) = mpsc::channel::<Incoming>();
    let (x11_tx, x11_rx) = mpsc::channel::<X11Request>();
    let (io_tx, io_rx) = tokio_mpsc::unbounded_channel::<IoRequest>();
    let (stt_tx, stt_rx) = mpsc::channel::<SttRequest>();

    let (x11_ready_tx, x11_ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let x11_incoming = incoming_tx.clone();
    let x11_generation = generation.clone();
    let x11_config = config.clone();
    let x11_handle = thread::Builder::new()
        .name("dilo-x11".into())
        .spawn(move || {
            x11_thread(
                x11_rx,
                x11_incoming,
                x11_generation,
                x11_config,
                x11_ready_tx,
            );
        })
        .map_err(|error| format!("cannot spawn X11 thread: {error}"))?;
    match x11_ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let _ = x11_handle.join();
            return Err(error);
        }
        Err(_) => {
            let _ = x11_handle.join();
            return Err("X11 thread stopped before it was ready".into());
        }
    }

    let browser_incoming = incoming_tx.clone();
    let browser_connected_thread = browser_connected.clone();
    let browser_handle = thread::Builder::new()
        .name("dilo-browser".into())
        .spawn(move || {
            browser_thread(
                browser_server,
                browser_rx,
                browser_incoming,
                browser_connected_thread,
            );
        })
        .map_err(|error| format!("cannot spawn browser thread: {error}"))?;

    let tray_quit = incoming_tx.clone();
    let tray: Option<mpsc::Sender<crate::core::State>> = match tray::start(move || {
        let _ = tray_quit.send(Incoming::Quit);
    }) {
        Ok(states) => Some(states),
        Err(error) => {
            eprintln!("dilo: status icon unavailable: {error}");
            None
        }
    };

    let (io_ready_tx, io_ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let io_incoming = incoming_tx.clone();
    let io_generation = generation.clone();
    let io_browser_tx = browser_tx;
    let io_browser_connected = browser_connected.clone();
    let io_handle = thread::Builder::new()
        .name("dilo-io".into())
        .spawn(move || {
            io_thread(
                listener,
                io_rx,
                io_incoming,
                tray,
                io_ready_tx,
                io_generation,
                io_browser_tx,
                io_browser_connected,
            );
        })
        .map_err(|error| format!("cannot spawn IO thread: {error}"))?;
    match io_ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            drop(x11_tx);
            let _ = x11_handle.join();
            let _ = io_handle.join();
            let _ = browser_handle.join();
            return Err(error);
        }
        Err(_) => {
            drop(x11_tx);
            let _ = x11_handle.join();
            let _ = io_handle.join();
            let _ = browser_handle.join();
            return Err("IO thread stopped before it was ready".into());
        }
    }

    let stt_incoming = incoming_tx.clone();
    let stt_config = config.clone();
    let stt_generation = generation.clone();
    let stt_handle = thread::Builder::new()
        .name("dilo-stt".into())
        .spawn(move || {
            stt_thread(stt_rx, stt_incoming, stt_config, stt_generation);
        })
        .map_err(|error| format!("cannot spawn STT thread: {error}"))?;

    let signal_tx = incoming_tx.clone();
    let mut signals = Signals::new([SIGINT, SIGTERM])
        .map_err(|error| format!("cannot handle signals: {error}"))?;
    let signal_handle = thread::Builder::new()
        .name("dilo-signals".into())
        .spawn(move || {
            if signals.forever().next().is_some() {
                let _ = signal_tx.send(Incoming::Quit);
            }
        })
        .map_err(|error| format!("cannot spawn signal thread: {error}"))?;

    let mut core = Core::new(&config, generation);
    let mut metrics = Metrics::default();
    let mut pending: HashMap<CommandId, Pending> = HashMap::new();
    let mut widget_status = core.widget_status();

    loop {
        let event = match core.deadline() {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    CoreEvent::Tick
                } else {
                    match incoming_rx.recv_timeout(deadline.saturating_duration_since(now)) {
                        Ok(Incoming::Core(event)) => event,
                        Ok(Incoming::Quit) => break,
                        Err(RecvTimeoutError::Timeout) => CoreEvent::Tick,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
            None => match incoming_rx.recv() {
                Ok(Incoming::Core(event)) => event,
                Ok(Incoming::Quit) | Err(_) => break,
            },
        };
        let now = Instant::now();
        match &event {
            CoreEvent::Stt(SttEvent::Heard {
                id,
                times,
                candidates,
                ..
            }) => {
                metrics.mark(*id, Step::SpeechEnd, times.speech_end);
                metrics.mark(*id, Step::SilenceConfirmed, times.silence_confirmed);
                metrics.mark(*id, Step::SttDone, times.stt_done);
                let engine = candidates
                    .first()
                    .map_or("vosk", |candidate| candidate.engine);
                metrics.set_engine(*id, engine);
            }
            CoreEvent::Stt(SttEvent::DictationAudio { id, times, .. }) => {
                metrics.mark(*id, Step::SpeechEnd, times.speech_end);
                metrics.mark(*id, Step::SilenceConfirmed, times.silence_confirmed);
                metrics.mark(*id, Step::SttDone, times.stt_done);
                metrics.set_engine(*id, "openrouter");
            }
            CoreEvent::Io(IoEvent::Transcribed {
                id,
                first_byte,
                response_done,
                ..
            }) => {
                if let Some(at) = first_byte {
                    metrics.mark(*id, Step::FirstByte, *at);
                }
                if let Some(at) = response_done {
                    metrics.mark(*id, Step::ResponseDone, *at);
                }
            }
            CoreEvent::Io(IoEvent::Typed { id, .. })
            | CoreEvent::X11(X11Event::Typed { id, .. }) => {
                metrics.set_engine(*id, "typed");
            }
            CoreEvent::X11(X11Event::Done { id, at }) => {
                metrics.mark(*id, Step::Visible, *at);
                if let Some(finished) = pending.remove(id) {
                    let outcome = finished.outcome.unwrap_or(Outcome::Executed(finished.kind));
                    metrics.set_result(*id, "ok");
                    send_complete(&io_tx, *id, outcome);
                }
            }
            CoreEvent::X11(X11Event::Cancelled { id }) if pending.remove(id).is_some() => {
                metrics.set_result(*id, "cancelled");
                send_complete(&io_tx, *id, Outcome::Cancelled);
            }
            _ => {}
        }
        let actions = core.handle(event, now);
        route_actions(
            actions,
            &x11_tx,
            &io_tx,
            &stt_tx,
            &incoming_tx,
            &mut metrics,
            &mut pending,
        );
        let next_widget_status = core.widget_status();
        if next_widget_status != widget_status {
            widget_status = next_widget_status;
            let _ = x11_tx.send(X11Request::WidgetStatus(widget_status));
        }
    }

    drop(x11_tx);
    drop(io_tx);
    drop(stt_tx);
    let _ = x11_handle.join();
    let _ = io_handle.join();
    let _ = browser_handle.join();
    let _ = stt_handle.join();
    let _ = signal_handle;

    if metrics.records().next().is_some() {
        eprintln!("{}", metrics.log());
        eprintln!("{}", metrics.report());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn route_actions(
    actions: Vec<Action>,
    x11_tx: &Sender<X11Request>,
    io_tx: &tokio_mpsc::UnboundedSender<IoRequest>,
    stt_tx: &Sender<SttRequest>,
    incoming_tx: &Sender<Incoming>,
    metrics: &mut Metrics,
    pending: &mut HashMap<CommandId, Pending>,
) {
    let now = Instant::now();
    for action in actions {
        match action {
            Action::Parsed { id, kind } => {
                metrics.mark(id, Step::Parsed, now);
                metrics.set_kind(id, kind);
                if kind == "stop" {
                    metrics.set_result(id, "ok");
                    for other in pending.keys() {
                        if *other != id {
                            metrics.set_result(*other, "cancelled");
                            send_complete(io_tx, *other, Outcome::Cancelled);
                        }
                    }
                    pending.clear();
                    send_complete(io_tx, id, Outcome::Stopped);
                } else if kind == "dictation" {
                    pending.remove(&id);
                    metrics.set_result(id, "ok");
                    send_complete(io_tx, id, Outcome::Executed(kind));
                } else {
                    pending.entry(id).or_insert(Pending {
                        kind,
                        outcome: None,
                    });
                }
            }
            Action::Rejected { id, reason } => {
                metrics.set_result(id, "rejected");
                pending.remove(&id);
                send_complete(io_tx, id, Outcome::Rejected(reason));
            }
            Action::Cancelled { id, reason } => {
                if pending.remove(&id).is_some() {
                    metrics.set_result(id, reason.name());
                    send_complete(io_tx, id, Outcome::Rejected(reason));
                }
            }
            Action::Finished { id, outcome } => {
                if pending.remove(&id).is_some() {
                    metrics.set_result(id, if outcome.ok() { "ok" } else { "failed" });
                    send_complete(io_tx, id, outcome);
                }
            }
            Action::X11(request) => {
                match &request {
                    X11Request::ShowLabels {
                        id, labels, notice, ..
                    } => {
                        if let Some(notice) = *notice
                            && notice.is_dictation()
                        {
                            eprintln!("dilo: {}", notice.text());
                        }
                        metrics.mark(*id, Step::ActionSent, now);
                        let kind = pending.get(id).map_or("labels", |item| item.kind);
                        let outcome = if let Some(notice) = *notice {
                            Outcome::Notice(notice)
                        } else if kind == "click" {
                            Outcome::Zoomed {
                                count: labels.len(),
                            }
                        } else if labels
                            .iter()
                            .any(|label| matches!(label.target, Target::Zoom { .. }))
                        {
                            Outcome::Grid {
                                count: labels.len(),
                            }
                        } else {
                            Outcome::Labels {
                                count: labels.len(),
                            }
                        };
                        pending
                            .entry(*id)
                            .or_insert(Pending {
                                kind,
                                outcome: None,
                            })
                            .outcome = Some(outcome);
                    }
                    X11Request::Perform { id, .. } => {
                        metrics.mark(*id, Step::ActionSent, now);
                        let kind = pending.get(id).map_or("unknown", |item| item.kind);
                        let outcome = if kind == "click" {
                            Outcome::Clicked
                        } else {
                            Outcome::Executed(kind)
                        };
                        pending
                            .entry(*id)
                            .or_insert(Pending {
                                kind,
                                outcome: None,
                            })
                            .outcome = Some(outcome);
                    }
                    X11Request::OpenBox { id, .. } => {
                        metrics.mark(*id, Step::ActionSent, now);
                    }
                    X11Request::HideLabels => {}
                    X11Request::WidgetStatus(_) => {}
                }
                let _ = x11_tx.send(request);
            }
            Action::Io(request) => {
                match &request {
                    IoRequest::Scan { id, .. } | IoRequest::ZoomGrid { id, .. } => {
                        metrics.mark(*id, Step::ActionSent, now);
                    }
                    IoRequest::Transcribe { id, .. } => {
                        metrics.mark(*id, Step::UploadStart, now);
                    }
                    IoRequest::Open { id, .. } => {
                        metrics.mark(*id, Step::ActionSent, now);
                        let kind = pending.get(id).map_or("open", |item| item.kind);
                        pending.remove(id);
                        metrics.set_result(*id, "ok");
                        send_complete(io_tx, *id, Outcome::Executed(kind));
                    }
                    IoRequest::HerdrTab { id, .. } => {
                        metrics.mark(*id, Step::ActionSent, now);
                    }
                    IoRequest::Activate { id, .. } => {
                        metrics.mark(*id, Step::ActionSent, now);
                    }
                    IoRequest::ClearBrowser
                    | IoRequest::PrepareDictation { .. }
                    | IoRequest::Status(_)
                    | IoRequest::Complete { .. }
                    | IoRequest::Cancel => {}
                }
                let _ = io_tx.send(request);
            }
            Action::Stt(request) => {
                let dictation = match &request {
                    SttRequest::StartDictation { generation } => Some(*generation),
                    _ => None,
                };
                if stt_tx.send(request).is_err()
                    && let Some(generation) = dictation
                {
                    let _ = incoming_tx.send(Incoming::Core(CoreEvent::Stt(
                        SttEvent::DictationFailed { generation },
                    )));
                }
            }
        }
    }
}

fn send_complete(io_tx: &tokio_mpsc::UnboundedSender<IoRequest>, id: CommandId, outcome: Outcome) {
    let _ = io_tx.send(IoRequest::Complete { id, outcome });
}

// ---------------------------------------------------------------------------
// Browser link thread

/// How long to wait for the extension to paint labels before falling back to the grid.
const BROWSER_LABEL_TIMEOUT: Duration = Duration::from_millis(1200);
/// How long to wait for an activation answer.
const BROWSER_ACTIVATE_TIMEOUT: Duration = Duration::from_millis(1000);

enum BrowserTask {
    Labels {
        id: CommandId,
        generation: u64,
        scan: u64,
    },
    Activate {
        id: CommandId,
        generation: u64,
        element: u64,
    },
    Clear,
    Cancel,
}

enum BrowserWait {
    Labels {
        id: CommandId,
        generation: u64,
        scan: u64,
    },
    Activate {
        id: CommandId,
        generation: u64,
    },
}

struct PendingBrowser {
    request_id: u64,
    wait: BrowserWait,
    deadline: Instant,
}

fn send_io(incoming: &Sender<Incoming>, event: IoEvent) {
    let _ = incoming.send(Incoming::Core(CoreEvent::Io(event)));
}

fn send_scanned(
    incoming: &Sender<Incoming>,
    id: CommandId,
    generation: u64,
    scan: u64,
    labels: Vec<Label>,
    browser: bool,
) {
    send_io(
        incoming,
        IoEvent::Scanned {
            id,
            generation,
            scan,
            labels,
            browser,
        },
    );
}

fn fail_browser_wait(wait: BrowserWait, incoming: &Sender<Incoming>) {
    match wait {
        BrowserWait::Labels {
            id,
            generation,
            scan,
        } => send_scanned(incoming, id, generation, scan, Vec::new(), true),
        BrowserWait::Activate { id, generation } => send_io(
            incoming,
            IoEvent::BrowserActivated {
                id,
                generation,
                ok: false,
            },
        ),
    }
}

fn fail_browser_task(task: BrowserTask, incoming: &Sender<Incoming>) {
    match task {
        BrowserTask::Labels {
            id,
            generation,
            scan,
        } => send_scanned(incoming, id, generation, scan, Vec::new(), true),
        BrowserTask::Activate {
            id,
            generation,
            element: _,
        } => send_io(
            incoming,
            IoEvent::BrowserActivated {
                id,
                generation,
                ok: false,
            },
        ),
        BrowserTask::Clear | BrowserTask::Cancel => {}
    }
}

fn browser_labels(labels: Vec<browser::Label>) -> Vec<Label> {
    labels
        .into_iter()
        .map(|label| Label {
            number: label.n,
            rect: crate::labels::Rect {
                x: label.x,
                y: label.y,
                width: label.w,
                height: label.h,
            },
            target: Target::Browser {
                element: u64::from(label.n),
            },
        })
        .collect()
}

fn browser_thread(
    server: Option<browser::Server>,
    tasks: mpsc::Receiver<BrowserTask>,
    incoming: Sender<Incoming>,
    connected: Arc<AtomicBool>,
) {
    let Some(server) = server else {
        return;
    };
    let mut connection: Option<browser::Connection> = None;
    let mut waiting: Option<PendingBrowser> = None;
    let mut deferred: VecDeque<BrowserTask> = VecDeque::new();
    let mut stopping = false;
    while !stopping {
        if connection.is_none() {
            match server.accept(Duration::from_millis(20)) {
                Ok(Some(new_connection)) => {
                    connection = Some(new_connection);
                    connected.store(true, Ordering::Release);
                }
                Ok(None) => {}
                // Another Dilo probing the socket (or a relay that closed before its
                // hello) is not an error and must not log or delay accepting.
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::UnexpectedEof
                    ) => {}
                Err(error) => {
                    eprintln!("dilo: browser link error: {error}");
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
        loop {
            match tasks.try_recv() {
                Ok(BrowserTask::Clear) => {
                    if let Some(conn) = connection.as_mut() {
                        let _ = conn.request(browser::Request::Clear);
                    }
                }
                Ok(BrowserTask::Cancel) => {
                    if let Some(conn) = connection.as_mut() {
                        let _ = conn.request(browser::Request::Clear);
                    }
                    waiting = None;
                    deferred.clear();
                }
                Ok(task) => deferred.push_back(task),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    stopping = true;
                    break;
                }
            }
        }
        if stopping {
            break;
        }
        if connection.is_none() {
            connected.store(false, Ordering::Release);
            waiting = None;
            while let Some(task) = deferred.pop_front() {
                fail_browser_task(task, &incoming);
            }
            continue;
        }
        let mut disconnected = false;
        if waiting.is_none()
            && let Some(task) = deferred.pop_front()
        {
            let conn = connection.as_mut().expect("connection checked above");
            match task {
                BrowserTask::Labels {
                    id,
                    generation,
                    scan,
                } => match conn.request(browser::Request::Labels) {
                    Ok(request_id) => {
                        waiting = Some(PendingBrowser {
                            request_id,
                            wait: BrowserWait::Labels {
                                id,
                                generation,
                                scan,
                            },
                            deadline: Instant::now() + BROWSER_LABEL_TIMEOUT,
                        });
                    }
                    Err(_) => {
                        disconnected = true;
                        send_scanned(&incoming, id, generation, scan, Vec::new(), true);
                    }
                },
                BrowserTask::Activate {
                    id,
                    generation,
                    element,
                } => match conn.request(browser::Request::Activate {
                    n: u32::try_from(element).unwrap_or(u32::MAX),
                }) {
                    Ok(request_id) => {
                        waiting = Some(PendingBrowser {
                            request_id,
                            wait: BrowserWait::Activate { id, generation },
                            deadline: Instant::now() + BROWSER_ACTIVATE_TIMEOUT,
                        });
                    }
                    Err(_) => {
                        disconnected = true;
                        send_io(
                            &incoming,
                            IoEvent::BrowserActivated {
                                id,
                                generation,
                                ok: false,
                            },
                        );
                    }
                },
                BrowserTask::Clear | BrowserTask::Cancel => {}
            }
        }
        if disconnected {
            connected.store(false, Ordering::Release);
            connection = None;
            continue;
        }
        if let Some(pending) = waiting.take() {
            if Instant::now() >= pending.deadline {
                fail_browser_wait(pending.wait, &incoming);
                continue;
            }
            if let Some(conn) = connection.as_mut() {
                let slice = pending
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20));
                match conn.wait_for(pending.request_id, slice, |_| {}) {
                    Ok(Some(message)) => match (pending.wait, message.body) {
                        (
                            BrowserWait::Labels {
                                id,
                                generation,
                                scan,
                            },
                            browser::Response::Labeled { labels, .. },
                        ) => {
                            send_scanned(
                                &incoming,
                                id,
                                generation,
                                scan,
                                browser_labels(labels),
                                true,
                            );
                        }
                        (
                            BrowserWait::Labels {
                                id,
                                generation,
                                scan,
                            },
                            _,
                        ) => send_scanned(&incoming, id, generation, scan, Vec::new(), true),
                        (
                            BrowserWait::Activate { id, generation },
                            browser::Response::Activated { ok, .. },
                        ) => send_io(&incoming, IoEvent::BrowserActivated { id, generation, ok }),
                        (BrowserWait::Activate { id, generation }, _) => send_io(
                            &incoming,
                            IoEvent::BrowserActivated {
                                id,
                                generation,
                                ok: false,
                            },
                        ),
                    },
                    Ok(None) => {
                        if conn.is_open() {
                            waiting = Some(pending);
                        } else {
                            fail_browser_wait(pending.wait, &incoming);
                            disconnected = true;
                        }
                    }
                    Err(_) => {
                        fail_browser_wait(pending.wait, &incoming);
                        disconnected = true;
                    }
                }
            }
            if disconnected {
                connected.store(false, Ordering::Release);
                connection = None;
            }
        } else if let Some(conn) = connection.as_mut() {
            match conn.response(Duration::from_millis(20)) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    connected.store(false, Ordering::Release);
                    connection = None;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => {
                    connected.store(false, Ordering::Release);
                    connection = None;
                }
            }
        }
    }
    if let Some(conn) = connection.take() {
        drop(conn);
    }
    connected.store(false, Ordering::Release);
}

// ---------------------------------------------------------------------------
// Dictation state in the IO thread

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WarmStatus {
    Pending,
    Ready,
    Failed,
}

struct DictationSession {
    generation: u64,
    client: Arc<OpenRouterClient>,
    status: tokio::sync::watch::Receiver<WarmStatus>,
    warm_task: tokio::task::JoinHandle<()>,
    transcribe_task: Option<tokio::task::JoinHandle<()>>,
}

fn dictation_notice(error: &OpenRouterError) -> Notice {
    match error {
        OpenRouterError::MissingKey => Notice::DictationNoKey,
        OpenRouterError::DailyCapExceeded { .. } => Notice::DictationCap,
        OpenRouterError::NoNetwork | OpenRouterError::Timeout => Notice::DictationNoNetwork,
        OpenRouterError::HttpError { status: 401 | 403 } => Notice::DictationNoKey,
        _ => Notice::DictationFailed,
    }
}

// ---------------------------------------------------------------------------
// STT and audio thread

fn stt_thread(
    requests: mpsc::Receiver<SttRequest>,
    incoming: Sender<Incoming>,
    config: Config,
    generation: Generation,
) {
    let mut start_audio = None;
    let (capture, reader) = match env::var_os("DILO_FAKE_WAV") {
        Some(path) => {
            let samples = match crate::audio::read_wav(Path::new(&path)) {
                Ok(samples) => samples,
                Err(error) => {
                    eprintln!("dilo: fake audio unavailable: {error}");
                    return;
                }
            };
            let start = Arc::new(AtomicBool::new(false));
            start_audio = Some(start.clone());
            match Capture::start_fake(samples, start) {
                Ok(pair) => pair,
                Err(error) => {
                    eprintln!("dilo: fake audio unavailable: {error}");
                    return;
                }
            }
        }
        None => match Capture::start(config.microphone.clone()) {
            Ok(pair) => pair,
            Err(error) => {
                eprintln!("dilo: microphone unavailable: {error}");
                return;
            }
        },
    };
    // Do not load the speech models until audio capture works, and do not give up
    // when the display manager starts Dilo before the audio server: keep waiting
    // while keeping early requests for the listener. A dictation request cannot
    // record without a microphone, so answer it with DictationFailed at once.
    let mut pending = Vec::new();
    let mut wait_notice = MicrophoneWait::new();
    loop {
        let status = reader.status();
        if matches!(status, AudioStatus::Capturing(_)) {
            break;
        }
        if let Some(message) = wait_notice.notice(&status) {
            eprintln!("{message}");
        }
        match requests.try_recv() {
            Ok(SttRequest::StartDictation { generation }) => {
                let _ = incoming.send(Incoming::Core(CoreEvent::Stt(SttEvent::DictationFailed {
                    generation,
                })));
            }
            Ok(request) => pending.push(request),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return,
        }
        thread::sleep(Duration::from_millis(50));
    }
    let mut listener = match Listener::new(&config, generation) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("dilo: speech models unavailable: {error}");
            return;
        }
    };
    for request in pending {
        match listener.request(request) {
            Ok(events) => {
                for event in events {
                    let _ = incoming.send(Incoming::Core(CoreEvent::Stt(event)));
                }
            }
            Err(error) => {
                eprintln!("dilo: speech stopped: {error}");
                return;
            }
        }
    }
    if let Some(start) = start_audio {
        start.store(true, Ordering::Release);
    }
    let _capture = capture;
    if let Err(error) = stt::run(listener, reader, &requests, |event| {
        let _ = incoming.send(Incoming::Core(CoreEvent::Stt(event)));
    }) {
        eprintln!("dilo: speech stopped: {error}");
    }
}

/// The message for a microphone status, with any failure reason.
fn waiting_for_microphone(status: &AudioStatus) -> Option<String> {
    match status {
        AudioStatus::Capturing(_) => None,
        AudioStatus::Waiting => {
            Some("dilo: waiting for microphone: no input device yet".to_owned())
        }
        AudioStatus::Failed(device, problem) => Some(format!(
            "dilo: waiting for microphone: {}: {problem}",
            device.name
        )),
    }
}

/// Prints the waiting message only after a short grace period, so a normal start
/// does not print it, and prints again if the status becomes Failed with a reason.
struct MicrophoneWait {
    started: Instant,
    waiting_printed: bool,
    last_failure: Option<String>,
}

impl MicrophoneWait {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            waiting_printed: false,
            last_failure: None,
        }
    }

    fn notice(&mut self, status: &AudioStatus) -> Option<String> {
        match status {
            AudioStatus::Capturing(_) => None,
            AudioStatus::Failed(_, _) => {
                let message = waiting_for_microphone(status)?;
                if self.last_failure.as_deref() == Some(message.as_str()) {
                    return None;
                }
                self.last_failure = Some(message.clone());
                Some(message)
            }
            AudioStatus::Waiting => {
                if self.waiting_printed
                    || self.last_failure.is_some()
                    || self.started.elapsed() < Duration::from_secs(2)
                {
                    return None;
                }
                self.waiting_printed = true;
                waiting_for_microphone(status)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// IO thread: AT-SPI, zoom grid, socket clients, tray, opens

struct ClientRequest {
    request: Request,
    reply: oneshot::Sender<Reply>,
}

#[allow(clippy::too_many_arguments)]
fn io_thread(
    listener: std::os::unix::net::UnixListener,
    requests: tokio_mpsc::UnboundedReceiver<IoRequest>,
    incoming: Sender<Incoming>,
    tray: Option<mpsc::Sender<crate::core::State>>,
    ready: SyncSender<Result<(), String>>,
    generation: Generation,
    browser_tx: Sender<BrowserTask>,
    browser_connected: Arc<AtomicBool>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(format!("cannot start IO runtime: {error}")));
            return;
        }
    };
    runtime.block_on(async move {
        if let Err(error) = listener.set_nonblocking(true) {
            let _ = ready.send(Err(format!("command socket: {error}")));
            return;
        }
        let listener = match TokioUnixListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                let _ = ready.send(Err(format!("command socket: {error}")));
                return;
            }
        };
        let scanner = match tokio::time::timeout(
            Duration::from_millis(1200),
            AtspiScanner::connect(),
        )
        .await
        {
            Ok(Ok(scanner)) => Some(Arc::new(tokio::sync::Mutex::new(scanner))),
            _ => None,
        };
        let _ = ready.send(Ok(()));

        let (client_tx, mut client_rx) = tokio_mpsc::unbounded_channel::<ClientRequest>();
        let mut pending_clients: HashMap<CommandId, oneshot::Sender<Reply>> = HashMap::new();
        let mut scans: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        let mut requests = requests;
        let mut dictation: Option<DictationSession> = None;

        loop {
            tokio::select! {
                biased;
                request = requests.recv() => {
                    let Some(request) = request else { break };
                    match request {
                        IoRequest::Scan { id, generation, scan, window } => {
                            if window
                                .as_ref()
                                .is_some_and(|window| browser::is_chrome_class(&window.class))
                            {
                                // Chrome pages use the extension when it is connected;
                                // otherwise (or if it returns nothing) core falls back to
                                // the grid.
                                if browser_connected.load(Ordering::Acquire) {
                                    if browser_tx
                                        .send(BrowserTask::Labels {
                                            id,
                                            generation,
                                            scan,
                                        })
                                        .is_err()
                                    {
                                        let _ = incoming.send(Incoming::Core(CoreEvent::Io(
                                            IoEvent::Scanned {
                                                id,
                                                generation,
                                                scan,
                                                labels: Vec::new(),
                                                browser: false,
                                            },
                                        )));
                                    }
                                } else {
                                    let _ = incoming.send(Incoming::Core(CoreEvent::Io(
                                        IoEvent::Scanned {
                                            id,
                                            generation,
                                            scan,
                                            labels: Vec::new(),
                                            browser: false,
                                        },
                                    )));
                                }
                            } else {
                                scans.retain(|handle| !handle.is_finished());
                                let scanner = scanner.clone();
                                let incoming = incoming.clone();
                                let handle = tokio::spawn(async move {
                                    let labels = match (scanner, window) {
                                        (Some(scanner), Some(window)) => {
                                            let active = crate::labels::atspi::ActiveWindow {
                                                pid: window.pid,
                                                class: window.class,
                                                geometry: window.geometry,
                                            };
                                            let mut guard = scanner.lock().await;
                                            guard.scan(active).await.labels
                                        }
                                        _ => Vec::new(),
                                    };
                                    let _ = incoming.send(Incoming::Core(CoreEvent::Io(
                                        IoEvent::Scanned {
                                            id,
                                            generation,
                                            scan,
                                            labels,
                                            browser: false,
                                        },
                                    )));
                                });
                                scans.push(handle);
                            }
                        }
                        IoRequest::ZoomGrid { id, generation, scan, area, level } => {
                            let labels = grid::cells(area, level);
                            let _ = incoming.send(Incoming::Core(CoreEvent::Io(
                                IoEvent::Scanned {
                                    id,
                                    generation,
                                    scan,
                                    labels,
                                    browser: false,
                                },
                            )));
                        }
                        IoRequest::Open { argv, .. } => {
                            if let Some((program, args)) = argv.split_first() {
                                match Command::new(program)
                                    .args(args)
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .spawn()
                                {
                                    Ok(mut child) => {
                                        thread::spawn(move || {
                                            let _ = child.wait();
                                        });
                                    }
                                    Err(error) => {
                                        eprintln!("dilo: cannot start {program}: {error}");
                                    }
                                }
                            }
                        }
                        IoRequest::HerdrTab { id, generation: request_generation, tab } => {
                            let herdr_generation = generation.clone();
                            let done = incoming.clone();
                            tokio::task::spawn_blocking(move || {
                                let ok = herdr::Herdr::new()
                                    .perform(tab, &herdr_generation, request_generation)
                                    .is_ok();
                                let _ = done.send(Incoming::Core(CoreEvent::Io(
                                    IoEvent::HerdrDone {
                                        id,
                                        generation: request_generation,
                                        ok,
                                    },
                                )));
                            });
                        }
                        IoRequest::ClearBrowser => {
                            let _ = browser_tx.send(BrowserTask::Clear);
                        }
                        IoRequest::Activate {
                            id,
                            generation,
                            element,
                        } => {
                            if !browser_connected.load(Ordering::Acquire)
                                || browser_tx
                                    .send(BrowserTask::Activate {
                                        id,
                                        generation,
                                        element,
                                    })
                                    .is_err()
                            {
                                let _ = incoming.send(Incoming::Core(CoreEvent::Io(
                                    IoEvent::BrowserActivated {
                                        id,
                                        generation,
                                        ok: false,
                                    },
                                )));
                            }
                        }
                        IoRequest::PrepareDictation { generation } => {
                            if let Some(old) = dictation.take() {
                                old.warm_task.abort();
                                if let Some(task) = old.transcribe_task {
                                    task.abort();
                                }
                            }
                            let config = OpenRouterConfig::from_env();
                            let cap = config.daily_cap_usd;
                            match OpenRouterClient::from_env(config) {
                                Err(error) => {
                                    let _ = incoming.send(Incoming::Core(CoreEvent::Io(
                                        IoEvent::DictationUnavailable {
                                            generation,
                                            notice: dictation_notice(&error),
                                        },
                                    )));
                                }
                                Ok(client) => {
                                    let client = Arc::new(client);
                                    let (status_tx, status_rx) =
                                        tokio::sync::watch::channel(WarmStatus::Pending);
                                    let incoming_warm = incoming.clone();
                                    let client_warm = client.clone();
                                    let warm_task = tokio::spawn(async move {
                                        let check_client = client_warm.clone();
                                        let capped = tokio::task::spawn_blocking(move || {
                                            check_client.today_usage()
                                        })
                                        .await
                                        .ok()
                                        .and_then(Result::ok)
                                        .is_some_and(|usage| usage.cost_usd >= cap - 1e-12);
                                        if capped {
                                            let _ = incoming_warm.send(Incoming::Core(
                                                CoreEvent::Io(IoEvent::DictationUnavailable {
                                                    generation,
                                                    notice: Notice::DictationCap,
                                                }),
                                            ));
                                            let _ = status_tx.send(WarmStatus::Failed);
                                            return;
                                        }
                                        let status = match client_warm.warm_up().await {
                                            Ok(()) => WarmStatus::Ready,
                                            Err(error) => {
                                                let _ = incoming_warm.send(Incoming::Core(
                                                    CoreEvent::Io(
                                                        IoEvent::DictationUnavailable {
                                                            generation,
                                                            notice: dictation_notice(&error),
                                                        },
                                                    ),
                                                ));
                                                WarmStatus::Failed
                                            }
                                        };
                                        let _ = status_tx.send(status);
                                    });
                                    dictation = Some(DictationSession {
                                        generation,
                                        client,
                                        status: status_rx,
                                        warm_task,
                                        transcribe_task: None,
                                    });
                                }
                            }
                        }
                        IoRequest::Transcribe {
                            id,
                            generation,
                            audio,
                        } => {
                            let matching = dictation
                                .as_mut()
                                .filter(|session| session.generation == generation);
                            if let Some(session) = matching {
                                if let Some(old) = session.transcribe_task.take() {
                                    old.abort();
                                }
                                let client = session.client.clone();
                                let mut status = session.status.clone();
                                let incoming_task = incoming.clone();
                                let samples = audio.0;
                                let task = tokio::spawn(async move {
                                    let ready = loop {
                                        let current = *status.borrow_and_update();
                                        match current {
                                            WarmStatus::Pending => {
                                                if status.changed().await.is_err() {
                                                    return;
                                                }
                                            }
                                            WarmStatus::Ready => break true,
                                            WarmStatus::Failed => break false,
                                        }
                                    };
                                    if !ready {
                                        return;
                                    }
                                    // The client's elapsed times start inside this call;
                                    // start the clock here so the warm-up wait stays in
                                    // the upload step instead of moving to check-and-type.
                                    let request_started = Instant::now();
                                    match client.transcribe_audio(&samples).await {
                                        Ok(transcript) => {
                                            let first_byte = transcript
                                                .first_byte
                                                .map(|elapsed| request_started + elapsed);
                                            let response_done = transcript
                                                .response_done
                                                .map(|elapsed| request_started + elapsed);
                                            let _ = incoming_task.send(Incoming::Core(
                                                CoreEvent::Io(IoEvent::Transcribed {
                                                    id,
                                                    generation,
                                                    text: Some(transcript.text),
                                                    first_byte,
                                                    response_done,
                                                }),
                                            ));
                                        }
                                        Err(error) => {
                                            let _ = incoming_task.send(Incoming::Core(
                                                CoreEvent::Io(IoEvent::DictationUnavailable {
                                                    generation,
                                                    notice: dictation_notice(&error),
                                                }),
                                            ));
                                        }
                                    }
                                });
                                session.transcribe_task = Some(task);
                            } else {
                                let _ = incoming.send(Incoming::Core(CoreEvent::Io(
                                    IoEvent::DictationUnavailable {
                                        generation,
                                        notice: Notice::DictationFailed,
                                    },
                                )));
                            }
                        }
                        IoRequest::Status(state) => {
                            if let Some(states) = &tray {
                                let _ = states.send(state);
                            }
                        }
                        IoRequest::Complete { id, outcome } => {
                            if let Some(reply_tx) = pending_clients.remove(&id) {
                                let message = outcome.message();
                                let reply = if outcome.ok() {
                                    Reply::Ok { result: message }
                                } else {
                                    Reply::Error { message }
                                };
                                let _ = reply_tx.send(reply);
                            }
                        }
                        IoRequest::Cancel => {
                            for handle in scans.drain(..) {
                                handle.abort();
                            }
                            if let Some(session) = dictation.take() {
                                session.warm_task.abort();
                                if let Some(task) = session.transcribe_task {
                                    task.abort();
                                }
                            }
                            let _ = browser_tx.send(BrowserTask::Cancel);
                        }
                    }
                }
                Some(client) = client_rx.recv() => {
                    let Request { command, open_box } = client.request;
                    if open_box {
                        let id = CommandId::next();
                        pending_clients.insert(id, client.reply);
                        let _ = incoming.send(Incoming::Core(CoreEvent::Io(
                            IoEvent::OpenBox { id },
                        )));
                    } else if command.trim().is_empty() {
                        let _ = client.reply.send(Reply::Error {
                            message: "empty command".into(),
                        });
                    } else {
                        let id = CommandId::next();
                        pending_clients.insert(id, client.reply);
                        let _ = incoming.send(Incoming::Core(CoreEvent::Io(
                            IoEvent::Typed { id, text: Spoken(command) },
                        )));
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let client_tx = client_tx.clone();
                            tokio::spawn(async move {
                                let (read, mut write) = stream.into_split();
                                let mut reader = BufReader::new(
                                    tokio::io::AsyncReadExt::take(read, (ipc::MAX_LINE + 1) as u64),
                                );
                                let mut line = Vec::new();
                                let read = tokio::time::timeout(
                                    Duration::from_secs(2),
                                    reader.read_until(b'\n', &mut line),
                                )
                                .await;
                                let reply = match read {
                                    Ok(Ok(_)) if line.len() <= ipc::MAX_LINE => {
                                        match serde_json::from_slice::<Request>(&line) {
                                            Ok(request) => {
                                                let (reply_tx, reply_rx) = oneshot::channel();
                                                if client_tx
                                                    .send(ClientRequest { request, reply: reply_tx })
                                                    .is_err()
                                                {
                                                    Reply::Error {
                                                        message: "dilo is stopping".into(),
                                                    }
                                                } else {
                                                    reply_rx.await.unwrap_or(Reply::Error {
                                                        message: "dilo stopped".into(),
                                                    })
                                                }
                                            }
                                            Err(_) => Reply::Error {
                                                message: "bad request".into(),
                                            },
                                        }
                                    }
                                    _ => Reply::Error {
                                        message: "bad request".into(),
                                    },
                                };
                                if let Ok(bytes) = ipc::encode_line(&reply) {
                                    let _ = write.write_all(&bytes).await;
                                    let _ = write.shutdown().await;
                                }
                            });
                        }
                        Err(error) => {
                            eprintln!("dilo: command socket accept failed: {error}");
                        }
                    }
                }
            }
        }
        for handle in scans.drain(..) {
            handle.abort();
        }
    });
}

// ---------------------------------------------------------------------------
// X11 thread

struct X11Ui {
    active_window: x11rb::protocol::xproto::Window,
    active_class: String,
    last_labels: Vec<Label>,
    last_notice: Option<Notice>,
    box_open: bool,
    box_text: String,
    box_grab_time: u32,
    layout: Option<KeyLayout>,
}

fn x11_thread(
    requests: mpsc::Receiver<X11Request>,
    incoming: Sender<Incoming>,
    generation: Generation,
    config: Config,
    ready: SyncSender<Result<(), String>>,
) {
    let x = match X11::connect() {
        Ok(x) => x,
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };
    let overlay = match Overlay::new(&x) {
        Ok(overlay) => overlay,
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };
    let widget = if config.floating_logo {
        match FloatingLogo::new(&x, config.floating_logo_scale, config.primary_language) {
            Ok(widget) => Some(widget),
            Err(error) => {
                let _ = ready.send(Err(error.to_string()));
                return;
            }
        }
    } else {
        None
    };
    let input = X11Input::new(&x);
    let active_atom = match x.conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") {
        Ok(cookie) => match cookie.reply() {
            Ok(reply) => reply.atom,
            Err(error) => {
                let _ = ready.send(Err(format!("X11 atom: {error}")));
                return;
            }
        },
        Err(error) => {
            let _ = ready.send(Err(format!("X11 atom: {error}")));
            return;
        }
    };
    let root_events = x.conn.change_window_attributes(
        x.root,
        &ChangeWindowAttributesAux::new()
            .event_mask(EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY),
    );
    let root_events = match root_events {
        Ok(cookie) => cookie.check().map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = root_events {
        let _ = ready.send(Err(format!("X11 root events: {error}")));
        return;
    }

    let mut ui = X11Ui {
        active_window: x.root,
        active_class: String::new(),
        last_labels: Vec::new(),
        last_notice: None,
        box_open: false,
        box_text: String::new(),
        box_grab_time: 0,
        layout: None,
    };
    refresh_active(&x, &mut ui, &incoming, false);
    let _ = ready.send(Ok(()));

    // Wake every millisecond while handling input, then back off to 10 ms when idle
    // so the polling loop does not spend measurable CPU during silence.
    let mut idle = 0u32;
    loop {
        let mut worked = false;
        loop {
            match requests.try_recv() {
                Ok(request) => {
                    worked = true;
                    handle_x11_request(
                        &x,
                        &overlay,
                        widget.as_ref(),
                        &input,
                        &config,
                        &mut ui,
                        request,
                        &generation,
                        &incoming,
                    );
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        loop {
            match x.poll_event() {
                Ok(Some(event)) => {
                    worked = true;
                    let _ = handle_x11_event(
                        &x,
                        &overlay,
                        widget.as_ref(),
                        &mut ui,
                        event,
                        active_atom,
                        &incoming,
                    );
                }
                Ok(None) => break,
                Err(_) => {
                    let _ = incoming.send(Incoming::Quit);
                    return;
                }
            }
        }
        if worked {
            idle = 0;
            thread::sleep(Duration::from_millis(1));
        } else if idle < 4 {
            idle += 1;
            thread::sleep(Duration::from_millis(1));
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn window_context(x: &X11) -> (ActiveWindowInfo, x11rb::protocol::xproto::Window) {
    let id = x11::active_window(&x.conn, x.root).unwrap_or(x.root);
    if id != x.root
        && let Ok(info) = x.window_info(id)
    {
        let pid = x.window_pid(id).ok().flatten().unwrap_or(0);
        return (
            ActiveWindowInfo {
                pid,
                class: info.class,
                geometry: info.geometry,
                window: u64::from(id),
            },
            id,
        );
    }
    let geometry = x
        .monitors()
        .ok()
        .and_then(|monitors| {
            monitors
                .iter()
                .find(|monitor| monitor.primary)
                .or_else(|| monitors.first())
                .map(|monitor| monitor.geometry)
        })
        .or_else(|| x.root_geometry().ok())
        .unwrap_or_default();
    (
        ActiveWindowInfo {
            pid: 0,
            class: String::new(),
            geometry,
            window: u64::from(x.root),
        },
        x.root,
    )
}

fn refresh_active(x: &X11, ui: &mut X11Ui, incoming: &Sender<Incoming>, notify: bool) {
    let (info, id) = window_context(x);
    if id != x.root
        && let Ok(cookie) = x.conn.change_window_attributes(
            id,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::BUTTON_PRESS),
        )
    {
        let _ = cookie.check();
    }
    if id != ui.active_window || info.class != ui.active_class {
        ui.active_window = id;
        ui.active_class = info.class.clone();
    }
    let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::ActiveWindow(info))));
    if notify {
        let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::WindowChanged)));
    }
}

fn load_layout(x: &X11) -> Option<KeyLayout> {
    let setup = x.conn.setup();
    let count = setup.max_keycode - setup.min_keycode + 1;
    let reply = x
        .conn
        .get_keyboard_mapping(setup.min_keycode, count)
        .ok()?
        .reply()
        .ok()?;
    Some(KeyLayout::new(
        setup.min_keycode,
        reply.keysyms_per_keycode,
        reply.keysyms,
    ))
}

fn open_box(x: &X11, overlay: &Overlay, ui: &mut X11Ui, time: u32) -> bool {
    let grab = |time: u32| {
        x.conn
            .grab_keyboard(false, x.root, time, GrabMode::ASYNC, GrabMode::ASYNC)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.status == GrabStatus::SUCCESS)
    };
    // A real timestamp lets the matching ungrab succeed later. CurrentTime is
    // only a fallback, but then the server records its own grab time.
    let mut grab_time = time;
    let mut grabbed = grab(time);
    if !grabbed && time != CURRENT_TIME {
        grab_time = CURRENT_TIME;
        grabbed = grab(CURRENT_TIME);
    }
    if !grabbed {
        return false;
    }
    ui.box_grab_time = grab_time;
    ui.box_open = true;
    ui.box_text.clear();
    ui.layout = load_layout(x);
    let _ = overlay.raise();
    let _ = overlay.draw_box("");
    true
}

fn close_box(x: &X11, overlay: &Overlay, ui: &mut X11Ui, restore: bool, time: u32) {
    if ui.box_open {
        let ungrab_time = if time == CURRENT_TIME {
            ui.box_grab_time
        } else {
            time
        };
        let _ = x.conn.ungrab_keyboard(ungrab_time);
        let _ = x.conn.flush();
        ui.box_open = false;
        ui.box_text.clear();
        ui.box_grab_time = 0;
        ui.layout = None;
    }
    if restore && (!ui.last_labels.is_empty() || ui.last_notice.is_some()) {
        let _ = overlay.draw(&ui.last_labels, ui.last_notice.map(Notice::text));
    } else {
        let _ = overlay.clear();
        if !restore {
            ui.last_labels.clear();
            ui.last_notice = None;
        }
    }
}

fn overlay_has_content(ui: &X11Ui) -> bool {
    ui.box_open || !ui.last_labels.is_empty() || ui.last_notice.is_some()
}

/// Keeps the logo above apps and labels/the typed box above the logo.
fn restack(overlay: &Overlay, widget: Option<&FloatingLogo<'_>>, ui: &X11Ui) {
    if let Some(widget) = widget {
        let _ = widget.raise();
    }
    if overlay_has_content(ui) {
        let _ = overlay.raise();
    }
}

fn handle_x11_event(
    x: &X11,
    overlay: &Overlay,
    widget: Option<&FloatingLogo<'_>>,
    ui: &mut X11Ui,
    event: Event,
    active_atom: u32,
    incoming: &Sender<Incoming>,
) -> x11::Result<()> {
    match &event {
        Event::Expose(expose)
            if widget.is_some_and(|widget| expose.window == widget.window())
                && expose.count == 0 =>
        {
            if let Some(widget) = widget {
                let _ = widget.handle_event(&event);
            }
        }
        Event::Expose(expose) if expose.window == overlay.window() && expose.count == 0 => {
            let _ = overlay.handle_event(&event);
        }
        Event::ButtonPress(button)
            if widget.is_some_and(|widget| button.event == widget.window()) =>
        {
            if button.detail == 1
                && let Some(action) = widget.and_then(|widget| {
                    widget.click_at(i32::from(button.event_x), i32::from(button.event_y))
                })
            {
                let event = match action {
                    WidgetClick::Hotkey => X11Event::Hotkey,
                    WidgetClick::Stop => X11Event::Stop,
                };
                let _ = incoming.send(Incoming::Core(CoreEvent::X11(event)));
            }
        }
        Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
            if let Some(widget) = widget {
                let _ = widget.reposition();
            }
            restack(overlay, widget, ui);
        }
        Event::KeyPress(key) => {
            if x.is_hotkey(&event) {
                // Super+Space toggles voice listening; the typed box opens with
                // `dilo box`.
                let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Hotkey)));
                return Ok(());
            }
            if !ui.box_open {
                return Ok(());
            }
            if ui.layout.is_none() {
                ui.layout = load_layout(x);
            }
            let action = match &ui.layout {
                Some(layout) => layout.action(key.detail, u16::from(key.state)),
                None => typed::KeyAction::Ignore,
            };
            match action {
                typed::KeyAction::Enter => {
                    let text = std::mem::take(&mut ui.box_text);
                    close_box(x, overlay, ui, true, key.time);
                    restack(overlay, widget, ui);
                    if !text.trim().is_empty() {
                        let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Typed {
                            id: CommandId::next(),
                            text: Spoken(text),
                        })));
                    }
                }
                typed::KeyAction::Escape => {
                    close_box(x, overlay, ui, false, key.time);
                    restack(overlay, widget, ui);
                    let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::TypedBox {
                        open: false,
                    })));
                }
                action => {
                    if typed::apply(&mut ui.box_text, action) {
                        let _ = overlay.draw_box(&ui.box_text);
                    }
                }
            }
        }
        Event::PropertyNotify(property)
            if property.window == x.root && property.atom == active_atom =>
        {
            refresh_active(x, ui, incoming, true);
            restack(overlay, widget, ui);
        }
        Event::ConfigureNotify(configure) if configure.window == ui.active_window => {
            refresh_active(x, ui, incoming, true);
            restack(overlay, widget, ui);
        }
        Event::MapNotify(map)
            if map.event == x.root
                && widget.is_some_and(|widget| {
                    map.window != widget.window() && map.window != overlay.window()
                }) =>
        {
            restack(overlay, widget, ui);
        }
        Event::ButtonPress(button) if button.event == ui.active_window => {
            let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::WindowChanged)));
            restack(overlay, widget, ui);
        }
        Event::DestroyNotify(destroy) if destroy.window == ui.active_window => {
            refresh_active(x, ui, incoming, true);
            restack(overlay, widget, ui);
        }
        Event::MappingNotify(_) if ui.box_open => {
            ui.layout = load_layout(x);
        }
        _ => {}
    }
    Ok(())
}

enum PerformOutcome {
    Done,
    Cancelled,
    Failed(String),
    /// The active terminal runs herdr; the tab action belongs to herdr.
    UseHerdr(Tab),
    /// The terminal may run herdr, so the action was skipped with a notice.
    Notice(Notice),
}

fn chord_names(chord: &Chord) -> Vec<String> {
    let mut names = Vec::new();
    if chord.ctrl {
        names.push("Control_L".into());
    }
    if chord.shift {
        names.push("Shift_L".into());
    }
    if chord.alt {
        names.push("Alt_L".into());
    }
    if chord.logo {
        names.push("Super_L".into());
    }
    names.push(chord.key.clone());
    names
}

/// Runs synthetic pointer input at a root position, temporarily clearing the
/// widget's input region when that position is over it so the app below gets it.
fn input_through_widget(
    widget: Option<&FloatingLogo<'_>>,
    x: i32,
    y: i32,
    action: impl FnOnce() -> x11::Result<()>,
) -> x11::Result<()> {
    let Some(widget) = widget.filter(|widget| widget.covers_screen_point(x, y)) else {
        return action();
    };
    if let Err(error) = widget.suspend_input() {
        let _ = widget.restore_input();
        return Err(error);
    }
    let performed = action();
    // XTEST queues pointer events asynchronously; keep the widget's input
    // region empty until the server has routed them to the app below.
    if performed.is_ok() {
        thread::sleep(Duration::from_millis(25));
    }
    let restored = widget.restore_input();
    match (performed, restored) {
        (Err(error), _) | (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn perform_input(
    input: &X11Input,
    config: &Config,
    ui: &X11Ui,
    widget: Option<&FloatingLogo<'_>>,
    active: &ActiveWindowInfo,
    generation: &Generation,
    request_generation: u64,
    action: &Input,
) -> PerformOutcome {
    let result = match action {
        Input::Click { x: px, y: py } => {
            input_through_widget(widget, *px, *py, || input.click(*px, *py, 1))
        }
        Input::Press(key) => input.command_key(*key),
        Input::Scroll(scroll) => match input.pointer_position() {
            Ok((x, y)) => input_through_widget(widget, x, y, || input.scroll(*scroll)),
            Err(error) => Err(error),
        },
        Input::Type(text) => {
            return match input.type_text(&text.0, generation, request_generation, ui.active_window)
            {
                Ok(true) => PerformOutcome::Done,
                Ok(false) => PerformOutcome::Cancelled,
                Err(error) => PerformOutcome::Failed(error.to_string()),
            };
        }
        Input::TypeInWindow { text, window } => {
            let expected = window
                .and_then(|window| u32::try_from(window).ok())
                .unwrap_or(ui.active_window);
            return match input.type_text(&text.0, generation, request_generation, expected) {
                Ok(true) => PerformOutcome::Done,
                Ok(false) => PerformOutcome::Cancelled,
                Err(error) => PerformOutcome::Failed(error.to_string()),
            };
        }
        Input::DeleteWord => {
            let chord = chord_names(&config.keys_for(&active.class).delete_word);
            let names: Vec<&str> = chord.iter().map(String::as_str).collect();
            input.chord(&names)
        }
        Input::Tab(tab) => {
            if crate::core::is_terminal_class(&active.class) {
                match herdr::detect(active.pid) {
                    herdr::Presence::Active => return PerformOutcome::UseHerdr(*tab),
                    herdr::Presence::Uncertain => {
                        return PerformOutcome::Notice(Notice::HerdrUncertain);
                    }
                    herdr::Presence::Absent => {}
                }
            }
            let keys = config.keys_for(&active.class);
            let chord = match tab {
                Tab::Next => &keys.next_tab,
                Tab::Previous => &keys.previous_tab,
                Tab::Close => &keys.close_tab,
            };
            let chord = chord_names(chord);
            let names: Vec<&str> = chord.iter().map(String::as_str).collect();
            input.chord(&names)
        }
    };
    match result {
        Ok(()) => PerformOutcome::Done,
        Err(error) => PerformOutcome::Failed(error.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_x11_request(
    x: &X11,
    overlay: &Overlay,
    widget: Option<&FloatingLogo<'_>>,
    input: &X11Input,
    config: &Config,
    ui: &mut X11Ui,
    request: X11Request,
    generation: &Generation,
    incoming: &Sender<Incoming>,
) {
    match request {
        X11Request::ShowLabels {
            id,
            generation: request_generation,
            labels,
            notice,
        } => {
            if !generation.is_current(request_generation) {
                let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Cancelled { id })));
                return;
            }
            let _ = overlay.raise();
            let drawn = overlay.draw(&labels, notice.map(Notice::text));
            if ui.box_open {
                let _ = overlay.draw_box(&ui.box_text);
            }
            if drawn.is_ok() {
                ui.last_labels = labels;
                ui.last_notice = notice;
                restack(overlay, widget, ui);
                let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Done {
                    id,
                    at: Instant::now(),
                })));
            } else {
                let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Cancelled { id })));
            }
        }
        X11Request::HideLabels => {
            if ui.box_open {
                let time = ui.box_grab_time;
                close_box(x, overlay, ui, false, time);
            }
            ui.last_labels.clear();
            ui.last_notice = None;
            let _ = overlay.clear();
            restack(overlay, widget, ui);
        }
        X11Request::OpenBox {
            id,
            generation: request_generation,
        } => {
            if !generation.is_current(request_generation) {
                let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Cancelled { id })));
                return;
            }
            if ui.box_open || open_box(x, overlay, ui, CURRENT_TIME) {
                restack(overlay, widget, ui);
                let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Done {
                    id,
                    at: Instant::now(),
                })));
            } else {
                let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Cancelled { id })));
            }
        }
        X11Request::Perform {
            id,
            generation: request_generation,
            input: action,
        } => {
            if !generation.is_current(request_generation) {
                let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Cancelled { id })));
                return;
            }
            // Read the active window now, not from the last event, so herdr detection
            // and the key map belong to the window that has focus at this moment.
            let (active, _) = window_context(x);
            match perform_input(
                input,
                config,
                ui,
                widget,
                &active,
                generation,
                request_generation,
                &action,
            ) {
                PerformOutcome::Done => {
                    // Confirm the X server has processed the action before timing it.
                    if let Ok(cookie) = x.conn.get_input_focus() {
                        let _ = cookie.reply();
                    }
                    let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Done {
                        id,
                        at: Instant::now(),
                    })));
                }
                PerformOutcome::Cancelled => {
                    let _ =
                        incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Cancelled { id })));
                }
                PerformOutcome::Failed(error) => {
                    eprintln!("dilo: input failed: {error}");
                    let _ =
                        incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Cancelled { id })));
                }
                PerformOutcome::UseHerdr(tab) => {
                    let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::UseHerdr {
                        id,
                        generation: request_generation,
                        tab,
                    })));
                }
                PerformOutcome::Notice(notice) => {
                    let _ = incoming.send(Incoming::Core(CoreEvent::X11(X11Event::Notice {
                        id,
                        generation: request_generation,
                        notice,
                    })));
                }
            }
        }
        X11Request::WidgetStatus(status) => {
            if let Some(widget) = widget
                && widget.set_status(status).is_ok()
            {
                restack(overlay, Some(widget), ui);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Device;

    #[test]
    fn waiting_message_includes_a_failure_reason() {
        let device = Device {
            id: "headset".into(),
            name: "Headset".into(),
        };
        let failed = AudioStatus::Failed(device.clone(), "device busy".into());
        let message = waiting_for_microphone(&failed).expect("waiting message");
        assert!(message.contains("waiting for microphone"));
        assert!(message.contains("Headset"));
        assert!(message.contains("device busy"));
        let waiting = waiting_for_microphone(&AudioStatus::Waiting).expect("waiting message");
        assert!(waiting.contains("waiting for microphone"));
        assert!(waiting_for_microphone(&AudioStatus::Capturing(device)).is_none());
    }

    #[test]
    fn waiting_waits_before_printing_and_prints_a_later_failure() {
        let device = Device {
            id: "headset".into(),
            name: "Headset".into(),
        };
        let failed = AudioStatus::Failed(device, "device busy".into());
        let mut wait = MicrophoneWait::new();
        assert!(wait.notice(&AudioStatus::Waiting).is_none());
        wait.started = Instant::now() - Duration::from_secs(2);
        let waiting = wait.notice(&AudioStatus::Waiting).expect("waiting message");
        assert!(waiting.contains("waiting for microphone"));
        assert!(wait.notice(&AudioStatus::Waiting).is_none());
        let failure = wait.notice(&failed).expect("failure message");
        assert!(failure.contains("device busy"));
        assert!(wait.notice(&failed).is_none());
        let mut immediate = MicrophoneWait::new();
        assert!(
            immediate
                .notice(&failed)
                .expect("failure message")
                .contains("device busy")
        );
    }
}
