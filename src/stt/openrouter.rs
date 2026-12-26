//! OpenRouter cloud dictation client, backup model and persistent daily spend cap.
//!
//! Uses `POST /api/v1/audio/transcriptions` with base64-encoded 16 kHz mono WAV audio,
//! automatic language detection, optional Groq provider preference, and fallback to
//! `openai/whisper-large-v3` on transient or malformed failures.
//!
//! Audio is never written to disk, and neither audio, transcripts nor the API key are
//! ever logged or placed in error messages.

use std::{
    collections::BTreeMap,
    env,
    error::Error,
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use reqwest::{
    Client, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use serde::{Deserialize, Serialize};

use crate::{
    messages::Spoken,
    stt::{SAMPLE_RATE, SpeechEngine, SttError, Transcript, Transcription},
};

/// Default OpenRouter API origin.
pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai";
/// Audio transcription endpoint path.
pub const TRANSCRIPTIONS_PATH: &str = "/api/v1/audio/transcriptions";
/// Public model discovery endpoint path, used for connection warm-up.
pub const MODELS_PATH: &str = "/api/v1/audio/transcriptions/models";
/// Default primary dictation model.
pub const PRIMARY_MODEL: &str = "openai/whisper-large-v3-turbo";
/// Default backup dictation model used when the primary fails.
pub const BACKUP_MODEL: &str = "openai/whisper-large-v3";
/// Default daily spend cap in US dollars (`PLAN.md` decision D10).
pub const DEFAULT_DAILY_CAP_USD: f64 = 0.05;
/// Default per-request HTTP timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
/// Environment variable holding the OpenRouter API key.
pub const API_KEY_ENV: &str = "OPENROUTER_API_KEY";
/// Optional override of the OpenRouter origin, for a local fake server in tests.
pub const BASE_URL_ENV: &str = "DILO_OPENROUTER_BASE_URL";
/// Optional override of the per-request timeout in milliseconds.
pub const TIMEOUT_MS_ENV: &str = "DILO_DICTATION_TIMEOUT_MS";
/// Optional override of the daily cap in US dollars.
pub const DAILY_CAP_ENV: &str = "DILO_DICTATION_CAP_USD";
/// Engine name reported in [`Transcript::engine`].
pub const ENGINE_NAME: &str = "openrouter";

/// Conservative pre-flight cost estimate for `openai/whisper-large-v3-turbo` ($/s).
/// Uses the higher Groq estimate from `PLAN.md` (OpenRouter model page lists $0.000003/s).
const PRIMARY_COST_PER_SEC_USD: f64 = 0.000_011;
/// Conservative pre-flight cost estimate for `openai/whisper-large-v3` ($/s).
/// Uses Groq's listed rate, the highest of the providers on OpenRouter.
const BACKUP_COST_PER_SEC_USD: f64 = 0.000_031;

/// Minimum speech duration before sending audio (100 ms at 16 kHz).
const MIN_AUDIO_SAMPLES: usize = (SAMPLE_RATE as usize) / 10;
/// VAD frame length (20 ms at 16 kHz).
const VAD_FRAME_SAMPLES: usize = (SAMPLE_RATE as usize) / 50;
/// Minimum RMS energy for a frame to count as voiced (~ -40 dBFS).
const VAD_MIN_RMS: f64 = 300.0;
/// Minimum peak sample amplitude for a frame to count as voiced.
const VAD_MIN_PEAK: i32 = 600;
/// Minimum number of voiced frames (60 ms total) required to accept an utterance.
const VAD_MIN_VOICED_FRAMES: usize = 3;

/// Maximum time to wait for the ledger lock file.
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval while waiting for the ledger lock file.
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(2);
/// Age after which a leftover lock file is treated as stale.
const STALE_LOCK_AGE: Duration = Duration::from_secs(30);
/// Floating-point slack when comparing spend against the cap.
const CAP_EPSILON: f64 = 1e-12;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Wrapper for `OPENROUTER_API_KEY` whose `Debug` output is always redacted.
#[derive(Clone)]
pub struct ApiKey(String);

impl ApiKey {
    /// Wraps a non-empty API key. Production code should call [`ApiKey::from_env`].
    pub fn new(key: impl Into<String>) -> Result<Self, OpenRouterError> {
        let key = key.into();
        if key.trim().is_empty() {
            return Err(OpenRouterError::MissingKey);
        }
        Ok(Self(key))
    }

    /// Reads the API key from `OPENROUTER_API_KEY`.
    pub fn from_env() -> Result<Self, OpenRouterError> {
        match env::var(API_KEY_ENV) {
            Ok(value) => Self::new(value),
            Err(_) => Err(OpenRouterError::MissingKey),
        }
    }

    fn bearer_header(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

/// Configuration for [`OpenRouterClient`].
#[derive(Clone, Debug)]
pub struct OpenRouterConfig {
    /// API origin, without a trailing slash (e.g. `https://openrouter.ai`).
    pub base_url: String,
    /// Primary transcription model slug.
    pub primary_model: String,
    /// Backup transcription model slug, tried if the primary fails.
    pub backup_model: Option<String>,
    /// When `true`, sends `provider: { "order": ["groq"], "allow_fallbacks": true }`.
    /// Can be disabled because OpenRouter's documentation disagrees on whether the
    /// transcription endpoint honors provider routing fields.
    pub prefer_groq: bool,
    /// Per-request timeout (connect + body).
    pub timeout: Duration,
    /// Maximum USD allowed per UTC day before refusing to send.
    pub daily_cap_usd: f64,
    /// Path to the persistent JSON usage ledger.
    pub usage_path: PathBuf,
}

impl Default for OpenRouterConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            primary_model: PRIMARY_MODEL.to_owned(),
            backup_model: Some(BACKUP_MODEL.to_owned()),
            prefer_groq: true,
            timeout: DEFAULT_TIMEOUT,
            daily_cap_usd: DEFAULT_DAILY_CAP_USD,
            usage_path: default_usage_path(),
        }
    }
}

impl OpenRouterConfig {
    /// Defaults with optional test/operator overrides from the environment.
    /// Invalid values keep their defaults.
    pub fn from_env() -> Self {
        let mut config = Self::default();
        if let Some(url) = env::var(BASE_URL_ENV)
            .ok()
            .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
        {
            config.base_url = url.trim_end_matches('/').to_owned();
        }
        if let Some(ms) = env::var(TIMEOUT_MS_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
        {
            config.timeout = Duration::from_millis(ms);
        }
        if let Some(cap) = env::var(DAILY_CAP_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|cap| cap.is_finite() && *cap >= 0.0)
        {
            config.daily_cap_usd = cap;
        }
        config
    }
}

/// `$XDG_STATE_HOME/dilo/openrouter_usage.json`, falling back to `~/.local/state`.
pub fn default_usage_path() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
    {
        return dir.join("dilo/openrouter_usage.json");
    }
    PathBuf::from("openrouter_usage.json")
}

/// Typed errors returned by [`OpenRouterClient`].
///
/// Messages never include the API key, audio samples, raw HTTP bodies or transcripts.
#[derive(Clone, Debug, PartialEq)]
pub enum OpenRouterError {
    MissingKey,
    DailyCapExceeded {
        spent_usd: f64,
        estimated_usd: f64,
        cap_usd: f64,
    },
    NoNetwork,
    NoSpeech,
    Timeout,
    RateLimited,
    ServerError {
        status: u16,
    },
    HttpError {
        status: u16,
    },
    MalformedResponse,
    LedgerError(String),
}

impl OpenRouterError {
    /// Whether a failure on the primary model should trigger the backup model.
    fn should_try_backup(&self) -> bool {
        matches!(
            self,
            Self::Timeout
                | Self::RateLimited
                | Self::ServerError { .. }
                | Self::MalformedResponse
                | Self::HttpError { status: 408 | 425 }
        )
    }

    /// Whether the provider definitely did not bill the request, so the pre-flight
    /// cap reservation can be released.
    fn is_definitely_unbilled(&self) -> bool {
        matches!(
            self,
            Self::NoNetwork | Self::RateLimited | Self::HttpError { status: 401 | 403 }
        )
    }
}

impl fmt::Display for OpenRouterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingKey => write!(f, "{API_KEY_ENV} is not set or empty"),
            Self::DailyCapExceeded {
                spent_usd,
                estimated_usd,
                cap_usd,
            } => write!(
                f,
                "daily dictation cap reached (${spent_usd:.6} spent + ${estimated_usd:.6} estimated > ${cap_usd:.6} cap)"
            ),
            Self::NoNetwork => f.write_str("no network connection to OpenRouter"),
            Self::NoSpeech => f.write_str("no speech detected in audio"),
            Self::Timeout => f.write_str("OpenRouter request timed out"),
            Self::RateLimited => f.write_str("OpenRouter rate limited the request (429)"),
            Self::ServerError { status } => {
                write!(f, "OpenRouter server error (HTTP {status})")
            }
            Self::HttpError { status } => {
                write!(f, "OpenRouter request failed (HTTP {status})")
            }
            Self::MalformedResponse => f.write_str("OpenRouter returned a malformed response"),
            Self::LedgerError(detail) => write!(f, "usage ledger error: {detail}"),
        }
    }
}

