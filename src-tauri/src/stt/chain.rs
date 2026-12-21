//! Engine fallback for plain (non-speaker) transcription.
//!
//! Groq's free tier gives each Whisper model its own bucket of audio: 1,800
//! seconds, refilled at half a second of audio per second (so "1,800 an
//! hour"), plus 7,200 a day. One request may not ask for more than the bucket
//! holds, so a 33-minute file is refused outright. This module runs an ordered
//! list of engines over the audio, cut into parts of about 10 minutes:
//!
//! - each part goes to the first engine that can take it;
//! - an engine that says "rate limit, try again in 5m" is skipped for parts of
//!   that size until then (here and in later runs), and used again after;
//! - an engine that fails any other way is out for the rest of the run, and a
//!   network failure also rules out the same provider's other models when
//!   another provider is available;
//! - parts that already succeeded are always kept.
//!
//! Each engine gets a deadline that matches how fast it normally is, so a
//! slow or silent engine hands over instead of holding the run. v3.8.0-
//! nightly.1 waited 150 s on Deepgram's hosted Whisper for one part; that is
//! the "stuck upload" this design removes.
//!
//! A caller that must stay on one engine (a conversation's Whisper pass stays
//! on Large v3) passes a `WaitPolicy`: a short rate-limit wait is then slept
//! through and the same engine continues.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::{chunk, SttError, SttOptions, SttProvider, Transcript};

/// Longest audio one part may hold, in seconds. 20 MB of 16 kHz mono 16-bit
/// WAV is ~655 s, so in practice the byte limit decides; this guards the
/// compressed-file case, where a small file can still be very long.
pub const MAX_PART_SECS: f64 = 600.0;

/// How long to stay off an engine that reported a rate limit without saying
/// when it frees up.
const DEFAULT_COOLDOWN: Duration = Duration::from_secs(60);

/// One engine in a chain.
pub struct Engine {
    pub stt: Box<dyn SttProvider>,
    /// Provider id ("groq", "deepgram", …), as stored on the row.
    pub provider: String,
    pub model: String,
}

impl Engine {
    pub fn label(&self) -> String {
        engine_label(&self.provider, &self.model)
    }

    fn key(&self) -> String {
        format!("{}:{}", self.provider, self.model)
    }

    /// Longest one request for a part may take before the next engine is tried.
    pub fn attempt_timeout(&self, bytes: u64, secs: Option<f64>) -> Duration {
        attempt_timeout_for(&self.provider, &self.model, bytes, secs)
    }
}

/// Per-request deadline by engine, for a part of `bytes` holding `secs` of audio.
pub fn attempt_timeout_for(provider: &str, model: &str, bytes: u64, secs: Option<f64>) -> Duration {
    match provider {
        // Groq answers a 10-minute part in 1-5 s. Its client gives up on a
        // stalled request after 30 s and retries, so 45 s covers one stall
        // plus the retry; past that the next engine is the faster way home.
        "groq" => Duration::from_secs(45),
        // Deepgram's hosted Whisper is slow (its docs warn of requests
        // running into the 10-minute server limit), so it gets room in
        // proportion to the audio, up to just under that limit.
        "deepgram" if model.starts_with("whisper") => {
            let audio = secs.unwrap_or(bytes as f64 / 32_000.0);
            Duration::from_secs_f64((120.0 + audio * 0.5).clamp(150.0, 570.0))
        }
        _ => super::scaled_request_timeout(bytes) + Duration::from_secs(15),
    }
}

/// Human name for a provider + model, e.g. "Groq Whisper Large v3".
pub fn engine_label(provider: &str, model: &str) -> String {
    let p = match provider {
        "groq" => "Groq",
        "deepgram" => "Deepgram",
        "openai" => "OpenAI",
        "elevenlabs" => "ElevenLabs",
        "gemini" => "Gemini",
        other => other,
    };
    let m = match model {
        "whisper-large-v3" => "Whisper Large v3".to_string(),
        "whisper-large-v3-turbo" => "Whisper Large v3 Turbo".to_string(),
        "whisper-large" => "Whisper Large".to_string(),
        "nova-3" => "Nova-3".to_string(),
        "gemini-transcribe-1" => "Transcribe 1".to_string(),
        other => other.to_string(),
    };
    format!("{p} {m}")
}

/// Lets a run sleep through a short rate-limit wait and stay on the same
/// engine, instead of moving to the next one.
#[derive(Debug, Clone, Copy)]
pub struct WaitPolicy {
    /// Longest single wait worth sleeping through.
    pub max_single: Duration,
    /// Most waiting one run may add up to.
    pub max_total: Duration,
}

/// Progress the caller can show while the chain runs.
#[derive(Debug, Clone)]
pub enum ChainEvent {
    /// Part `part` of `parts` is going to `label`.
    Part { part: usize, parts: usize, label: String },
    /// `from` failed on part `part` of `parts`; `to` takes it.
    Fallback { from: String, to: String, to_provider: String, reason: String, part: usize, parts: usize },
    /// `label` is still at a limit from an earlier request, so `to` takes
    /// this part without asking it again.
    Skipped { label: String, reason: String, to: String, to_provider: String, part: usize, parts: usize },
    /// `label` is at a limit that frees up in `secs`; the run waits for it.
    Waiting { label: String, secs: u64, part: usize, parts: usize },
}

