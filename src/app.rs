//! The running application: desktop, IO, STT and audio threads, the core event loop,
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

use crate::{
    audio::{Capture, Status as AudioStatus},
    backend::{Backend, Events, Link, Session},
    browser,
    config::Config,
    core::{Core, Generation},
    herdr,
    ipc::{self, Reply, Request},
    labels::{Label, Target, atspi::AtspiScanner, grid},
    messages::{
        Action, DesktopEvent, DesktopRequest, Event as CoreEvent, Incoming, IoEvent, IoRequest,
        Notice, Outcome, Spoken, SttEvent, SttRequest,
    },
    metrics::{CommandId, Metrics, Step},
    stt::{
        self, Listener,
        openrouter::{OpenRouterClient, OpenRouterConfig, OpenRouterError},
    },
    tray,
};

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
    let backend = Backend::for_session(&Session::from_env())?;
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

    let generation = Generation::default();
    let (incoming_tx, incoming_rx) = mpsc::channel::<Incoming>();
    let (desktop_tx, desktop_rx) = mpsc::channel::<DesktopRequest>();
    let (io_tx, io_rx) = tokio_mpsc::unbounded_channel::<IoRequest>();
    let (stt_tx, stt_rx) = mpsc::channel::<SttRequest>();

    let (desktop_ready_tx, desktop_ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let link = Link {
        requests: desktop_rx,
        events: Events::new(incoming_tx.clone()),
        generation: generation.clone(),
        config: config.clone(),
        ready: desktop_ready_tx,
    };
    let desktop_handle = thread::Builder::new()
        .name(backend.thread_name().into())
        .spawn(move || backend.run(link))
        .map_err(|error| format!("cannot spawn {} thread: {error}", backend.name()))?;
    match desktop_ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let _ = desktop_handle.join();
            return Err(error);
        }
        Err(_) => {
            let _ = desktop_handle.join();
            return Err(format!(
                "{} thread stopped before it was ready",
                backend.name()
            ));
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
            drop(desktop_tx);
            let _ = desktop_handle.join();
            let _ = io_handle.join();
            let _ = browser_handle.join();
            return Err(error);
        }
        Err(_) => {
            drop(desktop_tx);
            let _ = desktop_handle.join();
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
            | CoreEvent::Desktop(DesktopEvent::Typed { id, .. }) => {
                metrics.set_engine(*id, "typed");
            }
            CoreEvent::Desktop(DesktopEvent::Done { id, at }) => {
                metrics.mark(*id, Step::Visible, *at);
                if let Some(finished) = pending.remove(id) {
                    let outcome = finished.outcome.unwrap_or(Outcome::Executed(finished.kind));
                    metrics.set_result(*id, "ok");
                    send_complete(&io_tx, *id, outcome);
                }
            }
            CoreEvent::Desktop(DesktopEvent::Cancelled { id }) if pending.remove(id).is_some() => {
                metrics.set_result(*id, "cancelled");
                send_complete(&io_tx, *id, Outcome::Cancelled);
            }
            _ => {}
        }
        let actions = core.handle(event, now);
        route_actions(
            actions,
            &desktop_tx,
            &io_tx,
            &stt_tx,
            &incoming_tx,
            &mut metrics,
            &mut pending,
        );
        let next_widget_status = core.widget_status();
        if next_widget_status != widget_status {
            widget_status = next_widget_status;
            let _ = desktop_tx.send(DesktopRequest::WidgetStatus(widget_status));
        }
    }

    drop(desktop_tx);
    drop(io_tx);
    drop(stt_tx);
    let _ = desktop_handle.join();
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
    desktop_tx: &Sender<DesktopRequest>,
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
            Action::Desktop(request) => {
                match &request {
                    DesktopRequest::ShowLabels {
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
                    DesktopRequest::Perform { id, .. } => {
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
                    DesktopRequest::OpenBox { id, .. } => {
                        metrics.mark(*id, Step::ActionSent, now);
                    }
                    DesktopRequest::HideLabels => {}
                    DesktopRequest::WidgetStatus(_) => {}
                }
                let _ = desktop_tx.send(request);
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

/// Connects to the accessibility bus. Right after login its registry can still be
/// starting, so that a try fails or takes seconds.
async fn connect_scanner(scanner: Arc<tokio::sync::OnceCell<tokio::sync::Mutex<AtspiScanner>>>) {
    let mut problem = String::new();
    for _ in 0..10 {
        match AtspiScanner::connect().await {
            Ok(connected) => {
                // Only this task sets the cell.
                let _ = scanner.set(tokio::sync::Mutex::new(connected));
                return;
            }
            Err(error) => problem = error.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    eprintln!("dilo: accessibility is unavailable, so labels show only the grid: {problem}");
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
        // Startup waits a moment for accessibility; connecting goes on if it needs longer.
        let scanner = Arc::new(tokio::sync::OnceCell::new());
        let connecting = tokio::spawn(connect_scanner(Arc::clone(&scanner)));
        let _ = tokio::time::timeout(Duration::from_millis(1200), connecting).await;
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
                                    let labels = match (scanner.get(), window) {
                                        (Some(scanner), Some(window)) => {
                                            let active = crate::labels::atspi::ActiveWindow {
                                                pid: window.pid,
                                                class: window.class,
                                                geometry: window.geometry,
                                                surface: window.surface,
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
