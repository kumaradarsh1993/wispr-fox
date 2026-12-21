//! Serialized live-dictation coordinator plus transcription/delivery pipelines.
//!
//! Owns no `!Send` audio handles — the cpal Stream lives on a dedicated worker
//! thread inside `AudioController`, and we drive recording via async channel
//! calls. That keeps `Flow` Send + Sync, which Tauri requires for `State`.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use parking_lot::Mutex;
use tauri::{AppHandle, Emitter};

use crate::adaptive::{AdaptiveReducer, Availability, Decision};
use crate::audio::{AudioController, FinishedRecording};
use crate::clippy;
use crate::history::{AltKind, History, Status};
use crate::hotkey::{Edge, HotkeyEvent};
use crate::inject;
use crate::llm::{gemini::GeminiLlm, groq::GroqLlm, openai::OpenAiLlm, ClippyMode, LlmProvider};
use crate::secrets::{self, SecretKey};
use crate::settings::{AppSettings, Mode};
use crate::stt::chain::{self as stt_chain, ChainEvent, ChainOutcome, Engine};
use crate::stt::{
    deepgram::DeepgramStt, elevenlabs::ElevenLabsStt, gemini::GeminiStt, groq::GroqStt,
    openai::OpenAiStt, SttProvider,
};
use crate::usage::UsageTracker;

const MIN_DURATION_MS: i64 = 300;

/// Deletes the wrapped file when dropped. Used for the denoised side-WAV so
/// every pipeline exit (success, STT error, 120s timeout) cleans it up without
/// each early-return needing to remember to.
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// One-per-run latch for the slow-mic floater warning. Affected devices are
/// slow on EVERY press — warning once is enough to send the user to the mic
/// settings without nagging them every dictation.
static SLOW_MIC_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Head-gap past which the mic is "slow enough that it's eating your opening
/// words". Also the threshold the floater's waiting state escalates at.
pub const SLOW_MIC_MS: i64 = 2500;

/// Heuristic: does this device name look like a Bluetooth audio endpoint?
/// Windows decorates them consistently enough to be useful — "Headset
/// (DJI MIC2 Hands-Free AG Audio)", "Hands-Free AG Audio", "… Stereo" — and
/// getting this wrong only costs the user slightly-off advice, never a
/// dictation. No device-specific branching: any Bluetooth mic has the same
/// profile-negotiation delay.
fn looks_bluetooth(device: &str) -> bool {
    let d = device.to_ascii_lowercase();
    ["hands-free", "handsfree", "headset", "bluetooth", " ag audio", "wireless"]
        .iter()
        .any(|needle| d.contains(needle))
}

/// The slow-mic remediation text. Split by transport because the two causes
/// have genuinely different fixes and the wrong one sends the user hunting
/// through a settings pane that can't help them. Written to fit the floater
/// bubble's hard 2-line cap.
fn slow_mic_message(mic_ready_ms: i64, device: &str) -> String {
    let secs = (mic_ready_ms as f64) / 1000.0;
    if looks_bluetooth(device) {
        format!(
            "Bluetooth mic took {secs:.1}s to start — your first words were cut. Turn noise cancellation OFF on the mic before connecting; that's usually most of the delay."
        )
    } else {
        format!(
            "Your mic took {secs:.1}s to wake up — the first words of every recording are being cut. Usual fix: turn OFF the mic's audio enhancements and exclusive control (Sound settings → your microphone → Properties)."
        )
    }
}

/// Pretty display name for a provider id (as returned by `*.name()`).
fn pretty_provider(name: &str) -> &str {
    match name {
        "deepgram" => "Deepgram",
        "elevenlabs" => "ElevenLabs",
        "gemini" => "Gemini",
        "groq" => "Groq",
        "openai" => "OpenAI",
        other => other,
    }
}

/// Map a raw error string (from `anyhow::Error::to_string()`) to a short
/// user-readable message. We now attribute BOTH the stage (transcription vs
/// cleanup) and the provider where we can tell, so the floater toast says
/// e.g. "Transcription failed (Groq) — network issue" instead of a vague
/// "something went wrong". The stage/provider come from the `.context(...)`
/// wrappers added at each pipeline step.
fn user_friendly_error(raw: &str) -> String {
    let s = raw.to_ascii_lowercase();

    // Missing-key and local failures are stage-agnostic — handle first.
    if s.contains("no groq stt key")
        || s.contains("no groq llm key")
        || s.contains("no gemini api key")
        || s.contains("no openai")
        || s.contains("no deepgram")
        || s.contains("no elevenlabs")
    {
        return "API key missing - open Settings -> Providers & API keys.".to_string();
    }
    if s.contains("recording too short") {
        return "Recording too short — hold the hotkey longer.".to_string();
    }
    // The fallback chain ran out of engines: say which ones and why, instead
    // of blaming whichever provider name happens to appear first.
    if let Some(at) = raw.find("every engine failed — ") {
        let tail = &raw[at + "every engine failed — ".len()..];
        let tried = tail.split(". Last error").next().unwrap_or(tail).trim();
        return format!("Transcription failed on every engine — {tried}. Retry from History.");
    }
    if s.contains("injection") || s.contains("clipboard") {
        return "Couldn't paste — text is on the clipboard, press Ctrl+V manually.".to_string();
    }

    // Which stage failed? Inferred from the context wrappers ("Groq Whisper
    // request" / "Whisper STT timed out" for transcription; cleanup wraps
    // mention clean/clippy/draft).
    let stage = if s.contains("whisper") || s.contains("transcrib") {
        "Transcription"
    } else if s.contains("clean") || s.contains("clippy") || s.contains("draft") {
        "Cleanup"
    } else {
        ""
    };
    // Which provider? Gemini only ever appears in cleanup; Whisper/Groq STT
    // is always Groq.
    let provider = if s.contains("gemini") {
        " (Gemini)"
    } else if s.contains("openai") {
        " (OpenAI)"
    } else if s.contains("deepgram") {
        " (Deepgram)"
    } else if s.contains("elevenlabs") {
        " (ElevenLabs)"
    } else if s.contains("groq") || s.contains("whisper") {
        " (Groq)"
    } else {
        ""
    };

    // Short reason phrase.
    let reason = if s.contains("401")
        || s.contains("unauthorized")
        || s.contains("403")
        || s.contains("forbidden")
    {
        "API key rejected — check Settings"
    } else if s.contains("429") || s.contains("rate limit") {
        "rate limit — wait a minute"
    } else if s.contains("timed out") || s.contains("timeout") {
        "took too long — check your connection"
    } else if s.contains("dns")
        || s.contains("no such host")
        || s.contains("connect")
        || s.contains("network")
    {
        "network issue — check your connection"
    } else if s.contains("500")
        || s.contains("502")
        || s.contains("503")
        || s.contains("504")
        || s.contains("upstream")
    {
        "server hiccup — retry from History"
    } else {
        return format!(
            "Something went wrong — {}",
            raw.lines().next().unwrap_or(raw)
        );
    };

    if stage.is_empty() {
        // Couldn't attribute a stage — still give the reason.
        let r = reason.to_string();
        format!("{}{}", r[..1].to_uppercase(), &r[1..])
    } else {
        format!("{stage}{provider} failed — {reason}.")
    }
}

/// Build the floater notice shown when cleanup couldn't run but we still
/// pasted the raw transcript. Non-fatal — the user got their text, they just
/// didn't get the LLM polish, and they deserve to know why.
fn cleanup_failure_message(note: &str, provider: &str) -> String {
    let p = pretty_provider(provider);
    match note {
        "clippy_auth" => format!("Cleanup skipped — {p} key rejected. Pasted raw text."),
        "clippy_rate_limited" => format!("Cleanup skipped — {p} rate limit. Pasted raw text."),
        "clippy_upstream" => format!("Cleanup skipped — {p} server hiccup. Pasted raw text."),
        "clippy_timeout" => format!("Cleanup timed out ({p}) — pasted raw text."),
        _ => format!("Cleanup failed ({p}) — pasted raw text."),
    }
}

/// Pick the user-customised system prompt for the given mode, if set.
/// Empty string means "use the baked-in default" (handled by clippy::clean).
fn custom_prompt_for(s: &AppSettings, mode: Mode) -> Option<String> {
    let raw = match mode {
        Mode::Light => &s.custom_light_prompt,
        Mode::Advanced => &s.custom_advanced_prompt,
        Mode::Drafting => &s.custom_drafting_prompt,
    };
    if raw.trim().is_empty() {
        None
    } else {
        Some(raw.clone())
    }
}

fn mode_to_str(m: Mode) -> &'static str {
    match m {
        Mode::Light => "light",
        Mode::Advanced => "advanced",
        Mode::Drafting => "drafting",
    }
}

/// Construct an LLM client for `provider_id`, with a backup from another
/// provider behind it when that provider's key is saved: Groq is backed by
/// Gemini, and Gemini or OpenAI by Groq (OpenAI prefers Gemini). Cleanup,
/// drafts, meeting notes and titles all come through here, so a Groq rate
/// limit or its 8,000-tokens-a-minute cap no longer hands back raw text.
fn build_llm_provider(provider_id: &str, model: String) -> Result<Box<dyn LlmProvider>> {
    let primary = build_single_llm(provider_id, model)?;
    let has = |k: SecretKey| secrets::get(k).ok().flatten().is_some();
    let backup = match primary.name() {
        "groq" if has(SecretKey::GeminiLlm) => {
            build_single_llm("gemini", crate::llm::gemini::DEFAULT_MODEL.to_string()).ok()
        }
        "gemini" if has(SecretKey::GroqLlm) || has(SecretKey::GroqStt) => {
            build_single_llm("groq", crate::llm::groq::DEFAULT_ADVANCED_MODEL.to_string()).ok()
        }
        "openai" if has(SecretKey::GeminiLlm) => {
            build_single_llm("gemini", crate::llm::gemini::DEFAULT_MODEL.to_string()).ok()
        }
        "openai" if has(SecretKey::GroqLlm) || has(SecretKey::GroqStt) => {
            build_single_llm("groq", crate::llm::groq::DEFAULT_ADVANCED_MODEL.to_string()).ok()
        }
        _ => None,
    };
    Ok(match backup {
        Some(backup) => Box::new(crate::llm::FallbackLlm { primary, backup }),
        None => primary,
    })
}

/// One provider's client, no backup. Falls back to Groq if the id is
/// unrecognised (e.g. stale settings).
fn build_single_llm(provider_id: &str, model: String) -> Result<Box<dyn LlmProvider>> {
    match provider_id {
        "gemini" => {
            let key = secrets::get(SecretKey::GeminiLlm)?.ok_or_else(|| {
                anyhow!("no Gemini API key - open Settings -> Providers & API keys")
            })?;
            // If user has gemini selected but no model set, fall back to default.
            // Also auto-migrate model ids that Google has retired so saved
            // settings from older builds don't suddenly 404 against the API.
            let m = if !model.starts_with("gemini") {
                crate::llm::gemini::DEFAULT_MODEL.to_string()
            } else if crate::llm::gemini::DEPRECATED_MODELS
                .iter()
                .any(|d| *d == model.as_str())
            {
                tracing::info!(
                    "gemini model {model:?} is deprecated; using {} instead",
                    crate::llm::gemini::DEFAULT_MODEL
                );
                crate::llm::gemini::DEFAULT_MODEL.to_string()
            } else {
                model
            };
            Ok(Box::new(GeminiLlm::new(key, m)))
        }
        "openai" => {
            let key = secrets::get(SecretKey::OpenAiLlm)?
                .or_else(|| secrets::get(SecretKey::OpenAiStt).ok().flatten())
                .ok_or_else(|| {
                    anyhow!("no OpenAI API key - open Settings -> Providers & API keys")
                })?;
            let m = if model.starts_with("gpt-") {
                model
            } else {
                crate::llm::openai::DEFAULT_MODEL.to_string()
            };
            Ok(Box::new(OpenAiLlm::new(key, m)))
        }
        _ => {
            // "groq" or anything unknown -> Groq path.
            let key = secrets::get(SecretKey::GroqLlm)?
                .or_else(|| secrets::get(SecretKey::GroqStt).ok().flatten())
                .ok_or_else(|| {
                    anyhow!("no Groq LLM key - open Settings -> Providers & API keys")
                })?;
            // Keep saved settings from calling models retired by Groq in
            // August 2026, even before the settings UI has sanitised them.
            let model = match model.as_str() {
                "llama-3.1-8b-instant" => crate::llm::groq::DEFAULT_LIGHT_MODEL.to_string(),
                "llama-3.3-70b-versatile" | "meta-llama/llama-4-scout-17b-16e-instruct" => {
                    crate::llm::groq::DEFAULT_ADVANCED_MODEL.to_string()
                }
                // Groq shut qwen3.6-27b down on 2026-09-14; 3.8 is its successor.
                "qwen/qwen3.6-27b" => "qwen/qwen3.8-27b".to_string(),
                _ if model.trim().is_empty() => crate::llm::groq::DEFAULT_LIGHT_MODEL.to_string(),
                _ => model,
            };
            Ok(Box::new(GroqLlm::new(key, model)))
        }
    }
}

/// Model + prompt for the auto-title nicety. Deliberately a light Groq model
/// regardless of the user's main LLM pick — naming a note should be fast and
/// near-free, and Groq is the one key every install has.
const TITLE_SYSTEM: &str = "You title voice notes. Reply with ONLY a short title \
for the user's dictation: 3-7 words, plain language, no quotes, no trailing \
punctuation, written in the same language as the dictation.";

/// One-line descriptor for a finished recording. Ok(None) = transcript too
/// short to be worth an LLM call (the time/duration header is enough).
///
/// `provider`/`model` come from the Settings picker rather than the main LLM
/// pick — see `AppSettings::title_provider`. Any provider works, but the
/// default stays Groq's 8B because a title is five words and shouldn't cost
/// a frontier-model call.
async fn generate_title(text: &str, provider: &str, model: &str) -> Result<Option<String>> {
    let trimmed = text.trim();
    if trimmed.split_whitespace().count() < 8 {
        return Ok(None);
    }
    // The opening of a dictation carries its topic; don't ship a 15-minute
    // monologue to the model just to get five words back.
    let snippet: String = trimmed.chars().take(1200).collect();
    let llm = build_llm_provider(provider, model.to_string())?;
    let out = llm.complete(TITLE_SYSTEM, &snippet, 0.3).await?;
    let title = out
        .text
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return Ok(None);
    }
    // Hard cap so a rambling model can't blow up the card header.
    Ok(Some(title.chars().take(80).collect()))
}

/// Name a finished recording in the background. A failure is written to the
/// row's event log (after a short wait, so the run's own log has been saved
/// first) instead of disappearing, and the History card shows "Untitled".
fn spawn_title(
    history: History,
    app: AppHandle,
    record_id: String,
    text: String,
    provider: String,
    model: String,
) {
    tauri::async_runtime::spawn(async move {
        match generate_title(&text, &provider, &model).await {
            Ok(Some(title)) => {
                if let Err(e) = history.set_title(&record_id, &title) {
                    tracing::warn!("auto-title: db write failed (non-fatal): {e:#}");
                } else {
                    let _ = app.emit("wispr:history_changed", ());
                }
            }
            Ok(None) => {} // too short to be worth naming
            Err(e) => {
                let line = format!("{e:#}");
                tracing::warn!("auto-title failed (non-fatal): {line}");
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let first = line.lines().next().unwrap_or("error").chars().take(240).collect::<String>();
                let _ = history.append_event(&record_id, &format!("title FAILED · {provider} {model} · {first}"));
                let _ = app.emit("wispr:history_changed", ());
            }
        }
    });
}

fn selected_model_or(default_model: &str, current: &str, provider_models: &[&str]) -> String {
    if provider_models.iter().any(|m| *m == current) {
        current.to_string()
    } else {
        default_model.to_string()
    }
}

/// Groq's two Whisper models. Each has its own free-tier audio budget.
const GROQ_LARGE: &str = "whisper-large-v3";
const GROQ_TURBO: &str = "whisper-large-v3-turbo";

/// The provider id and model a settings snapshot resolves to, after the same
/// clean-up `build_stt_provider` applies (unknown or retired model ids map to
/// the provider default). Unknown providers resolve to Groq.
fn resolve_stt(settings: &AppSettings) -> (&'static str, String) {
    match settings.stt_provider.as_str() {
        "openai" => (
            "openai",
            selected_model_or(
                crate::stt::openai::DEFAULT_MODEL,
                &settings.stt_model,
                &[
                    "gpt-transcribe",
                    "gpt-4o-transcribe-diarize",
                    "gpt-4o-transcribe",
                    "gpt-4o-mini-transcribe",
                    "whisper-1",
                ],
            ),
        ),
        "deepgram" => (
            "deepgram",
            if crate::stt::deepgram::is_supported_model(&settings.stt_model) {
                settings.stt_model.clone()
            } else {
                crate::stt::deepgram::DEFAULT_MODEL.to_string()
            },
        ),
        "elevenlabs" => (
            "elevenlabs",
            if settings.stt_model.starts_with("scribe_") {
                settings.stt_model.clone()
            } else {
                crate::stt::elevenlabs::DEFAULT_MODEL.to_string()
            },
        ),
        "gemini" => ("gemini", crate::stt::gemini::DEFAULT_MODEL.to_string()),
        // distil-whisper-large-v3-en was retired by Groq; saved picks of it
        // land on Large v3, the default.
        _ => ("groq", selected_model_or(GROQ_LARGE, &settings.stt_model, &[GROQ_LARGE, GROQ_TURBO])),
    }
}

/// Construct an STT provider client for the user-chosen `stt_provider`.
/// Unknown/stale settings fall back to Groq to preserve existing installs.
fn build_stt_provider(settings: &AppSettings) -> Result<Box<dyn SttProvider>> {
    let (provider, model) = resolve_stt(settings);
    match provider {
        "openai" => {
            let key = secrets::get(SecretKey::OpenAiStt)?
                .or_else(|| secrets::get(SecretKey::OpenAiLlm).ok().flatten())
                .ok_or_else(|| {
                    anyhow!("no OpenAI STT key - open Settings -> Providers & API keys")
                })?;
            Ok(Box::new(OpenAiStt::with_model(key, model)))
        }
        "deepgram" => {
            let key = secrets::get(SecretKey::DeepgramStt)?.ok_or_else(|| {
                anyhow!("no Deepgram STT key - open Settings -> Providers & API keys")
            })?;
            Ok(Box::new(DeepgramStt::with_model(key, model)))
        }
        "elevenlabs" => {
            let key = secrets::get(SecretKey::ElevenLabsStt)?.ok_or_else(|| {
                anyhow!("no ElevenLabs STT key - open Settings -> Providers & API keys")
            })?;
            Ok(Box::new(ElevenLabsStt::with_model(key, model)))
        }
        "gemini" => {
            // Gemini Transcribe uses the same Google API key as Gemini cleanup.
            let key = secrets::get(SecretKey::GeminiLlm)?.ok_or_else(|| {
                anyhow!("no Gemini API key - open Settings -> Providers & API keys")
            })?;
            Ok(Box::new(GeminiStt::with_model(key, model)))
        }
        _ => {
            let key = secrets::get(SecretKey::GroqStt)?.ok_or_else(|| {
                anyhow!("no Groq STT key - open Settings -> Providers & API keys")
            })?;
            Ok(Box::new(GroqStt::with_model(key, model)))
        }
    }
}