impl Error for OpenRouterError {}

impl From<OpenRouterError> for SttError {
    fn from(err: OpenRouterError) -> Self {
        Self(err.to_string())
    }
}

/// Persisted usage total for a single UTC day.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DailyUsage {
    pub seconds: f64,
    pub cost_usd: f64,
    pub requests: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct UsageLedgerFile {
    #[serde(default)]
    days: BTreeMap<String, DailyUsage>,
}

#[derive(Clone, Debug)]
struct Reservation {
    day: String,
    seconds: f64,
    estimated_usd: f64,
}

/// Persistent, lock-protected daily spend ledger.
#[derive(Clone, Debug)]
struct SpendLedger {
    path: PathBuf,
}

impl SpendLedger {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn lock_path(&self) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(".lock");
        PathBuf::from(name)
    }

    fn with_lock<T>(
        &self,
        f: impl FnOnce(&mut UsageLedgerFile) -> Result<(T, bool), OpenRouterError>,
    ) -> Result<T, OpenRouterError> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_dir_private(parent)?;
        }
        let _guard = acquire_lock(&self.lock_path())?;
        let mut ledger = load_ledger_file(&self.path)?;
        let (result, dirty) = f(&mut ledger)?;
        if dirty {
            save_ledger_file(&self.path, &ledger)?;
        }
        Ok(result)
    }

    fn reserve(
        &self,
        day: &str,
        seconds: f64,
        estimated_usd: f64,
        cap_usd: f64,
    ) -> Result<Reservation, OpenRouterError> {
        let day_owned = day.to_owned();
        self.with_lock(|ledger| {
            let entry = ledger.days.entry(day_owned.clone()).or_default();
            if entry.cost_usd + estimated_usd > cap_usd + CAP_EPSILON {
                return Err(OpenRouterError::DailyCapExceeded {
                    spent_usd: entry.cost_usd,
                    estimated_usd,
                    cap_usd,
                });
            }
            entry.seconds += seconds;
            entry.cost_usd += estimated_usd;
            entry.requests += 1;
            Ok((
                Reservation {
                    day: day_owned,
                    seconds,
                    estimated_usd,
                },
                true,
            ))
        })
    }

    fn reconcile(
        &self,
        reservation: &Reservation,
        actual_seconds: Option<f64>,
        actual_cost_usd: Option<f64>,
    ) -> Result<(), OpenRouterError> {
        self.with_lock(|ledger| {
            let entry = ledger.days.entry(reservation.day.clone()).or_default();
            if let Some(seconds) = actual_seconds.filter(|s| s.is_finite() && *s >= 0.0) {
                entry.seconds = (entry.seconds + (seconds - reservation.seconds)).max(0.0);
            }
            if let Some(cost) = actual_cost_usd.filter(|c| c.is_finite() && *c >= 0.0) {
                entry.cost_usd = (entry.cost_usd + (cost - reservation.estimated_usd)).max(0.0);
            }
            Ok(((), true))
        })
    }

    fn release(&self, reservation: &Reservation) -> Result<(), OpenRouterError> {
        self.with_lock(|ledger| {
            let entry = ledger.days.entry(reservation.day.clone()).or_default();
            entry.seconds = (entry.seconds - reservation.seconds).max(0.0);
            entry.cost_usd = (entry.cost_usd - reservation.estimated_usd).max(0.0);
            entry.requests = entry.requests.saturating_sub(1);
            Ok(((), true))
        })
    }

    async fn reserve_async(
        &self,
        day: String,
        seconds: f64,
        estimated_usd: f64,
        cap_usd: f64,
    ) -> Result<Reservation, OpenRouterError> {
        let ledger = self.clone();
        tokio::task::spawn_blocking(move || ledger.reserve(&day, seconds, estimated_usd, cap_usd))
            .await
            .map_err(|_| OpenRouterError::LedgerError("ledger task failed".to_owned()))?
    }

    async fn reconcile_async(
        &self,
        reservation: Reservation,
        actual_seconds: Option<f64>,
        actual_cost_usd: Option<f64>,
    ) -> Result<(), OpenRouterError> {
        let ledger = self.clone();
        tokio::task::spawn_blocking(move || {
            ledger.reconcile(&reservation, actual_seconds, actual_cost_usd)
        })
        .await
        .map_err(|_| OpenRouterError::LedgerError("ledger task failed".to_owned()))?
    }

    async fn release_async(&self, reservation: Reservation) -> Result<(), OpenRouterError> {
        let ledger = self.clone();
        tokio::task::spawn_blocking(move || ledger.release(&reservation))
            .await
            .map_err(|_| OpenRouterError::LedgerError("ledger task failed".to_owned()))?
    }

    fn get_day(&self, day: &str) -> Result<DailyUsage, OpenRouterError> {
        self.with_lock(|ledger| Ok((ledger.days.get(day).cloned().unwrap_or_default(), false)))
    }
}

