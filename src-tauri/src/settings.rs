//! User settings — defaults the app boots with, mutated via the settings UI.
//!
//! Persisted on the JS side via `tauri-plugin-store`. The Rust side reads them
//! through commands when needed (e.g. flow.rs reads hotkey strings + Clippy mode).

use serde::{Deserialize, Serialize};

use crate::llm::ClippyMode;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    // ── Hotkeys ────────────────────────────────────────────────────────────
    pub light_hotkey: String,
    pub advanced_hotkey: String,
    /// Drafting mode — user gives a brief, LLM drafts a polished output.
    pub drafting_hotkey: String,

    /// Compatibility-only fields from the pre-adaptive hotkey model. They are
    /// still serialized so old settings round-trip, but registration and flow
    /// interpretation intentionally ignore them.
    pub sticky_light: bool,
    pub sticky_advanced: bool,
    pub sticky_drafting: bool,

    /// Compatibility-only legacy sticky bindings. They are not registered.
    pub light_sticky_hotkey: String,
    pub advanced_sticky_hotkey: String,
    pub drafting_sticky_hotkey: String,

    /// Force-clean variant of the Light hotkey. Pressing it triggers
    /// F8 with `auto_clean_in_light` overridden to TRUE for this single
    /// invocation — doesn't persist. Used when the user normally wants
    /// raw F8 output but occasionally needs a cleaned version on-demand.
    /// The sticky field remains serialized for backward compatibility only.
    #[serde(default = "default_force_clean_hotkey")]
    pub force_clean_hotkey: String,
    #[serde(default = "default_force_clean_sticky_hotkey")]
    pub force_clean_sticky_hotkey: String,

    /// Global "show / hide the main window" combo. NOT a dictation binding —
    /// it never starts a recording, so it is registered on its own path and
    /// carries no Mode. Empty string disables it.
    #[serde(default = "default_toggle_window_hotkey")]
    pub toggle_window_hotkey: String,

    /// Pause / resume the dictation that is already running. NOT a dictation
    /// binding — it never starts or ends a recording, so like
    /// `toggle_window_hotkey` it carries no Mode and registers on its own path.
    ///
    /// Default is the start key plus Control (`Ctrl+Option+Space` on macOS,
    /// `Ctrl+F8` on Windows), so there is one thing to remember: "add Control to
    /// pause". A modifier-only chord cannot be registered as a global shortcut,
    /// which is why Control+Option alone is not the binding. Empty disables it.
    #[serde(default = "default_pause_hotkey")]
    pub pause_hotkey: String,

    // ── Cleanup behaviour per mode ────────────────────────────────────────
    // Whether each mode runs the LLM cleanup step. Light defaults to OFF
    // (raw Whisper transcript is good enough; user can opt in). Advanced
    // and Drafting default to ON because their whole purpose is the
    // transformative LLM pass.
    pub auto_clean_in_light: bool,
    pub auto_clean_in_advanced: bool,
    pub auto_clean_in_drafting: bool,

    /// Auto-name each recording with a one-line LLM descriptor after the
    /// pipeline finishes (parallel track — never blocks paste). Costs ~a
    /// sentence of tokens per recording.
    #[serde(default = "default_true")]
    pub auto_title: bool,

    /// Provider + model for the auto-title call. Deliberately independent of
    /// `llm_provider`/`llm_model`: naming a note is a tiny, latency-tolerant
    /// job that suits the cheapest fast model, and nobody should have to
    /// downgrade their cleanup model to get cheap titles. Defaults to Groq's
    /// 8B — the key nearly every install already has.
    #[serde(default = "default_title_provider")]
    pub title_provider: String,
    #[serde(default = "default_title_model")]
    pub title_model: String,

    // ── Models ────────────────────────────────────────────────────────────
    // Simplified May 2026: ONE STT choice + ONE LLM choice. All three modes
    // use the same LLM client; only the system prompt
    // differs per mode. Old per-mode fields kept for backwards compat but
    // ignored by the flow layer.
    pub stt_provider: String,
    pub stt_model: String,
    pub llm_provider: String,
    pub llm_model: String,
    #[serde(default = "default_draft_llm_provider")]
    pub draft_llm_provider: String,
    #[serde(default = "default_draft_llm_model")]
    pub draft_llm_model: String,
    pub language_hint: Option<String>,

    /// Mic noise reduction applied to the recorded WAV before STT (fan hum /
    /// whir from laptop built-in mics). "off" | "on" (90 Hz rumble high-pass)
    /// | "aggressive" (high-pass + RNNoise). The raw recording on disk is
    /// never modified — only the audio sent to the STT provider. Applies to
    /// hotkey recordings, not uploaded files.
    #[serde(default = "default_noise_reduction")]
    pub noise_reduction: String,

    // ── Input device ───────────────────────────────────────────────────────
    /// Which microphone to record from, by cpal device name. `None` (and the
    /// empty string, which is what the UI's "System default" option sends)
    /// means "whatever the OS default is" — byte-identical to the behaviour
    /// before the picker existed.
    ///
    /// Resolution is deliberately forgiving: if the saved device isn't present
    /// when the hotkey is pressed (mic switched off, Bluetooth unpaired — the
    /// normal case for an external mic), we fall back to the system default and
    /// keep recording rather than failing. See `audio::resolve_input_device`.
    #[serde(default)]
    pub input_device: Option<String>,

    /// Boost audio that came in too quiet before sending it for transcription.
    /// On by default: a quiet recording doesn't fail loudly, it comes back with
    /// words silently missing, and peak-normalising costs nothing measurable.
    /// The saved recording is never modified — only the copy that is uploaded.
    #[serde(default = "default_true")]
    pub auto_gain: bool,

    // Legacy per-mode fields. Kept so old settings.json files still
    // deserialize cleanly. New code uses llm_provider / llm_model.
    #[serde(default)]
    pub clippy_light_model: String,
    #[serde(default)]
    pub clippy_advanced_model: String,
    #[serde(default)]
    pub clippy_drafting_model: String,
    #[serde(default)]
    pub light_provider: String,
    #[serde(default)]
    pub advanced_provider: String,
    #[serde(default)]
    pub drafting_provider: String,

    // ── Retention ──────────────────────────────────────────────────────────
    pub retention_days: u32,
    pub retention_max_mb: u64,

    // ── System integration ─────────────────────────────────────────────────
    pub autostart: bool,

    /// When true (default): main window stays hidden on launch — only the
    /// Clippy floater + tray icon show up. User clicks tray or double-clicks
    /// Clippy to open the main window. When false: open the main window on
    /// startup like a normal app.
    #[serde(default = "default_open_silently")]
    pub open_silently: bool,

    // ── Audio cues (filename within %APPDATA%/com.wispr-fox.app/sounds/) ──
    /// Empty string = use built-in generated tone.
    pub start_sound: String,
    pub stop_sound: String,
    pub cues_enabled: bool,

    // ── Look & feel ────────────────────────────────────────────────────────
    /// "auto" | "light" | "dark" | "retro"
    pub theme: String,

    // ── Injection behaviour ────────────────────────────────────────────────
    /// When true: if the user has navigated to a different app during the
    /// LLM gap, yank focus back to where they started speaking and inject
    /// there. When false (default): respect the new app, deliver the result
    /// silently to the clipboard and show a Clippy bubble. Off by default
    /// because pulling Chrome (or whatever) back to Outlook feels hostile.
    #[serde(default)]
    pub pull_back_on_navigation: bool,

    /// When true (default): after every successful dictation, leave the
    /// cleaned text on the clipboard so the user can Ctrl+V it again
    /// anywhere — even if injection already pasted it once. Sacrifices the
    /// user's prior clipboard contents (no restore-to-prior). When false:
    /// restore prior clipboard ~800ms after paste (legacy behaviour).
    #[serde(default = "default_keep_in_clipboard")]
    pub keep_in_clipboard: bool,

    /// When true (default): F9 drafting reads the foreground app's process
    /// name + window title at hotkey-down time, classifies it into a coarse
    /// bucket (email / chat / social / doc / code / AI), and nudges the
    /// LLM's tone to match (formal email, casual WhatsApp message, punchy
    /// LinkedIn post, etc.). Only the bucket NAME is sent to the LLM —
    /// never the raw process or title. Disable if you want the LLM to
    /// pick the register from your brief's content alone.
    #[serde(default = "default_adapt_to_app")]
    pub adapt_to_app: bool,

    // ── Custom prompts (override built-in defaults) ───────────────────────
    // Empty string = use the baked-in default from prompts.rs.
    // Set via Settings UI. Reset button clears these strings.
    #[serde(default)]
    pub custom_light_prompt: String,
    #[serde(default)]
    pub custom_advanced_prompt: String,
    #[serde(default)]
    pub custom_drafting_prompt: String,
    #[serde(default)]
    pub custom_meeting_prompt: String,

    // ── Accounts + cross-device sync (v3.0.0) ─────────────────────────────
    /// This install's display name — shown to the user (and other signed-in
    /// devices) as "Desktop · <name>". Defaults to the machine hostname;
    /// editable in Settings → Account. Stamped onto every new recording row
    /// and the `devices` table's `name` column on sign-in/sync.
    #[serde(default = "default_device_name")]
    pub device_name: String,

    /// Last answer to the upload dialog's first question: `"voice_note"` or
    /// `"conversation"`. Preselected the next time the dialog opens.
    #[serde(default = "default_upload_kind")]
    pub upload_kind: String,

    /// When the chosen engine fails (a Groq rate limit, a bad key, a server
    /// error), try the next engine instead of failing the note. Order with
    /// Groq chosen: the picked Groq Whisper model, the other Groq Whisper
    /// model, then Deepgram. Conversations never fall back to Turbo.
    #[serde(default = "default_true")]
    pub stt_fallback: bool,

    /// Deepgram model used as the last fallback: `"nova-3"` (fast, the
    /// default) or `"whisper-large"` (Deepgram's hosted Whisper: closer to
    /// Groq's wording, but minutes per 10-minute part).
    #[serde(default = "default_stt_fallback_model")]
    pub stt_fallback_model: String,
}