/// A fallback engine, or `None` when its key isn't saved.
fn optional_engine(provider: &str, model: &str) -> Option<Engine> {
    let stt: Box<dyn SttProvider> = match provider {
        "groq" => Box::new(GroqStt::with_model(
            secrets::get(SecretKey::GroqStt).ok().flatten()?,
            model.to_string(),
        )),
        "deepgram" => Box::new(DeepgramStt::with_model(
            secrets::get(SecretKey::DeepgramStt).ok().flatten()?,
            model.to_string(),
        )),
        "gemini" => Box::new(GeminiStt::with_model(
            secrets::get(SecretKey::GeminiLlm).ok().flatten()?,
            model.to_string(),
        )),
        _ => return None,
    };
    Some(Engine { stt, provider: provider.to_string(), model: model.to_string() })
}

/// The Deepgram model used as the last fallback: Nova-3 (seconds for an
/// hour of audio) unless the user picked Deepgram's hosted Whisper, which
/// takes minutes for a 10-minute part.
fn fallback_deepgram_model(s: &AppSettings) -> &str {
    if crate::stt::deepgram::is_supported_model(&s.stt_fallback_model) {
        &s.stt_fallback_model
    } else {
        crate::stt::deepgram::DEFAULT_MODEL
    }
}

/// The engines plain transcription tries, in order: dictation, voice-note
/// uploads and reruns without speaker labels.
///
/// With Groq selected (the default): the chosen Groq Whisper model, then the
/// other Groq Whisper model (its own free-tier budget), then Deepgram, which
/// is paid from the account's credit. With another engine selected, it goes
/// first and Groq Large v3, then Turbo, follow. Engines without a saved key
/// are left out. `stt_fallback = false` keeps only the chosen engine.
fn build_stt_chain(settings: &AppSettings) -> Result<Vec<Engine>> {
    let (provider, model) = resolve_stt(settings);
    let mut engines = vec![Engine {
        stt: build_stt_provider(settings)?,
        provider: provider.to_string(),
        model: model.clone(),
    }];
    if !settings.stt_fallback {
        return Ok(engines);
    }
    let deepgram_model = fallback_deepgram_model(settings).to_string();
    let candidates: Vec<(&str, String)> = if provider == "groq" {
        let other = if model == GROQ_TURBO { GROQ_LARGE } else { GROQ_TURBO };
        vec![("groq", other.to_string()), ("deepgram", deepgram_model)]
    } else {
        vec![("groq", GROQ_LARGE.to_string()), ("groq", GROQ_TURBO.to_string()), ("deepgram", deepgram_model)]
    };
    for (p, m) in candidates {
        // Same provider as a failed non-Groq primary usually fails the same
        // way (key, credit), so don't spend a request on it.
        if provider != "groq" && p == provider {
            continue;
        }
        if engines.iter().any(|e| e.provider == p && e.model == m) {
            continue;
        }
        if let Some(e) = optional_engine(p, &m) {
            engines.push(e);
        }
    }
    Ok(engines)
}

/// Engines for a conversation's Whisper transcript: Groq Whisper Large v3,
/// then Deepgram's hosted Whisper. Never Turbo: conversations always get the
/// most accurate Whisper available.
fn build_accuracy_chain(settings: &AppSettings) -> std::result::Result<Vec<Engine>, String> {
    let mut engines = Vec::new();
    if let Some(e) = optional_engine("groq", GROQ_LARGE) {
        engines.push(e);
    }
    if settings.stt_fallback || engines.is_empty() {
        if let Some(e) = optional_engine("deepgram", crate::stt::deepgram::WHISPER_MODEL) {
            engines.push(e);
        }
    }
    if engines.is_empty() {
        return Err("no Groq or Deepgram key — add one in Settings → Providers".to_string());
    }
    Ok(engines)
}

/// " · then Groq Whisper Large v3 Turbo → Deepgram Whisper Large" for the
/// event log, or "" when there is no fallback.
fn fallback_note(engines: &[Engine]) -> String {
    if engines.len() < 2 {
        return String::new();
    }
    let rest = engines[1..].iter().map(|e| e.label()).collect::<Vec<_>>().join(" → ");
    format!(" · then {rest}")
}

/// How long a conversation's Whisper pass may wait for Groq's Large v3
/// budget instead of leaving it. Groq refills half a second of audio per
/// second, so the last part of a 33-minute file frees up in about 5 minutes.
const ACCURACY_WAIT: stt_chain::WaitPolicy = stt_chain::WaitPolicy {
    max_single: std::time::Duration::from_secs(390),
    max_total: std::time::Duration::from_secs(840),
};

/// Lightweight per-recording flight recorder. Collects timestamped one-line
/// events (`ms` = elapsed since pipeline start) plus the two headline stage
/// durations, so the History (i) inspector can explain a slow or failed run
/// after the fact — "STT 19.2s / cleanup 0.9s / total 20.4s" + a timeline.
/// Persisted once near the end of `do_pipeline` and on every error return.
struct Timeline {
    start: std::time::Instant,
    events: Vec<serde_json::Value>,
    stt_ms: Option<i64>,
    cleanup_ms: Option<i64>,
}

impl Timeline {
    fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            events: Vec::new(),
            stt_ms: None,
            cleanup_ms: None,
        }
    }

    fn mark(&mut self, msg: impl Into<String>) {
        let ms = self.start.elapsed().as_millis() as u64;
        self.mark_at(ms, msg);
    }

    /// Record an event that happened `ms` after the start, for events
    /// collected while the timeline itself was borrowed elsewhere.
    fn mark_at(&mut self, ms: u64, msg: impl Into<String>) {
        self.events
            .push(serde_json::json!({ "ms": ms, "msg": msg.into() }));
    }

    fn total_ms(&self) -> i64 {
        self.start.elapsed().as_millis() as i64
    }

    fn json(&self) -> String {
        serde_json::to_string(&self.events).unwrap_or_else(|_| "[]".to_string())
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlowPhase {
    Idle,
    Starting,
    Recording,
    /// Mid-dictation with the microphone released, waiting for a resume. The
    /// session, its history row and the Escape-to-finish binding all stay alive.
    Paused,
    Stopping,
    Processing,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlowStage {
    Transcribing,
    Denoising,
    Cleaning,
    Injecting,
}

#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputDisposition {
    Undecided,
    Latched,
    HoldToTalk,
}

#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MicPhase {
    Inactive,
    Waking,
    Live,
    Unavailable,
}

#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoticeSeverity {
    Info,
    Error,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FlowNotice {
    pub code: String,
    pub severity: NoticeSeverity,
    pub summary: String,
    pub detail_ref: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FlowSnapshot {
    pub revision: u64,
    pub session_id: Option<String>,
    pub phase: FlowPhase,
    pub stage: Option<FlowStage>,
    pub mode: Option<String>,
    pub input: Option<InputDisposition>,
    pub mic: MicPhase,
    pub mic_ready_ms: Option<i64>,
    /// How many stretches of speech this dictation holds. 1 for an ordinary
    /// dictation; climbs with each pause/resume. The floater shows it while
    /// paused so the user can see their earlier speech is banked, not lost.
    pub segments: u32,
    pub notice: Option<FlowNotice>,
}

impl Default for FlowSnapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            session_id: None,
            phase: FlowPhase::Idle,
            stage: None,
            mode: None,
            input: None,
            mic: MicPhase::Inactive,
            mic_ready_ms: None,
            segments: 0,
            notice: None,
        }
    }
}

#[derive(Clone)]
struct SessionContext {
    id: String,
    mode: Mode,
    force_clean: bool,
    capture_generation: u64,
    input: InputDisposition,
    mic: MicPhase,
    mic_ready_ms: Option<i64>,
}

enum RuntimeState {
    Idle,
    Starting {
        session: SessionContext,
        stop_requested: bool,
    },
    Recording {
        session: SessionContext,
        in_flight: InFlight,
        /// True while the microphone is released mid-dictation. The session is
        /// still live: Escape/the dictation key still finish it, and the next
        /// resume appends to the same audio file rather than starting a new one.
        paused: bool,
        /// Stretches of speech banked so far, including the one in progress.
        segments: u32,
    },
    Processing {
        session: SessionContext,
        record_id: String,
    },
}

struct FlowState {
    input: AdaptiveReducer,
    runtime: RuntimeState,
    snapshot: FlowSnapshot,
}

impl Default for FlowState {
    fn default() -> Self {
        Self {
            input: AdaptiveReducer::default(),
            runtime: RuntimeState::Idle,
            snapshot: FlowSnapshot::default(),
        }
    }
}

impl FlowState {
    fn availability(&self) -> Availability {
        match &self.runtime {
            RuntimeState::Idle => Availability::Idle,
            RuntimeState::Starting {
                stop_requested: false,
                ..
            }
            | RuntimeState::Recording { .. } => Availability::Active,
            RuntimeState::Starting {
                stop_requested: true,
                ..
            }
            | RuntimeState::Processing { .. } => Availability::Busy,
        }
    }

    fn revise(
        &mut self,
        phase: FlowPhase,
        stage: Option<FlowStage>,
        notice: Option<FlowNotice>,
    ) -> FlowSnapshot {
        self.snapshot.revision = self.snapshot.revision.saturating_add(1);
        self.snapshot.phase = phase;
        self.snapshot.stage = stage;
        self.snapshot.notice = notice;
        self.snapshot.clone()
    }
}

struct InFlight {
    mode: Mode,
    record_id: String,
    audio_path: PathBuf,
    /// Foreground window + focused control at recording start. Restored
    /// just before injection to defeat focus drift during the LLM gap
    /// (F10 menu activation in Outlook, user clicking away, notification
    /// stealers, etc.). None when capture wasn't possible — e.g. when the
    /// user dictated into wispr-fox's own window.
    captured_focus: Option<inject::focus::CapturedFocus>,
    /// Set by the Shift+F8 hotkey: force the cleanup pass on (override
    /// `auto_clean_in_light` to true) for this single invocation, without
    /// persisting the setting change.
    force_clean: bool,
}

#[derive(Clone)]
pub struct Flow {
    /// Serializes state mutation with its externally visible side effects
    /// (Escape registration and snapshot/legacy events). The state mutex alone
    /// was insufficient: a Stop could publish/disarm, then an older Start
    /// handler could resume and re-arm/publish its stale revision.
    transitions: Arc<Mutex<()>>,
    state: Arc<Mutex<FlowState>>,
    /// Latest Escape-stop registration intent. See `EscapeIntent`.
    escape: Arc<Mutex<EscapeIntent>>,
    history: History,
    settings: Arc<Mutex<AppSettings>>,
    audio_dir: PathBuf,
    audio: AudioController,
    usage: UsageTracker,
}

enum FlowAction {
    Start(SessionContext),
    DisarmEscape,
    Stop {
        session_id: String,
        in_flight: InFlight,
    },
    /// Release the mic but keep the dictation open.
    Pause { session_id: String },
    /// Re-open the mic into a new segment of the open dictation.
    Resume { session_id: String },
}

struct CaptureCompletion {
    snapshot: Option<FlowSnapshot>,
    action: Option<FlowAction>,
    stale: Option<InFlight>,
}

/// Desired Escape-stop registration, plus the revision that asked for it.
///
/// The registration itself CANNOT happen on the thread that decided it — see
/// `Flow::prepare_action`. Decoupling the decision from the effect reintroduces
/// the ordering hazard that putting arm/disarm inside the serialized section
/// was meant to solve (a stale Start re-arming after a newer Stop disarmed), so
/// each decision stamps a monotonic revision and the applier drops anything
/// that is no longer the latest intent.
#[derive(Default)]
struct EscapeIntent {
    revision: u64,
    armed: bool,
}

impl EscapeIntent {
    /// Stamp the newest intent, returning the revision the applier must quote.
    fn record(&mut self, armed: bool) -> u64 {
        self.revision = self.revision.saturating_add(1);
        self.armed = armed;
        self.revision
    }

    /// `Some(armed)` when `revision` is still the newest intent, `None` when a
    /// later transition has superseded it and this applier must do nothing.
    fn claim(&self, revision: u64) -> Option<bool> {
        (self.revision == revision).then_some(self.armed)
    }
}

impl Flow {
    pub fn new(
        history: History,
        settings: AppSettings,
        audio_dir: PathBuf,
        audio: AudioController,
        usage: UsageTracker,
    ) -> Self {
        Self {
            transitions: Arc::new(Mutex::new(())),
            state: Arc::new(Mutex::new(FlowState::default())),
            escape: Arc::new(Mutex::new(EscapeIntent::default())),
            history,
            settings: Arc::new(Mutex::new(settings)),
            audio_dir,
            audio,
            usage,
        }
    }

    pub fn settings(&self) -> AppSettings {
        self.settings.lock().clone()
    }

    /// The live settings cell, for background tasks (the retention sweep)
    /// that must see what the user saved rather than a startup copy.
    pub fn settings_handle(&self) -> Arc<Mutex<AppSettings>> {
        self.settings.clone()
    }

    pub fn set_settings(&self, s: AppSettings) -> AppSettings {
        std::mem::replace(&mut *self.settings.lock(), s)
    }

    pub fn get_flow_snapshot(&self) -> FlowSnapshot {
        self.state.lock().snapshot.clone()
    }

    pub fn handle_hotkey(&self, app: &AppHandle, evt: HotkeyEvent) {
        let _transition = self.transitions.lock();
        let at_ms = monotonic_ms();
        let mut action = None;
        let snapshot = {
            let mut state = self.state.lock();
            let availability = state.availability();
            let decision = match evt.edge {
                Edge::Down => state
                    .input
                    .physical_down(&evt.trigger_id, at_ms, availability),
                Edge::Up => state.input.physical_up(&evt.trigger_id, at_ms),
            };
            let start = (decision == Decision::Start).then(|| {
                self.new_session(evt.mode, evt.force_clean, false)
            });
            Self::apply_decision_locked(
                &mut state,
                decision,
                start,
                &mut action,
            )
        };
        self.prepare_action(app, action.as_ref());
        self.publish_if_some(app, snapshot);
        self.dispatch_action(app, action);
    }

    /// Explicit toggle for the floater and Touch Bar. These controls do not
    /// fabricate physical edges, so they cannot pollute the key-repeat latch.
    pub fn toggle_recording(&self, app: &AppHandle, mode: Mode, force_clean: bool) {
        let _transition = self.transitions.lock();
        let mut action = None;
        let snapshot = {
            let mut state = self.state.lock();
            let availability = state.availability();
            let decision = state.input.direct_toggle(availability);
            let start = (decision == Decision::Start).then(|| {
                self.new_session(mode, force_clean, true)
            });
            Self::apply_decision_locked(
                &mut state,
                decision,
                start,
                &mut action,
            )
        };
        self.prepare_action(app, action.as_ref());
        self.publish_if_some(app, snapshot);
        self.dispatch_action(app, action);
    }

    pub fn stop_recording(&self, app: &AppHandle) {
        let _transition = self.transitions.lock();
        let mut action = None;
        let snapshot = {
            let mut state = self.state.lock();
            let availability = state.availability();
            let decision = state.input.escape(availability);
            Self::apply_decision_locked(
                &mut state,
                decision,
                None,
                &mut action,
            )
        };
        self.prepare_action(app, action.as_ref());
        self.publish_if_some(app, snapshot);
        self.dispatch_action(app, action);
    }

    fn new_session(&self, mode: Mode, force_clean: bool, direct: bool) -> SessionContext {
        SessionContext {
            id: uuid::Uuid::new_v4().to_string(),
            mode,
            force_clean,
            capture_generation: self.audio.reserve_generation(),
            input: if direct {
                InputDisposition::Latched
            } else {
                InputDisposition::Undecided
            },
            mic: MicPhase::Waking,
            mic_ready_ms: None,
        }
    }

    fn apply_decision_locked(
        state: &mut FlowState,
        decision: Decision,
        start: Option<SessionContext>,
        action: &mut Option<FlowAction>,
    ) -> Option<FlowSnapshot> {
        match decision {
            Decision::Start => {
                let session = start.expect("Start decision requires a reserved session");
                state.snapshot.session_id = Some(session.id.clone());
                state.snapshot.mode = Some(mode_to_str(session.mode).to_owned());
                state.snapshot.input = Some(session.input);
                state.snapshot.mic = session.mic;
                state.snapshot.mic_ready_ms = None;
                state.runtime = RuntimeState::Starting {
                    session: session.clone(),
                    stop_requested: false,
                };
                *action = Some(FlowAction::Start(session));
                Some(state.revise(FlowPhase::Starting, None, None))
            }
            Decision::Stop => Self::request_stop_locked(state, action),
            Decision::Latch => {
                let updated = match &mut state.runtime {
                    RuntimeState::Starting { session, .. }
                    | RuntimeState::Recording { session, .. } => {
                        session.input = InputDisposition::Latched;
                        true
                    }
                    _ => false,
                };
                if updated {
                    state.snapshot.input = Some(InputDisposition::Latched);
                    let phase = state.snapshot.phase;
                    let stage = state.snapshot.stage;
                    Some(state.revise(phase, stage, None))
                } else {
                    None
                }
            }
            Decision::Busy => {
                let phase = state.snapshot.phase;
                let stage = state.snapshot.stage;
                Some(state.revise(
                    phase,
                    stage,
                    Some(FlowNotice {
                        code: "session_busy".to_owned(),
                        severity: NoticeSeverity::Info,
                        summary: "Still finishing the previous dictation.".to_owned(),
                        detail_ref: None,
                    }),
                ))
            }
            Decision::Ignore => None,
        }
    }