struct LockGuard(PathBuf);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn acquire_lock(lock_path: &Path) -> Result<LockGuard, OpenRouterError> {
    let deadline = Instant::now() + LOCK_WAIT_TIMEOUT;
    loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(_) => return Ok(LockGuard(lock_path.to_owned())),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if try_reap_stale_lock(lock_path) {
                    continue;
                }
                if Instant::now() >= deadline {
                    return Err(OpenRouterError::LedgerError(
                        "timed out waiting for ledger lock".to_owned(),
                    ));
                }
                thread::sleep(LOCK_RETRY_INTERVAL);
            }
            Err(err) => {
                return Err(OpenRouterError::LedgerError(format!(
                    "could not create ledger lock: {}",
                    err.kind()
                )));
            }
        }
    }
}

/// Claims a stale lock file atomically via `rename` before removing it so two
/// concurrent waiters cannot both unlink a freshly recreated lock.
fn try_reap_stale_lock(lock_path: &Path) -> bool {
    let is_stale = fs::metadata(lock_path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > STALE_LOCK_AGE);
    if !is_stale {
        return false;
    }

    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut stale_name = lock_path.as_os_str().to_owned();
    stale_name.push(format!(".stale.{}.{}", std::process::id(), seq));
    let stale_path = PathBuf::from(stale_name);
    if fs::rename(lock_path, &stale_path).is_ok() {
        let _ = fs::remove_file(&stale_path);
        return true;
    }
    false
}