fn default_stt_fallback_model() -> String {
    crate::stt::deepgram::DEFAULT_MODEL.to_string()
}

fn default_upload_kind() -> String {
    "voice_note".to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        // Platform-split hotkey defaults.
        //
        // Windows: F-keys are nearly always free system-wide. (F10 is the one
        // exception — Windows reserves it as the menu-activation key, which
        // stole focus to Outlook's ribbon, so it was retired in favour of F9.)
        //   F8 = transcribe (Light), F9 = draft (Drafting).
        //
        // macOS: the function row sends media/volume events by default, NOT
        // F8/F9 keycodes — so a global F8/F9 shortcut never fires (it just
        // plays/pauses music). Current defaults use one Option chord and fire
        // regardless of the "use F1/F2 as standard function keys" setting.
        // Existing Mac installs are migrated off F8/F9 by the frontend store.
        let mac = cfg!(target_os = "macos");
        Self {
            // macOS: ⌥Space dictates (F8's job) and ⇧⌥Space drafts (F9's job),
            // instead of ⌃⌥ three-key combos. Works out of the box (no "use
            // F-keys as standard" setting needed, unlike bare F8/F9).
            // Drafting was ⌥Enter until Nov 2026. That stole Excel's new line
            // inside a cell (Option+Enter), and a global shortcut always wins
            // over the focused app, so Enter combos are off the table.
            // Legacy sticky values below remain only so old settings round-trip;
            // the hotkey registrar deliberately ignores them.
            light_hotkey: if mac { "Alt+Space" } else { "F8" }.to_string(),
            advanced_hotkey: String::new(),
            drafting_hotkey: if mac { "Shift+Alt+Space" } else { "F9" }.to_string(),
            sticky_light: false,
            sticky_advanced: false,
            sticky_drafting: false,
            light_sticky_hotkey: if mac { "Super+Alt+Space" } else { "Super+F8" }.to_string(),
            advanced_sticky_hotkey: String::new(),
            drafting_sticky_hotkey: if mac { "Super+Shift+Alt+Space" } else { "Super+F9" }.to_string(),
            force_clean_hotkey: default_force_clean_hotkey(),
            force_clean_sticky_hotkey: default_force_clean_sticky_hotkey(),
            toggle_window_hotkey: default_toggle_window_hotkey(),
            pause_hotkey: default_pause_hotkey(),
            // F8 default OFF — raw Whisper is fast + accurate, no LLM tax.
            auto_clean_in_light: false,
            auto_clean_in_advanced: true,
            auto_clean_in_drafting: true,
            auto_title: true,
            title_provider: default_title_provider(),
            title_model: default_title_model(),
            // Simplified globals.
            // Large v3 for the wording; Turbo is the first fallback when Large
            // v3's free-tier hour runs out (each model has its own budget).
            stt_provider: "groq".to_string(),
            stt_model: "whisper-large-v3".to_string(),
            llm_provider: "groq".to_string(),
            llm_model: crate::llm::groq::DEFAULT_LIGHT_MODEL.to_string(),
            draft_llm_provider: default_draft_llm_provider(),
            draft_llm_model: default_draft_llm_model(),
            language_hint: None,
            noise_reduction: default_noise_reduction(),
            input_device: None,
            auto_gain: true,
            // Legacy per-mode fields — mirror the globals so any code that
            // still reads them gets a sane value.
            clippy_light_model: crate::llm::groq::DEFAULT_ADVANCED_MODEL.to_string(),
            clippy_advanced_model: crate::llm::groq::DEFAULT_ADVANCED_MODEL.to_string(),
            clippy_drafting_model: crate::llm::groq::DEFAULT_ADVANCED_MODEL.to_string(),
            light_provider: "groq".to_string(),
            advanced_provider: "groq".to_string(),
            drafting_provider: "groq".to_string(),
            retention_days: 3,
            retention_max_mb: 500,
            autostart: false,
            start_sound: String::new(),
            stop_sound: String::new(),
            cues_enabled: true,
            // Light by default — user feedback May 2026: many surfaces still
            // need dark-mode polish, so don't auto-flip on system dark.
            theme: "light".to_string(),
            custom_light_prompt: String::new(),
            custom_advanced_prompt: String::new(),
            custom_drafting_prompt: String::new(),
            custom_meeting_prompt: String::new(),
            pull_back_on_navigation: false,
            keep_in_clipboard: default_keep_in_clipboard(),
            open_silently: default_open_silently(),
            adapt_to_app: default_adapt_to_app(),
            device_name: default_device_name(),
            upload_kind: default_upload_kind(),
            stt_fallback: true,
            stt_fallback_model: default_stt_fallback_model(),
        }
    }
}

