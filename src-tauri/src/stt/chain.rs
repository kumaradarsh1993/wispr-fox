//! Engine fallback for plain (non-speaker) transcription.
//!
//! Groq's free tier caps each Whisper model at 1,800 seconds of audio an hour
//! and 7,200 a day, and one request may not carry more than that hour's
//! budget (a 33-minute file is refused outright with a 413). The limits are
//! kept per model, so Whisper Large v3 and Whisper Large v3 Turbo each have
//! their own budget. This module runs an ordered list of engines over the
//! audio: the first engine takes every part it can, and the moment it fails
//! the NEXT engine takes over from that part onwards. Parts that already
//! succeeded are kept, so a 40-minute note that runs out of Large v3 budget
//! after 30 minutes finishes its last 10 on the next engine instead of being
//! thrown away and redone.
//!
//! Long audio is cut into parts of at most ~10.9 minutes (20 MB of 16 kHz mono
//! WAV) so each request stays well under the per-request hourly budget.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{chunk, SttError, SttOptions, SttProvider, Transcript};

/// Longest audio one part may hold, in seconds. 20 MB of 16 kHz mono 16-bit
/// WAV is ~655 s, so in practice the byte limit decides; this guards the
/// compressed-file case, where a small file can still be very long.
pub const MAX_PART_SECS: f64 = 600.0;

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

/// Progress the caller can show while the chain runs.
#[derive(Debug, Clone)]
pub enum ChainEvent {
    /// `from` failed on part `part` of `parts`; `to` takes over from there.
    Fallback { from: String, to: String, to_provider: String, reason: String, part: usize, parts: usize },
    /// Part `part` of `parts` is going to `label`.
    Part { part: usize, parts: usize, label: String },
}

