use std::{
    collections::VecDeque,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use dilo::stt::{
    SAMPLE_RATE, SpeechEngine,
    openrouter::{
        ApiKey, BACKUP_MODEL, ENGINE_NAME, MODELS_PATH, OpenRouterClient, OpenRouterConfig,
        OpenRouterError, PRIMARY_MODEL, TRANSCRIPTIONS_PATH, clean_transcript, has_speech,
    },
};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::timeout,
};
use tracing_subscriber::fmt::MakeWriter;

#[path = "common/mod.rs"]
mod common;

const DUMMY_KEY: &str = "sk-or-v1-DUMMY_SECRET_KEY_MUST_NEVER_LEAK_9f8e7d6c";

/// Generates a 16 kHz mono 440 Hz tone that passes speech-energy checks.
fn voiced_audio(duration_ms: usize) -> Vec<i16> {
    let samples = SAMPLE_RATE as usize * duration_ms / 1000;
    (0..samples)
        .map(|i| {
            let t = i as f32 / SAMPLE_RATE as f32;
            (f32::sin(2.0 * std::f32::consts::PI * 440.0 * t) * 8_000.0) as i16
        })
        .collect()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dilo-openrouter-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn usage_path(&self) -> PathBuf {
        self.0.join("usage.json")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    auth: Option<String>,
    body: String,
    conn_id: usize,
}

#[derive(Clone)]
struct FakeReply {
    status: u16,
    body: String,
    delay: Duration,
    content_type: &'static str,
}

impl FakeReply {
    fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
            delay: Duration::ZERO,
            content_type: "application/json",
        }
    }

    fn ok_text(text: &str, seconds: f64, cost: f64) -> Self {
        Self::json(
            200,
            serde_json::json!({
                "text": text,
                "usage": {
                    "audio_duration_seconds": seconds,
                    "cost": cost
                }
            })
            .to_string(),
        )
    }

    fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

struct FakeServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    connections: Arc<AtomicUsize>,
    _task: tokio::task::JoinHandle<()>,
}

impl FakeServer {
    async fn start(replies: Vec<FakeReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));

        let reqs_clone = Arc::clone(&requests);
        let conns_clone = Arc::clone(&connections);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_id = conns_clone.fetch_add(1, Ordering::SeqCst);
                let reqs = Arc::clone(&reqs_clone);
                let queue = Arc::clone(&queue);
                tokio::spawn(async move {
                    handle_conn(stream, conn_id, reqs, queue).await;
                });
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            requests,
            connections,
            _task: task,
        }
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

async fn handle_conn(
    mut stream: TcpStream,
    conn_id: usize,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    queue: Arc<Mutex<VecDeque<FakeReply>>>,
) {
    let mut buf = Vec::with_capacity(8192);
    loop {
        let Some(req) = read_http_request(&mut stream, &mut buf, conn_id).await else {
            break;
        };
        requests.lock().unwrap().push(req);
        let reply = queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| FakeReply::ok_text("fallback", 1.0, 0.000_01));
        if !reply.delay.is_zero() {
            tokio::time::sleep(reply.delay).await;
        }
        let reason = match reply.status {
            200 => "OK",
            401 => "Unauthorized",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Error",
        };
        let response = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
            reply.status,
            reply.content_type,
            reply.body.len(),
            reply.body
        );
        if stream.write_all(response.as_bytes()).await.is_err() {
            break;
        }
    }
}

async fn read_http_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    conn_id: usize,
) -> Option<RecordedRequest> {
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut content_length = 0usize;
    let mut auth = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = val.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("authorization") {
                auth = Some(val.trim().to_owned());
            }
        }
    }

    while buf.len() < header_end + content_length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }

    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_length]).into_owned();
    buf.drain(..header_end + content_length);

    Some(RecordedRequest {
        method,
        path,
        auth,
        body,
        conn_id,
    })
}

fn test_config(base_url: String, usage_path: PathBuf) -> OpenRouterConfig {
    OpenRouterConfig {
        base_url,
        timeout: Duration::from_secs(2),
        usage_path,
        ..OpenRouterConfig::default()
    }
}

#[derive(Clone, Default)]
struct SharedLogBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedLogBuffer {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

struct BufWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for BufWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for SharedLogBuffer {
    type Writer = BufWriter;