impl ChainEvent {
    /// One line for the floater, the upload dialog and the event log.
    pub fn message(&self) -> String {
        let of = |part: &usize, parts: &usize| {
            if *parts > 1 {
                format!(" on part {part} of {parts}")
            } else {
                String::new()
            }
        };
        match self {
            ChainEvent::Part { part, parts, label } => {
                format!("Transcribing part {part} of {parts} with {label}…")
            }
            ChainEvent::Fallback { from, to, reason, part, parts, .. } => {
                format!("{from} failed{} ({reason}). Trying {to}…", of(part, parts))
            }
            ChainEvent::Skipped { label, reason, to, part, parts, .. } => {
                format!("{label} is at its limit ({reason}). Using {to}{}…", of(part, parts))
            }
            ChainEvent::Waiting { label, secs, part, parts } => {
                format!(
                    "{label} reached its limit. Waiting {} for it to free up, then continuing{}…",
                    fmt_wait(Duration::from_secs(*secs)),
                    of(part, parts)
                )
            }
        }
    }

    /// The provider that takes over, when this event is a hand-over.
    pub fn next_provider(&self) -> Option<&str> {
        match self {
            ChainEvent::Fallback { to_provider, .. } | ChainEvent::Skipped { to_provider, .. } => {
                Some(to_provider.as_str())
            }
            _ => None,
        }
    }
}

/// Which engine transcribed one part.
#[derive(Debug, Clone)]
pub struct PartResult {
    pub provider: String,
    pub model: String,
    pub label: String,
    pub seconds: f64,
}

pub struct ChainOutcome {
    pub transcript: Transcript,
    pub parts: Vec<PartResult>,
    /// Engines that failed or were skipped along the way, with a short
    /// reason, in order.
    #[allow(dead_code)]
    pub failures: Vec<(String, String)>,
    /// The engine the run was meant to use.
    pub first_label: String,
    /// Requests that failed during this run (skips from memory not counted).
    pub live_failures: usize,
}

impl ChainOutcome {
    /// Provider id of the engine that finished the job (the last part).
    pub fn provider(&self) -> &str {
        self.parts.last().map(|p| p.provider.as_str()).unwrap_or("groq")
    }

    pub fn model(&self) -> &str {
        self.parts.last().map(|p| p.model.as_str()).unwrap_or("")
    }

    /// True when any part was done by an engine other than the first choice.
    pub fn fell_back(&self) -> bool {
        self.parts.iter().any(|p| p.label != self.first_label)
    }

    /// True when every part came from the same engine.
    pub fn single_engine(&self) -> bool {
        self.parts.windows(2).all(|w| w[0].label == w[1].label)
    }

    /// "Groq Whisper Large v3" or, after a fallback, e.g.
    /// "Groq Whisper Large v3 (parts 1-2) + Groq Whisper Large v3 Turbo (part 3)".
    pub fn summary(&self) -> String {
        let n = self.parts.len();
        let mut runs: Vec<(String, usize, usize)> = Vec::new();
        for (i, p) in self.parts.iter().enumerate() {
            match runs.last_mut() {
                Some((label, _, end)) if *label == p.label => *end = i + 1,
                _ => runs.push((p.label.clone(), i + 1, i + 1)),
            }
        }
        if runs.len() == 1 || n <= 1 {
            return runs.first().map(|r| r.0.clone()).unwrap_or_default();
        }
        runs.iter()
            .map(|(label, a, b)| {
                if a == b {
                    format!("{label} (part {a})")
                } else {
                    format!("{label} (parts {a}-{b})")
                }
            })
            .collect::<Vec<_>>()
            .join(" + ")
    }
}

#[derive(Debug)]
pub struct ChainError {
    pub failures: Vec<(String, String)>,
    pub last: SttError,
}

impl std::fmt::Display for ChainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.failures.len() <= 1 {
            return write!(f, "{}", self.last);
        }
        let tried = self
            .failures
            .iter()
            .map(|(label, reason)| format!("{label}: {reason}"))
            .collect::<Vec<_>>()
            .join(" · ");
        write!(f, "every engine failed — {tried}. Last error: {}", self.last)
    }
}

impl std::error::Error for ChainError {}

/// What kind of failure a request ended in, which decides what happens next.
#[derive(Debug, PartialEq)]
enum Failure {
    /// The engine is at a limit; `Some` when it said how long until it frees.
    RateLimited(Option<Duration>),
    /// The request never got an answer (connect, send, timeout).
    Network,
    /// Anything else: bad key, server error, refused request.
    Other,
}

fn is_rate_limit(status: u16, body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    status == 429 || b.contains("rate_limit") || b.contains("rate limit")
}

fn classify(e: &SttError) -> Failure {
    match e {
        SttError::Http { status, body } if is_rate_limit(*status, body) => {
            Failure::RateLimited(retry_wait(body))
        }
        SttError::Network(_) => Failure::Network,
        _ => Failure::Other,
    }
}

/// Short, human reason for a failed request, used in the fallback notices.
pub fn short_reason(e: &SttError) -> String {
    match e {
        SttError::Http { status, body } => {
            if is_rate_limit(*status, body) {
                let what = limit_name(body);
                match retry_wait(body) {
                    Some(t) => format!("{what}, free again in {}", fmt_wait(t)),
                    None => what.to_string(),
                }
            } else {
                match status {
                    401 | 403 => "key rejected".to_string(),
                    413 => "file too large".to_string(),
                    400 => "request refused".to_string(),
                    404 => "model not found".to_string(),
                    500..=599 => format!("server error {status}"),
                    s => format!("HTTP {s}"),
                }
            }
        }
        SttError::Network(m) => {
            if m.to_ascii_lowercase().contains("timed out") {
                "no answer in time".to_string()
            } else {
                "network error".to_string()
            }
        }
        SttError::FileTooLarge { .. } => "file too large".to_string(),
        SttError::MissingKey(_) => "no API key".to_string(),
        SttError::Decode(_) => "unreadable reply".to_string(),
        SttError::Io(_) => "couldn't read the audio".to_string(),
    }
}