    fn request_stop_locked(
        state: &mut FlowState,
        action: &mut Option<FlowAction>,
    ) -> Option<FlowSnapshot> {
        let runtime = std::mem::replace(&mut state.runtime, RuntimeState::Idle);
        match runtime {
            RuntimeState::Starting {
                mut session,
                stop_requested: _,
            } => {
                if session.input == InputDisposition::Undecided {
                    session.input = InputDisposition::HoldToTalk;
                    state.snapshot.input = Some(InputDisposition::HoldToTalk);
                }
                state.runtime = RuntimeState::Starting {
                    session,
                    stop_requested: true,
                };
                *action = Some(FlowAction::DisarmEscape);
                Some(state.revise(FlowPhase::Stopping, None, None))
            }
            RuntimeState::Recording {
                mut session,
                in_flight,
                ..
            } => {
                if session.input == InputDisposition::Undecided {
                    session.input = InputDisposition::HoldToTalk;
                    state.snapshot.input = Some(InputDisposition::HoldToTalk);
                }
                let session_id = session.id.clone();
                let record_id = in_flight.record_id.clone();
                state.runtime = RuntimeState::Processing { session, record_id };
                state.input.session_ended();
                *action = Some(FlowAction::Stop {
                    session_id,
                    in_flight,
                });
                Some(state.revise(FlowPhase::Stopping, None, None))
            }
            other => {
                state.runtime = other;
                None
            }
        }
    }

    fn publish_if_some(&self, app: &AppHandle, snapshot: Option<FlowSnapshot>) {
        if let Some(snapshot) = snapshot {
            publish_snapshot(app, &snapshot);
        }
    }