    fn make_writer(&'a self) -> Self::Writer {
        BufWriter(Arc::clone(&self.0))
    }
}

#[tokio::test]
async fn success_sends_expected_request_and_cleans_text() {
    let server = FakeServer::start(vec![FakeReply::ok_text(
        "<|speaker:0|> Hola\n\r\t mundo\u{0007} <|en|>",
        0.5,
        0.000_004,
    )])
    .await;
    let dir = TempDir::new("success");
    let key = ApiKey::new(DUMMY_KEY).unwrap();
    let mut client =
        OpenRouterClient::new(key, test_config(server.base_url.clone(), dir.usage_path())).unwrap();

    let audio = voiced_audio(500);
    let transcript = client.transcribe(&audio).await.unwrap();
    assert_eq!(transcript.text.0, "Hola mundo");
    assert_eq!(transcript.engine, ENGINE_NAME);

    let reqs = server.recorded();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, TRANSCRIPTIONS_PATH);
    assert_eq!(
        reqs[0].auth.as_deref(),
        Some(format!("Bearer {DUMMY_KEY}").as_str())
    );

    let json: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(json["model"], PRIMARY_MODEL);
    assert_eq!(json["input_audio"]["format"], "wav");
    assert!(
        json.get("language").is_none(),
        "language must be auto-detected"
    );
    assert_eq!(json["provider"]["order"][0], "groq");
    assert_eq!(json["provider"]["allow_fallbacks"], true);

    let raw_b64 = json["input_audio"]["data"].as_str().unwrap();
    assert!(!raw_b64.starts_with("data:"));
    let wav = BASE64_STANDARD.decode(raw_b64).unwrap();
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(&wav[8..12], b"WAVE");

    let usage = client.today_usage().unwrap();
    assert_eq!(usage.requests, 1);
    assert!((usage.seconds - 0.5).abs() < 1e-6);
    assert!((usage.cost_usd - 0.000_004).abs() < 1e-9);
}

#[tokio::test]
async fn prefer_groq_can_be_disabled() {
    let server = FakeServer::start(vec![FakeReply::ok_text("ok", 0.5, 0.000_002)]).await;
    let dir = TempDir::new("no-groq");
    let mut cfg = test_config(server.base_url.clone(), dir.usage_path());
    cfg.prefer_groq = false;
    let client = OpenRouterClient::new(ApiKey::new(DUMMY_KEY).unwrap(), cfg).unwrap();

    let res = client.transcribe_audio(&voiced_audio(300)).await.unwrap();
    assert_eq!(res.text.0, "ok");

    let json: Value = serde_json::from_str(&server.recorded()[0].body).unwrap();
    assert!(json.get("provider").is_none());
}