fn create_dir_private(dir: &Path) -> Result<(), OpenRouterError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|err| {
                OpenRouterError::LedgerError(format!(
                    "could not create ledger directory: {}",
                    err.kind()
                ))
            })
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).map_err(|err| {
            OpenRouterError::LedgerError(format!(
                "could not create ledger directory: {}",
                err.kind()
            ))
        })
    }
}

fn load_ledger_file(path: &Path) -> Result<UsageLedgerFile, OpenRouterError> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|_| OpenRouterError::LedgerError("corrupt ledger file".to_owned())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(UsageLedgerFile::default()),
        Err(err) => Err(OpenRouterError::LedgerError(format!(
            "could not read ledger file: {}",
            err.kind()
        ))),
    }
}

fn save_ledger_file(path: &Path, ledger: &UsageLedgerFile) -> Result<(), OpenRouterError> {
    let encoded = serde_json::to_vec_pretty(ledger)
        .map_err(|_| OpenRouterError::LedgerError("could not encode ledger file".to_owned()))?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(format!(".tmp.{}.{}", std::process::id(), seq));
    let tmp_path = PathBuf::from(tmp_name);

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let write_res = (|| -> io::Result<()> {
        let mut file = options.open(&tmp_path)?;
        file.write_all(&encoded)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(OpenRouterError::LedgerError(format!(
            "could not write ledger file: {}",
            err.kind()
        )));
    }
    Ok(())
}

/// Returns the current UTC date as `YYYY-MM-DD`.
fn utc_today() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[derive(Serialize)]
struct TranscriptionRequest<'a> {
    model: &'a str,
    input_audio: InputAudio<'a>,
    response_format: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<ProviderPrefs>,
}