/// Which limit a rate-limit reply is about.
fn limit_name(body: &str) -> &'static str {
    let b = body.to_ascii_lowercase();
    if b.contains("seconds of audio per hour") || b.contains("(asph)") {
        "hourly audio limit"
    } else if b.contains("seconds of audio per day") || b.contains("(asd)") {
        "daily audio limit"
    } else if b.contains("requests per day") || b.contains("(rpd)") {
        "daily request limit"
    } else if b.contains("requests per minute") || b.contains("(rpm)") {
        "per-minute request limit"
    } else {
        "rate limit"
    }
}

/// The wait in "Please try again in 4m10.5s".
fn retry_wait(body: &str) -> Option<Duration> {
    let lower = body.to_ascii_lowercase();
    let at = lower.find("try again in ")? + "try again in ".len();
    let token: String = body[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    parse_wait(token.trim_end_matches('.'))
}

/// "4m10.5s", "12s", "1h2m3s", "532ms" → a duration.
fn parse_wait(s: &str) -> Option<Duration> {
    let mut total = 0.0f64;
    let mut num = String::new();
    let mut seen = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let unit = match c {
            'h' => 3600.0,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                0.001
            }
            'm' => 60.0,
            's' => 1.0,
            _ => return None,
        };
        total += num.parse::<f64>().ok()? * unit;
        num.clear();
        seen = true;
    }
    (seen && num.is_empty()).then(|| Duration::from_secs_f64(total))
}

/// 250 s → "4m10s"; 45 s → "45s"; 3,725 s → "1h02m".
pub fn fmt_wait(d: Duration) -> String {
    let s = d.as_secs_f64().ceil() as u64;
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

// ─── Rate-limit memory ──────────────────────────────────────────────────────
//
// Kept for the life of the process, so the dictation after a refused upload
// doesn't spend a request (and a notice) asking the same engine again.

#[derive(Clone)]
struct Cooldown {
    until: Instant,
    /// Length of the request that was refused. A shorter one may still fit in
    /// what the bucket has, so it is allowed to try.
    min_secs: f64,
    reason: String,
}

fn cooldowns() -> &'static Mutex<HashMap<String, Cooldown>> {
    static MAP: OnceLock<Mutex<HashMap<String, Cooldown>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Time left and the reason, when `key` should not be asked for a part of
/// `part_secs`. A part of unknown length is always allowed to try.
fn cooling(key: &str, part_secs: Option<f64>) -> Option<(Duration, String)> {
    let mut map = cooldowns().lock().unwrap_or_else(|p| p.into_inner());
    let c = map.get(key).cloned()?;
    let now = Instant::now();
    if now >= c.until {
        map.remove(key);
        return None;
    }
    let secs = part_secs?;
    if secs < c.min_secs * 0.9 {
        return None;
    }
    Some((c.until - now, c.reason))
}

fn set_cooldown(key: &str, wait: Duration, refused_secs: Option<f64>, reason: &str) {
    let mut map = cooldowns().lock().unwrap_or_else(|p| p.into_inner());
    map.insert(
        key.to_string(),
        Cooldown {
            until: Instant::now() + wait,
            min_secs: refused_secs.unwrap_or(f64::INFINITY),
            reason: reason.to_string(),
        },
    );
}

// ─── Cutting audio into parts ───────────────────────────────────────────────

/// Audio cut into request-sized parts. Temporary files are deleted on drop.
pub struct Prepared {
    pub parts: Vec<PathBuf>,
    temps: Vec<PathBuf>,
}

impl Prepared {
    pub fn whole(audio: &Path) -> Self {
        Self { parts: vec![audio.to_path_buf()], temps: Vec::new() }
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        for t in &self.temps {
            let _ = std::fs::remove_file(t);
        }
    }
}

/// Cut `audio` into parts that one Whisper request can take: at most
/// `max_part_bytes` and about `MAX_PART_SECS` of audio each.
///
/// - A short file is sent as it is.
/// - A WAV is resampled to 16 kHz mono when that is smaller, then split.
/// - On macOS a long compressed file (.m4a, .mp3, …) is converted to 16 kHz
///   mono WAV with the built-in `afconvert` (about 2 s for 95 minutes) and
///   split. Where there is no converter, or it can't read the format (.ogg,
///   .opus, .webm), the file is sent whole and an engine that can't take it
///   hands over to the next one.
pub async fn prepare_parts(audio: &Path, max_part_bytes: u64) -> Result<Prepared, String> {
    let bytes = std::fs::metadata(audio).map(|m| m.len()).map_err(|e| e.to_string())?;
    let is_wav = audio
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wav"));

    // Owns every temporary file from here on, so an early return cleans up.
    let mut prepared = Prepared { parts: Vec::new(), temps: Vec::new() };
    let wav: PathBuf = if is_wav {
        if bytes <= max_part_bytes {
            return Ok(Prepared::whole(audio));
        }
        let src = audio.to_path_buf();
        match tokio::task::spawn_blocking(move || crate::audio::wavio::shrink_for_stt(&src)).await {
            Ok(Ok(Some(small))) => {
                prepared.temps.push(small.clone());
                small
            }
            _ => audio.to_path_buf(),
        }
    } else {
        let secs = audio_seconds(audio).await;
        let long = secs.map(|s| s > MAX_PART_SECS).unwrap_or(bytes > max_part_bytes);
        if !long && bytes <= max_part_bytes {
            return Ok(Prepared::whole(audio));
        }
        match convert_to_wav(audio).await {
            Ok(Some(converted)) => {
                prepared.temps.push(converted.clone());
                converted
            }
            // No converter on this platform: send the file whole.
            Ok(None) => return Ok(Prepared::whole(audio)),
            Err(e) => {
                tracing::warn!("{e}; sending the file whole");
                return Ok(Prepared::whole(audio));
            }
        }
    };

    let wav_for_split = wav.clone();
    let parts = tokio::task::spawn_blocking(move || chunk::split_wav_if_needed(&wav_for_split, max_part_bytes))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("couldn't split the audio: {e:#}"))?;
    for p in &parts {
        if *p != wav && !prepared.temps.contains(p) {
            prepared.temps.push(p.clone());
        }
    }
    if parts.len() > 1 {
        tracing::info!(n_parts = parts.len(), src_bytes = bytes, "audio split into parts for Whisper");
    }
    prepared.parts = parts;
    Ok(prepared)
}

