//! LLM provider abstraction for Clippy cleanup.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub mod gemini;
pub mod groq;
pub mod openai;
pub mod prompts;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClippyMode {
    Light,
    Advanced,
    /// "Drafting" — user gives a brief, LLM drafts a polished output (longer,
    /// more transformative than Advanced).
    Drafting,
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("missing API key for provider {0}")]
    MissingKey(&'static str),
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("network error: {0}")]
    Network(String),
    #[error("decode error: {0}")]
    Decode(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmOutput {
    pub text: String,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn name(&self) -> &'static str;

    /// How long the live dictation path should wait on this provider before
    /// giving up and pasting the raw transcript.
    ///
    /// This exists because a single shared deadline is wrong: Groq's Llama
    /// answers in 1-3s, while Gemini's thinking phase alone can outlast the
    /// old flat 8s wall — which is exactly why every Gemini cleanup used to
    /// come back as `clippy_timeout`. Providers that need more room say so.
    fn timeout_hint(&self) -> std::time::Duration {
        std::time::Duration::from_secs(8)
    }

    async fn complete(
        &self,
        system: &str,
        user: &str,
        temperature: f32,
    ) -> Result<LlmOutput, LlmError>;
}

/// A provider with a second provider behind it. When the first one fails —
/// Groq's free tier refuses anything over 8,000 tokens a minute on GPT-OSS
/// (a 10-minute transcript is enough) and caps it at 100 requests a day — the
/// same request goes to the backup instead of handing back the raw text.
pub struct FallbackLlm {
    pub primary: Box<dyn LlmProvider>,
    pub backup: Box<dyn LlmProvider>,
}

#[async_trait]
impl LlmProvider for FallbackLlm {
    fn name(&self) -> &'static str {
        self.primary.name()
    }

    /// Room for a fast failure on the first provider plus a full answer from
    /// the second.
    fn timeout_hint(&self) -> std::time::Duration {
        self.primary.timeout_hint() + self.backup.timeout_hint()
    }

    async fn complete(
        &self,
        system: &str,
        user: &str,
        temperature: f32,
    ) -> Result<LlmOutput, LlmError> {
        match self.primary.complete(system, user, temperature).await {
            Ok(out) => Ok(out),
            Err(first) => {
                tracing::warn!(
                    primary = self.primary.name(),
                    backup = self.backup.name(),
                    error = %first,
                    "LLM request failed; trying the backup provider"
                );
                self.backup.complete(system, user, temperature).await.map_err(|second| {
                    LlmError::Network(format!(
                        "{} failed ({first}); {} failed too ({second})",
                        self.primary.name(),
                        self.backup.name()
                    ))
                })
            }
        }
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;

    struct Fixed(&'static str, Result<&'static str, u16>);

    #[async_trait]
    impl LlmProvider for Fixed {
        fn name(&self) -> &'static str {
            self.0
        }
        async fn complete(&self, _: &str, _: &str, _: f32) -> Result<LlmOutput, LlmError> {
            match self.1 {
                Ok(t) => Ok(LlmOutput { text: t.into(), usage: None }),
                Err(status) => Err(LlmError::Http { status, body: "nope".into() }),
            }
        }
    }

    #[tokio::test]
    async fn backup_answers_when_the_primary_fails() {
        let f = FallbackLlm {
            primary: Box::new(Fixed("groq", Err(413))),
            backup: Box::new(Fixed("gemini", Ok("cleaned"))),
        };
        assert_eq!(f.complete("s", "u", 0.2).await.unwrap().text, "cleaned");
    }

    #[tokio::test]
    async fn primary_answer_wins() {
        let f = FallbackLlm {
            primary: Box::new(Fixed("groq", Ok("fast"))),
            backup: Box::new(Fixed("gemini", Ok("slow"))),
        };
        assert_eq!(f.complete("s", "u", 0.2).await.unwrap().text, "fast");
    }

    #[tokio::test]
    async fn both_failing_names_both() {
        let f = FallbackLlm {
            primary: Box::new(Fixed("groq", Err(429))),
            backup: Box::new(Fixed("gemini", Err(503))),
        };
        let e = f.complete("s", "u", 0.2).await.err().unwrap().to_string();
        assert!(e.contains("groq failed") && e.contains("gemini failed too"), "{e}");
    }
}