    /// Record the Escape-stop intent for this transition and apply it OFF the
    /// deciding thread.
    ///
    /// **Never touch the global-shortcut registry from here synchronously.**
    /// `handle_hotkey` and `stop_recording` both run *inside* a global-shortcut
    /// callback, and tauri-plugin-global-shortcut invokes handlers while
    /// holding its `shortcuts: Mutex<HashMap<..>>`:
    ///
    /// ```ignore
    /// if let Some(shortcut) = shortcuts_.lock().unwrap().get(&e.id) {
    ///     handler(&app_handle, &shortcut.shortcut, e);   // lock still held
    /// ```
    ///
    /// `arm_escape_stop`/`disarm_escape_stop` call `is_registered`,
    /// `on_shortcut` and `unregister`, each of which re-locks that same
    /// non-reentrant `std::sync::Mutex` — and `register`/`unregister`
    /// additionally block on a main-thread round-trip. Calling them here wedged
    /// the hotkey event thread on the very first key-down, with the registry
    /// mutex still held, which killed every shortcut for the rest of the
    /// process (v3.3.0-nightly.2).
    fn prepare_action(&self, app: &AppHandle, action: Option<&FlowAction>) {
        let armed = match action {
            Some(FlowAction::Start(_)) => true,
            Some(FlowAction::DisarmEscape | FlowAction::Stop { .. }) => false,
            // Pause and resume leave the session open, so Escape must keep
            // working exactly as it did — do not touch the registration.
            Some(FlowAction::Pause { .. } | FlowAction::Resume { .. }) => return,
            None => return,
        };

        let revision = self.escape.lock().record(armed);

        let this = self.clone();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            // Holding the intent lock across the apply serializes concurrent
            // appliers, so an older one can never land after a newer one.
            let intent = this.escape.lock();
            match intent.claim(revision) {
                Some(true) => arm_escape_stop(&app, &this),
                Some(false) => disarm_escape_stop(&app),
                None => {}
            }
        });
    }

    fn dispatch_action(&self, app: &AppHandle, action: Option<FlowAction>) {
        match action {
            Some(FlowAction::Start(session)) => {
                let this = self.clone();
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let session_id = session.id.clone();
                    let result = this.prepare_recording_async(&app, &session).await;
                    this.capture_started(&app, &session_id, result);
                });
            }
            Some(FlowAction::Stop {
                session_id,
                in_flight,
            }) => {
                let this = self.clone();
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let record_id = in_flight.record_id.clone();
                    let outcome = this.do_pipeline(&app, &session_id, in_flight).await;
                    this.pipeline_finished(&app, &session_id, &record_id, outcome);
                });
            }
            Some(FlowAction::Pause { session_id }) => {
                let this = self.clone();
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    match this.audio.pause().await {
                        Ok(segments) => {
                            tracing::info!(%session_id, segments, "dictation paused");
                            this.pause_settled(&app, &session_id, true, segments, None);
                        }
                        Err(e) => {
                            // The mic could not be closed cleanly. Roll the UI
                            // back to Recording rather than showing a paused
                            // state the audio layer does not actually hold.
                            tracing::warn!(%session_id, "pause failed: {e:#}");
                            this.pause_settled(
                                &app,
                                &session_id,
                                false,
                                1,
                                Some("Could not pause — still recording.".to_owned()),
                            );
                        }
                    }
                });
            }
            Some(FlowAction::Resume { session_id }) => {
                let this = self.clone();
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let device = this
                        .settings
                        .lock()
                        .clone()
                        .input_device
                        .filter(|d| !d.trim().is_empty());
                    match this.audio.resume(device).await {
                        Ok(segments) => {
                            tracing::info!(%session_id, segments, "dictation resumed");
                            this.pause_settled(&app, &session_id, false, segments, None);
                        }
                        Err(e) => {
                            // Resume failed but the banked audio is still held
                            // by the audio layer, so stay paused and say so —
                            // Escape will still transcribe what we have.
                            tracing::error!(%session_id, "resume failed: {e:#}");
                            this.pause_settled(
                                &app,
                                &session_id,
                                true,
                                0,
                                Some(format!("{e}")),
                            );
                        }
                    }
                });
            }
            Some(FlowAction::DisarmEscape) => {}
            None => {}
        }
    }

    /// Land the outcome of a pause or resume on the state machine.
    ///
    /// `segments` of 0 means "leave the count alone" — used when a resume fails
    /// and the banked count has not changed.
    fn pause_settled(
        &self,
        app: &AppHandle,
        session_id: &str,
        now_paused: bool,
        segments: u32,
        problem: Option<String>,
    ) {
        let snapshot = {
            let mut state = self.state.lock();
            // A session that ended while the pause was in flight must not be
            // resurrected — check identity before touching anything.
            let matches = matches!(
                &state.runtime,
                RuntimeState::Recording { session, .. } if session.id == session_id
            );
            if !matches {
                tracing::debug!(%session_id, "ignoring stale pause/resume result");
                None
            } else {
                if let RuntimeState::Recording {
                    paused,
                    segments: held,
                    ..
                } = &mut state.runtime
                {
                    *paused = now_paused;
                    if segments > 0 {
                        *held = segments;
                    }
                    state.snapshot.segments = *held;
                }
                // While paused the mic really is released, so report it as such
                // rather than leaving a live mic indicator in the UI.
                state.snapshot.mic = if now_paused {
                    MicPhase::Inactive
                } else {
                    MicPhase::Live
                };
                let phase = if now_paused {
                    FlowPhase::Paused
                } else {
                    FlowPhase::Recording
                };
                let notice = problem.map(|summary| FlowNotice {
                    code: if now_paused {
                        "resume_failed".to_owned()
                    } else {
                        "pause_failed".to_owned()
                    },
                    severity: NoticeSeverity::Error,
                    summary,
                    detail_ref: None,
                });
                Some(state.revise(phase, None, notice))
            }
        };
        self.publish_if_some(app, snapshot);
    }

    /// Toggle pause on the live dictation. No-op unless one is recording.
    ///
    /// Returns true when a transition was requested. The actual mic work happens
    /// off this thread for the same reason Start/Stop do — this can be called
    /// from inside a global-shortcut callback, and blocking there wedges every
    /// shortcut in the process (v3.3.0-nightly.2).
    pub fn toggle_pause(&self, app: &AppHandle) -> bool {
        let (snapshot, action) = {
            let mut state = self.state.lock();
            match &state.runtime {
                RuntimeState::Recording {
                    session, paused, ..
                } => {
                    let session_id = session.id.clone();
                    let going_to_pause = !*paused;
                    let action = if going_to_pause {
                        FlowAction::Pause { session_id }
                    } else {
                        FlowAction::Resume { session_id }
                    };
                    // Show the intent immediately so the floater reacts on the
                    // keypress, not after the mic finishes closing.
                    let phase = if going_to_pause {
                        FlowPhase::Paused
                    } else {
                        FlowPhase::Recording
                    };
                    (Some(state.revise(phase, None, None)), Some(action))
                }
                _ => (None, None),
            }
        };
        let requested = action.is_some();
        self.publish_if_some(app, snapshot);
        self.dispatch_action(app, action);
        requested
    }

    async fn prepare_recording_async(
        &self,
        app: &AppHandle,
        session: &SessionContext,
    ) -> Result<InFlight> {
        let date = Utc::now().format("%Y-%m-%d").to_string();
        let id_seed = uuid::Uuid::new_v4().to_string();
        let path = self.audio_dir.join(date).join(format!("{id_seed}.wav"));

        let captured_focus = inject::focus::capture();
        let friendly = captured_focus
            .as_ref()
            .and_then(inject::focus::friendly_app_name)
            .unwrap_or_default();
        let _ = app.emit("wispr:active_app", friendly);

        let input_device = self
            .settings
            .lock()
            .input_device
            .clone()
            .filter(|s| !s.trim().is_empty());

        // The history row is the transaction anchor. If audio startup fails,
        // compensate it immediately and remove any partial WAV.
        let device_name = self.settings.lock().device_name.clone();
        let record_id = self
            .history
            .insert_new(&path, ClippyMode::from(session.mode), &device_name)
            .context("creating recording history row")?;

        if let Err(e) = self
            .audio
            .start(path.clone(), input_device, session.capture_generation)
            .await
            .context("starting audio capture")
        {
            let raw = format!("{e:#}");
            let _ = self.history.set_error(&record_id, &raw);
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        crate::audio::cues::play_start();

        Ok(InFlight {
            mode: session.mode,
            record_id,
            audio_path: path,
            captured_focus,
            force_clean: session.force_clean,
        })
    }

    fn capture_started(&self, app: &AppHandle, session_id: &str, result: Result<InFlight>) {
        let _transition = self.transitions.lock();
        let completion = {
            let mut state = self.state.lock();
            Self::apply_capture_completion_locked(&mut state, session_id, result)
        };

        if let Some(orphan) = completion.stale {
            let _ = self
                .history
                .set_error(&orphan.record_id, "stale capture startup completion");
            let audio = self.audio.clone();
            tauri::async_runtime::spawn(async move {
                let _ = audio.stop().await;
            });
        }
        self.prepare_action(app, completion.action.as_ref());
        self.publish_if_some(app, completion.snapshot);
        self.dispatch_action(app, completion.action);
    }

    fn apply_capture_completion_locked(
        state: &mut FlowState,
        session_id: &str,
        result: Result<InFlight>,
    ) -> CaptureCompletion {
        let runtime = std::mem::replace(&mut state.runtime, RuntimeState::Idle);
        match runtime {
            RuntimeState::Starting {
                session,
                stop_requested,
            } if session.id == session_id => match result {
                Ok(in_flight) if stop_requested => {
                    let record_id = in_flight.record_id.clone();
                    state.runtime = RuntimeState::Processing { session, record_id };
                    state.input.session_ended();
                    CaptureCompletion {
                        snapshot: Some(state.revise(FlowPhase::Stopping, None, None)),
                        action: Some(FlowAction::Stop {
                            session_id: session_id.to_owned(),
                            in_flight,
                        }),
                        stale: None,
                    }
                }
                Ok(in_flight) => {
                    state.runtime = RuntimeState::Recording {
                        session,
                        in_flight,
                        paused: false,
                        segments: 1,
                    };
                    CaptureCompletion {
                        snapshot: Some(state.revise(FlowPhase::Recording, None, None)),
                        action: None,
                        stale: None,
                    }
                }
                Err(e) => {
                    let raw = format!("{e:#}");
                    let friendly = user_friendly_error(&raw);
                    tracing::warn!(session_id, "capture startup failed: {raw}");
                    state.input.session_ended();
                    state.snapshot.mic = MicPhase::Unavailable;
                    CaptureCompletion {
                        snapshot: Some(state.revise(
                            FlowPhase::Failed,
                            None,
                            Some(FlowNotice {
                                code: "capture_start_failed".to_owned(),
                                severity: NoticeSeverity::Error,
                                summary: friendly,
                                detail_ref: Some(session_id.to_owned()),
                            }),
                        )),
                        action: Some(FlowAction::DisarmEscape),
                        stale: None,
                    }
                }
            },
            other => {
                state.runtime = other;
                CaptureCompletion {
                    snapshot: None,
                    action: None,
                    stale: result.ok(),
                }
            }
        }
    }

    fn pipeline_finished(
        &self,
        app: &AppHandle,
        session_id: &str,
        record_id: &str,
        outcome: Result<()>,
    ) {
        let _transition = self.transitions.lock();
        let snapshot = {
            let mut state = self.state.lock();
            let matches = matches!(
                &state.runtime,
                RuntimeState::Processing {
                    session,
                    record_id: active_record,
                } if session.id == session_id && active_record == record_id
            );
            if !matches {
                return;
            }

            state.runtime = RuntimeState::Idle;
            state.input.session_ended();
            state.snapshot.mic = MicPhase::Inactive;
            match outcome {
                Ok(()) => Some(state.revise(FlowPhase::Succeeded, None, None)),
                Err(e) => {
                    let raw = format!("{e:#}");
                    tracing::warn!(record_id, session_id, "pipeline failed: {raw}");
                    let _ = self.history.set_error(record_id, &raw);
                    let friendly = user_friendly_error(&raw);
                    Some(state.revise(
                        FlowPhase::Failed,
                        None,
                        Some(FlowNotice {
                            code: "pipeline_failed".to_owned(),
                            severity: NoticeSeverity::Error,
                            summary: friendly,
                            detail_ref: Some(record_id.to_owned()),
                        }),
                    ))
                }
            }
        };
        self.publish_if_some(app, snapshot);
    }

    pub fn handle_mic_ready(&self, app: &AppHandle, generation: u64, ready_ms: i64) {
        let _transition = self.transitions.lock();
        let snapshot = {
            let mut state = self.state.lock();
            Self::apply_mic_ready_locked(&mut state, generation, ready_ms)
        };
        self.publish_if_some(app, snapshot);
    }

    fn apply_mic_ready_locked(
        state: &mut FlowState,
        generation: u64,
        ready_ms: i64,
    ) -> Option<FlowSnapshot> {
        let updated = match &mut state.runtime {
            RuntimeState::Starting { session, .. }
            | RuntimeState::Recording { session, .. }
                if session.capture_generation == generation =>
            {
                session.mic = MicPhase::Live;
                session.mic_ready_ms = Some(ready_ms);
                true
            }
            _ => false,
        };
        if updated {
            state.snapshot.mic = MicPhase::Live;
            state.snapshot.mic_ready_ms = Some(ready_ms);
            let phase = state.snapshot.phase;
            let stage = state.snapshot.stage;
            Some(state.revise(phase, stage, None))
        } else {
            None
        }
    }

    fn report_pipeline_stage(
        &self,
        app: &AppHandle,
        session_id: &str,
        stage: FlowStage,
    ) {
        let _transition = self.transitions.lock();
        let snapshot = {
            let mut state = self.state.lock();
            let matches = matches!(
                &state.runtime,
                RuntimeState::Processing { session, .. } if session.id == session_id
            );
            if matches {
                Some(state.revise(FlowPhase::Processing, Some(stage), None))
            } else {
                None
            }
        };
        self.publish_if_some(app, snapshot);
    }

    /// Start the Settings mic test on `device` (None = system default).
    /// Returns the resolved device name. Metering only — no file, no history
    /// row; see `commands::start_mic_test` for why this exists.
    pub async fn start_mic_test(&self, device: Option<String>) -> Result<String> {
        self.audio
            .start_preview(device.filter(|s| !s.trim().is_empty()))
            .await
    }

    pub async fn stop_mic_test(&self) -> Result<()> {
        self.audio.stop_preview().await
    }

    /// Write the flight-recorder timings/event-log for a recording. Best-effort:
    /// a failure here is a log line, never a pipeline error (diagnostics must
    /// not break the thing they're diagnosing).
    fn persist_timeline(&self, record_id: &str, tl: &Timeline) {
        if let Err(e) = self.history.set_timings(
            record_id,
            tl.stt_ms,
            tl.cleanup_ms,
            Some(tl.total_ms()),
            &tl.json(),
        ) {
            tracing::warn!("set_timings failed (non-fatal): {e:#}");
        }
    }

    async fn do_pipeline(
        &self,
        app: &AppHandle,
        session_id: &str,
        in_flight: InFlight,
    ) -> Result<()> {
        let InFlight {
            mode,
            record_id,
            audio_path: _,
            captured_focus,
            force_clean,
        } = in_flight;

        // Flight recorder for this run — start the clock now (recording just
        // stopped), so `total_ms` measures true end-to-end turnaround.
        let mut tl = Timeline::new();

        self.report_pipeline_stage(app, session_id, FlowStage::Transcribing);

        let FinishedRecording {
            path,
            duration_ms,
            captured_ms,
            stream_errored,
            mic_ready_ms,
            device_name: capture_device,
            device_fallback,
        } = self.audio.stop().await?;
        crate::audio::cues::play_stop();
        self.history
            .set_duration(&record_id, duration_ms, captured_ms)?;

        // Capture-integrity check. `duration_ms` is the wall-clock timer;
        // `captured_ms` is how much audio actually reached the WAV. If the mic
        // dropped mid-recording they diverge — and the transcript WILL be
        // truncated, because the audio simply isn't there. We flag this loudly
        // (timeline + a user-facing warning) instead of silently pasting a
        // fragment and calling it a success. Retrying can't recover lost audio.
        let capture_gap = crate::audio::is_capture_gap(duration_ms, captured_ms, stream_errored);
        // Which mic this actually ran on. Recorded unconditionally so "why did
        // it use the laptop mic?" is answerable from the (i) inspector after
        // the fact, instead of being a guess.
        tl.mark(format!(
            "input device · {capture_device}{}",
            if device_fallback {
                " (saved device not found — fell back to system default)"
            } else {
                ""
            }
        ));
        if device_fallback {
            let _ = app.emit(
                "wispr:clippy_warning",
                format!(
                    "Your chosen mic wasn't available — recorded with {capture_device} instead. Turn the mic on (or re-pair it) before the next dictation."
                ),
            );
        }
        tl.mark(format!(
            "audio · {:.1}s recorded / {:.1}s captured{}",
            (duration_ms.max(0) as f64) / 1000.0,
            (captured_ms.max(0) as f64) / 1000.0,
            if stream_errored {
                " · mic stream ERROR"
            } else {
                ""
            }
        ));
        if capture_gap {
            let lost = ((duration_ms - captured_ms).max(0) as f64) / 1000.0;
            tl.mark(format!(
                "⚠ capture gap · ~{lost:.0}s of audio missing (mic dropped mid-recording)"
            ));
            tracing::warn!(
                record_id,
                duration_ms,
                captured_ms,
                stream_errored,
                "capture gap — transcript will be truncated"
            );
        }

        // Mic wake-up (head-gap) telemetry. `mic_ready_ms` is key-down →
        // first audio callback: anything the user said in that window never
        // reached the WAV, and the wall-clock timer can't see it either
        // (it also starts late). Emitted on EVERY recording so the
        // onboarding demo doubles as a mic health-check; the floater warning
        // fires once per run for pathological wake-ups (typically Windows
        // "audio enhancements" / exclusive-mode arbitration on the mic).
        tl.mark(format!(
            "mic wake-up · {:.2}s",
            (mic_ready_ms.max(0) as f64) / 1000.0
        ));
        #[derive(Clone, serde::Serialize)]
        struct MicDiag {
            mic_ready_ms: i64,
            duration_ms: i64,
            captured_ms: i64,
            stream_errored: bool,
        }
        let _ = app.emit(
            "wispr:mic_diag",
            MicDiag { mic_ready_ms, duration_ms, captured_ms, stream_errored },
        );
        if mic_ready_ms > SLOW_MIC_MS
            && !SLOW_MIC_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            // Two different mechanisms, two different fixes, and the wrong
            // advice wastes the user's time. A wired/built-in mic that is slow
            // is almost always Windows audio enhancements or exclusive-mode
            // arbitration. A Bluetooth mic that is slow is the headset profile
            // link coming up — and on a DJI transmitter specifically, the
            // dominant term is it negotiating ITSELF out of noise-cancellation
            // mode, which takes ~7-8s and is fixed by leaving NC off.
            let _ = app.emit(
                "wispr:clippy_warning",
                slow_mic_message(mic_ready_ms, &capture_device),
            );
        }

        // Trim trailing silence before sending to Whisper — prevents
        // hallucinations like "thank you" / "gracias" on silent tails.
        if let Err(e) = crate::audio::trim_trailing_silence(&path, 500, 300) {
            tracing::warn!("silence trimming failed (non-fatal): {e:#}");
        }

        if duration_ms < MIN_DURATION_MS {
            tracing::info!(record_id, duration_ms, "discarding too-short recording");
            self.history.set_error(&record_id, "recording too short")?;
            let _ = std::fs::remove_file(&path);
            return Err(anyhow!("recording too short"));
        }

        self.history
            .update_status(&record_id, Status::Transcribing)?;

        // Provider-specific key lookup happens in build_stt_provider(); the
        // chain adds the fallback engines that have a saved key.
        let stt_settings = self.settings();
        let engines = build_stt_chain(&stt_settings)?;
        let stt_name = engines[0].stt.name();
        // Tell the floater which service is doing the transcription so its
        // bubble can read "transcribing · Groq" — and so a stall is clearly
        // attributable rather than a mystery spinner.
        let _ = app.emit("wispr:stt_provider", stt_name);

        // Optional mic noise reduction (laptop fan hum/whir). Processes the
        // recording into a SIDE file that only the STT request sees — the raw
        // WAV in history stays untouched, so playback and re-diagnosis always
        // have the original. Runs on a blocking thread (pure CPU, ~130-600x
        // realtime). Fail-open: any error falls back to the raw audio, because
        // denoising must never cost the user a dictation. The guard deletes
        // the side file on every exit path (success, STT error, timeout).
        let nr = crate::audio::denoise::NoiseReduction::parse(&stt_settings.noise_reduction);
        let (stt_input, _denoise_guard) = if nr != crate::audio::denoise::NoiseReduction::Off {
            self.report_pipeline_stage(app, session_id, FlowStage::Denoising);
            let src = path.clone();
            let result =
                tokio::task::spawn_blocking(move || {
                    crate::audio::denoise::denoise_to_side_file(&src, nr)
                })
                .await
                .map_err(anyhow::Error::new)
                .and_then(|r| r);
            self.report_pipeline_stage(app, session_id, FlowStage::Transcribing);
            match result {
                Ok(out) => {
                    tl.mark(format!(
                        "noise reduction ({}) · {}ms",
                        stt_settings.noise_reduction, out.elapsed_ms
                    ));
                    let guard = TempFileGuard(out.path.clone());
                    (out.path, Some(guard))
                }
                Err(e) => {
                    tl.mark("noise reduction FAILED · using raw audio".to_string());
                    tracing::warn!("denoise failed (non-fatal, using raw audio): {e:#}");
                    (path.clone(), None)
                }
            }
        } else {
            (path.clone(), None)
        };

        // Level check + quiet-audio rescue. This is cheap (one pass over a
        // short WAV) and it addresses a failure mode that is otherwise
        // invisible: audio around -46 dBFS transcribes to a plausible-looking
        // transcript with whole phrases silently deleted — no error, nothing in
        // the UI, the user can't tell. Measured on a real external-mic clip.
        // Boosting a copy to -3 dBFS peak recovered the dropped speech with
        // zero clipped samples.
        //
        // Fail-open throughout: a measurement problem falls back to the audio
        // we already had. The recording on disk is never modified.
        let (stt_input, _gain_guard, level_stats) = if stt_settings.auto_gain {
            let src = stt_input.clone();
            match tokio::task::spawn_blocking(move || crate::audio::level::analyze_and_rescue(&src))
                .await
                .map_err(anyhow::Error::new)
                .and_then(|r| r)
            {
                Ok(outcome) => {
                    tl.mark(format!(
                        "level · {:.1} dBFS RMS / {:.1} dBFS peak",
                        outcome.stats.rms_dbfs, outcome.stats.peak_dbfs
                    ));
                    match outcome.normalized {
                        Some(boosted) => {
                            tl.mark(format!(
                                "quiet audio · boosted {:.1} dB before transcription",
                                outcome.gain_db
                            ));
                            let guard = TempFileGuard(boosted.clone());
                            (boosted, Some(guard), Some((outcome.stats, outcome.gain_db)))
                        }
                        None => (stt_input, None, Some((outcome.stats, outcome.gain_db))),
                    }
                }
                Err(e) => {
                    tracing::warn!("level analysis failed (non-fatal): {e:#}");
                    (stt_input, None, None)
                }
            }
        } else {
            // Auto-gain off: still measure, so the flight recorder can explain
            // a bad transcript even when the user opted out of the fix.
            let src = stt_input.clone();
            let measured = tokio::task::spawn_blocking(move || {
                crate::audio::wavio::read_mono_f32(&src)
                    .map(|d| crate::audio::level::measure_samples(&d.samples))
            })
            .await
            .ok()
            .and_then(|r| r.ok());
            if let Some(stats) = measured {
                tl.mark(format!(
                    "level · {:.1} dBFS RMS / {:.1} dBFS peak (auto-gain off)",
                    stats.rms_dbfs, stats.peak_dbfs
                ));
            }
            (stt_input, None, measured.map(|s| (s, 0.0f32)))
        };

        // Warn only when the audio the provider ACTUALLY RECEIVES is still too
        // quiet — i.e. after the rescue boost, not before it.
        //
        // Warning on the raw measurement was a real defect. A mic that idles
        // near -38 dBFS RMS sits right on the -40 warn line, so about every
        // other dictation raised a red terminal-error bubble even though the
        // audio had already been boosted to a healthy -3 dBFS peak and
        // transcribed perfectly. A warning that fires on a problem the app just
        // fixed is noise, and it buries the case that genuinely matters: a
        // boost clamped by MAX_GAIN_DB that left the recording quiet anyway.
        if let Some((stats, gain_db)) = level_stats {
            let delivered = stats.with_gain(gain_db);
            if delivered.is_quiet() {
                tl.mark(format!(
                    "quiet WARNING · {:.1} dBFS RMS reaching speech-to-text",
                    delivered.rms_dbfs
                ));
                let _ = app.emit(
                    "wispr:clippy_warning",
                    crate::audio::level::quiet_warning(&stats, gain_db),
                );
            }
        }

        // Shrink the upload to 16 kHz mono — the rate every STT provider
        // resamples to server-side anyway, so the transcript is unaffected.
        // On 48 kHz mics (every Mac) this cuts the upload 3x and keeps long
        // dictations under the 20 MB chunk threshold (chunks upload
        // sequentially, each paying its own round-trip — the measured cause
        // of "the Mac takes 15-50 s where other machines take 2"). Side file
        // only: history keeps the full-rate original. Fail-open like the
        // denoise and gain stages above.
        let (stt_input, _shrink_guard) = {
            let src = stt_input.clone();
            match tokio::task::spawn_blocking(move || {
                crate::audio::wavio::shrink_for_stt(&src)
            })
            .await
            .map_err(anyhow::Error::new)
            .and_then(|r| r)
            {
                Ok(Some(small)) => {
                    let guard = TempFileGuard(small.clone());
                    (small, Some(guard))
                }
                Ok(None) => (stt_input, None),
                Err(e) => {
                    tracing::warn!("stt downsample failed (non-fatal, sending original): {e:#}");
                    (stt_input, None)
                }
            }
        };

        let wav_size = tokio::fs::metadata(&stt_input)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        tracing::info!(
            record_id,
            wav_bytes = wav_size,
            provider = stt_name,
            "sending WAV to speech-to-text provider"
        );

        tl.mark(format!(
            "STT request → {} ({}){}",
            pretty_provider(stt_name),
            engines[0].model,
            fallback_note(&engines)
        ));

        // Each engine attempt has its own deadline (`chain_attempt_timeout`)
        // so a stalled engine hands over to the next one, and the whole run
        // is capped too: something wedged surfaces as an error instead of a
        // floater that spins forever.
        //
        // The STT wall-time is the single most useful debugging number, so we
        // measure it explicitly and record it on the timeline for EVERY outcome
        // before propagating.
        let stt_t0 = std::time::Instant::now();
        // Live dictation never diarizes — it's one person talking into their
        // own mic, and the surcharge/latency would buy nothing. Diarization is
        // an upload-path option (see `run_upload_pipeline`).
        let stt_opts = crate::stt::SttOptions {
            language: stt_settings.language_hint.clone(),
            diarize: false,
        };
        // Tell the floater about every engine change while it happens: "Groq
        // Whisper Large v3 failed (hourly audio limit). Trying … Turbo…".
        // An engine skipped because it is still at a known limit changes the
        // floater's label without a notice: saying it on every dictation for
        // the next few minutes would be noise. The card shows "via …".
        let app_for_events = app.clone();
        let notify = move |e: &ChainEvent| {
            if let Some(provider) = e.next_provider() {
                let _ = app_for_events.emit("wispr:stt_provider", provider);
            }
            if matches!(e, ChainEvent::Fallback { .. }) {
                let _ = app_for_events.emit("wispr:clippy_message", e.message());
            }
        };
        let stt_result = self
            .run_stt_chain(
                &engines,
                &stt_input,
                &stt_opts,
                &mut tl,
                None,
                Some((app, record_id.as_str())),
                &notify,
            )
            .await;
        let stt_elapsed = stt_t0.elapsed().as_millis() as i64;
        tl.stt_ms = Some(stt_elapsed);

        let outcome = match stt_result {
            Err(e) => {
                tl.mark(format!(
                    "STT FAILED after {stt_elapsed}ms · {}",
                    e.lines().next().unwrap_or("error")
                ));
                self.persist_timeline(&record_id, &tl);
                return Err(anyhow!("{e}")).with_context(|| {
                    format!(
                        "{provider} transcription request",
                        provider = pretty_provider(stt_name)
                    )
                });
            }
            Ok(o) => o,
        };
        if outcome.fell_back() && outcome.live_failures > 0 {
            let _ = app.emit(
                "wispr:clippy_message",
                format!("Transcribed with {}", outcome.summary()),
            );
        }
        let stt_name = outcome.provider().to_string();
        let transcript = outcome.transcript;
        // Provider-reported processed duration is the third leg of the
        // triangulation: if the WAV held 180s but the provider only processed
        // 32s, the truncation happened in upload/transport rather than
        // capture. Usage was recorded per part inside `run_stt_chain`.
        let processed = transcript
            .duration_seconds
            .map(|d| format!(" · provider processed {d:.1}s"))
            .unwrap_or_default();
        tl.mark(format!(
            "STT ok · {stt_elapsed}ms · {} chars{processed}",
            transcript.text.chars().count()
        ));

        tracing::info!(
            record_id,
            chars = transcript.text.chars().count(),
            language = ?transcript.language,
            duration_secs = ?transcript.duration_seconds,
            stt_ms = stt_elapsed,
            provider = %stt_name,
            "speech-to-text response"
        );

        self.history
            .set_transcript(&record_id, &transcript.text, &stt_name)?;

        let clippy_settings = self.settings();
        let needs_clippy = match mode {
            // Light: cleanup either when the persistent toggle is on OR
            // when the user hit Shift+F8 (force_clean) for this single press.
            Mode::Light => clippy_settings.auto_clean_in_light || force_clean,
            Mode::Advanced => clippy_settings.auto_clean_in_advanced,
            Mode::Drafting => clippy_settings.auto_clean_in_drafting,
        };
        if force_clean {
            tracing::info!(
                record_id,
                "force-clean override active (Shift+F8 invocation)"
            );
        }

        let final_text = if needs_clippy {
            self.report_pipeline_stage(app, session_id, FlowStage::Cleaning);
            self.history.update_status(&record_id, Status::Cleaning)?;

            // Simplified: ONE LLM provider + model for all three modes.
            // The mode only changes which system prompt is sent (Light /
            // Advanced / Drafting) — not which model is called.
            let provider_id = clippy_settings.llm_provider.clone();
            let model = clippy_settings.llm_model.clone();
            let _ = mode; // mode is used downstream in clippy::clean for prompt selection

            let llm: Box<dyn LlmProvider> = build_llm_provider(&provider_id, model.clone())?;
            // Surface which LLM is doing cleanup so the floater reads
            // "polishing · Gemini" / "polishing · Groq". This is the single
            // most-requested bit of visibility: when cleanup is slow or fails,
            // the user wants to know whether it's the Groq or the Gemini call.
            let _ = app.emit("wispr:llm_provider", llm.name());
            let custom = custom_prompt_for(&clippy_settings, mode);
            // App-context hint: ONLY for Drafting (the mode that's allowed to
            // reshape register/structure). When the user opts out via the
            // adapt_to_app setting we skip the lookup entirely.
            let app_hint = if matches!(mode, Mode::Drafting) && clippy_settings.adapt_to_app {
                let kind = captured_focus
                    .as_ref()
                    .map(inject::focus::classify_app)
                    .unwrap_or(inject::focus::AppKind::Default);
                if kind != inject::focus::AppKind::Default {
                    tracing::info!(?kind, "app-context hint active for drafting");
                }
                inject::focus::context_hint(kind)
            } else {
                None
            };
            tl.mark(format!("cleanup request → {} ({})", llm.name(), model));
            let clean_t0 = std::time::Instant::now();
            let cleaned = clippy::clean(
                &transcript.text,
                ClippyMode::from(mode),
                custom.as_deref(),
                app_hint,
                llm.as_ref(),
            )
            .await;
            let clean_elapsed = clean_t0.elapsed().as_millis() as i64;
            tl.cleanup_ms = Some(clean_elapsed);
            if cleaned.used_clippy {
                tl.mark(format!("cleanup ok · {clean_elapsed}ms"));
            } else {
                tl.mark(format!(
                    "cleanup skipped · {clean_elapsed}ms · {}",
                    cleaned.note.as_deref().unwrap_or("no LLM output")
                ));
            }
            self.usage
                .record_llm(llm.name(), &model, cleaned.usage.as_ref());
            // Cleanup couldn't run (timeout, auth, rate limit, upstream) but
            // we still have the raw transcript to paste. Previously this was
            // SILENT — the user just saw a slow result and never knew the LLM
            // step failed. Now we tell them, attributed to the provider, as a
            // non-fatal floater notice (the pipeline continues + pastes raw).
            // `light_length_drift` is excluded: that's an intentional safety
            // fallback, not a failure.
            if !cleaned.used_clippy {
                if let Some(note) = cleaned.note {
                    if note != "light_length_drift" {
                        let _ = app.emit(
                            "wispr:clippy_warning",
                            cleanup_failure_message(note, llm.name()),
                        );
                    }
                }
            }
            // Drafting mode (F9) writes to `drafted_text`; everything else
            // (Light cleanup, Advanced cleanup) writes to `cleaned_text`.
            // This lets the history UI show both versions independently.
            let alt = if matches!(mode, Mode::Drafting) {
                AltKind::Drafted
            } else {
                AltKind::Cleaned
            };
            self.history.set_alt(
                &record_id,
                alt,
                &cleaned.text,
                Some(llm.name()),
                cleaned.used_clippy,
                cleaned.note,
            )?;
            cleaned.text
        } else {
            transcript.text.clone()
        };

        // Tally the lifetime daily-stats rollup once per recording, right after
        // the final text exists and before delivery (so it's counted whether we
        // paste or fall back to silent clipboard). Keyed by LOCAL calendar day
        // so "per day" lines up with the user's wall calendar, not UTC. Failure
        // here is non-fatal — stats are a nicety, never block the paste.
        {
            let words = final_text.split_whitespace().count() as i64;
            let date = chrono::Local::now().format("%Y-%m-%d").to_string();
            if let Err(e) =
                self.history
                    .record_session(&date, words, duration_ms, ClippyMode::from(mode))
            {
                tracing::warn!("daily-stats record_session failed (non-fatal): {e:#}");
            }
        }

        // Auto-title (parallel track): name the recording with a one-line LLM
        // descriptor so the history card headers read like a table of contents.
        // Fire-and-forget on a light Groq model — never blocks the paste,
        // failures are a log line, not a user-visible error.
        // Read the whole title config under one lock — the spawned task
        // outlives this scope and must not hold the settings mutex.
        let title_cfg = {
            let s = self.settings.lock();
            s.auto_title
                .then(|| (s.title_provider.clone(), s.title_model.clone()))
        };
        if let Some((title_provider, title_model)) = title_cfg {
            spawn_title(
                self.history.clone(),
                app.clone(),
                record_id.clone(),
                final_text.clone(),
                title_provider,
                title_model,
            );
        }

        self.report_pipeline_stage(app, session_id, FlowStage::Injecting);
        self.history.update_status(&record_id, Status::Injecting)?;

        // Decision tree:
        //   (a) Foreground HWND + focused control unchanged → SKIP restore.
        //       This is the "user stayed put" case (Teams compose, normal
        //       same-window dictation). Touching focus here actively hurts
        //       in Electron apps: SetForegroundWindow on an already-foreground
        //       window fires WM_ACTIVATE, which Electron uses to re-seat
        //       focus on its preferred element — usually NOT the user's
        //       compose box.
        //   (b) Same process but focus drifted (focused_ctrl changed, OR
        //       foreground HWND changed within same pid) → restore.
        //       This is the F10/Outlook ribbon-keytip case.
        //   (c) Different process AND pull_back_on_navigation == true →
        //       user opted in to focus-stealing; restore + inject.
        //   (d) Different process AND pull_back_on_navigation == false →
        //       respect the new app. Silent clipboard delivery + Clippy
        //       bubble. No focus theft.
        //   (e) Foreground unreadable (pid 0 after retries) → NOT (d). We have
        //       no reading, not a reading of "somewhere else"; restore the
        //       captured window and paste normally.
        let inj_settings = self.settings();
        let (current_fg, current_ctrl, current_pid) =
            inject::focus::current_foreground_state_settled();
        let cap_ref = captured_focus.as_ref();
        // A pid of 0 means the OS wouldn't tell us who is in front, even after
        // retries — not that the user moved. Case (d) below MUST NOT fire on
        // an unknown reading: doing so silently downgrades a normal paste to
        // "Copied to clipboard" while the caret is still sitting in the box
        // the user dictated into.
        let foreground_unknown = current_pid == 0;
        let same_fg = cap_ref
            .map(|c| c.foreground_hwnd() == current_fg && current_fg != 0)
            .unwrap_or(false);
        let same_ctrl = cap_ref
            .map(|c| c.focused_ctrl() == current_ctrl)
            .unwrap_or(false);
        let same_process = cap_ref
            .map(|c| c.pid() == current_pid && current_pid != 0)
            .unwrap_or(false);
        let nothing_changed = same_fg && same_ctrl;
        // On an unknown reading, restore. If `GetForegroundWindow` really did
        // return NULL then NO window owns focus at this instant, and SendInput
        // would type into the void — putting the captured window back is both
        // the safest guess and the user's stated intent.
        let should_restore_focus = !nothing_changed
            && (same_process || foreground_unknown || inj_settings.pull_back_on_navigation);

        if foreground_unknown {
            // Rare, and previously invisible — it presented to the user as a
            // random "Copied to clipboard" instead of a paste. Record it so
            // the per-recording timeline shows which path was taken.
            tl.mark("foreground unreadable · restoring captured window and pasting");
            tracing::warn!(
                captured_pid = cap_ref.map(|c| c.pid()).unwrap_or(0),
                "foreground window unreadable after retries; treating as 'user stayed put'"
            );
        }

        if let (Some(cap), true) = (cap_ref, should_restore_focus) {
            if let Err(e) = inject::focus::restore(cap) {
                tracing::warn!("focus restore failed (non-fatal): {e:#}");
            }
        } else if nothing_changed && cap_ref.is_some() {
            tracing::debug!("focus restore skipped: foreground + focused control unchanged");
        }

        if !same_process
            && !foreground_unknown
            && !inj_settings.pull_back_on_navigation
            && captured_focus.is_some()
        {
            // Cross-process silent delivery. Don't paste anywhere — that
            // would either pollute the wrong app (Chrome address bar, etc.)
            // or fight the user's current task. Just leave it on clipboard
            // and tell Clippy to show a "copied" bubble.
            tracing::info!(
                captured_pid = captured_focus.as_ref().map(|c| c.pid()).unwrap_or(0),
                current_pid,
                chars = final_text.chars().count(),
                "silent clipboard delivery (user navigated away)"
            );
            match inject::clipboard::set_only(&final_text) {
                Ok(()) => {
                    tl.mark("delivered · clipboard (navigated away)");
                    let _ = app.emit("wispr:clippy_message", "Copied to clipboard");
                    self.history.update_status(&record_id, Status::Done)?;
                    crate::sync::engine::notify_recording_done(app);
                }
                Err(e) => {
                    tl.mark(format!("clipboard delivery FAILED · {e}"));
                    tracing::warn!("silent clipboard set failed: {e:#}");
                    self.history
                        .set_error(&record_id, &format!("clipboard: {e}"))?;
                    self.persist_timeline(&record_id, &tl);
                    return Err(anyhow!("clipboard delivery failed: {e}"));
                }
            }
        } else {
            match inject::inject(&final_text, inj_settings.keep_in_clipboard) {
                Ok(channel) => {
                    tl.mark(format!("delivered · {channel:?}"));
                    tracing::info!(
                        ?channel,
                        chars = final_text.chars().count(),
                        keep_in_clipboard = inj_settings.keep_in_clipboard,
                        "injected"
                    );
                    // Delivered, but not where the user was looking. Say so —
                    // this used to be indistinguishable from a normal paste,
                    // which is how "it transcribed and then nothing happened"
                    // came to look like a transcription bug.
                    if matches!(channel, inject::Channel::ClipboardNoPaste) {
                        let _ = app.emit(
                            "wispr:clippy_warning",
                            "Your text is on the clipboard — press ⌘V to paste it. Auto-paste needs Accessibility permission, which macOS drops on every update. Settings → About → Repair permission fixes it.",
                        );
                    }
                    self.history.update_status(&record_id, Status::Done)?;
                    crate::sync::engine::notify_recording_done(app);
                }
                Err(e) => {
                    tl.mark(format!("injection FAILED · {e}"));
                    tracing::warn!("injection failed: {e:#}");
                    self.history
                        .set_error(&record_id, &format!("injection: {e}"))?;
                    self.persist_timeline(&record_id, &tl);
                    return Err(anyhow!("injection failed: {e}"));
                }
            }
        }

        // If the mic dropped mid-recording, tell the user plainly. They got a
        // (partial) transcript, so this is a warning, not a hard error — but
        // they deserve to know the result is cut short and that a retry can't
        // fix it (the audio was never captured).
        if capture_gap {
            let recorded = (duration_ms.max(0) as f64) / 1000.0;
            let got = (captured_ms.max(0) as f64) / 1000.0;
            let _ = app.emit(
                "wispr:clippy_warning",
                format!(
                    "Mic dropped mid-recording — only ~{got:.0}s of ~{recorded:.0}s reached the file, so this transcript is incomplete. The missing audio was never captured, so retrying can't recover it."
                ),
            );
        }

        // Flight recorder: persist the full timeline + stage durations now that
        // delivery is done. This is the success path; error returns above have
        // already persisted their partial timeline.
        self.persist_timeline(&record_id, &tl);

        // wrapper emits idle
        Ok(())
    }

    /// Validate an uploaded file and copy it into the dated audio store, so
    /// playback, the (i) inspector and retention GC treat it like a
    /// recording. Shared by voice-note and conversation uploads.
    async fn ingest_upload(&self, src_path: &str) -> Result<PathBuf> {
        let src = PathBuf::from(src_path);
        if !src.is_file() {
            return Err(anyhow!("file not found: {src_path}"));
        }
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .unwrap_or_default();
        if !crate::stt::is_supported_audio_ext(&ext) {
            return Err(anyhow!(
                "unsupported audio format '.{ext}' — use wav, mp3, m4a, aac, ogg, opus, flac, or webm"
            ));
        }

        // Copy into audio_dir/YYYY-MM-DD/{uuid}.{ext}, preserving the original
        // extension so the STT providers (which sniff by container/filename)
        // and the <audio> playback both get the right format.
        let date = Utc::now().format("%Y-%m-%d").to_string();
        let id_seed = uuid::Uuid::new_v4().to_string();
        let dir = self.audio_dir.join(&date);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {dir:?}"))?;
        let dest = dir.join(format!("{id_seed}.{ext}"));
        std::fs::copy(&src, &dest).with_context(|| format!("copying upload to {dest:?}"))?;

        // Normalise exotic WAVs to 16 kHz mono 16-bit PCM at ingest.
        //
        // This is the hard blocker for meeting capture. External field
        // recorders (DJI, Zoom, Tascam) write 24-bit by default — 144 KB/s at
        // 48 kHz mono, so any recording past ~2.3 minutes crossed the 20 MB
        // chunk threshold and then failed outright, because the chunker read
        // samples as i16. An hour-long meeting is ~520 MB and never had a
        // chance. Transcoding here fixes the failure AND shrinks the upload
        // about 9x at no cost to the transcript (every provider resamples to
        // 16 kHz internally anyway).
        //
        // Best-effort: a file we can't decode is left exactly as it was and
        // handed to the provider, which may well cope with it server-side.
        if ext == "wav" {
            let dest_for_convert = dest.clone();
            match tokio::task::spawn_blocking(move || {
                crate::audio::wavio::canonicalize_in_place(&dest_for_convert)
            })
            .await
            {
                Ok(Ok(true)) => tracing::info!(?dest, "upload transcoded for transcription"),
                Ok(Ok(false)) => {}
                Ok(Err(e)) => tracing::warn!("upload transcode skipped (non-fatal): {e:#}"),
                Err(e) => tracing::warn!("upload transcode task failed (non-fatal): {e}"),
            }
        }
        Ok(dest)
    }

    /// Transcribe a user-supplied audio file (drag-and-drop or file picker)
    /// instead of a live mic recording. The file is copied into the same dated
    /// audio store the recorder uses — so playback, the (i) inspector, and the
    /// retention GC treat it identically — then run through STT and the optional
    /// cleanup/draft passes. It lands in History flagged `source = upload` (the
    /// "Uploaded" badge) and is NOT injected anywhere: an upload isn't aimed at
    /// a text field, it's just a new history entry.
    ///
    /// `stt_provider`/`stt_model`/`llm_provider`/`llm_model` are per-batch
    /// overrides from the upload dialog; `None` means "use the current global
    /// setting". `do_cleanup` and `do_draft` each add the corresponding version
    /// column, exactly like the Cleaned/Drafted tabs on a dictation.
    ///
    /// Returns the new recording id.
    #[allow(clippy::too_many_arguments)]
    pub async fn transcribe_file(
        &self,
        app: &AppHandle,
        src_path: &str,
        stt_provider: Option<String>,
        stt_model: Option<String>,
        llm_provider: Option<String>,
        llm_model: Option<String>,
        draft_llm_provider: Option<String>,
        draft_llm_model: Option<String>,
        do_cleanup: bool,
        do_draft: bool,
        do_diarize: bool,
        do_meeting_notes: bool,
    ) -> Result<String> {
        let dest = self.ingest_upload(src_path).await?;

        let device_name = self.settings.lock().device_name.clone();
        let record_id = self
            .history
            .insert_upload(&dest, ClippyMode::Light, &device_name)?;
        if do_diarize || do_meeting_notes {
            self.history
                .set_meeting_metadata(&record_id, true, do_diarize, None)?;
        }
        // Show the pending row immediately; the pipeline fills it in.
        let _ = app.emit("wispr:history_changed", ());

        let outcome = self
            .run_upload_pipeline(
                app,
                &record_id,
                &dest,
                stt_provider,
                stt_model,
                llm_provider,
                llm_model,
                draft_llm_provider,
                draft_llm_model,
                do_cleanup,
                do_draft,
                do_diarize,
                do_meeting_notes,
            )
            .await;

        if let Err(e) = &outcome {
            let raw = format!("{e:#}");
            tracing::warn!(record_id = %record_id, "upload pipeline failed: {raw}");
            let _ = self.history.set_error(&record_id, &raw);
            let _ = app.emit(
                "wispr:flow_error",
                user_friendly_error(&raw),
            );
        }
        let _ = app.emit("wispr:history_changed", ());
        outcome.map(|_| record_id)
    }

    /// The STT (+ optional cleanup/draft) body for an uploaded file. Separate
    /// from `do_pipeline` because uploads skip everything mic-specific: no
    /// capture-gap / mic-wake-up telemetry, no silence trimming, no focus
    /// capture or injection.
    #[allow(clippy::too_many_arguments)]
    async fn run_upload_pipeline(
        &self,
        app: &AppHandle,
        record_id: &str,
        audio_path: &std::path::Path,
        stt_provider: Option<String>,
        stt_model: Option<String>,
        llm_provider: Option<String>,
        llm_model: Option<String>,
        draft_llm_provider: Option<String>,
        draft_llm_model: Option<String>,
        do_cleanup: bool,
        do_draft: bool,
        do_diarize: bool,
        do_meeting_notes: bool,
    ) -> Result<()> {
        let mut tl = Timeline::new();
        let base_settings = self.settings();

        let file_bytes = std::fs::metadata(audio_path).map(|m| m.len()).unwrap_or(0);

        // STT provider — clone settings and apply the per-batch override so we
        // reuse the exact key-lookup + model-validation logic in build_stt_provider.
        let mut stt_settings = base_settings.clone();
        if let Some(p) = &stt_provider {
            stt_settings.stt_provider = p.clone();
        }
        if let Some(m) = &stt_model {
            stt_settings.stt_model = m.clone();
        }
        let (resolved_provider, resolved_model) = resolve_stt(&stt_settings);

        // Diarization is only honoured on providers that actually have a
        // speaker model. The dialog greys the option out for Groq/OpenAI, but
        // enforce it here too — a per-batch provider override could otherwise
        // route a diarize request to Whisper, which would return an unlabelled
        // wall of text with no indication anything was dropped.
        let diarize = do_diarize
            && crate::stt::provider_supports_diarization(resolved_provider, &resolved_model);
        if do_diarize && !diarize {
            tl.mark(format!(
                "diarization skipped · {} has no speaker model",
                pretty_provider(resolved_provider)
            ));
        }

        // Live stage feed for the Upload dialog. Without it the dialog can
        // only say "Working…" for the whole multi-minute pipeline; with it
        // the user sees transcribe → clean → draft → notes progress.
        let stage = |s: &str| {
            let _ = app.emit(
                "wispr:job_stage",
                serde_json::json!({ "id": record_id, "stage": s }),
            );
        };
        stage(if diarize { "Transcribing + labelling speakers…" } else { "Transcribing…" });

        let stt_t0 = std::time::Instant::now();
        let stt_opts = crate::stt::SttOptions {
            language: stt_settings.language_hint.clone(),
            diarize,
        };

        // Speaker labels need the whole file in one request (labels must mean
        // the same people throughout), so a diarized upload goes to its one
        // engine. Everything else runs through the fallback chain, which also
        // splits long files for Whisper.
        let (transcript, stt_name, stt_model_used) = if diarize {
            let stt = build_stt_provider(&stt_settings)?;
            let stt_name = stt.name();
            tl.mark(format!(
                "upload STT → {} ({}) · diarized",
                pretty_provider(stt_name),
                resolved_model
            ));
            // Uploaded files can be long, so give STT a wider ceiling than
            // live dictation: at least 180s, and never shorter than the
            // provider's own size-scaled request deadline (plus headroom).
            let upload_cap = upload_stt_deadline(file_bytes);
            let cap_secs = upload_cap.as_secs();
            let stt_result = tokio::time::timeout(upload_cap, stt.transcribe(audio_path, &stt_opts)).await;
            let stt_elapsed = stt_t0.elapsed().as_millis() as i64;
            tl.stt_ms = Some(stt_elapsed);
            let t = match stt_result {
                Err(_) => {
                    tl.mark(format!("STT TIMED OUT after {stt_elapsed}ms ({cap_secs}s cap)"));
                    self.persist_timeline(record_id, &tl);
                    return Err(anyhow!(
                        "Transcription timed out after {cap_secs}s — try a shorter file"
                    ));
                }
                Ok(Err(e)) => {
                    tl.mark(format!(
                        "STT FAILED after {stt_elapsed}ms · {}",
                        e.to_string().lines().next().unwrap_or("error")
                    ));
                    self.persist_timeline(record_id, &tl);
                    return Err(anyhow::Error::new(e)).with_context(|| {
                        format!("{} transcription request", pretty_provider(stt_name))
                    });
                }
                Ok(Ok(t)) => t,
            };
            let secs = t.duration_seconds.unwrap_or(0.0);
            self.usage.record_stt(stt_name, &resolved_model, secs);
            (t, stt_name.to_string(), resolved_model.clone())
        } else {
            let engines = build_stt_chain(&stt_settings)?;
            tl.mark(format!(
                "upload STT → {} ({}){}",
                pretty_provider(&engines[0].provider),
                engines[0].model,
                fallback_note(&engines)
            ));
            let notify = |e: &ChainEvent| stage(&e.message());
            let result = self
                .run_stt_chain(
                    &engines,
                    audio_path,
                    &stt_opts,
                    &mut tl,
                    None,
                    Some((app, record_id)),
                    &notify,
                )
                .await;
            let stt_elapsed = stt_t0.elapsed().as_millis() as i64;
            tl.stt_ms = Some(stt_elapsed);
            match result {
                Err(e) => {
                    tl.mark(format!(
                        "STT FAILED after {stt_elapsed}ms · {}",
                        e.lines().next().unwrap_or("error")
                    ));
                    self.persist_timeline(record_id, &tl);
                    return Err(anyhow!("{e}")).with_context(|| {
                        format!("{} transcription request", pretty_provider(&engines[0].provider))
                    });
                }
                Ok(o) => {
                    if o.fell_back() {
                        let _ = app.emit(
                            "wispr:clippy_message",
                            format!("Transcribed with {}", o.summary()),
                        );
                    }
                    let provider = o.provider().to_string();
                    let model = o.model().to_string();
                    (o.transcript, provider, model)
                }
            }
        };
        let stt_elapsed = stt_t0.elapsed().as_millis() as i64;
        let speakers = transcript
            .speakers
            .as_ref()
            .map(|turns| {
                let distinct = turns
                    .iter()
                    .map(|x| x.speaker.as_str())
                    .collect::<std::collections::BTreeSet<_>>()
                    .len();
                format!(" · {distinct} speakers, {} turns", turns.len())
            })
            .unwrap_or_default();
        tl.mark(format!(
            "STT ok · {stt_elapsed}ms · {} chars{speakers}",
            transcript.text.chars().count()
        ));

        // Diarization was asked for and the provider ran, but the audio had no
        // detectable speaker split (one person, or speakers too similar). The
        // transcript is still fine — say so rather than leaving the user to
        // wonder why there are no labels.
        if diarize && transcript.speakers.is_none() {
            let _ = app.emit(
                "wispr:clippy_message",
                "Transcribed, but no separate speakers were detected in this recording.",
            );
        }

        // We didn't record the file, so its length comes from the provider's
        // reported audio duration (Groq/Deepgram return it). captured == duration
        // for an upload — there's no mic to drop.
        let dur_ms = transcript
            .duration_seconds
            .map(|d| (d * 1000.0) as i64)
            .unwrap_or(0);
        self.history.set_duration(record_id, dur_ms, dur_ms)?;
        self.history
            .set_transcript(record_id, &transcript.text, &stt_name)?;
        let turns_json = transcript.speakers.as_ref().map(|turns| {
            let mut doc = crate::conversation::TurnsDoc::default();
            doc.apply_speakers(Ok((
                turns.clone(),
                crate::conversation::EngineInfo {
                    provider: stt_name.clone(),
                    model: stt_model_used.clone(),
                },
            )));
            doc.to_json()
        });
        if do_diarize || do_meeting_notes {
            self.history.set_meeting_metadata(
                record_id,
                true,
                diarize,
                turns_json.as_deref(),
            )?;
        }

        // Optional cleanup and/or draft. Both may be requested from the dialog;
        // each writes into its own column so the history row shows both tabs.
        //
        // Meeting notes reuse the Drafting transform with a prompt override,
        // but persist in their own column. Draft and Meeting Notes may both be
        // selected and generated from the same raw transcript.
        if do_cleanup || do_draft || do_meeting_notes {
            let provider_id = llm_provider
                .clone()
                .unwrap_or_else(|| base_settings.llm_provider.clone());
            let model = llm_model
                .clone()
                .unwrap_or_else(|| base_settings.llm_model.clone());
            self.history.update_status(record_id, Status::Cleaning)?;

            if do_cleanup {
                stage("Cleaning up…");
                let llm = build_llm_provider(&provider_id, model.clone())?;
                let custom = custom_prompt_for(&base_settings, Mode::Light);
                tl.mark(format!("cleanup → {} ({})", llm.name(), model));
                let t0 = std::time::Instant::now();
                let cleaned = clippy::clean(
                    &transcript.text,
                    ClippyMode::Light,
                    custom.as_deref(),
                    None,
                    llm.as_ref(),
                )
                .await;
                tl.cleanup_ms = Some(t0.elapsed().as_millis() as i64);
                self.usage
                    .record_llm(llm.name(), &model, cleaned.usage.as_ref());
                self.history.set_alt(
                    record_id,
                    AltKind::Cleaned,
                    &cleaned.text,
                    Some(llm.name()),
                    cleaned.used_clippy,
                    cleaned.note,
                )?;
            }

            if do_draft || do_meeting_notes {
                stage(if do_meeting_notes { "Writing meeting notes…" } else { "Drafting…" });
                let draft_provider_id = draft_llm_provider
                    .clone()
                    .unwrap_or_else(|| base_settings.draft_llm_provider.clone());
                let draft_model = draft_llm_model
                    .clone()
                    .unwrap_or_else(|| base_settings.draft_llm_model.clone());
                let llm = build_llm_provider(&draft_provider_id, draft_model.clone())?;
                // Meeting notes override the Drafting prompt; a user's custom
                // draft prompt still wins for a plain draft.
                let custom = if do_meeting_notes {
                    Some(if base_settings.custom_meeting_prompt.trim().is_empty() {
                        crate::llm::prompts::MEETING_NOTES_SYSTEM.to_string()
                    } else {
                        base_settings.custom_meeting_prompt.clone()
                    })
                } else {
                    custom_prompt_for(&base_settings, Mode::Drafting)
                };
                tl.mark(format!(
                    "{} → {} ({})",
                    if do_meeting_notes { "meeting notes" } else { "draft" },
                    llm.name(),
                    draft_model
                ));
                let t0 = std::time::Instant::now();
                // A meeting transcript is long and the user is watching a
                // progress row, not waiting on a paste — give the model the
                // generous on-demand deadline instead of the paste-latency one.
                let drafted = clippy::clean_with_timeout(
                    &transcript.text,
                    ClippyMode::Drafting,
                    custom.as_deref(),
                    None,
                    llm.as_ref(),
                    if do_meeting_notes {
                        // Scaled to the transcript: a 40-minute call blows
                        // straight past a flat 90s, and the fallback on
                        // timeout is to hand back the raw transcript.
                        clippy::on_demand_timeout_for(&transcript.text)
                    } else {
                        llm.timeout_hint()
                    },
                )
                .await;
                let d = t0.elapsed().as_millis() as i64;
                tl.cleanup_ms = Some(tl.cleanup_ms.unwrap_or(0) + d);
                self.usage
                    .record_llm(llm.name(), &draft_model, drafted.usage.as_ref());
                self.history.set_alt(
                    record_id,
                    if do_meeting_notes { AltKind::MeetingNotes } else { AltKind::Drafted },
                    &drafted.text,
                    Some(llm.name()),
                    drafted.used_clippy,
                    drafted.note,
                )?;
            }

            // Draft and Meeting Notes are independent artifacts. The block
            // above prioritises Meeting Notes when both were selected, so run
            // the normal drafting prompt as a second pass and keep both tabs.
            if do_draft && do_meeting_notes {
                stage("Drafting…");
                let draft_provider_id = draft_llm_provider
                    .clone()
                    .unwrap_or_else(|| base_settings.draft_llm_provider.clone());
                let draft_model = draft_llm_model
                    .clone()
                    .unwrap_or_else(|| base_settings.draft_llm_model.clone());
                let llm = build_llm_provider(&draft_provider_id, draft_model.clone())?;
                let custom = custom_prompt_for(&base_settings, Mode::Drafting);
                tl.mark(format!("draft -> {} ({})", llm.name(), draft_model));
                let t0 = std::time::Instant::now();
                let drafted = clippy::clean_with_timeout(
                    &transcript.text,
                    ClippyMode::Drafting,
                    custom.as_deref(),
                    None,
                    llm.as_ref(),
                    llm.timeout_hint(),
                )
                .await;
                let d = t0.elapsed().as_millis() as i64;
                tl.cleanup_ms = Some(tl.cleanup_ms.unwrap_or(0) + d);
                self.usage
                    .record_llm(llm.name(), &draft_model, drafted.usage.as_ref());
                self.history.set_alt(
                    record_id,
                    AltKind::Drafted,
                    &drafted.text,
                    Some(llm.name()),
                    drafted.used_clippy,
                    drafted.note,
                )?;
            }
        }

        // Count uploads toward lifetime stats too (words + audio seconds).
        {
            let words = transcript.text.split_whitespace().count() as i64;
            let date = chrono::Local::now().format("%Y-%m-%d").to_string();
            let _ = self
                .history
                .record_session(&date, words, dur_ms, ClippyMode::Light);
        }

        // Auto-title, same fire-and-forget path as a dictation.
        let title_cfg = {
            let s = self.settings.lock();
            s.auto_title
                .then(|| (s.title_provider.clone(), s.title_model.clone()))
        };
        if let Some((title_provider, title_model)) = title_cfg {
            spawn_title(
                self.history.clone(),
                app.clone(),
                record_id.to_string(),
                transcript.text.clone(),
                title_provider,
                title_model,
            );
        }

        self.history.update_status(record_id, Status::Done)?;
        crate::sync::engine::notify_recording_done(app);
        self.persist_timeline(record_id, &tl);
        Ok(())
    }

    /// Generate a Cleaned or Drafted version for an existing recording.
    /// The raw transcript must already exist (i.e. STT has run); we just
    /// feed it through the LLM with the appropriate prompt and persist
    /// the result to the correct column. Returns the generated text so
    /// the frontend can show it immediately without a full history refresh.
    pub async fn generate_alt_version(
        &self,
        record_id: &str,
        kind: &str,
        provider_override: Option<String>,
        model_override: Option<String>,
    ) -> Result<String> {
        let target = match kind {
            "cleaned" => AltKind::Cleaned,
            "drafted" => AltKind::Drafted,
            "meeting_notes" => AltKind::MeetingNotes,
            other => return Err(anyhow!("unknown alt-version kind '{other}'")),
        };

        let rec = self
            .history
            .get(record_id)?
            .ok_or_else(|| anyhow!("recording {record_id} not found"))?;
        let transcript = rec
            .transcript
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("no raw transcript yet — retry the recording first"))?;

        let settings = self.settings();
        let mode = match target {
            // Cleaned-raw uses the Light prompt (now the "cleaned raw" formatter).
            AltKind::Cleaned => Mode::Light,
            AltKind::Drafted => Mode::Drafting,
            AltKind::MeetingNotes => Mode::Drafting,
        };

        let (default_provider, default_model) = if matches!(target, AltKind::Cleaned) {
            (settings.llm_provider.clone(), settings.llm_model.clone())
        } else {
            (settings.draft_llm_provider.clone(), settings.draft_llm_model.clone())
        };
        let provider_id = provider_override.unwrap_or(default_provider);
        let model = model_override.unwrap_or(default_model);
        let llm: Box<dyn LlmProvider> = build_llm_provider(&provider_id, model.clone())?;

        let custom = if matches!(target, AltKind::MeetingNotes) {
            Some(if settings.custom_meeting_prompt.trim().is_empty() {
                crate::llm::prompts::MEETING_NOTES_SYSTEM.to_string()
            } else {
                settings.custom_meeting_prompt.clone()
            })
        } else {
            custom_prompt_for(&settings, mode)
        };
        // On-demand "generate cleaned/drafted version" from History has no
        // app-context — the original target window is long gone. Skip the
        // hint and let the LLM pick register from the brief's content.
        //
        // Generous deadline: this path is a button click with a spinner, not
        // a paste the user is waiting on, so let a slow model finish rather
        // than handing back the raw transcript.
        let cleaned = clippy::clean_with_timeout(
            transcript,
            ClippyMode::from(mode),
            custom.as_deref(),
            None,
            llm.as_ref(),
            clippy::on_demand_timeout_for(transcript),
        )
        .await;
        self.usage
            .record_llm(llm.name(), &model, cleaned.usage.as_ref());

        self.history.set_alt(
            record_id,
            target,
            &cleaned.text,
            Some(llm.name()),
            cleaned.used_clippy,
            cleaned.note,
        )?;
        if matches!(target, AltKind::MeetingNotes) {
            self.history.set_meeting_metadata(record_id, true, rec.diarization_enabled, rec.speaker_turns.as_deref())?;
        }
        Ok(cleaned.text)
    }

    /// Re-run transcription + cleanup on an existing recording. Used by the
    /// retry button in the History UI when the original attempt errored
    /// (rate limit, network blip, etc.). The audio file must still exist.
    pub async fn retry_recording(&self, app: &AppHandle, record_id: &str) -> Result<()> {
        self.retry_recording_with(app, record_id, None, None, false, true).await
    }

    /// Re-run STT with one-off engine choices. Used by the consolidated
    /// History Rerun dialog; choices do not mutate application defaults.
    pub async fn retry_recording_with(
        &self,
        app: &AppHandle,
        record_id: &str,
        stt_provider: Option<String>,
        stt_model: Option<String>,
        diarize: bool,
        run_default_cleanup: bool,
    ) -> Result<()> {
        let rec = self
            .history
            .get(record_id)?
            .ok_or_else(|| anyhow!("recording {record_id} not found"))?;
        if !rec.audio_path.exists() {
            return Err(anyhow!(
                "audio file gone (likely purged by retention) — cannot retry"
            ));
        }

        self.history.bump_retry(record_id)?;
        // Clear any previous error so the row stops showing as failed.
        self.history
            .update_status(record_id, Status::Transcribing)?;
        let _ = app.emit("wispr:state", "transcribing");

        // Flight recorder for the retry attempt too, so the (i) inspector shows
        // the fresh timing (and overwrites the failed original's timeline).
        let mut tl = Timeline::new();

        let mut stt_settings = self.settings();
        if let Some(provider) = stt_provider { stt_settings.stt_provider = provider; }
        if let Some(model) = stt_model { stt_settings.stt_model = model; }
        let (resolved_provider, resolved_model) = resolve_stt(&stt_settings);
        let diarize = diarize
            && crate::stt::provider_supports_diarization(resolved_provider, &resolved_model);

        let stt_t0 = std::time::Instant::now();
        let retry_opts = crate::stt::SttOptions {
            language: stt_settings.language_hint.clone(),
            diarize,
        };
        // Any early exit below must hand the floater and the quick controls
        // back to idle, or they stay "busy" until the next dictation.
        let fail = |msg: &str, tl: &Timeline| {
            self.persist_timeline(record_id, tl);
            let _ = self.history.set_error(record_id, msg);
            let _ = app.emit("wispr:state", "idle");
            let _ = app.emit("wispr:history_changed", ());
        };

        let (transcript, stt_name, stt_model_used) = if diarize {
            let stt = match build_stt_provider(&stt_settings) {
                Ok(s) => s,
                Err(e) => {
                    fail(&e.to_string(), &tl);
                    return Err(e);
                }
            };
            let stt_name = stt.name();
            tl.mark(format!(
                "retry STT request → {} ({}) · diarized",
                pretty_provider(stt_name),
                resolved_model
            ));
            // Same ceiling as the upload path. This path had NO timeout once: a
            // request that never came back left the Rerun dialog saying
            // "Working…" forever, with no way to close it.
            let retry_bytes = std::fs::metadata(&rec.audio_path).map(|m| m.len()).unwrap_or(0);
            let retry_cap = upload_stt_deadline(retry_bytes);
            let cap_secs = retry_cap.as_secs();
            let stt_res = tokio::time::timeout(retry_cap, stt.transcribe(&rec.audio_path, &retry_opts)).await;
            let stt_elapsed = stt_t0.elapsed().as_millis() as i64;
            tl.stt_ms = Some(stt_elapsed);
            match stt_res {
                Err(_) => {
                    tl.mark(format!("retry STT TIMED OUT after {stt_elapsed}ms ({cap_secs}s cap)"));
                    fail(&format!("transcription timed out after {cap_secs}s"), &tl);
                    return Err(anyhow!(
                        "Transcription timed out after {cap_secs}s — try again, or pick a faster engine"
                    ));
                }
                Ok(Err(e)) => {
                    tl.mark(format!(
                        "retry STT FAILED after {stt_elapsed}ms · {}",
                        e.to_string().lines().next().unwrap_or("error")
                    ));
                    fail(&e.to_string(), &tl);
                    return Err(anyhow::Error::new(e)).with_context(|| {
                        format!("{} transcription retry", pretty_provider(stt_name))
                    });
                }
                Ok(Ok(t)) => {
                    tl.mark(format!(
                        "retry STT ok · {stt_elapsed}ms · {} chars",
                        t.text.chars().count()
                    ));
                    self.usage.record_stt(
                        stt_name,
                        &resolved_model,
                        t.duration_seconds
                            .unwrap_or_else(|| (rec.duration_ms.max(0) as f64) / 1000.0),
                    );
                    (t, stt_name.to_string(), resolved_model.clone())
                }
            }
        } else {
            let engines = match build_stt_chain(&stt_settings) {
                Ok(e) => e,
                Err(e) => {
                    fail(&e.to_string(), &tl);
                    return Err(e);
                }
            };
            tl.mark(format!(
                "retry STT request → {} ({}){}",
                pretty_provider(&engines[0].provider),
                engines[0].model,
                fallback_note(&engines)
            ));
            let rid = record_id.to_string();
            let notify = |e: &ChainEvent| {
                let _ = app.emit(
                    "wispr:job_stage",
                    serde_json::json!({ "id": rid, "stage": e.message() }),
                );
            };
            let result = self
                .run_stt_chain(
                    &engines,
                    &rec.audio_path,
                    &retry_opts,
                    &mut tl,
                    None,
                    Some((app, record_id)),
                    &notify,
                )
                .await;
            let stt_elapsed = stt_t0.elapsed().as_millis() as i64;
            tl.stt_ms = Some(stt_elapsed);
            match result {
                Err(e) => {
                    tl.mark(format!(
                        "retry STT FAILED after {stt_elapsed}ms · {}",
                        e.lines().next().unwrap_or("error")
                    ));
                    fail(&e, &tl);
                    return Err(anyhow!("{e}")).with_context(|| {
                        format!("{} transcription retry", pretty_provider(&engines[0].provider))
                    });
                }
                Ok(o) => {
                    tl.mark(format!(
                        "retry STT ok · {stt_elapsed}ms · {} chars",
                        o.transcript.text.chars().count()
                    ));
                    let provider = o.provider().to_string();
                    let model = o.model().to_string();
                    (o.transcript, provider, model)
                }
            }
        };
        self.history
            .set_transcript(record_id, &transcript.text, &stt_name)?;
        // Merge into the existing envelope rather than replacing it, so a
        // conversation's Whisper transcript and pass states survive a rerun.
        let turns_json = transcript.speakers.as_ref().map(|turns| {
            let mut doc =
                crate::conversation::TurnsDoc::parse_or_default(rec.speaker_turns.as_deref());
            doc.apply_speakers(Ok((
                turns.clone(),
                crate::conversation::EngineInfo {
                    provider: stt_name.clone(),
                    model: stt_model_used.clone(),
                },
            )));
            doc.to_json()
        });
        if diarize || rec.is_meeting {
            self.history.set_meeting_metadata(
                record_id,
                diarize || rec.is_meeting,
                diarize,
                turns_json.as_deref(),
            )?;
        }

        let mode = match rec.mode {
            ClippyMode::Light => Mode::Light,
            ClippyMode::Advanced => Mode::Advanced,
            ClippyMode::Drafting => Mode::Drafting,
        };
        let needs_clippy = run_default_cleanup && match mode {
            Mode::Light => stt_settings.auto_clean_in_light,
            Mode::Advanced => stt_settings.auto_clean_in_advanced,
            Mode::Drafting => stt_settings.auto_clean_in_drafting,
        };

        let final_text = if needs_clippy {
            let _ = app.emit("wispr:state", "cleaning");
            self.history.update_status(record_id, Status::Cleaning)?;
            // Retry path: same single global provider + model.
            let provider_id = stt_settings.llm_provider.clone();
            let model = stt_settings.llm_model.clone();
            let llm: Box<dyn LlmProvider> = build_llm_provider(&provider_id, model.clone())?;
            let custom = custom_prompt_for(&stt_settings, mode);
            // Retry path has no captured focus context (it ran possibly
            // hours ago into a different app), so skip the app-context
            // hint here. The user can always trigger a fresh F9 if they
            // want app-adapted output.
            tl.mark(format!("retry cleanup request → {} ({})", llm.name(), model));
            let clean_t0 = std::time::Instant::now();
            // Same reasoning as generate_alt_version: a retry is user-initiated
            // from History, so favour finishing over failing fast.
            let cleaned = clippy::clean_with_timeout(
                &transcript.text,
                ClippyMode::from(mode),
                custom.as_deref(),
                None,
                llm.as_ref(),
                clippy::on_demand_timeout_for(&transcript.text),
            )
            .await;
            let clean_elapsed = clean_t0.elapsed().as_millis() as i64;
            tl.cleanup_ms = Some(clean_elapsed);
            tl.mark(format!("retry cleanup done · {clean_elapsed}ms"));
            self.usage
                .record_llm(llm.name(), &model, cleaned.usage.as_ref());
            let alt = if matches!(mode, Mode::Drafting) {
                AltKind::Drafted
            } else {
                AltKind::Cleaned
            };
            self.history.set_alt(
                record_id,
                alt,
                &cleaned.text,
                Some(llm.name()),
                cleaned.used_clippy,
                cleaned.note,
            )?;
            cleaned.text
        } else {
            transcript.text.clone()
        };

        // Don't auto-paste on retry — the user is likely viewing history,
        // not waiting at a target field. Leave injection up to the manual
        // "copy" button.
        let _ = final_text;
        self.persist_timeline(record_id, &tl);
        self.history.update_status(record_id, Status::Done)?;
        crate::sync::engine::notify_recording_done(app);
        let _ = app.emit("wispr:state", "idle");
        Ok(())
    }
}