/// Length of a WAV from its header.
fn wav_seconds(path: &Path) -> Option<f64> {
    let is_wav = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wav"));
    if !is_wav {
        return None;
    }
    let r = hound::WavReader::open(path).ok()?;
    let rate = r.spec().sample_rate;
    (rate > 0).then(|| r.duration() as f64 / rate as f64)
}

/// Length of an audio file: a WAV from its header, a compressed file from
/// macOS `afinfo`. `None` when it can't be told.
pub async fn probe_seconds(audio: &Path) -> Option<f64> {
    match wav_seconds(audio) {
        Some(s) => Some(s),
        None => audio_seconds(audio).await,
    }
}

/// Length of a compressed file from macOS `afinfo`. `None` when unknown.
async fn audio_seconds(audio: &Path) -> Option<f64> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let out = tokio::process::Command::new("/usr/bin/afinfo").arg(audio).output().await.ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find_map(|l| l.trim().strip_prefix("estimated duration:"))
        .and_then(|v| v.trim().split_whitespace().next()?.parse::<f64>().ok())
}

/// 16 kHz mono 16-bit WAV copy of a compressed file, macOS only.
async fn convert_to_wav(audio: &Path) -> Result<Option<PathBuf>, String> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let out = std::env::temp_dir().join(format!("{TEMP_PREFIX}{}.wav", uuid::Uuid::new_v4()));
    let status = tokio::process::Command::new("/usr/bin/afconvert")
        .args(["-f", "WAVE", "-d", "LEI16@16000", "-c", "1"])
        .arg(audio)
        .arg(&out)
        .status()
        .await
        .map_err(|e| format!("couldn't convert the file for Whisper: {e}"))?;
    if !status.success() || std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0) == 0 {
        let _ = std::fs::remove_file(&out);
        return Err("couldn't convert the file for Whisper (afconvert failed)".to_string());
    }
    Ok(Some(out))
}

const TEMP_PREFIX: &str = "wispr-fox-split-";

/// Delete part files a run left behind because the app exited mid-run (a
/// 32-minute upload leaves 125 MB). Only files older than 10 minutes go, so
/// a run that has just started is never touched. Call once at startup.
pub fn cleanup_stale_parts(audio_dir: Option<&Path>) {
    let old = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(600))
    };
    let mut removed = 0usize;
    if let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) {
        for e in entries.flatten() {
            let name = e.file_name();
            if name.to_string_lossy().starts_with(TEMP_PREFIX) && old(&e.path()) {
                removed += std::fs::remove_file(e.path()).is_ok() as usize;
            }
        }
    }
    // Parts of a WAV are written next to it, in the day folders.
    if let Some(dir) = audio_dir {
        for day in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            for f in std::fs::read_dir(day.path()).into_iter().flatten().flatten() {
                let name = f.file_name().to_string_lossy().to_string();
                let is_part = name.ends_with(".wav") && (name.contains(".chunk") || name.contains(".stt16k"));
                if is_part && old(&f.path()) {
                    removed += std::fs::remove_file(f.path()).is_ok() as usize;
                }
            }
        }
    }
    if removed > 0 {
        tracing::info!(removed, "removed part files left by an interrupted transcription");
    }
}

// ─── Running the chain ──────────────────────────────────────────────────────

/// Longest a whole run can take: every engine's deadline on every part, plus
/// the waiting a `WaitPolicy` allows. A safety net, not a target.
pub fn worst_case(engines: &[Engine], parts: &[PathBuf], wait: Option<WaitPolicy>) -> Duration {
    let mut total = wait.map(|w| w.max_total).unwrap_or_default() + Duration::from_secs(30);
    for p in parts {
        let bytes = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let secs = wav_seconds(p);
        for e in engines {
            total += e.attempt_timeout(bytes, secs);
        }
    }
    total
}