#[tokio::test]
async fn warm_up_and_connection_reuse() {
    let server = FakeServer::start(vec![
        FakeReply::json(200, r#"{"data":[]}"#),
        FakeReply::ok_text("hello", 0.3, 0.000_002),
    ])
    .await;
    let dir = TempDir::new("warmup");
    let client = OpenRouterClient::new(
        ApiKey::new(DUMMY_KEY).unwrap(),
        test_config(server.base_url.clone(), dir.usage_path()),
    )
    .unwrap();

    client.warm_up().await.unwrap();
    let res = client.transcribe_audio(&voiced_audio(300)).await.unwrap();
    assert_eq!(res.text.0, "hello");

    let reqs = server.recorded();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, MODELS_PATH);
    assert_eq!(reqs[1].method, "POST");
    assert_eq!(reqs[1].path, TRANSCRIPTIONS_PATH);
    assert_eq!(
        reqs[0].conn_id, reqs[1].conn_id,
        "connection should be reused"
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn backup_on_429() {
    let server = FakeServer::start(vec![
        FakeReply::json(429, format!(r#"{{"error":"rate limited {DUMMY_KEY}"}}"#)),
        FakeReply::ok_text("from backup", 0.3, 0.000_009),
    ])
    .await;
    let dir = TempDir::new("429");
    let client = OpenRouterClient::new(
        ApiKey::new(DUMMY_KEY).unwrap(),
        test_config(server.base_url.clone(), dir.usage_path()),
    )
    .unwrap();

    let res = client.transcribe_audio(&voiced_audio(300)).await.unwrap();
    assert_eq!(res.text.0, "from backup");

    let reqs = server.recorded();
    assert_eq!(reqs.len(), 2);
    let m1: Value = serde_json::from_str(&reqs[0].body).unwrap();
    let m2: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert_eq!(m1["model"], PRIMARY_MODEL);
    assert_eq!(m2["model"], BACKUP_MODEL);

    // 429 on primary was definitely unbilled and released; only backup remains.
    assert_eq!(client.today_usage().unwrap().requests, 1);
}

#[tokio::test]
async fn backup_on_5xx() {
    let server = FakeServer::start(vec![
        FakeReply::json(503, r#"{"error":"unavailable"}"#),
        FakeReply::ok_text("recovered", 0.3, 0.000_009),
    ])
    .await;
    let dir = TempDir::new("5xx");
    let client = OpenRouterClient::new(
        ApiKey::new(DUMMY_KEY).unwrap(),
        test_config(server.base_url.clone(), dir.usage_path()),
    )
    .unwrap();

    let res = client.transcribe_audio(&voiced_audio(300)).await.unwrap();
    assert_eq!(res.text.0, "recovered");

    let reqs = server.recorded();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        serde_json::from_str::<Value>(&reqs[1].body).unwrap()["model"],
        BACKUP_MODEL
    );
}

#[tokio::test]
async fn client_400_does_not_try_backup() {
    let server = FakeServer::start(vec![
        FakeReply::json(400, r#"{"error":"bad request"}"#),
        FakeReply::ok_text("should not be called", 0.3, 0.000_009),
    ])
    .await;
    let dir = TempDir::new("400");
    let client = OpenRouterClient::new(
        ApiKey::new(DUMMY_KEY).unwrap(),
        test_config(server.base_url.clone(), dir.usage_path()),
    )
    .unwrap();

    let err = client
        .transcribe_audio(&voiced_audio(300))
        .await
        .unwrap_err();
    assert_eq!(err, OpenRouterError::HttpError { status: 400 });
    assert_eq!(server.recorded().len(), 1);
}

#[tokio::test]
async fn backup_on_malformed_reply() {
    let server = FakeServer::start(vec![
        FakeReply::json(200, "not valid json"),
        FakeReply::ok_text("clean", 0.3, 0.000_009),
    ])
    .await;
    let dir = TempDir::new("malformed");
    let client = OpenRouterClient::new(
        ApiKey::new(DUMMY_KEY).unwrap(),
        test_config(server.base_url.clone(), dir.usage_path()),
    )
    .unwrap();

    let res = client.transcribe_audio(&voiced_audio(300)).await.unwrap();
    assert_eq!(res.text.0, "clean");
    assert_eq!(server.recorded().len(), 2);
}

#[tokio::test]
async fn backup_on_timeout_and_timeout_error_when_both_stall() {
    let server = FakeServer::start(vec![
        FakeReply::ok_text("too late", 0.3, 0.000_002).delayed(Duration::from_millis(500)),
        FakeReply::ok_text("backup fast", 0.3, 0.000_009),
    ])
    .await;
    let dir = TempDir::new("timeout-backup");
    let mut cfg = test_config(server.base_url.clone(), dir.usage_path());
    cfg.timeout = Duration::from_millis(120);
    let client = OpenRouterClient::new(ApiKey::new(DUMMY_KEY).unwrap(), cfg).unwrap();

    let res = client.transcribe_audio(&voiced_audio(300)).await.unwrap();
    assert_eq!(res.text.0, "backup fast");

    let server2 = FakeServer::start(vec![
        FakeReply::ok_text("late 1", 0.3, 0.000_002).delayed(Duration::from_millis(500)),
        FakeReply::ok_text("late 2", 0.3, 0.000_009).delayed(Duration::from_millis(500)),
    ])
    .await;
    let dir2 = TempDir::new("timeout-both");
    let mut cfg2 = test_config(server2.base_url.clone(), dir2.usage_path());
    cfg2.timeout = Duration::from_millis(100);
    let client2 = OpenRouterClient::new(ApiKey::new(DUMMY_KEY).unwrap(), cfg2).unwrap();

    let err = client2
        .transcribe_audio(&voiced_audio(300))
        .await
        .unwrap_err();
    assert_eq!(err, OpenRouterError::Timeout);
}

#[tokio::test]
async fn abort_drops_in_flight_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let started = Arc::new(Notify::new());
    let started_clone = Arc::clone(&started);

    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf).await;
        started_clone.notify_one();
        // Hold the socket open without responding.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let dir = TempDir::new("abort");
    let mut cfg = test_config(format!("http://{addr}"), dir.usage_path());
    cfg.timeout = Duration::from_secs(10);
    let client = OpenRouterClient::new(ApiKey::new(DUMMY_KEY).unwrap(), cfg).unwrap();

    let audio = voiced_audio(300);
    let fut = client.transcribe_audio(&audio);
    tokio::pin!(fut);

    let aborted = tokio::select! {
        res = &mut fut => panic!("expected abort before completion, got {res:?}"),
        _ = async {
            started.notified().await;
            tokio::time::sleep(Duration::from_millis(30)).await;
        } => true,
    };
    assert!(aborted);
    server_task.abort();
}

#[tokio::test]
async fn daily_cap_persists_and_blocks_before_sending() {
    let server = FakeServer::start(vec![FakeReply::ok_text("first", 10.0, 0.0499)]).await;
    let dir = TempDir::new("cap");
    let usage_path = dir.usage_path();

    let cfg1 = test_config(server.base_url.clone(), usage_path.clone());
    let client1 = OpenRouterClient::new(ApiKey::new(DUMMY_KEY).unwrap(), cfg1).unwrap();
    client1.transcribe_audio(&voiced_audio(500)).await.unwrap();
    drop(client1);

    // Simulate process restart with a brand-new client reading the same ledger file.
    let cfg2 = test_config(server.base_url.clone(), usage_path);
    let client2 = OpenRouterClient::new(ApiKey::new(DUMMY_KEY).unwrap(), cfg2).unwrap();
    let err = client2
        .transcribe_audio(&voiced_audio(10_000))
        .await
        .unwrap_err();
    assert!(matches!(err, OpenRouterError::DailyCapExceeded { .. }));
    assert_eq!(
        server.recorded().len(),
        1,
        "second call must not hit the server"
    );
}

#[tokio::test]
async fn daily_cap_prevents_concurrent_overspend() {
    let server = FakeServer::start(vec![
        FakeReply::ok_text("one", 1.0, 0.000_011).delayed(Duration::from_millis(80)),
        FakeReply::ok_text("two", 1.0, 0.000_011).delayed(Duration::from_millis(80)),
    ])
    .await;
    let dir = TempDir::new("cap-concurrent");
    let mut cfg = test_config(server.base_url.clone(), dir.usage_path());
    // Allow only a single 1-second primary request ($0.000011).
    cfg.daily_cap_usd = 0.000_015;
    cfg.backup_model = None;
    let client = Arc::new(OpenRouterClient::new(ApiKey::new(DUMMY_KEY).unwrap(), cfg).unwrap());

    let audio = Arc::new(voiced_audio(1000));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let c = Arc::clone(&client);
        let a = Arc::clone(&audio);
        handles.push(tokio::spawn(async move { c.transcribe_audio(&a).await }));
    }

    let mut ok = 0;
    let mut capped = 0;
    for handle in handles {
        match handle.await.unwrap() {
            Ok(_) => ok += 1,
            Err(OpenRouterError::DailyCapExceeded { .. }) => capped += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert_eq!(ok, 1);
    assert_eq!(capped, 3);
    assert_eq!(server.recorded().len(), 1);
}

#[test]
fn missing_key_and_redacted_debug() {
    assert_eq!(ApiKey::new("").unwrap_err(), OpenRouterError::MissingKey);
    assert_eq!(
        ApiKey::new("   \t ").unwrap_err(),
        OpenRouterError::MissingKey
    );
    let key = ApiKey::new(DUMMY_KEY).unwrap();
    let dbg = format!("{key:?}");
    assert_eq!(dbg, "ApiKey(<redacted>)");
    assert!(!dbg.contains(DUMMY_KEY));
}

#[tokio::test]
async fn no_network_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let dir = TempDir::new("no-net");
    let cfg = test_config(format!("http://127.0.0.1:{port}"), dir.usage_path());
    let client = OpenRouterClient::new(ApiKey::new(DUMMY_KEY).unwrap(), cfg).unwrap();

    let err = timeout(
        Duration::from_secs(3),
        client.transcribe_audio(&voiced_audio(300)),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(err, OpenRouterError::NoNetwork);
}

#[tokio::test]
async fn silence_and_short_audio_refused_before_sending() {
    assert!(!has_speech(&[]));
    assert!(!has_speech(&[10_000i16; 100])); // too short
    assert!(!has_speech(&vec![0i16; SAMPLE_RATE as usize])); // silence
    assert!(!has_speech(&vec![15_000i16; SAMPLE_RATE as usize])); // DC offset only

    let server = FakeServer::start(vec![]).await;
    let dir = TempDir::new("silence");
    let client = OpenRouterClient::new(
        ApiKey::new(DUMMY_KEY).unwrap(),
        test_config(server.base_url.clone(), dir.usage_path()),
    )
    .unwrap();

    let err = client
        .transcribe_audio(&vec![0i16; SAMPLE_RATE as usize])
        .await
        .unwrap_err();
    assert_eq!(err, OpenRouterError::NoSpeech);
    assert!(server.recorded().is_empty());
}

#[test]
fn clean_transcript_strips_tags_control_chars_and_line_breaks() {
    assert_eq!(
        clean_transcript("<|speaker:0|>  Hola\nque\rtal\u{0000}\t<|nospeech|>  bien!"),
        "Hola que tal bien!"
    );
    assert_eq!(clean_transcript("<|en|><|speaker:1|>"), "");
    assert_eq!(clean_transcript("sin etiquetas"), "sin etiquetas");
}

#[tokio::test]
async fn dummy_key_never_appears_in_debug_errors_or_logs() {
    let logs = SharedLogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let server = FakeServer::start(vec![
        FakeReply::json(429, DUMMY_KEY),
        FakeReply::json(500, DUMMY_KEY),
        FakeReply::json(200, DUMMY_KEY),
        FakeReply::ok_text("ok", 0.3, 0.000_002),
    ])
    .await;
    let dir = TempDir::new("secret-scan");
    let key = ApiKey::new(DUMMY_KEY).unwrap();
    let client = OpenRouterClient::new(
        key.clone(),
        test_config(server.base_url.clone(), dir.usage_path()),
    )
    .unwrap();

    let mut texts = vec![format!("{key:?}")];
    let e1 = client
        .transcribe_audio(&voiced_audio(300))
        .await
        .unwrap_err();
    texts.push(format!("{e1} | {e1:?}"));
    let _ = client.transcribe_audio(&voiced_audio(300)).await.unwrap();
    texts.push(logs.contents());

    for text in texts {
        assert!(
            !text.contains(DUMMY_KEY),
            "dummy API key leaked into output: {text}"
        );
    }
}

/// Manual live check: spends OpenRouter credit and is ignored by default.
///
/// Run with the real key in the environment, never logged:
/// `cargo test --all-features --test openrouter live_openrouter_latency_accuracy_cost -- --ignored --nocapture`
#[tokio::test]
#[ignore = "spends OpenRouter credit; run manually with OPENROUTER_API_KEY"]
async fn live_openrouter_latency_accuracy_cost() {
    use dilo::{
        command::Lang,
        stt::openrouter::{OpenRouterConfig, default_usage_path},
    };

    let Ok(key) = std::env::var("OPENROUTER_API_KEY") else {
        eprintln!("SKIP live check: OPENROUTER_API_KEY is not set");
        return;
    };
    if key.trim().is_empty() {
        eprintln!("SKIP live check: OPENROUTER_API_KEY is empty");
        return;
    }
    if dilo::stt::openrouter::default_usage_path()
        .as_os_str()
        .is_empty()
    {
        eprintln!("SKIP live check: no usage path");
        return;
    }
    if let Some(problem) = common::missing() {
        eprintln!("SKIP live check: {problem}");
        return;
    }

    let phrases: [(Lang, &str); 30] = [
        (Lang::Es, "hola mundo"),
        (Lang::Es, "buenos días a todos"),
        (Lang::Es, "la reunión empieza ahora"),
        (Lang::Es, "dictado en español"),
        (Lang::Es, "quiero comprar pan"),
        (Lang::Es, "el niño come una manzana"),
        (Lang::Es, "abre la ventana por favor"),
        (Lang::Es, "vamos al parque mañana"),
        (Lang::Es, "necesito enviar el correo"),
        (Lang::Es, "gracias por tu ayuda"),
        (Lang::Es, "el tren sale a las ocho"),
        (Lang::Es, "cómo estás hoy"),
        (Lang::Es, "la música suena muy bien"),
        (Lang::Es, "apaga la luz del salón"),
        (Lang::Es, "escribe una nota rápida"),
        (Lang::En, "hello world"),
        (Lang::En, "the meeting starts now"),
        (Lang::En, "please send me the report"),
        (Lang::En, "turn on the lights"),
        (Lang::En, "this is a dictation test"),
        (Lang::En, "open the browser window"),
        (Lang::En, "where is the train station"),
        (Lang::En, "I need a cup of coffee"),
        (Lang::En, "let us meet tomorrow morning"),
        (Lang::En, "close the door quietly"),
        (Lang::En, "the weather is very nice today"),
        (Lang::En, "write a short message"),
        (Lang::En, "thank you for your help"),
        (Lang::En, "the music sounds great"),
        (Lang::En, "scroll down the page"),
    ];
    let clips: Vec<(Lang, String, Vec<i16>)> = phrases
        .iter()
        .map(|&(lang, text)| {
            (
                lang,
                text.to_owned(),
                common::synth(text, lang, 130).expect("synthesize speech"),
            )
        })
        .collect();

    let norm = |text: &str| -> String {
        text.to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };

    // Provider preference: order Groq first, then no preference, same clips.
    let config_order = OpenRouterConfig {
        prefer_groq: true,
        ..OpenRouterConfig::default()
    };
    let config_plain = OpenRouterConfig {
        prefer_groq: false,
        ..OpenRouterConfig::default()
    };
    // Keep the real default ledger path so the daily cap is enforced across runs.
    assert_eq!(config_order.usage_path, default_usage_path());

    let order_client = OpenRouterClient::from_env(config_order.clone()).expect("client");
    let plain_client = OpenRouterClient::from_env(config_plain).expect("client");
    // Warm both connections once, which does not send audio.
    order_client.warm_up().await.expect("warm-up order");
    plain_client.warm_up().await.expect("warm-up plain");

    let mut latencies_order = Vec::new();
    let mut latencies_plain = Vec::new();
    let mut correct_order = 0usize;
    let mut correct_plain = 0usize;
    let mut costs_order = 0.0f64;
    let mut costs_plain = 0.0f64;
    let mut total_spend = 0.0f64;
    for (index, (_lang, expected, clip)) in clips.iter().enumerate() {
        for (client, latencies, correct, cost_acc) in [
            (
                &order_client,
                &mut latencies_order,
                &mut correct_order,
                &mut costs_order,
            ),
            (
                &plain_client,
                &mut latencies_plain,
                &mut correct_plain,
                &mut costs_plain,
            ),
        ] {
            let before_call = client.today_usage().map(|u| u.cost_usd).unwrap_or(0.0);
            let started = Instant::now();
            let transcript = client
                .transcribe_audio(clip)
                .await
                .expect("live transcription");
            let elapsed = started.elapsed();
            latencies.push(elapsed);
            let usage = client.today_usage().expect("usage");
            *cost_acc += (usage.cost_usd - before_call).max(0.0);
            total_spend = usage.cost_usd;
            if norm(&transcript.text.0) == norm(expected) {
                *correct += 1;
            } else {
                eprintln!(
                    "live miss {}: expected {:?} got {:?}",
                    index, expected, transcript.text.0
                );
            }
        }
    }
    let after = order_client.today_usage().unwrap_or_default();
    let stats = |samples: &[Duration]| {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let median = (sorted[(n - 1) / 2] + sorted[n / 2]) / 2;
        let p95 = sorted[(n * 95).div_ceil(100) - 1];
        (median, p95, *sorted.last().unwrap())
    };
    let (om, op, ox) = stats(&latencies_order);
    let (pm, pp, px) = stats(&latencies_plain);
    eprintln!(
        "live provider order=groq: n={} correct={}/{} median={om:?} p95={op:?} max={ox:?} cost={costs_order:.6} (ledger {:.6})",
        clips.len(),
        correct_order,
        clips.len(),
        after.cost_usd
    );
    eprintln!(
        "live provider default: n={} correct={}/{} median={pm:?} p95={pp:?} max={px:?} cost={costs_plain:.6}",
        clips.len(),
        correct_plain,
        clips.len()
    );
    eprintln!(
        "live usage ledger: seconds={:.3} requests={} cost=${:.6} total_tracked=${:.6}",
        after.seconds, after.requests, after.cost_usd, total_spend
    );

    // Backup model on one short clip.
    let backup_config = OpenRouterConfig {
        primary_model: BACKUP_MODEL.to_owned(),
        backup_model: None,
        ..OpenRouterConfig::default()
    };
    let backup_client = OpenRouterClient::from_env(backup_config).expect("backup client");
    backup_client.warm_up().await.expect("warm-up backup");
    let backup_clip = clips
        .iter()
        .find(|(_, text, _)| text == "hello world")
        .map(|(_, _, clip)| clip.as_slice())
        .expect("English test clip");
    let started = Instant::now();
    let backup = backup_client
        .transcribe_audio(backup_clip)
        .await
        .expect("backup transcription");
    eprintln!(
        "live backup {}: {:?} elapsed={:?} usage={:?}",
        BACKUP_MODEL,
        backup.text.0,
        started.elapsed(),
        backup_client.today_usage().ok()
    );
}
