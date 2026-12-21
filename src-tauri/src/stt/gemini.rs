//! Google Gemini Transcribe 1 (`gemini-transcribe-1`), pre-recorded audio.
//!
//! Uses the Interactions API with the audio inline (base64), per Google's
//! "Audio transcription" guide (checked 21 Dec 2026):
//! - up to 8 hours per request for plain transcription;
//! - speaker labels (up to 8 speakers) only on audio up to 15 minutes, in
//!   `verbatim` mode;
//! - inline payloads up to 100 MB;
//! - free tier: 30 requests a minute, 300 a day, 100,000 tokens a minute
//!   (audio is ~25 tokens a second, so about an hour of audio a minute).
//!   Free-tier content may be used by Google to improve its products; the
//!   paid tier ($0.19/h) excludes it.
//!
//! We always ask for `verbatim`. Google's `smart` mode also strips fillers,
//! but it obeys spoken editing commands by default ("make it more
//! professional"), which would rewrite dictations that are instructions
//! meant for another AI.

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use tokio::fs;

use super::{SttError, SttOptions, SttProvider, Transcript};

const ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1beta/interactions";
/// Pins the response shape the parser below was written against.
const API_REVISION: &str = "2026-05-20";
pub const DEFAULT_MODEL: &str = "gemini-transcribe-1";
/// Speaker labels are only offered on recordings up to this long.
pub const DIARIZE_MAX_SECS: f64 = 15.0 * 60.0;
/// Raw bytes we inline. Base64 grows data by 4/3, and the request may be at
/// most 100 MB, so stay comfortably under ~75 MB of audio.
const MAX_INLINE_BYTES: u64 = 70 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

static SHARED_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

fn shared_client() -> reqwest::Client {
    SHARED_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .expect("reqwest client construction is infallible with default config")
        })
        .clone()
}

pub struct GeminiStt {
    client: reqwest::Client,
    api_key: String,
    model: String,
}

impl GeminiStt {
    pub fn with_model(api_key: String, model: String) -> Self {
        Self { client: shared_client(), api_key, model }
    }
}

/// Gemini's own MIME names; it lists `audio/m4a` and `audio/mp3` rather than
/// the `audio/mp4` / `audio/mpeg` the other providers take.
fn gemini_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("m4a") | Some("mp4") => "audio/m4a",
        Some("mp3") | Some("mpga") | Some("mpeg") => "audio/mp3",
        Some("aac") => "audio/aac",
        Some("ogg") | Some("oga") => "audio/ogg",
        Some("opus") => "audio/opus",
        Some("flac") => "audio/flac",
        Some("webm") => "audio/webm",
        Some("aif") | Some("aiff") => "audio/aiff",
        _ => "audio/wav",
    }
}

/// The request body. Split out so the shape is unit-tested.
pub fn request_body(model: &str, b64: &str, mime: &str, opts: &SttOptions) -> Value {
    let mut config = serde_json::Map::new();
    if let Some(lang) = opts.language() {
        config.insert("language_codes".into(), json!([lang]));
    }
    let mut mode = json!({ "type": "verbatim" });
    if opts.diarize {
        mode["diarization_mode"] = json!("speaker");
        // Segment start/end times, so the conversation reader can show them.
        mode["timestamp_granularities"] = json!(["word"]);
    }
    config.insert("mode".into(), mode);
    json!({
        "model": model,
        "input": [{ "type": "audio", "data": b64, "mime_type": mime }],
        "generation_config": { "transcription_config": Value::Object(config) },
    })
}

/// "1.250s" → 1.25.
fn offset_secs(v: Option<&Value>) -> Option<f64> {
    let s = v?.as_str()?;
    s.trim_end_matches('s').parse::<f64>().ok()
}

/// What we read back: the text, and speaker-labelled pieces when present.
#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub text: String,
    /// (speaker id, text, start, end)
    pub words: Vec<(String, String, Option<f64>, Option<f64>)>,
    pub language: Option<String>,
}

/// Read an Interactions response. Accepts the documented `steps[].content[]`
/// shape, the older `outputs[]` shape, and a top-level `output_text`.
pub fn parse_response(v: &Value) -> Parsed {
    let mut out = Parsed::default();
    let mut texts: Vec<String> = Vec::new();
    let mut contents: Vec<&Value> = Vec::new();
    if let Some(steps) = v.get("steps").and_then(|s| s.as_array()) {
        for step in steps {
            if let Some(c) = step.get("content").and_then(|c| c.as_array()) {
                contents.extend(c.iter());
            }
        }
    }
    if let Some(outputs) = v.get("outputs").and_then(|o| o.as_array()) {
        contents.extend(outputs.iter());
    }
    for c in contents {
        if c.get("type").and_then(|t| t.as_str()).unwrap_or("text") != "text" {
            continue;
        }
        if let Some(t) = c.get("text").and_then(|t| t.as_str()) {
            texts.push(t.to_string());
        }
        for a in c.get("annotations").and_then(|a| a.as_array()).into_iter().flatten() {
            if a.get("type").and_then(|t| t.as_str()) != Some("word_info") {
                continue;
            }
            if out.language.is_none() {
                out.language = a.get("language_code").and_then(|l| l.as_str()).map(str::to_string);
            }
            let Some(speaker) = a.get("speaker").and_then(|s| s.as_str()) else { continue };
            let Some(word) = a.get("text").and_then(|t| t.as_str()) else { continue };
            out.words.push((
                speaker.to_string(),
                word.to_string(),
                offset_secs(a.get("start_offset")),
                offset_secs(a.get("end_offset")),
            ));
        }
    }
    out.text = if texts.is_empty() {
        v.get("output_text").and_then(|t| t.as_str()).unwrap_or("").to_string()
    } else {
        texts.join("\n")
    };
    out.text = out.text.trim().to_string();
    out
}