/// Run `engines` over `parts`. See the module docs for the rules.
pub async fn transcribe_parts(
    engines: &[Engine],
    parts: &[PathBuf],
    opts: &SttOptions,
    wait: Option<WaitPolicy>,
    notify: &(dyn Fn(&ChainEvent) + Send + Sync),
) -> Result<ChainOutcome, ChainError> {
    assert!(!engines.is_empty(), "a chain needs at least one engine");
    let n = parts.len();
    // Engines that failed in a way that won't fix itself during this run.
    let mut out = vec![false; engines.len()];
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut done: Vec<PartResult> = Vec::with_capacity(n);
    let mut texts: Vec<String> = Vec::with_capacity(n);
    let mut language: Option<String> = None;
    let mut total_secs = 0.0f64;
    let mut all_known = true;
    let mut waited = Duration::ZERO;
    let mut live_failures = 0usize;

    for (idx, part) in parts.iter().enumerate() {
        let bytes = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
        let part_secs = wav_seconds(part);
        // Engines already asked (or skipped) for this part.
        let mut tried = vec![false; engines.len()];
        let mut last_err: Option<SttError> = None;

        loop {
            let Some(i) = (0..engines.len()).find(|i| !out[*i] && !tried[*i]) else {
                let last = last_err.unwrap_or_else(|| SttError::Network("no engine available".into()));
                return Err(ChainError { failures, last });
            };
            let engine = &engines[i];
            let label = engine.label();
            let next = |out: &[bool], tried: &[bool]| {
                (0..engines.len()).find(|j| *j != i && !out[*j] && !tried[*j])
            };
            let can_wait = |d: Duration, waited: Duration| {
                wait.is_some_and(|w| d <= w.max_single && waited + d <= w.max_total)
            };

            // Still at a limit from an earlier request: wait it out if the
            // caller wants this engine, else let the next one take the part.
            if let Some((left, why)) = cooling(&engine.key(), part_secs) {
                if can_wait(left, waited) {
                    notify(&ChainEvent::Waiting { label: label.clone(), secs: left.as_secs(), part: idx + 1, parts: n });
                    tokio::time::sleep(left + Duration::from_millis(1500)).await;
                    waited += left;
                    continue;
                }
                if let Some(j) = next(&out, &tried) {
                    let reason = format!("{why}, free again in {}", fmt_wait(left));
                    tried[i] = true;
                    failures.push((label.clone(), reason.clone()));
                    notify(&ChainEvent::Skipped {
                        label,
                        reason,
                        to: engines[j].label(),
                        to_provider: engines[j].provider.clone(),
                        part: idx + 1,
                        parts: n,
                    });
                    continue;
                }
                // Nothing else to try: ask it anyway.
            }

            if n > 1 {
                notify(&ChainEvent::Part { part: idx + 1, parts: n, label: label.clone() });
            }
            let deadline = engine.attempt_timeout(bytes, part_secs);
            let result = match tokio::time::timeout(deadline, engine.stt.transcribe(part, opts)).await {
                Ok(r) => r,
                Err(_) => Err(SttError::Network(format!("timed out after {}s", deadline.as_secs()))),
            };
            let e = match result {
                Ok(t) => {
                    all_known &= t.duration_seconds.or(part_secs).is_some();
                    let secs = t.duration_seconds.or(part_secs).unwrap_or(bytes as f64 / 32_000.0);
                    total_secs += secs;
                    if language.is_none() {
                        language = t.language.clone();
                    }
                    done.push(PartResult {
                        provider: engine.provider.clone(),
                        model: engine.model.clone(),
                        label,
                        seconds: secs,
                    });
                    texts.push(t.text.trim().to_string());
                    break;
                }
                Err(SttError::Io(e)) => {
                    // Our own file is unreadable: no engine can help.
                    failures.push((label, "couldn't read the audio".to_string()));
                    return Err(ChainError { failures, last: SttError::Io(e) });
                }
                Err(e) => e,
            };

            live_failures += 1;
            let reason = short_reason(&e);
            tracing::warn!(engine = %label, part = idx + 1, parts = n, %reason, "transcription engine failed");
            match classify(&e) {
                Failure::RateLimited(hint) => {
                    let name = match &e {
                        SttError::Http { body, .. } => limit_name(body),
                        _ => "rate limit",
                    };
                    set_cooldown(&engine.key(), hint.unwrap_or(DEFAULT_COOLDOWN), part_secs, name);
                    if let Some(h) = hint.filter(|h| can_wait(*h, waited)) {
                        notify(&ChainEvent::Waiting { label, secs: h.as_secs(), part: idx + 1, parts: n });
                        tokio::time::sleep(h + Duration::from_millis(1500)).await;
                        waited += h;
                        continue;
                    }
                    // Fine for other parts later, once the limit frees up.
                    tried[i] = true;
                }
                Failure::Network => {
                    out[i] = true;
                    // The same host is unlikely to answer for another model,
                    // so go straight to a different provider when there is one.
                    let other_provider =
                        (0..engines.len()).any(|j| !out[j] && engines[j].provider != engine.provider);
                    if other_provider {
                        for j in 0..engines.len() {
                            if engines[j].provider == engine.provider {
                                out[j] = true;
                            }
                        }
                    }
                }
                Failure::Other => out[i] = true,
            }
            failures.push((label.clone(), reason.clone()));
            match next(&out, &tried) {
                Some(j) => notify(&ChainEvent::Fallback {
                    from: label,
                    to: engines[j].label(),
                    to_provider: engines[j].provider.clone(),
                    reason,
                    part: idx + 1,
                    parts: n,
                }),
                None => return Err(ChainError { failures, last: e }),
            }
            last_err = Some(e);
        }
    }

    let text = texts.into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ");
    Ok(ChainOutcome {
        transcript: Transcript::plain(text, language, (all_known && total_secs > 0.0).then_some(total_secs)),
        parts: done,
        failures,
        first_label: engines[0].label(),
        live_failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const LIMIT_BODY: &str = "Rate limit reached for model `whisper-large-v3` on seconds of audio per hour (ASPH): Limit 1800, Used 1302, Requested 651. Please try again in 4m10.5s.";

    /// Fails with `error` on the calls listed in `fail_on` (0-based call
    /// index), otherwise returns the part's file stem as the text.
    struct Fake {
        calls: Arc<AtomicUsize>,
        fail_on: Vec<usize>,
        error: fn() -> SttError,
        delay: Duration,
    }

    #[async_trait]
    impl SttProvider for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        async fn transcribe(&self, p: &Path, _o: &SttOptions) -> Result<Transcript, SttError> {
            let i = self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            if self.fail_on.contains(&i) {
                return Err((self.error)());
            }
            Ok(Transcript::plain(
                p.file_stem().unwrap().to_string_lossy().to_string(),
                Some("en".into()),
                Some(10.0),
            ))
        }
    }

    fn limited() -> SttError {
        SttError::Http { status: 429, body: LIMIT_BODY.into() }
    }
    fn unauthorized() -> SttError {
        SttError::Http { status: 401, body: "invalid key".into() }
    }
    fn offline() -> SttError {
        SttError::Network("error sending request".into())
    }

    fn engine_with(
        provider: &str,
        model: &str,
        fail_on: Vec<usize>,
        error: fn() -> SttError,
    ) -> (Engine, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Engine {
                stt: Box::new(Fake { calls: calls.clone(), fail_on, error, delay: Duration::ZERO }),
                provider: provider.into(),
                model: model.into(),
            },
            calls,
        )
    }

    fn engine(provider: &str, model: &str, fail_on: Vec<usize>) -> (Engine, Arc<AtomicUsize>) {
        engine_with(provider, model, fail_on, limited)
    }

    /// Paths with no file behind them: their length is unknown, so the
    /// rate-limit memory never skips an engine for them.
    fn parts(n: usize) -> Vec<PathBuf> {
        (1..=n).map(|i| PathBuf::from(format!("p{i}"))).collect()
    }

    /// Real one-second WAV parts, so the rate-limit memory sees their length.
    fn wav_parts(dir: &Path, n: usize) -> Vec<PathBuf> {
        (1..=n)
            .map(|i| {
                let p = dir.join(format!("p{i}.wav"));
                let spec = hound::WavSpec {
                    channels: 1,
                    sample_rate: 16_000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                };
                let mut w = hound::WavWriter::create(&p, spec).unwrap();
                for _ in 0..16_000 {
                    w.write_sample(0i16).unwrap();
                }
                w.finalize().unwrap();
                p
            })
            .collect()
    }

    async fn run(engines: &[Engine], parts: &[PathBuf]) -> (Result<ChainOutcome, ChainError>, Vec<String>) {
        let events = std::sync::Mutex::new(Vec::new());
        let r = transcribe_parts(engines, parts, &SttOptions::default(), None, &|e| {
            events.lock().unwrap().push(e.message())
        })
        .await;
        (r, events.into_inner().unwrap())
    }

    #[tokio::test]
    async fn first_engine_does_everything_when_it_works() {
        let (a, a_calls) = engine("groq", "t1-large", vec![]);
        let (b, b_calls) = engine("groq", "t1-turbo", vec![]);
        let (out, _) = run(&[a, b], &parts(3)).await;
        let out = out.unwrap();
        assert_eq!(out.transcript.text, "p1 p2 p3");
        assert_eq!(a_calls.load(Ordering::SeqCst), 3);
        assert_eq!(b_calls.load(Ordering::SeqCst), 0);
        assert!(!out.fell_back());
        assert_eq!(out.summary(), "Groq t1-large");
        assert_eq!(out.transcript.duration_seconds, Some(30.0));
    }

    #[tokio::test]
    async fn a_limited_engine_hands_over_one_part_and_is_asked_again() {
        // Large succeeds on parts 1-2 and is refused on part 3. The parts'
        // length is unknown here, so it is asked again for part 4.
        let (a, a_calls) = engine("groq", "t2-large", vec![2]);
        let (b, b_calls) = engine("groq", "t2-turbo", vec![]);
        let (out, events) = run(&[a, b], &parts(4)).await;
        let out = out.unwrap();
        assert_eq!(out.transcript.text, "p1 p2 p3 p4", "no part lost or redone");
        assert_eq!(a_calls.load(Ordering::SeqCst), 4);
        assert_eq!(b_calls.load(Ordering::SeqCst), 1, "Turbo takes only the refused part");
        assert!(out.fell_back());
        assert_eq!(out.summary(), "Groq t2-large (parts 1-2) + Groq t2-turbo (part 3) + Groq t2-large (part 4)");
        assert!(
            events.iter().any(|m| m.contains("Groq t2-large failed on part 3 of 4 (hourly audio limit, free again in 4m11s). Trying Groq t2-turbo")),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_limited_engine_is_skipped_for_parts_of_the_same_size() {
        let dir = tempfile::tempdir().unwrap();
        let (a, a_calls) = engine("groq", "t3-large", vec![1]);
        let (b, b_calls) = engine("groq", "t3-turbo", vec![]);
        let (out, events) = run(&[a, b], &wav_parts(dir.path(), 4)).await;
        let out = out.unwrap();
        assert_eq!(out.transcript.text, "p1 p2 p3 p4");
        assert_eq!(a_calls.load(Ordering::SeqCst), 2, "not asked again while the limit lasts");
        assert_eq!(b_calls.load(Ordering::SeqCst), 3);
        assert_eq!(out.summary(), "Groq t3-large (part 1) + Groq t3-turbo (parts 2-4)");
        assert!(events.iter().any(|m| m.contains("is at its limit (hourly audio limit, free again in")), "{events:?}");

        // A later run remembers the limit too, and says so without a request.
        let (a2, a2_calls) = engine("groq", "t3-large", vec![]);
        let (b2, _) = engine("groq", "t3-turbo", vec![]);
        let (out2, _) = run(&[a2, b2], &wav_parts(dir.path(), 1)).await;
        assert_eq!(a2_calls.load(Ordering::SeqCst), 0);
        assert!(out2.unwrap().fell_back());
    }

    #[tokio::test]
    async fn a_limited_engine_is_still_asked_when_it_is_the_only_one() {
        let dir = tempfile::tempdir().unwrap();
        let ps = wav_parts(dir.path(), 1);
        set_cooldown("groq:t4-only", Duration::from_secs(300), Some(1.0), "hourly audio limit");
        let (a, a_calls) = engine("groq", "t4-only", vec![]);
        let (out, _) = run(&[a], &ps).await;
        assert!(out.is_ok());
        assert_eq!(a_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_shorter_request_may_try_a_limited_engine() {
        let dir = tempfile::tempdir().unwrap();
        let ps = wav_parts(dir.path(), 1); // 1 s
        // A 10-minute request was refused; a 1-second one may still fit.
        set_cooldown("groq:t5-large", Duration::from_secs(300), Some(600.0), "hourly audio limit");
        let (a, a_calls) = engine("groq", "t5-large", vec![]);
        let (b, b_calls) = engine("groq", "t5-turbo", vec![]);
        let (out, _) = run(&[a, b], &ps).await;
        assert!(!out.unwrap().fell_back());
        assert_eq!(a_calls.load(Ordering::SeqCst), 1);
        assert_eq!(b_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_broken_engine_is_out_for_the_rest_of_the_run() {
        let (a, a_calls) = engine_with("groq", "t6-large", vec![0], unauthorized);
        let (b, b_calls) = engine("deepgram", "t6-nova", vec![]);
        let (out, _) = run(&[a, b], &parts(3)).await;
        let out = out.unwrap();
        assert_eq!(a_calls.load(Ordering::SeqCst), 1, "a rejected key is not retried per part");
        assert_eq!(b_calls.load(Ordering::SeqCst), 3);
        assert_eq!(out.summary(), "Deepgram t6-nova");
        assert!(out.fell_back());
    }

    #[tokio::test]
    async fn a_network_failure_skips_the_same_provider() {
        let (a, _) = engine_with("groq", "t7-large", vec![0], offline);
        let (b, b_calls) = engine("groq", "t7-turbo", vec![]);
        let (c, c_calls) = engine("deepgram", "t7-nova", vec![]);
        let (out, events) = run(&[a, b, c], &parts(2)).await;
        assert_eq!(out.unwrap().summary(), "Deepgram t7-nova");
        assert_eq!(b_calls.load(Ordering::SeqCst), 0, "same host, not worth a second wait");
        assert_eq!(c_calls.load(Ordering::SeqCst), 2);
        assert!(events.iter().any(|m| m.contains("(network error). Trying Deepgram t7-nova")), "{events:?}");
    }

    #[tokio::test]
    async fn a_network_failure_still_tries_the_other_model_when_there_is_no_other_provider() {
        let (a, _) = engine_with("groq", "t8-large", vec![0], offline);
        let (b, b_calls) = engine("groq", "t8-turbo", vec![]);
        let (out, _) = run(&[a, b], &parts(1)).await;
        assert!(out.is_ok());
        assert_eq!(b_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn walks_the_whole_chain_then_reports_every_failure() {
        let (a, _) = engine("groq", "t9-large", vec![0]);
        let (b, _) = engine("groq", "t9-turbo", vec![0]);
        let (c, _) = engine_with("deepgram", "t9-nova", vec![0], unauthorized);
        let (out, _) = run(&[a, b, c], &parts(1)).await;
        let err = out.err().unwrap();
        assert_eq!(err.failures.len(), 3);
        let msg = err.to_string();
        assert!(msg.starts_with("every engine failed"), "{msg}");
        assert!(msg.contains("Deepgram t9-nova: key rejected"), "{msg}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_engine_hands_over_at_its_deadline() {
        // Groq's deadline is 45 s; this fake would take 10 minutes.
        let calls = Arc::new(AtomicUsize::new(0));
        let slow = Engine {
            stt: Box::new(Fake { calls: calls.clone(), fail_on: vec![], error: limited, delay: Duration::from_secs(600) }),
            provider: "groq".into(),
            model: "t10-large".into(),
        };
        let (b, b_calls) = engine("deepgram", "t10-nova", vec![]);
        let t0 = tokio::time::Instant::now();
        let (out, events) = run(&[slow, b], &parts(1)).await;
        assert!(out.unwrap().fell_back());
        assert_eq!(b_calls.load(Ordering::SeqCst), 1);
        assert!(t0.elapsed() < Duration::from_secs(50), "handed over after {:?}", t0.elapsed());
        assert!(events.iter().any(|m| m.contains("(no answer in time)")), "{events:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn waits_out_a_short_limit_and_stays_on_the_same_engine() {
        // Refused once ("try again in 4m10.5s"), then fine.
        let (a, a_calls) = engine("groq", "t11-large", vec![1]);
        let (b, b_calls) = engine("deepgram", "t11-whisper", vec![]);
        let wait = WaitPolicy { max_single: Duration::from_secs(400), max_total: Duration::from_secs(800) };
        let events = std::sync::Mutex::new(Vec::new());
        let t0 = tokio::time::Instant::now();
        let out = transcribe_parts(&[a, b], &parts(3), &SttOptions::default(), Some(wait), &|e| {
            events.lock().unwrap().push(e.message())
        })
        .await
        .unwrap();
        assert_eq!(out.transcript.text, "p1 p2 p3");
        assert_eq!(a_calls.load(Ordering::SeqCst), 4, "part 2 asked twice");
        assert_eq!(b_calls.load(Ordering::SeqCst), 0, "never left the first engine");
        assert!(!out.fell_back());
        assert!(t0.elapsed() >= Duration::from_secs(250));
        let ev = events.into_inner().unwrap();
        assert!(ev.iter().any(|m| m.contains("reached its limit. Waiting 4m10s")), "{ev:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_wait_longer_than_the_policy_allows() {
        let (a, _) = engine("groq", "t12-large", vec![0]);
        let (b, b_calls) = engine("deepgram", "t12-whisper", vec![]);
        let wait = WaitPolicy { max_single: Duration::from_secs(60), max_total: Duration::from_secs(60) };
        let out = transcribe_parts(&[a, b], &parts(1), &SttOptions::default(), Some(wait), &|_| {}).await.unwrap();
        assert!(out.fell_back());
        assert_eq!(b_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn deadlines_match_engine_speed() {
        let part = 20 * 1024 * 1024;
        assert_eq!(attempt_timeout_for("groq", "whisper-large-v3", part, Some(651.0)).as_secs(), 45);
        // Deepgram's hosted Whisper needs minutes for a 10-minute part.
        assert_eq!(attempt_timeout_for("deepgram", "whisper-large", part, Some(651.0)).as_secs(), 445);
        assert_eq!(attempt_timeout_for("deepgram", "whisper-large", 0, Some(30.0)).as_secs(), 150);
        assert_eq!(attempt_timeout_for("deepgram", "whisper-large", 0, Some(3000.0)).as_secs(), 570);
        assert_eq!(attempt_timeout_for("deepgram", "nova-3", part, Some(651.0)).as_secs(), 165);
    }

    #[test]
    fn short_reasons_name_the_limit() {
        let e = SttError::Http {
            status: 413,
            body: "Request too large for model `whisper-large-v3-turbo` on seconds of audio per hour (ASPH): Limit 1800, Requested 1954".into(),
        };
        assert_eq!(short_reason(&e), "file too large");
        let e = SttError::Http {
            status: 413,
            body: r#"{"error":{"message":"Request too large ... (ASPH): Limit 1800, Requested 1954","type":"seconds","code":"rate_limit_exceeded"}}"#.into(),
        };
        assert_eq!(short_reason(&e), "hourly audio limit");
        assert_eq!(classify(&e), Failure::RateLimited(None));
        assert_eq!(short_reason(&limited()), "hourly audio limit, free again in 4m11s");
        assert_eq!(classify(&limited()), Failure::RateLimited(Some(Duration::from_secs_f64(250.5))));
        assert_eq!(short_reason(&unauthorized()), "key rejected");
        assert_eq!(classify(&unauthorized()), Failure::Other);
        let e = SttError::Http { status: 503, body: String::new() };
        assert_eq!(short_reason(&e), "server error 503");
        assert_eq!(short_reason(&SttError::Network("timed out after 45s".into())), "no answer in time");
        assert_eq!(classify(&offline()), Failure::Network);
    }

    #[test]
    fn waits_parse_and_print() {
        assert_eq!(parse_wait("4m10.5s"), Some(Duration::from_secs_f64(250.5)));
        assert_eq!(parse_wait("12s"), Some(Duration::from_secs(12)));
        assert_eq!(parse_wait("1h2m3s"), Some(Duration::from_secs(3723)));
        assert_eq!(parse_wait("532ms").map(|d| d.as_millis()), Some(532));
        assert_eq!(parse_wait("soon"), None);
        assert_eq!(parse_wait("12"), None);
        assert_eq!(retry_wait("Please try again in 5m2s. Need more tokens?"), Some(Duration::from_secs(302)));
        assert_eq!(retry_wait("no hint"), None);
        assert_eq!(fmt_wait(Duration::from_secs(302)), "5m02s");
        assert_eq!(fmt_wait(Duration::from_secs(45)), "45s");
        assert_eq!(fmt_wait(Duration::from_secs(3725)), "1h02m");
    }

    #[test]
    fn labels() {
        assert_eq!(engine_label("groq", "whisper-large-v3"), "Groq Whisper Large v3");
        assert_eq!(engine_label("deepgram", "whisper-large"), "Deepgram Whisper Large");
    }

    #[test]
    fn stale_part_cleanup_leaves_fresh_files_alone() {
        let fresh = std::env::temp_dir().join(format!("{TEMP_PREFIX}test-{}.wav", uuid::Uuid::new_v4()));
        std::fs::write(&fresh, b"x").unwrap();
        cleanup_stale_parts(None);
        assert!(fresh.exists(), "a run that just started must keep its parts");
        std::fs::remove_file(&fresh).unwrap();
    }
}
