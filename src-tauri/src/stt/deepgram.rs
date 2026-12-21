//! Deepgram pre-recorded transcription client. Binary POST -> /v1/listen.

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::fs;

use super::{SttError, SttOptions, SttProvider, Transcript};

const ENDPOINT: &str = "https://api.deepgram.com/v1/listen";
/// Deepgram's best pre-recorded model (Dec 2026). Flux is newer but is a
/// streaming model for voice agents, not for files.
pub const DEFAULT_MODEL: &str = "nova-3";
/// Deepgram's hosted Whisper. Deepgram's "whisper-large" is Whisper Large
/// **v2**, not v3 (their docs: "whisper-large (defaults to large-v2)"); Groq
/// is the place for v3. Deepgram adds speaker labels and word timings on top.
pub const WHISPER_MODEL: &str = "whisper-large";

/// Models this client knows how to call.
pub fn is_supported_model(model: &str) -> bool {
    model.starts_with("nova-") || model.starts_with("whisper")
}

/// Query parameters for one request, apart from the key and the body.
///
/// Every Deepgram model assumes English unless told otherwise, which is why
/// Nova-3 used to miss Hindi words in mixed speech. With no language hint we
/// now ask for what Whisper does by default: Nova-3 gets `language=multi`
/// (its code-switching mode) and Whisper gets `detect_language=true`.
/// Speaker labels: Nova uses the current diarizer via `diarize_model=latest`;
/// Whisper takes the classic `diarize=true`, the form its docs list.
pub fn query_params(model: &str, language: Option<&str>, diarize: bool) -> Vec<(&'static str, String)> {
    let whisper = model.starts_with("whisper");
    let mut q: Vec<(&'static str, String)> =
        vec![("model", model.to_string()), ("smart_format", "true".to_string())];
    match language {
        Some(lang) => q.push(("language", lang.to_string())),
        None if whisper => q.push(("detect_language", "true".to_string())),
        None if model.starts_with("nova-3") => q.push(("language", "multi".to_string())),
        None => {}
    }
    if diarize {
        if whisper {
            q.push(("diarize", "true".to_string()));
        } else {
            q.push(("diarize_model", "latest".to_string()));
        }
    }
    q
}
const TIMEOUT: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

/// Process-wide pooled client. Previously a fresh `reqwest::Client` was built
/// for EVERY recording, so every dictation paid a full DNS + TCP + TLS
/// handshake to api.deepgram.com with zero connection reuse — a real chunk of
/// the intermittent tail latency, especially from a high-RTT link. A shared
/// client keeps warm keep-alive connections in its pool, so back-to-back
/// dictations skip the handshake entirely. Cloning it is cheap (it's an Arc)
/// and the pool is shared across clones. Key/model stay per-request, so one
/// client serves every user and model.
static SHARED_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

fn shared_client() -> reqwest::Client {
    SHARED_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .expect("reqwest client construction is infallible with default config")
        })
        .clone()
}

pub struct DeepgramStt {
    client: reqwest::Client,
    api_key: String,
    model: String,
}

impl DeepgramStt {
    pub fn with_model(api_key: String, model: String) -> Self {
        Self {
            client: shared_client(),
            api_key,
            model,
        }
    }
}

#[derive(Deserialize)]
struct DeepgramResponse {
    metadata: Option<DeepgramMetadata>,
    results: DeepgramResults,
}

#[derive(Deserialize)]
struct DeepgramMetadata {
    duration: Option<f64>,
}

#[derive(Deserialize)]
struct DeepgramResults {
    channels: Vec<DeepgramChannel>,
}

#[derive(Deserialize)]
struct DeepgramChannel {
    alternatives: Vec<DeepgramAlternative>,
    #[serde(default)]
    detected_language: Option<String>,
}

#[derive(Deserialize)]
struct DeepgramAlternative {
    transcript: String,
    /// Present on every response; carries `speaker` per word once diarization
    /// is on. We only read it when we asked for speakers.
    #[serde(default)]
    words: Vec<DeepgramWord>,
}

#[derive(Deserialize)]
struct DeepgramWord {
    /// `punctuated_word` appears when smart_format/punctuate is on (it always
    /// is for us) and is what a reader wants; `word` is the bare token.
    #[serde(default)]
    punctuated_word: Option<String>,
    #[serde(default)]
    word: Option<String>,
    #[serde(default)]
    speaker: Option<i64>,
    #[serde(default)]
    start: Option<f64>,
    #[serde(default)]
    end: Option<f64>,
}