/// Best-effort hostname lookup, used as the default device name shown in
/// Settings → Account and stamped on synced rows/devices. Falls through a
/// couple of common env vars before shelling out to the `hostname` command
/// (present on Windows, macOS, and Linux) — no extra crate needed for
/// something this simple.
fn default_device_name() -> String {
    if let Ok(v) = std::env::var("COMPUTERNAME") {
        if !v.trim().is_empty() {
            return v;
        }
    }
    if let Ok(v) = std::env::var("HOSTNAME") {
        if !v.trim().is_empty() {
            return v;
        }
    }
    if let Ok(out) = std::process::Command::new("hostname").output() {
        if let Ok(s) = String::from_utf8(out.stdout) {
            let s = s.trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    "My Computer".to_string()
}

fn default_adapt_to_app() -> bool {
    true
}

fn default_noise_reduction() -> String {
    "off".to_string()
}

fn default_keep_in_clipboard() -> bool {
    true
}

fn default_open_silently() -> bool {
    // Windows: hide main window on launch — users find the tray icon easily,
    // and there's no Dock to give them a re-entry point. Silent start is the
    // expected "background utility" pattern.
    //
    // macOS: the menu-bar item (our equivalent of tray) is easy to miss, and
    // Dock clicks don't auto-reopen a hidden window without explicit Reopen
    // handling. Default to showing the main window on launch so users have an
    // obvious entry point. RunEvent::Reopen in lib.rs covers subsequent Dock
    // clicks even when the user later flips this off.
    !cfg!(target_os = "macos")
}

/// macOS moved from ⇧⌥Space to ⌃⇧⌥Space in Nov 2026, when ⇧⌥Space became
/// the Drafting key.
fn default_force_clean_hotkey() -> String {
    if cfg!(target_os = "macos") { "Ctrl+Shift+Alt+Space" } else { "Shift+F8" }.to_string()
}

/// Show/hide the main window.
///
/// **Windows: `Win+F8`**, which the owner asked for by name. It sits next to
/// the F8/F9 dictation keys, and Windows does not reserve Win+F8 (unlike
/// Win+L, Win+D, Win+Tab and friends). If a future Windows build does claim
/// it, registration fails loudly in the log and the binding is rebindable.
///
/// **macOS: `Cmd+Shift+Space`.** The Mac function row sends media keys, so an
/// F-key default is out for the same reason F8/F9 were dropped there. The
/// combos deliberately NOT chosen, and why:
///   - `Cmd+Space`      — Spotlight.
///   - `Ctrl+Space`     — previous input source.
///   - `Cmd+Alt+Space`  — Finder search window.
///   - `Ctrl+Cmd+Space` — Emoji & Symbols viewer.
///   - `Alt+Space`      — already this app's dictate key (and Alfred's default).
///   - `Shift+Alt+Space`— already this app's Drafting key.
/// `Cmd+Shift+Space` is unassigned by default on macOS and is not bound in
/// Word, Chrome, WhatsApp or Claude. A global shortcut wins over the focused
/// app, so the cost of a wrong guess is stealing a key from an app — which is
/// why the list above errs conservative.
fn default_toggle_window_hotkey() -> String {
    if cfg!(target_os = "macos") { "Super+Shift+Space" } else { "Super+F8" }.to_string()
}

/// The dictation key plus Control — "add Control to pause".
fn default_pause_hotkey() -> String {
    if cfg!(target_os = "macos") { "Ctrl+Alt+Space" } else { "Ctrl+F8" }.to_string()
}

fn default_true() -> bool {
    true
}

/// Title defaults. `TITLE_MODEL` in `flow.rs` used to hardcode these; they
/// live here now so the picker in Settings → General has something to reset
/// to, and so installs upgrading from before the picker keep today's
/// behaviour byte-for-byte.
pub const DEFAULT_TITLE_PROVIDER: &str = "groq";
pub const DEFAULT_TITLE_MODEL: &str = "openai/gpt-oss-20b";

fn default_draft_llm_provider() -> String {
    "groq".to_string()
}

fn default_draft_llm_model() -> String {
    crate::llm::groq::DEFAULT_ADVANCED_MODEL.to_string()
}

fn default_title_provider() -> String {
    DEFAULT_TITLE_PROVIDER.to_string()
}

fn default_title_model() -> String {
    DEFAULT_TITLE_MODEL.to_string()
}

fn default_force_clean_sticky_hotkey() -> String {
    if cfg!(target_os = "macos") { "Super+Ctrl+Shift+Alt+Space" } else { "Shift+Super+F8" }.to_string()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Mode {
    Light,
    Advanced,
    Drafting,
}

impl From<Mode> for ClippyMode {
    fn from(m: Mode) -> ClippyMode {
        match m {
            Mode::Light => ClippyMode::Light,
            Mode::Advanced => ClippyMode::Advanced,
            // Drafting uses the Advanced cleanup pipeline but with its own prompt.
            Mode::Drafting => ClippyMode::Drafting,
        }
    }
}