// ─── Conversations ──────────────────────────────────────────────────────────
//
// Three independent passes per docs/CONVERSATIONS_CONTRACT.md: speakers
// (diarizing engine, whole file, never chunked), accuracy (Groq Whisper,
// optional) and notes (Draft engine, optional). Each records its own
// done/failed state and error in the v2 `speaker_turns` envelope, so one
// failing never discards another's result, and each can be retried alone.

/// The Whisper pass runs on Groq's Large v3, never Turbo: it exists for
/// wording accuracy, which is the one thing Turbo trades away. Deepgram's
/// hosted Whisper covers what Groq can't take (`build_accuracy_chain`).
/// This id is only the fallback label for rows written before engines were
/// recorded per pass.
const ACCURACY_PROVIDER: &str = "groq";

fn upload_stt_deadline(bytes: u64) -> std::time::Duration {
    (crate::stt::scaled_request_timeout(bytes) + std::time::Duration::from_secs(30))
        .max(std::time::Duration::from_secs(180))
}

/// One readable line for a pass error stored in the envelope and shown on the
/// card. Long provider bodies are cut, not dropped.
fn pass_error(e: impl std::fmt::Display) -> String {
    let s = e.to_string();
    let line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim();
    if line.chars().count() > 240 {
        format!("{}…", line.chars().take(240).collect::<String>())
    } else {
        line.to_string()
    }
}