#[async_trait]
impl SttProvider for DeepgramStt {
    fn name(&self) -> &'static str {
        "deepgram"
    }

    async fn transcribe(
        &self,
        wav_path: &Path,
        opts: &SttOptions,
    ) -> Result<Transcript, SttError> {
        let bytes = fs::read(wav_path).await?;
        // Per-request deadline scaled to the file; overrides the client's
        // 90 s fallback, which a long meeting upload would blow through.
        // Deepgram's hosted Whisper is far slower than Nova (minutes for a
        // 10-minute file), so it gets up to Deepgram's own 10-minute limit;
        // the caller decides how long it is actually willing to wait.
        let deadline = if self.model.starts_with("whisper") {
            Duration::from_secs(585)
        } else {
            super::scaled_request_timeout(bytes.len() as u64)
        };
        // `diarize_model` both enables diarization and pins the version in one
        // parameter; `latest` keeps Nova on Deepgram's current speaker model.
        // Pre-recorded diarization is included in the base rate (Deepgram
        // pricing, Dec 2026); only streaming charges extra for it.
        let params = query_params(&self.model, opts.language(), opts.diarize);
        let req = self
            .client
            .post(ENDPOINT)
            .timeout(deadline)
            .query(&params)
            .header("Authorization", format!("Token {}", self.api_key))
            .header("Content-Type", super::mime_for_audio(wav_path))
            .body(bytes);

        let resp = req
            .send()
            .await
            .map_err(|e| SttError::Network(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SttError::Http { status: status.as_u16(), body });
        }

        let parsed: DeepgramResponse = resp
            .json()
            .await
            .map_err(|e| SttError::Decode(e.to_string()))?;

        let first_channel = parsed.results.channels.into_iter().next();
        let language = first_channel
            .as_ref()
            .and_then(|c| c.detected_language.clone())
            .or_else(|| opts.language.clone());
        let alternative = first_channel.and_then(|c| c.alternatives.into_iter().next());

        let duration_seconds = parsed.metadata.and_then(|m| m.duration);
        let Some(alt) = alternative else {
            return Ok(Transcript::plain(String::new(), language, duration_seconds));
        };

        // Speaker labels, when we asked for them and Deepgram actually returned
        // per-word speakers. Falling back to the flat transcript is deliberate:
        // a mono recording of one person yields no speaker split, and that must
        // read as a normal transcript rather than an error.
        if opts.diarize {
            let turns = super::turns_from_words(alt.words.into_iter().filter_map(|w| {
                let speaker = w.speaker?;
                let word = w.punctuated_word.or(w.word)?;
                Some((speaker.to_string(), word, w.start, w.end))
            }));
            if !turns.is_empty() {
                return Ok(Transcript {
                    text: super::render_turns(&turns),
                    language,
                    duration_seconds,
                    speakers: Some(turns),
                });
            }
            tracing::info!("diarization requested but Deepgram returned no speaker labels");
        }

        Ok(Transcript::plain(alt.transcript, language, duration_seconds))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(q: &[(&'static str, String)], k: &str, v: &str) -> bool {
        q.iter().any(|(a, b)| *a == k && b == v)
    }

    #[test]
    fn nova3_without_a_hint_uses_multilingual_mode() {
        let q = query_params("nova-3", None, false);
        assert!(has(&q, "language", "multi"));
        assert!(!q.iter().any(|(k, _)| *k == "diarize_model"));
    }

    #[test]
    fn a_language_hint_wins() {
        let q = query_params("nova-3", Some("en"), true);
        assert!(has(&q, "language", "en"));
        assert!(!has(&q, "language", "multi"));
        assert!(has(&q, "diarize_model", "latest"));
    }

    #[test]
    fn whisper_detects_language_and_uses_classic_diarize() {
        let q = query_params("whisper-large", None, true);
        assert!(has(&q, "model", "whisper-large"));
        assert!(has(&q, "detect_language", "true"));
        assert!(has(&q, "diarize", "true"));
        assert!(!q.iter().any(|(k, _)| *k == "language" || *k == "diarize_model"));
    }

    #[test]
    fn supported_models() {
        assert!(is_supported_model("nova-3"));
        assert!(is_supported_model("whisper-large"));
        assert!(!is_supported_model("scribe_v2"));
    }
}