#[derive(Serialize)]
struct InputAudio<'a> {
    data: &'a str,
    format: &'static str,
}

#[derive(Serialize)]
struct ProviderPrefs {
    order: [&'static str; 1],
    allow_fallbacks: bool,
}

#[derive(Deserialize)]
struct TranscriptionResponse {
    text: String,
    #[serde(default)]
    usage: Option<UsageInfo>,
}

#[derive(Deserialize)]
struct UsageInfo {
    /// OpenRouter documents `seconds`; older/fake responses use `audio_duration_seconds`.
    #[serde(default, alias = "seconds")]
    audio_duration_seconds: Option<f64>,
    #[serde(default)]
    cost: Option<f64>,
}

/// Async OpenRouter speech-to-text client implementing [`SpeechEngine`].
///
/// Holds a single pooled `reqwest::Client` so HTTP/TLS connections are reused across
/// dictation requests.
pub struct OpenRouterClient {
    http: Client,
    api_key: ApiKey,
    config: OpenRouterConfig,
    transcriptions_url: String,
    models_url: String,
    ledger: SpendLedger,
}

impl OpenRouterClient {
    /// Creates a client using an already-wrapped [`ApiKey`].
    pub fn new(api_key: ApiKey, config: OpenRouterConfig) -> Result<Self, OpenRouterError> {
        let base = config.base_url.trim_end_matches('/').to_owned();
        let transcriptions_url = format!("{base}{TRANSCRIPTIONS_PATH}");
        let models_url = format!("{base}{MODELS_PATH}");
        let http = Client::builder()
            .pool_max_idle_per_host(2)
            .connect_timeout(config.timeout)
            .timeout(config.timeout)
            .build()
            .map_err(|_| OpenRouterError::NoNetwork)?;
        let ledger = SpendLedger::new(config.usage_path.clone());
        Ok(Self {
            http,
            api_key,
            config,
            transcriptions_url,
            models_url,
            ledger,
        })
    }

    /// Creates a client by reading `OPENROUTER_API_KEY` from the environment.
    pub fn from_env(config: OpenRouterConfig) -> Result<Self, OpenRouterError> {
        let api_key = ApiKey::from_env()?;
        Self::new(api_key, config)
    }

    /// Returns the recorded usage for the current UTC day.
    pub fn today_usage(&self) -> Result<DailyUsage, OpenRouterError> {
        self.ledger.get_day(&utc_today())
    }