/// Engine choices for one conversation upload. `None` = use the defaults.
#[derive(Debug, Clone)]
pub struct ConversationRequest {
    pub speakers_provider: Option<String>,
    pub speakers_model: Option<String>,
    pub accuracy: bool,
    pub notes: bool,
    pub notes_llm_provider: Option<String>,
    pub notes_llm_model: Option<String>,
}

struct SpeakersOut {
    turns: Vec<crate::stt::SpeakerTurn>,
    engine: crate::conversation::EngineInfo,
    duration: Option<f64>,
}

impl Flow {
    /// Transcribe an uploaded conversation. The row is created as a
    /// conversation (`is_meeting = 1`) immediately so it shows on the
    /// Conversations page while the passes run.
    pub async fn transcribe_conversation(
        &self,
        app: &AppHandle,
        src_path: &str,
        req: ConversationRequest,
    ) -> Result<String> {
        use crate::conversation::{Pass, PassState, TurnsDoc};

        let dest = self.ingest_upload(src_path).await?;
        let device_name = self.settings.lock().device_name.clone();
        let record_id = self
            .history
            .insert_upload(&dest, ClippyMode::Light, &device_name)?;

        let mut doc = TurnsDoc::default();
        doc.set_state(Pass::Speakers, PassState::Running);
        doc.set_state(
            Pass::Accuracy,
            if req.accuracy { PassState::Running } else { PassState::Skipped },
        );
        doc.set_state(
            Pass::Notes,
            if req.notes { PassState::Running } else { PassState::Skipped },
        );
        self.history
            .set_meeting_metadata(&record_id, true, true, Some(&doc.to_json()))?;
        let _ = app.emit("wispr:history_changed", ());

        let stage = |s: &str| {
            let _ = app.emit(
                "wispr:job_stage",
                serde_json::json!({ "id": record_id, "stage": s }),
            );
        };
        let mut tl = Timeline::new();

        let (speakers_provider, speakers_model) = resolve_speakers_engine(
            req.speakers_provider.as_deref(),
            req.speakers_model.as_deref(),
        );
        tl.mark(format!(
            "conversation · speakers → {} ({speakers_model}){}{}",
            pretty_provider(&speakers_provider),
            if req.accuracy { " · whisper" } else { "" },
            if req.notes { " · notes" } else { "" },
        ));
        stage(if req.accuracy {
            "Labelling speakers + Whisper transcript…"
        } else {
            "Labelling speakers…"
        });

        // Speakers and accuracy are independent requests against different
        // providers, so run them side by side.
        //
        // The speakers are saved the moment they arrive, not after both
        // passes: the Whisper pass may wait minutes for Groq's hourly budget,
        // and the conversation should be readable meanwhile (and keep its
        // speakers if the app is closed before Whisper finishes).
        let t0 = std::time::Instant::now();
        let doc_cell = Mutex::new(doc);
        let speakers_fut = async {
            let r = self.run_speakers_pass(&dest, &speakers_provider, &speakers_model).await;
            let mut d = doc_cell.lock();
            let (line, dur) = match r {
                Ok(out) => {
                    let line = format!("speakers ok · {} turns", out.turns.len());
                    let dur = out.duration.or_else(|| out.turns.last().and_then(|t| t.end));
                    d.apply_speakers(Ok((out.turns, out.engine)));
                    (line, dur)
                }
                Err(e) => {
                    let line = format!("speakers FAILED · {e}");
                    d.apply_speakers(Err(e));
                    (line, None)
                }
            };
            let _ = self.write_conversation_transcript(&record_id, &d);
            let _ = self.history.set_speaker_turns(&record_id, &d.to_json());
            drop(d);
            if let Some(secs) = dur {
                let ms = (secs * 1000.0) as i64;
                let _ = self.history.set_duration(&record_id, ms, ms);
            }
            let _ = app.emit("wispr:history_changed", ());
            (line, dur, t0.elapsed().as_millis() as u64)
        };
        let rid_for_events = record_id.clone();
        let whisper_event = |e: &ChainEvent| {
            let _ = app.emit(
                "wispr:job_stage",
                serde_json::json!({ "id": rid_for_events, "stage": format!("Whisper: {}", e.message()) }),
            );
        };
        let accuracy_fut = async {
            if req.accuracy {
                Some(self.run_accuracy_pass(&dest, None, &whisper_event).await)
            } else {
                None
            }
        };
        let ((speakers_line, speakers_dur, speakers_ms), accuracy) = tokio::join!(speakers_fut, accuracy_fut);
        tl.stt_ms = Some(t0.elapsed().as_millis() as i64);
        let mut doc = doc_cell.into_inner();
        tl.mark_at(speakers_ms, speakers_line);

        let mut duration: Option<f64> = speakers_dur;
        if let Some(acc) = accuracy {
            match acc {
                Ok((a, d, log)) => {
                    for line in log {
                        tl.mark(format!("whisper · {line}"));
                    }
                    tl.mark(format!("whisper ok · {} chars", a.text.chars().count()));
                    duration = duration.or(d);
                    doc.apply_accuracy(Ok(a));
                }
                Err(e) => {
                    tl.mark(format!("whisper FAILED · {e}"));
                    doc.apply_accuracy(Err(e));
                }
            }
        }
        let duration = duration.or_else(|| doc.turns.last().and_then(|t| t.end));
        if let Some(d) = duration {
            let ms = (d * 1000.0) as i64;
            self.history.set_duration(&record_id, ms, ms)?;
        }
        self.write_conversation_transcript(&record_id, &doc)?;
        self.history.set_speaker_turns(&record_id, &doc.to_json())?;
        let _ = app.emit("wispr:history_changed", ());

        if req.notes {
            stage("Writing meeting notes…");
            let t0 = std::time::Instant::now();
            let r = self
                .run_notes_pass(
                    &record_id,
                    doc.speaker_text().as_deref(),
                    doc.accuracy_text(),
                    req.notes_llm_provider.clone(),
                    req.notes_llm_model.clone(),
                )
                .await;
            tl.cleanup_ms = Some(t0.elapsed().as_millis() as i64);
            match &r {
                Ok(()) => tl.mark("notes ok".to_string()),
                Err(e) => tl.mark(format!("notes FAILED · {e}")),
            }
            doc.apply_notes(r);
            self.history.set_speaker_turns(&record_id, &doc.to_json())?;
        }

        let outcome = if doc.has_transcript() {
            let text = doc
                .speaker_text()
                .or_else(|| doc.accuracy_text().map(str::to_string))
                .unwrap_or_default();
            let words = text.split_whitespace().count() as i64;
            let date = chrono::Local::now().format("%Y-%m-%d").to_string();
            let dur_ms = duration.map(|d| (d * 1000.0) as i64).unwrap_or(0);
            let _ = self
                .history
                .record_session(&date, words, dur_ms, ClippyMode::Light);
            self.spawn_auto_title(app, &record_id, text);
            self.history.update_status(&record_id, Status::Done)?;
            crate::sync::engine::notify_recording_done(app);
            Ok(record_id.clone())
        } else {
            let msg = doc
                .errors
                .get("speakers")
                .cloned()
                .unwrap_or_else(|| "no transcript was produced".to_string());
            let _ = self.history.set_error(&record_id, &msg);
            let _ = app.emit("wispr:flow_error", user_friendly_error(&msg));
            Err(anyhow!("Speaker labelling failed: {msg}"))
        };
        self.persist_timeline(&record_id, &tl);
        let _ = app.emit("wispr:history_changed", ());
        outcome
    }