/// Length of a 16-bit WAV from its size, for the 15-minute speaker limit.
fn wav_seconds(path: &Path) -> Option<f64> {
    let r = hound::WavReader::open(path).ok()?;
    let spec = r.spec();
    let frames = r.duration() as f64;
    (spec.sample_rate > 0).then(|| frames / spec.sample_rate as f64)
}

#[async_trait]
impl SttProvider for GeminiStt {
    fn name(&self) -> &'static str {
        "gemini"
    }

    async fn transcribe(&self, path: &Path, opts: &SttOptions) -> Result<Transcript, SttError> {
        let bytes = fs::read(path).await?;
        if bytes.len() as u64 > MAX_INLINE_BYTES {
            return Err(SttError::FileTooLarge { bytes: bytes.len() as u64, max: MAX_INLINE_BYTES });
        }
        let secs = wav_seconds(path);
        if opts.diarize && secs.is_some_and(|s| s > DIARIZE_MAX_SECS) {
            return Err(SttError::Http {
                status: 400,
                body: "Gemini Transcribe labels speakers only on recordings up to 15 minutes".into(),
            });
        }
        let deadline = super::scaled_request_timeout(bytes.len() as u64) + Duration::from_secs(60);
        let body = request_body(&self.model, &STANDARD.encode(&bytes), gemini_mime(path), opts);
        drop(bytes);

        let resp = self
            .client
            .post(ENDPOINT)
            .timeout(deadline)
            .header("x-goog-api-key", &self.api_key)
            .header("Api-Revision", API_REVISION)
            .json(&body)
            .send()
            .await
            .map_err(|e| SttError::Network(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SttError::Http { status: status.as_u16(), body });
        }
        let v: Value = resp.json().await.map_err(|e| SttError::Decode(e.to_string()))?;
        if let Some(state) = v.get("status").and_then(|s| s.as_str()) {
            if state != "completed" {
                return Err(SttError::Decode(format!("interaction not completed (status {state})")));
            }
        }
        let parsed = parse_response(&v);
        if opts.diarize && !parsed.words.is_empty() {
            let turns = super::turns_from_words(parsed.words);
            if !turns.is_empty() {
                return Ok(Transcript {
                    text: super::render_turns(&turns),
                    language: parsed.language,
                    duration_seconds: secs,
                    speakers: Some(turns),
                });
            }
        }
        Ok(Transcript::plain(parsed.text, parsed.language.or_else(|| opts.language.clone()), secs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_request_is_verbatim_with_auto_language() {
        let b = request_body("gemini-transcribe-1", "AAA", "audio/wav", &SttOptions::default());
        assert_eq!(b["model"], "gemini-transcribe-1");
        assert_eq!(b["input"][0]["type"], "audio");
        assert_eq!(b["input"][0]["mime_type"], "audio/wav");
        let cfg = &b["generation_config"]["transcription_config"];
        assert_eq!(cfg["mode"]["type"], "verbatim");
        assert!(cfg.get("language_codes").is_none(), "omitted = auto-detect + code-switching");
        assert!(cfg["mode"].get("diarization_mode").is_none());
    }

    #[test]
    fn diarized_request_asks_for_speakers() {
        let o = SttOptions { language: Some("en-IN".into()), diarize: true };
        let b = request_body("gemini-transcribe-1", "AAA", "audio/m4a", &o);
        let cfg = &b["generation_config"]["transcription_config"];
        assert_eq!(cfg["mode"]["diarization_mode"], "speaker");
        assert_eq!(cfg["language_codes"][0], "en-IN");
    }

    #[test]
    fn parses_the_documented_steps_shape_with_speakers() {
        let v: Value = serde_json::from_str(
            r#"{"id":"interactions/abc","status":"completed","steps":[{"id":"s1","type":"model_output","content":[{"type":"text","text":"Hello world. Hi.","annotations":[
              {"type":"word_info","text":"Hello world.","speaker":"spk:0","language_code":"en","start_offset":"0.100s","end_offset":"0.800s"},
              {"type":"word_info","text":"Hi.","speaker":"spk:1","start_offset":"1.0s","end_offset":"1.2s"}]}]}]}"#,
        )
        .unwrap();
        let p = parse_response(&v);
        assert_eq!(p.text, "Hello world. Hi.");
        assert_eq!(p.language.as_deref(), Some("en"));
        assert_eq!(p.words.len(), 2);
        assert_eq!(p.words[0], ("spk:0".into(), "Hello world.".into(), Some(0.1), Some(0.8)));
        let turns = crate::stt::turns_from_words(p.words);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].speaker, "Speaker 2");
    }

    #[test]
    fn parses_outputs_and_output_text_shapes() {
        let v: Value = serde_json::from_str(r#"{"outputs":[{"type":"text","text":" one "}]}"#).unwrap();
        assert_eq!(parse_response(&v).text, "one");
        let v: Value = serde_json::from_str(r#"{"output_text":"two"}"#).unwrap();
        assert_eq!(parse_response(&v).text, "two");
    }

    #[test]
    fn mime_names() {
        assert_eq!(gemini_mime(Path::new("a.m4a")), "audio/m4a");
        assert_eq!(gemini_mime(Path::new("a.MP3")), "audio/mp3");
        assert_eq!(gemini_mime(Path::new("a.wav")), "audio/wav");
    }
}