    /// Opens and warms a pooled HTTP connection without sending audio or spending credit.
    pub async fn warm_up(&self) -> Result<(), OpenRouterError> {
        let started = Instant::now();
        let response = self
            .http
            .get(&self.models_url)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let status = response.status();
        // Drain the body so reqwest can return the connection to the keep-alive pool.
        let _ = response.bytes().await;
        tracing::debug!(
            engine = ENGINE_NAME,
            status = status.as_u16(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "warm_up completed"
        );
        if status.is_success() {
            Ok(())
        } else {
            Err(map_status_error(status))
        }
    }

    /// Transcribes 16 kHz mono audio, refusing silence, enforcing the daily cap before
    /// sending, and falling back to the backup model if the primary fails.
    ///
    /// Dropping the returned future aborts the in-flight HTTP request.
    pub async fn transcribe_audio(&self, audio: &[i16]) -> Result<Transcript, OpenRouterError> {
        if !has_speech(audio) {
            return Err(OpenRouterError::NoSpeech);
        }
        let started = Instant::now();
        let audio_seconds = audio.len() as f64 / SAMPLE_RATE as f64;
        let wav_bytes = encode_wav_16k_mono(audio);
        let wav_b64 = BASE64_STANDARD.encode(&wav_bytes);
        drop(wav_bytes);

        let primary_est = estimate_cost_usd(&self.config.primary_model, audio_seconds);
        let primary_res = self
            .send_transcription(
                &self.config.primary_model,
                audio_seconds,
                &wav_b64,
                primary_est,
            )
            .await;

        let (text, first_byte_at, response_done_at) = match primary_res {
            Ok(timed) => timed,
            Err(primary_err) if primary_err.should_try_backup() => {
                let Some(backup_model) = self.config.backup_model.as_deref() else {
                    return Err(primary_err);
                };
                tracing::warn!(
                    engine = ENGINE_NAME,
                    primary = %self.config.primary_model,
                    backup = %backup_model,
                    error = %primary_err,
                    "primary transcription failed, trying backup model"
                );
                let backup_est = estimate_cost_usd(backup_model, audio_seconds);
                self.send_transcription(backup_model, audio_seconds, &wav_b64, backup_est)
                    .await?
            }
            Err(err) => return Err(err),
        };

        let elapsed = started.elapsed();
        tracing::info!(
            engine = ENGINE_NAME,
            audio_ms = (audio_seconds * 1000.0) as u64,
            elapsed_ms = elapsed.as_millis() as u64,
            "transcription completed"
        );
        Ok(Transcript {
            text: Spoken(clean_transcript(&text)),
            confidence: None,
            engine: ENGINE_NAME,
            elapsed,
            first_byte: Some(first_byte_at.saturating_duration_since(started)),
            response_done: Some(response_done_at.saturating_duration_since(started)),
        })
    }

    async fn send_transcription(
        &self,
        model: &str,
        audio_seconds: f64,
        wav_b64: &str,
        estimated_cost_usd: f64,
    ) -> Result<(String, Instant, Instant), OpenRouterError> {
        let day = utc_today();
        let reservation = self
            .ledger
            .reserve_async(
                day,
                audio_seconds,
                estimated_cost_usd,
                self.config.daily_cap_usd,
            )
            .await?;

        let provider = self.config.prefer_groq.then_some(ProviderPrefs {
            order: ["groq"],
            allow_fallbacks: true,
        });
        let body = TranscriptionRequest {
            model,
            input_audio: InputAudio {
                data: wav_b64,
                format: "wav",
            },
            response_format: "json",
            provider,
        };

        let response = match self
            .http
            .post(&self.transcriptions_url)
            .header(AUTHORIZATION, self.api_key.bearer_header())
            .header(CONTENT_TYPE, "application/json")
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                let mapped = map_reqwest_error(err);
                if mapped.is_definitely_unbilled() {
                    let _ = self.ledger.release_async(reservation).await;
                }
                return Err(mapped);
            }
        };

        let first_byte_at = Instant::now();
        let status = response.status();
        if !status.is_success() {
            // Drain body so the connection can be reused, but never inspect or log it.
            let _ = response.bytes().await;
            let mapped = map_status_error(status);
            if mapped.is_definitely_unbilled() {
                let _ = self.ledger.release_async(reservation).await;
            }
            return Err(mapped);
        }

        let payload = response.bytes().await.map_err(map_reqwest_error)?;
        let response_done_at = Instant::now();
        let parsed: TranscriptionResponse =
            serde_json::from_slice(&payload).map_err(|_| OpenRouterError::MalformedResponse)?;