    /// Rerun one pass for an existing conversation and update its envelope.
    /// Speakers and accuracy need the audio, so they only run on the device
    /// that has it; notes can run anywhere.
    pub async fn retry_conversation_pass(
        &self,
        app: &AppHandle,
        record_id: &str,
        pass: crate::conversation::Pass,
        provider: Option<String>,
        model: Option<String>,
    ) -> Result<()> {
        use crate::conversation::{Pass, PassState, TurnsDoc};

        let rec = self
            .history
            .get(record_id)?
            .ok_or_else(|| anyhow!("recording {record_id} not found"))?;
        let needs_audio = matches!(pass, Pass::Speakers | Pass::Accuracy);
        if needs_audio && (rec.remote || !rec.audio_path.exists()) {
            return Err(anyhow!(
                "The audio for this conversation isn't on this computer, so it can't be transcribed again here."
            ));
        }
        let mut doc = TurnsDoc::parse_or_default(rec.speaker_turns.as_deref());
        doc.set_state(pass, PassState::Running);
        self.history.set_speaker_turns(record_id, &doc.to_json())?;
        let _ = app.emit("wispr:history_changed", ());

        match pass {
            Pass::Speakers => {
                let (p, m) = match (&provider, &doc.engine) {
                    (Some(p), _) => resolve_speakers_engine(Some(p), model.as_deref()),
                    (None, Some(e)) => resolve_speakers_engine(Some(&e.provider), Some(&e.model)),
                    (None, None) => resolve_speakers_engine(rec.stt_provider.as_deref(), None),
                };
                match self.run_speakers_pass(&rec.audio_path, &p, &m).await {
                    Ok(out) => {
                        if let Some(d) = out.duration.or_else(|| out.turns.last().and_then(|t| t.end)) {
                            let ms = (d * 1000.0) as i64;
                            self.history.set_duration(record_id, ms, ms)?;
                        }
                        doc.apply_speakers(Ok((out.turns, out.engine)));
                    }
                    Err(e) => doc.apply_speakers(Err(e)),
                }
                self.write_conversation_transcript(record_id, &doc)?;
            }
            Pass::Accuracy => {
                let rid = record_id.to_string();
                let on_event = |e: &ChainEvent| {
                    let _ = app.emit(
                        "wispr:job_stage",
                        serde_json::json!({ "id": rid, "stage": format!("Whisper: {}", e.message()) }),
                    );
                };
                let r = self
                    .run_accuracy_pass(&rec.audio_path, None, &on_event)
                    .await
                    .map(|(a, _, _)| a);
                doc.apply_accuracy(r);
                if doc.turns.is_empty() {
                    self.write_conversation_transcript(record_id, &doc)?;
                }
            }
            Pass::Notes => {
                // Old rows may hold speaker text only in the flat transcript.
                let speakers = doc.speaker_text().or_else(|| rec.transcript.clone());
                let r = self
                    .run_notes_pass(
                        record_id,
                        speakers.as_deref(),
                        doc.accuracy_text(),
                        provider,
                        model,
                    )
                    .await;
                doc.apply_notes(r);
            }
        }

        self.history.set_speaker_turns(record_id, &doc.to_json())?;
        if doc.has_transcript() || rec.transcript.as_deref().is_some_and(|t| !t.trim().is_empty()) {
            self.history.set_done_after_retry(record_id)?;
        }
        crate::sync::engine::notify_recording_done(app);
        let _ = app.emit("wispr:history_changed", ());
        match doc.errors.get(pass.key()) {
            Some(e) if doc.state(pass) == Some(PassState::Failed) => Err(anyhow!("{e}")),
            _ => Ok(()),
        }
    }

    /// Keep the flat `transcript` column readable by every client: the
    /// speaker turns when they exist, else the Whisper text.
    fn write_conversation_transcript(
        &self,
        record_id: &str,
        doc: &crate::conversation::TurnsDoc,
    ) -> Result<()> {
        if let Some(text) = doc.speaker_text() {
            let provider = doc.engine.as_ref().map(|e| e.provider.as_str()).unwrap_or("deepgram");
            self.history.set_transcript(record_id, &text, provider)?;
        } else if let Some(text) = doc.accuracy_text() {
            let provider = doc
                .accuracy
                .as_ref()
                .map(|a| a.provider.as_str())
                .filter(|p| !p.is_empty())
                .unwrap_or(ACCURACY_PROVIDER);
            self.history.set_transcript(record_id, text, provider)?;
        }
        Ok(())
    }

    /// Speaker labels from the chosen engine. When that engine fails and it
    /// isn't Deepgram (Gemini past its 15-minute speaker limit, ElevenLabs out
    /// of free hours, a bad key), Deepgram Nova-3 takes the file instead, so
    /// the conversation still gets speakers.
    async fn run_speakers_pass(
        &self,
        audio: &std::path::Path,
        provider: &str,
        model: &str,
    ) -> std::result::Result<SpeakersOut, String> {
        match self.try_speakers(audio, provider, model).await {
            Ok(out) => Ok(out),
            Err(first) => {
                let settings = self.settings();
                let has_deepgram = secrets::get(SecretKey::DeepgramStt).ok().flatten().is_some();
                if provider == "deepgram" || !settings.stt_fallback || !has_deepgram {
                    return Err(first);
                }
                tracing::warn!(%first, "speaker engine failed; trying Deepgram Nova-3");
                self.try_speakers(audio, "deepgram", crate::stt::deepgram::DEFAULT_MODEL)
                    .await
                    .map_err(|second| format!("{first} · then Deepgram Nova-3: {second}"))
            }
        }
    }

    async fn try_speakers(
        &self,
        audio: &std::path::Path,
        provider: &str,
        model: &str,
    ) -> std::result::Result<SpeakersOut, String> {
        let mut s = self.settings();
        s.stt_provider = provider.to_string();
        s.stt_model = model.to_string();
        if !crate::stt::provider_supports_diarization(provider, model) {
            return Err(format!(
                "{} {model} can't label speakers — pick Deepgram, ElevenLabs, Gemini or OpenAI Diarize",
                pretty_provider(provider)
            ));
        }
        let stt = build_stt_provider(&s).map_err(pass_error)?;
        let name = stt.name();
        let bytes = std::fs::metadata(audio).map(|m| m.len()).unwrap_or(0);
        let deadline = crate::stt::scaled_request_timeout(bytes) + std::time::Duration::from_secs(30);
        let opts = crate::stt::SttOptions {
            language: s.language_hint.clone(),
            diarize: true,
        };
        // Whole file, one request: diarizing in pieces would let "Speaker 1"
        // mean different people in different pieces.
        let t = tokio::time::timeout(deadline, stt.transcribe(audio, &opts))
            .await
            .map_err(|_| format!("{} timed out after {}s", pretty_provider(name), deadline.as_secs()))?
            .map_err(|e| format!("{}: {}", pretty_provider(name), pass_error(e)))?;
        let turns = crate::conversation::turns_or_single(t.speakers, &t.text, t.duration_seconds);
        if turns.is_empty() {
            return Err(format!("{} returned an empty transcript", pretty_provider(name)));
        }
        let duration = t.duration_seconds.or_else(|| turns.last().and_then(|x| x.end));
        self.usage.record_stt(name, model, duration.unwrap_or(0.0));
        Ok(SpeakersOut {
            turns,
            engine: crate::conversation::EngineInfo {
                provider: name.to_string(),
                model: model.to_string(),
            },
            duration,
        })
    }