impl ChainEvent {
    /// One line for the floater, the upload dialog and the event log.
    pub fn message(&self) -> String {
        match self {
            ChainEvent::Fallback { from, to, reason, part, parts, .. } => {
                if *parts > 1 {
                    format!("{from} failed on part {part} of {parts} ({reason}). Trying {to}…")
                } else {
                    format!("{from} failed ({reason}). Trying {to}…")
                }
            }
            ChainEvent::Part { part, parts, label } => {
                format!("Transcribing part {part} of {parts} with {label}…")
            }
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
    /// Engines that failed along the way, with a short reason, in order.
    pub failures: Vec<(String, String)>,
}

impl ChainOutcome {
    /// Provider id of the engine that finished the job (the last part).
    pub fn provider(&self) -> &str {
        self.parts.last().map(|p| p.provider.as_str()).unwrap_or("groq")
    }

    pub fn model(&self) -> &str {
        self.parts.last().map(|p| p.model.as_str()).unwrap_or("")
    }

    /// True when anything other than the first engine was used.
    pub fn fell_back(&self) -> bool {
        !self.failures.is_empty()
    }

    /// "Groq Whisper Large v3" or, after a fallback, e.g.
    /// "Groq Whisper Large v3 (parts 1-3) + Groq Whisper Large v3 Turbo (part 4)".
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

/// Short, human reason for a failed request, used in the fallback notices.
pub fn short_reason(e: &SttError) -> String {
    match e {
        SttError::Http { status, body } => {
            let b = body.to_ascii_lowercase();
            let rate = *status == 429 || b.contains("rate_limit") || b.contains("rate limit");
            if rate {
                let what = if b.contains("seconds of audio per hour") || b.contains("(asph)") {
                    "hourly audio limit"
                } else if b.contains("seconds of audio per day") || b.contains("(asd)") {
                    "daily audio limit"
                } else if b.contains("requests per day") || b.contains("(rpd)") {
                    "daily request limit"
                } else if b.contains("requests per minute") || b.contains("(rpm)") {
                    "per-minute request limit"
                } else {
                    "rate limit"
                };
                match retry_hint(body) {
                    Some(t) => format!("{what}, free again in {t}"),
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
                "timed out".to_string()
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

/// "Please try again in 4m10.5s" → "4m10s".
fn retry_hint(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    let at = lower.find("try again in ")? + "try again in ".len();
    let rest: String = body[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    let rest = rest.trim_end_matches('.').to_string();
    if rest.is_empty() {
        return None;
    }
    // Drop fractional seconds: "4m10.5s" -> "4m10s".
    let cleaned = match rest.find('.') {
        Some(dot) => {
            let tail: String = rest[dot..].chars().skip_while(|c| *c == '.' || c.is_ascii_digit()).collect();
            format!("{}{}", &rest[..dot], tail)
        }
        None => rest,
    };
    Some(cleaned)
}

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
///   split. Elsewhere it is sent whole, and an engine that can't take it
///   hands over to the next one.
pub async fn prepare_parts(audio: &Path, max_part_bytes: u64) -> Result<Prepared, String> {
    let bytes = std::fs::metadata(audio).map(|m| m.len()).map_err(|e| e.to_string())?;
    let is_wav = audio
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wav"));

    let mut temps: Vec<PathBuf> = Vec::new();
    let wav: PathBuf = if is_wav {
        if bytes <= max_part_bytes {
            return Ok(Prepared::whole(audio));
        }
        let src = audio.to_path_buf();
        match tokio::task::spawn_blocking(move || crate::audio::wavio::shrink_for_stt(&src)).await {
            Ok(Ok(Some(small))) => {
                temps.push(small.clone());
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
        match convert_to_wav(audio).await? {
            Some(converted) => {
                temps.push(converted.clone());
                converted
            }
            // No converter on this platform: send the file whole.
            None => return Ok(Prepared::whole(audio)),
        }
    };

    let wav_for_split = wav.clone();
    let parts = tokio::task::spawn_blocking(move || chunk::split_wav_if_needed(&wav_for_split, max_part_bytes))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("couldn't split the audio: {e:#}"))?;
    for p in &parts {
        if *p != wav && !temps.contains(p) {
            temps.push(p.clone());
        }
    }
    if parts.len() > 1 {
        tracing::info!(n_parts = parts.len(), src_bytes = bytes, "audio split into parts for Whisper");
    }
    Ok(Prepared { parts, temps })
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
    let out = std::env::temp_dir().join(format!("wispr-fox-split-{}.wav", uuid::Uuid::new_v4()));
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

/// Run `engines` over `parts` in order. Each part goes to the current engine;
/// when it fails, the next engine takes that part and every part after it.
///
/// `attempt_timeout` bounds one request for a part of the given size, so a
/// hung engine hands over instead of eating the whole budget.
pub async fn transcribe_parts(
    engines: &[Engine],
    parts: &[PathBuf],
    opts: &SttOptions,
    attempt_timeout: &(dyn Fn(u64) -> Duration + Send + Sync),
    notify: &(dyn Fn(&ChainEvent) + Send + Sync),
) -> Result<ChainOutcome, ChainError> {
    assert!(!engines.is_empty(), "a chain needs at least one engine");
    let n = parts.len();
    let mut current = 0usize;
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut done: Vec<PartResult> = Vec::with_capacity(n);
    let mut texts: Vec<String> = Vec::with_capacity(n);
    let mut language: Option<String> = None;
    let mut total_secs = 0.0f64;

    for (idx, part) in parts.iter().enumerate() {
        let bytes = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
        loop {
            let engine = &engines[current];
            let label = engine.label();
            if n > 1 {
                notify(&ChainEvent::Part { part: idx + 1, parts: n, label: label.clone() });
            }
            let result = match tokio::time::timeout(attempt_timeout(bytes), engine.stt.transcribe(part, opts)).await {
                Ok(r) => r,
                Err(_) => Err(SttError::Network("timed out".to_string())),
            };
            match result {
                Ok(t) => {
                    let secs = t.duration_seconds.unwrap_or((bytes as f64) / 32_000.0);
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
                Err(e) => {
                    let reason = short_reason(&e);
                    tracing::warn!(engine = %label, part = idx + 1, parts = n, %reason, "transcription engine failed");
                    failures.push((label.clone(), reason.clone()));
                    if current + 1 >= engines.len() {
                        return Err(ChainError { failures, last: e });
                    }
                    current += 1;
                    notify(&ChainEvent::Fallback {
                        from: label,
                        to: engines[current].label(),
                        to_provider: engines[current].provider.clone(),
                        reason,
                        part: idx + 1,
                        parts: n,
                    });
                }
            }
        }
    }

    let text = texts.into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ");
    Ok(ChainOutcome {
        transcript: Transcript::plain(text, language, (total_secs > 0.0).then_some(total_secs)),
        parts: done,
        failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Fails with `fail_with` on calls listed in `fail_on` (0-based call index),
    /// otherwise returns the part's file name as the text.
    struct Fake {
        calls: Arc<AtomicUsize>,
        fail_on: Vec<usize>,
        status: u16,
    }

    #[async_trait]
    impl SttProvider for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        async fn transcribe(&self, p: &Path, _o: &SttOptions) -> Result<Transcript, SttError> {
            let i = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_on.contains(&i) {
                return Err(SttError::Http {
                    status: self.status,
                    body: "Rate limit reached for model `whisper-large-v3` on seconds of audio per hour (ASPH): Limit 1800. Please try again in 4m10.5s.".into(),
                });
            }
            Ok(Transcript::plain(
                p.file_name().unwrap().to_string_lossy().to_string(),
                Some("en".into()),
                Some(10.0),
            ))
        }
    }

    fn engine(provider: &str, model: &str, fail_on: Vec<usize>) -> (Engine, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Engine {
                stt: Box::new(Fake { calls: calls.clone(), fail_on, status: 429 }),
                provider: provider.into(),
                model: model.into(),
            },
            calls,
        )
    }

    fn parts(n: usize) -> Vec<PathBuf> {
        (1..=n).map(|i| PathBuf::from(format!("p{i}"))).collect()
    }

    fn quick(_: u64) -> Duration {
        Duration::from_secs(5)
    }

    #[tokio::test]
    async fn first_engine_does_everything_when_it_works() {
        let (a, a_calls) = engine("groq", "whisper-large-v3", vec![]);
        let (b, b_calls) = engine("groq", "whisper-large-v3-turbo", vec![]);
        let out = transcribe_parts(&[a, b], &parts(3), &SttOptions::default(), &quick, &|_| {}).await.unwrap();
        assert_eq!(out.transcript.text, "p1 p2 p3");
        assert_eq!(a_calls.load(Ordering::SeqCst), 3);
        assert_eq!(b_calls.load(Ordering::SeqCst), 0);
        assert!(!out.fell_back());
        assert_eq!(out.summary(), "Groq Whisper Large v3");
        assert_eq!(out.transcript.duration_seconds, Some(30.0));
    }

    #[tokio::test]
    async fn falls_back_from_the_failed_part_and_keeps_earlier_parts() {
        // Large v3 succeeds on parts 1-2, fails on part 3.
        let (a, a_calls) = engine("groq", "whisper-large-v3", vec![2]);
        let (b, b_calls) = engine("groq", "whisper-large-v3-turbo", vec![]);
        let events = Mutex::new(Vec::new());
        let out = transcribe_parts(&[a, b], &parts(4), &SttOptions::default(), &quick, &|e| {
            events.lock().unwrap().push(e.message())
        })
        .await
        .unwrap();
        assert_eq!(out.transcript.text, "p1 p2 p3 p4", "no part lost or redone");
        assert_eq!(a_calls.load(Ordering::SeqCst), 3, "Large v3 is not retried after it failed");
        assert_eq!(b_calls.load(Ordering::SeqCst), 2, "Turbo takes part 3 and part 4");
        assert!(out.fell_back());
        assert_eq!(out.provider(), "groq");
        assert_eq!(out.model(), "whisper-large-v3-turbo");
        assert_eq!(
            out.summary(),
            "Groq Whisper Large v3 (parts 1-2) + Groq Whisper Large v3 Turbo (parts 3-4)"
        );
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|m| m.contains("failed on part 3 of 4 (hourly audio limit, free again in 4m10s). Trying Groq Whisper Large v3 Turbo")), "{ev:?}");
    }

    #[tokio::test]
    async fn walks_the_whole_chain_then_reports_every_failure() {
        let (a, _) = engine("groq", "whisper-large-v3", vec![0]);
        let (b, _) = engine("groq", "whisper-large-v3-turbo", vec![0]);
        let (c, _) = engine("deepgram", "nova-3", vec![0]);
        let err = transcribe_parts(&[a, b, c], &parts(1), &SttOptions::default(), &quick, &|_| {})
            .await
            .err()
            .unwrap();
        assert_eq!(err.failures.len(), 3);
        let msg = err.to_string();
        assert!(msg.starts_with("every engine failed"), "{msg}");
        assert!(msg.contains("Deepgram Nova-3"), "{msg}");
    }

    #[tokio::test]
    async fn last_engine_rescues_a_single_part() {
        let (a, _) = engine("groq", "whisper-large-v3", vec![0]);
        let (b, _) = engine("groq", "whisper-large-v3-turbo", vec![0]);
        let (c, _) = engine("deepgram", "nova-3", vec![]);
        let out = transcribe_parts(&[a, b, c], &parts(1), &SttOptions::default(), &quick, &|_| {}).await.unwrap();
        assert_eq!(out.provider(), "deepgram");
        assert_eq!(out.summary(), "Deepgram Nova-3");
        assert_eq!(out.failures.len(), 2);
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
        let e = SttError::Http { status: 401, body: "invalid key".into() };
        assert_eq!(short_reason(&e), "key rejected");
        let e = SttError::Http { status: 503, body: String::new() };
        assert_eq!(short_reason(&e), "server error 503");
        assert_eq!(retry_hint("Please try again in 4m10.123s. Need more"), Some("4m10s".into()));
        assert_eq!(retry_hint("try again in 12s"), Some("12s".into()));
        assert_eq!(retry_hint("no hint"), None);
    }

    #[test]
    fn labels() {
        assert_eq!(engine_label("groq", "whisper-large-v3"), "Groq Whisper Large v3");
        assert_eq!(engine_label("deepgram", "whisper-large"), "Deepgram Whisper Large");
    }
}