        let (actual_seconds, actual_cost) = match parsed.usage {
            Some(usage) => (usage.audio_duration_seconds, usage.cost),
            None => (None, None),
        };
        if (actual_seconds.is_some() || actual_cost.is_some())
            && let Err(err) = self
                .ledger
                .reconcile_async(reservation, actual_seconds, actual_cost)
                .await
        {
            tracing::warn!(engine = ENGINE_NAME, error = %err, "failed to reconcile usage ledger");
        }

        Ok((parsed.text, first_byte_at, response_done_at))
    }
}

impl SpeechEngine for OpenRouterClient {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn transcribe<'a>(&'a mut self, audio: &'a [i16]) -> Transcription<'a> {
        Box::pin(async move { self.transcribe_audio(audio).await.map_err(SttError::from) })
    }
}

fn estimate_cost_usd(model: &str, audio_seconds: f64) -> f64 {
    let rate = if model == PRIMARY_MODEL {
        PRIMARY_COST_PER_SEC_USD
    } else {
        BACKUP_COST_PER_SEC_USD
    };
    (audio_seconds.max(0.0)) * rate
}

fn map_reqwest_error(err: reqwest::Error) -> OpenRouterError {
    if err.is_timeout() {
        OpenRouterError::Timeout
    } else if err.is_decode() {
        OpenRouterError::MalformedResponse
    } else {
        OpenRouterError::NoNetwork
    }
}

fn map_status_error(status: StatusCode) -> OpenRouterError {
    if status == StatusCode::TOO_MANY_REQUESTS {
        OpenRouterError::RateLimited
    } else if status.is_server_error() {
        OpenRouterError::ServerError {
            status: status.as_u16(),
        }
    } else {
        OpenRouterError::HttpError {
            status: status.as_u16(),
        }
    }
}

/// Returns `true` if `audio` contains enough energy above noise to look like speech.
///
/// Runs purely in memory and never persists audio.
pub fn has_speech(audio: &[i16]) -> bool {
    if audio.len() < MIN_AUDIO_SAMPLES {
        return false;
    }
    let mut sum = 0i64;
    for &sample in audio {
        sum += i64::from(sample);
    }
    let mean = sum as f64 / audio.len() as f64;

    let mut voiced_frames = 0usize;
    for frame in audio.chunks_exact(VAD_FRAME_SAMPLES) {
        let mut energy = 0.0f64;
        let mut peak = 0i32;
        for &sample in frame {
            let centered = f64::from(sample) - mean;
            energy += centered * centered;
            let abs = (i32::from(sample) - mean.round() as i32).abs();
            if abs > peak {
                peak = abs;
            }
        }
        let rms = (energy / frame.len() as f64).sqrt();
        if rms >= VAD_MIN_RMS && peak >= VAD_MIN_PEAK {
            voiced_frames += 1;
            if voiced_frames >= VAD_MIN_VOICED_FRAMES {
                return true;
            }
        }
    }
    false
}

/// Encodes 16 kHz mono signed 16-bit PCM samples as a standard RIFF/WAVE byte buffer.
fn encode_wav_16k_mono(audio: &[i16]) -> Vec<u8> {
    let data_len = audio.len().saturating_mul(2);
    let data_len_u32 = data_len as u32;
    let riff_size = 36u32.saturating_add(data_len_u32);
    let byte_rate = SAMPLE_RATE * 2;
    let mut wav = Vec::with_capacity(44 + data_len);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // Mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes()); // Block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len_u32.to_le_bytes());
    for &sample in audio {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

/// Strips Whisper/provider tags such as `<|speaker:0|>`, removes control characters and
/// line breaks, and collapses whitespace so the result is safe to type.
pub fn clean_transcript(raw: &str) -> String {
    let mut without_tags = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<|") {
        without_tags.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(end) = after_open.find("|>") {
            without_tags.push(' ');
            rest = &after_open[end + 2..];
        } else {
            without_tags.push_str("<|");
            rest = after_open;
        }
    }
    without_tags.push_str(rest);

    let mut cleaned = String::with_capacity(without_tags.len());
    for ch in without_tags.chars() {
        if ch.is_control() {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}