    /// Plain transcription through `engines`, with automatic fallback.
    ///
    /// Long audio is cut into request-sized parts when the first engine has a
    /// per-request limit (Groq, OpenAI). Usage is recorded per part, against
    /// the engine that did it. Every part and every engine change is logged
    /// on `tl`, and `notify` sees each event as it happens (the floater and
    /// the upload dialog show them).
    ///
    /// `live` names the row being transcribed: its event log is then saved on
    /// every event, not only at the end, so a slow run shows what it is doing
    /// and an interrupted one keeps its story.
    async fn run_stt_chain(
        &self,
        engines: &[Engine],
        audio: &std::path::Path,
        opts: &crate::stt::SttOptions,
        tl: &mut Timeline,
        wait: Option<stt_chain::WaitPolicy>,
        live: Option<(&AppHandle, &str)>,
        notify: &(dyn Fn(&ChainEvent) + Send + Sync),
    ) -> std::result::Result<ChainOutcome, String> {
        let limited = matches!(engines[0].provider.as_str(), "groq" | "openai");
        let prepared = if limited {
            stt_chain::prepare_parts(audio, crate::stt::chunk::TARGET_CHUNK_BYTES).await?
        } else {
            stt_chain::Prepared::whole(audio)
        };
        let parts = prepared.parts.clone();
        if parts.len() > 1 {
            tl.mark(format!("audio split into {} parts of up to ~10 min", parts.len()));
        }
        let t_start = tl.start;
        let base = tl.events.clone();
        let save_live = |log: &[(u64, String)]| {
            let Some((app, rid)) = live else { return };
            let mut events = base.clone();
            events.extend(log.iter().map(|(ms, msg)| serde_json::json!({ "ms": ms, "msg": msg })));
            let json = serde_json::to_string(&events).unwrap_or_else(|_| "[]".to_string());
            let _ = self.history.set_event_log(rid, &json);
            let _ = app.emit("wispr:history_changed", ());
        };
        save_live(&[]);
        let log: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());
        let on_event = |e: &ChainEvent| {
            {
                let mut log = log.lock();
                log.push((t_start.elapsed().as_millis() as u64, e.message()));
                save_live(&log);
            }
            notify(e);
        };
        let total = stt_chain::worst_case(engines, &parts, wait);
        let result = tokio::time::timeout(
            total,
            stt_chain::transcribe_parts(engines, &parts, opts, wait, &on_event),
        )
        .await;
        for (ms, msg) in log.into_inner() {
            tl.mark_at(ms, msg);
        }
        drop(prepared);
        let mut outcome = match result {
            Err(_) => return Err(format!("transcription timed out after {}s", total.as_secs())),
            Ok(Err(e)) => return Err(e.to_string()),
            Ok(Ok(o)) => o,
        };
        if outcome.transcript.duration_seconds.is_none() {
            outcome.transcript.duration_seconds = stt_chain::probe_seconds(audio).await;
        }
        for p in &outcome.parts {
            self.usage.record_stt(&p.provider, &p.model, p.seconds);
        }
        tl.mark(format!(
            "engine · {}{}",
            outcome.summary(),
            if outcome.fell_back() { " (fallback)" } else { "" }
        ));
        Ok(outcome)
    }

    /// A conversation's Whisper transcript, on Groq Whisper Large v3. Never
    /// Turbo. When Groq's hourly budget runs out part-way, the pass waits for
    /// it (a few minutes for a file just over half an hour) and continues on
    /// Large v3. Only when the wait would be long, or Groq fails outright,
    /// does Deepgram's hosted Whisper take the rest; it is slow, minutes per
    /// part, which is why it is the last resort and not the first answer.
    async fn run_accuracy_pass(
        &self,
        audio: &std::path::Path,
        live: Option<(&AppHandle, &str)>,
        on_event: &(dyn Fn(&ChainEvent) + Send + Sync),
    ) -> std::result::Result<(crate::conversation::Accuracy, Option<f64>, Vec<String>), String> {
        let settings = self.settings();
        let engines = build_accuracy_chain(&settings)?;
        let opts = crate::stt::SttOptions {
            language: settings.language_hint.clone(),
            diarize: false,
        };
        let mut tl = Timeline::new();
        let outcome = self
            .run_stt_chain(&engines, audio, &opts, &mut tl, Some(ACCURACY_WAIT), live, on_event)
            .await
            .map_err(pass_error)?;
        let log: Vec<String> = tl
            .events
            .iter()
            .filter_map(|e| e.get("msg").and_then(|m| m.as_str()).map(str::to_string))
            .collect();
        let text = outcome.transcript.text.trim().to_string();
        if text.is_empty() {
            return Err("Whisper returned an empty transcript".to_string());
        }
        let (provider, model) = if outcome.single_engine() {
            (outcome.provider().to_string(), outcome.model().to_string())
        } else {
            // Mixed engines: keep the first provider id and spell out which
            // engine did which part in the model field the card shows.
            (
                outcome.parts.first().map(|p| p.provider.clone()).unwrap_or_default(),
                outcome.summary(),
            )
        };
        Ok((
            crate::conversation::Accuracy { text, provider, model },
            outcome.transcript.duration_seconds,
            log,
        ))
    }

    /// Meeting notes from the Draft engine. Writes `meeting_notes_text` on
    /// success; a failed call never overwrites notes that already exist.
    async fn run_notes_pass(
        &self,
        record_id: &str,
        speakers: Option<&str>,
        accuracy: Option<&str>,
        provider: Option<String>,
        model: Option<String>,
    ) -> std::result::Result<(), String> {
        let input = crate::conversation::notes_input(speakers, accuracy)
            .ok_or_else(|| "no transcript to write notes from".to_string())?;
        let s = self.settings();
        let provider_id = provider.unwrap_or_else(|| s.draft_llm_provider.clone());
        let model = model.unwrap_or_else(|| s.draft_llm_model.clone());
        let llm = build_llm_provider(&provider_id, model.clone()).map_err(pass_error)?;
        let mut system = if s.custom_meeting_prompt.trim().is_empty() {
            crate::llm::prompts::MEETING_NOTES_SYSTEM.to_string()
        } else {
            s.custom_meeting_prompt.clone()
        };
        let has_speakers = speakers.is_some_and(|t| !t.trim().is_empty());
        let has_accuracy = accuracy.is_some_and(|t| !t.trim().is_empty());
        if has_speakers && has_accuracy {
            system.push_str(crate::conversation::NOTES_REFERENCE_RULE);
        }
        let out = clippy::clean_with_timeout(
            &input,
            ClippyMode::Drafting,
            Some(&system),
            None,
            llm.as_ref(),
            clippy::on_demand_timeout_for(&input),
        )
        .await;
        self.usage.record_llm(llm.name(), &model, out.usage.as_ref());
        if !out.used_clippy || out.text.trim().is_empty() {
            return Err(format!(
                "{} {model}: {}",
                pretty_provider(llm.name()),
                out.note.unwrap_or("no notes returned")
            ));
        }
        self.history
            .set_alt(record_id, AltKind::MeetingNotes, &out.text, Some(llm.name()), true, None)
            .map_err(pass_error)?;
        Ok(())
    }

    fn spawn_auto_title(&self, app: &AppHandle, record_id: &str, text: String) {
        let title_cfg = {
            let s = self.settings.lock();
            s.auto_title
                .then(|| (s.title_provider.clone(), s.title_model.clone()))
        };
        let Some((title_provider, title_model)) = title_cfg else {
            return;
        };
        spawn_title(
            self.history.clone(),
            app.clone(),
            record_id.to_string(),
            text,
            title_provider,
            title_model,
        );
    }
}

/// Pick the diarizing engine: the requested one when it can label speakers,
/// otherwise Deepgram Nova-3 (the contract's default).
fn resolve_speakers_engine(provider: Option<&str>, model: Option<&str>) -> (String, String) {
    match provider.unwrap_or("deepgram") {
        "elevenlabs" => (
            "elevenlabs".into(),
            model
                .filter(|m| m.starts_with("scribe_"))
                .unwrap_or(crate::stt::elevenlabs::DEFAULT_MODEL)
                .into(),
        ),
        "openai" => ("openai".into(), "gpt-4o-transcribe-diarize".into()),
        "gemini" => ("gemini".into(), crate::stt::gemini::DEFAULT_MODEL.into()),
        _ => (
            "deepgram".into(),
            model
                .filter(|m| crate::stt::deepgram::is_supported_model(m))
                .unwrap_or(crate::stt::deepgram::DEFAULT_MODEL)
                .into(),
        ),
    }
}

// ─── Escape-stop dynamic hotkey ─────────────────────────────────────────────
//
// Escape means "stop and send" for both Starting and Recording. We register it
// as soon as a session is reserved, then remove it on stop/failure so we don't
// steal it from focused apps the rest of the
// time (closing dialogs, exiting autocomplete, leaving fullscreen, etc.).

fn monotonic_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

fn publish_snapshot(app: &AppHandle, snapshot: &FlowSnapshot) {
    let _ = app.emit("wispr:flow_snapshot", snapshot);

    // Transitional compatibility for non-floater windows. The floater consumes
    // only the revisioned snapshot and never infers backend state from these.
    if let Some(mode) = snapshot.mode.as_deref() {
        let _ = app.emit("wispr:mode", mode);
    }
    let legacy_state = match snapshot.phase {
        FlowPhase::Idle | FlowPhase::Succeeded | FlowPhase::Failed => "idle",
        FlowPhase::Starting | FlowPhase::Recording => "recording",
        // A paused dictation is still an open recording as far as the legacy
        // string is concerned — the session has not ended.
        FlowPhase::Paused => "recording",
        FlowPhase::Stopping => "transcribing",
        FlowPhase::Processing => match snapshot.stage {
            Some(FlowStage::Denoising) => "denoising",
            Some(FlowStage::Cleaning) => "cleaning",
            Some(FlowStage::Injecting) => "injecting",
            Some(FlowStage::Transcribing) | None => "transcribing",
        },
    };
    let _ = app.emit("wispr:state", legacy_state);
}

use std::str::FromStr;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

fn arm_escape_stop(app: &AppHandle, flow: &Flow) {
    let Ok(esc) = Shortcut::from_str("Escape") else {
        return;
    };
    // If somehow already registered (race / leftover from a previous
    // start_recording that errored out before unregister), skip — we'd just
    // get a "shortcut already registered" error and the existing handler is
    // still valid.
    if app.global_shortcut().is_registered(esc.clone()) {
        return;
    }
    let flow_clone = flow.clone();
    let app_clone = app.clone();
    let esc_match = esc.clone();
    let result = app
        .global_shortcut()
        .on_shortcut(esc, move |_a, fired, event| {
            if fired != &esc_match {
                return;
            }
            // Only react on key-down. Escape's key-up is not interesting.
            if event.state() != ShortcutState::Pressed {
                return;
            }
            // Only stop if recording is actually active. If it's not (e.g. user
            // hit Escape after recording already ended but before our unregister
            // ran), do nothing — emitting a stop would be harmless but we'd
            // rather no-op cleanly.
            flow_clone.stop_recording(&app_clone);
        });
    if let Err(e) = result {
        tracing::debug!("escape-stop register failed (non-fatal): {e:#}");
    }
}

fn disarm_escape_stop(app: &AppHandle) {
    let Ok(esc) = Shortcut::from_str("Escape") else {
        return;
    };
    if app.global_shortcut().is_registered(esc.clone()) {
        if let Err(e) = app.global_shortcut().unregister(esc) {
            tracing::debug!("escape-stop unregister failed (non-fatal): {e:#}");
        }
    }
}

#[cfg(test)]
mod coordinator_tests {
    use super::*;

    /// Escape arm/disarm is applied off the deciding thread (the global-shortcut
    /// callback holds the plugin's registry mutex, so touching it there
    /// deadlocks). Ordering is preserved by revision instead: whichever
    /// transition stamped last wins, and an older applier that wakes up late
    /// must decline rather than re-arm a session that has already stopped.
    #[test]
    fn stale_escape_applier_cannot_rearm_after_a_newer_stop() {
        let mut intent = EscapeIntent::default();

        let start = intent.record(true);
        assert_eq!(intent.claim(start), Some(true));

        // A stop lands before the start's applier got to run.
        let stop = intent.record(false);
        assert_ne!(start, stop);
        assert_eq!(
            intent.claim(start),
            None,
            "the superseded start must not re-arm Escape"
        );
        assert_eq!(intent.claim(stop), Some(false));

        // Re-arming for a fresh session still works after the stale decline.
        let restart = intent.record(true);
        assert_eq!(intent.claim(restart), Some(true));
        assert_eq!(intent.claim(stop), None);
    }

    fn session(id: &str, mode: Mode, generation: u64) -> SessionContext {
        SessionContext {
            id: id.to_owned(),
            mode,
            force_clean: false,
            capture_generation: generation,
            input: InputDisposition::Undecided,
            mic: MicPhase::Waking,
            mic_ready_ms: None,
        }
    }

    fn flight(id: &str, mode: Mode) -> InFlight {
        InFlight {
            mode,
            record_id: id.to_owned(),
            audio_path: PathBuf::from(format!("{id}.wav")),
            captured_focus: None,
            force_clean: false,
        }
    }

    fn down(
        state: &mut FlowState,
        trigger: &str,
        at_ms: u64,
        start: Option<SessionContext>,
    ) -> (Option<FlowSnapshot>, Option<FlowAction>) {
        let availability = state.availability();
        let decision = state
            .input
            .physical_down(trigger, at_ms, availability);
        let mut action = None;
        let snapshot = Flow::apply_decision_locked(state, decision, start, &mut action);
        (snapshot, action)
    }

    fn up(
        state: &mut FlowState,
        trigger: &str,
        at_ms: u64,
    ) -> (Option<FlowSnapshot>, Option<FlowAction>) {
        let decision = state.input.physical_up(trigger, at_ms);
        let mut action = None;
        let snapshot = Flow::apply_decision_locked(state, decision, None, &mut action);
        (snapshot, action)
    }

    #[test]
    fn queued_sub_700_up_latches_then_startup_enters_recording() {
        let mut state = FlowState::default();
        let (_, action) = down(
            &mut state,
            "F8",
            1_000,
            Some(session("session-a", Mode::Light, 11)),
        );
        assert!(matches!(action, Some(FlowAction::Start(_))));

        let (snapshot, action) = up(&mut state, "F8", 1_699);
        assert!(action.is_none());
        assert_eq!(snapshot.unwrap().input, Some(InputDisposition::Latched));

        let completion = Flow::apply_capture_completion_locked(
            &mut state,
            "session-a",
            Ok(flight("record-a", Mode::Light)),
        );
        assert!(completion.action.is_none());
        assert_eq!(completion.snapshot.unwrap().phase, FlowPhase::Recording);
        assert!(matches!(
            &state.runtime,
            RuntimeState::Recording {
                session: SessionContext {
                    input: InputDisposition::Latched,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn exact_700_up_dispatches_one_stop_after_startup() {
        let mut state = FlowState::default();
        let _ = down(
            &mut state,
            "F8",
            5_000,
            Some(session("session-a", Mode::Light, 12)),
        );

        let (_, action) = up(&mut state, "F8", 5_700);
        assert!(matches!(action, Some(FlowAction::DisarmEscape)));
        let (_, duplicate_up) = up(&mut state, "F8", 5_701);
        assert!(duplicate_up.is_none());

        let completion = Flow::apply_capture_completion_locked(
            &mut state,
            "session-a",
            Ok(flight("record-a", Mode::Light)),
        );
        assert!(matches!(completion.action, Some(FlowAction::Stop { .. })));
        assert!(matches!(&state.runtime, RuntimeState::Processing { .. }));

        let duplicate = Flow::apply_capture_completion_locked(
            &mut state,
            "session-a",
            Ok(flight("duplicate", Mode::Light)),
        );
        assert!(duplicate.action.is_none());
        assert!(duplicate.snapshot.is_none());
        assert!(duplicate.stale.is_some());
        assert!(matches!(&state.runtime, RuntimeState::Processing { .. }));
    }

    #[test]
    fn second_key_and_escape_stop_the_original_session_mode() {
        let mut state = FlowState::default();
        let mut original = session("advanced", Mode::Advanced, 20);
        original.force_clean = true;
        let _ = down(&mut state, "F8", 0, Some(original));
        let _ = Flow::apply_capture_completion_locked(
            &mut state,
            "advanced",
            Ok(flight("record-advanced", Mode::Advanced)),
        );

        let (_, action) = down(&mut state, "F9", 100, None);
        match action {
            Some(FlowAction::Stop {
                session_id,
                in_flight,
            }) => {
                assert_eq!(session_id, "advanced");
                assert!(matches!(in_flight.mode, Mode::Advanced));
            }
            _ => panic!("second dictation Down must stop the original session"),
        }

        let mut state = FlowState::default();
        let _ = down(
            &mut state,
            "F8",
            0,
            Some(session("escape-owned", Mode::Drafting, 21)),
        );
        let _ = Flow::apply_capture_completion_locked(
            &mut state,
            "escape-owned",
            Ok(flight("record-draft", Mode::Drafting)),
        );
        let availability = state.availability();
        let decision = state.input.escape(availability);
        let mut action = None;
        let _ = Flow::apply_decision_locked(&mut state, decision, None, &mut action);
        assert!(matches!(
            action,
            Some(FlowAction::Stop {
                session_id,
                in_flight: InFlight {
                    mode: Mode::Drafting,
                    ..
                },
            }) if session_id == "escape-owned"
        ));
    }

    #[test]
    fn processing_down_is_busy_and_never_starts() {
        let mut state = FlowState::default();
        state.runtime = RuntimeState::Processing {
            session: session("busy", Mode::Light, 30),
            record_id: "record-busy".to_owned(),
        };
        state.snapshot.session_id = Some("busy".to_owned());
        state.snapshot.phase = FlowPhase::Processing;

        let (snapshot, action) = down(&mut state, "F9", 100, None);
        assert!(action.is_none());
        let snapshot = snapshot.expect("busy notice revision");
        assert_eq!(snapshot.phase, FlowPhase::Processing);
        assert_eq!(snapshot.notice.unwrap().code, "session_busy");
        assert!(matches!(
            &state.runtime,
            RuntimeState::Processing { session, .. } if session.id == "busy"
        ));
    }

    #[test]
    fn stale_capture_completion_cannot_replace_current_start() {
        let mut state = FlowState::default();
        let _ = down(
            &mut state,
            "F9",
            0,
            Some(session("current", Mode::Drafting, 40)),
        );
        let revision = state.snapshot.revision;

        let stale = Flow::apply_capture_completion_locked(
            &mut state,
            "old-session",
            Ok(flight("old-record", Mode::Light)),
        );
        assert!(stale.snapshot.is_none());
        assert!(stale.action.is_none());
        assert_eq!(stale.stale.unwrap().record_id, "old-record");
        assert_eq!(state.snapshot.revision, revision);
        assert!(matches!(
            &state.runtime,
            RuntimeState::Starting { session, .. } if session.id == "current"
        ));
    }

    #[test]
    fn stale_mic_generation_is_ignored_without_revision() {
        let mut state = FlowState::default();
        let _ = down(
            &mut state,
            "F8",
            0,
            Some(session("mic", Mode::Light, 50)),
        );
        let revision = state.snapshot.revision;

        assert!(Flow::apply_mic_ready_locked(&mut state, 49, 123).is_none());
        assert_eq!(state.snapshot.revision, revision);
        assert_eq!(state.snapshot.mic, MicPhase::Waking);

        let snapshot = Flow::apply_mic_ready_locked(&mut state, 50, 124)
            .expect("matching generation becomes live");
        assert_eq!(snapshot.revision, revision + 1);
        assert_eq!(snapshot.mic, MicPhase::Live);
        assert_eq!(snapshot.mic_ready_ms, Some(124));
    }
}
