# THETA_MEMORY — wispr-fox (all three clients, append-only)

Detailed log of what was done, why, and what it changed, across desktop (this repo), Android (`../wispr-fox-android`) and web (`../wispr-fox-web`). Add new entries at the bottom; never rewrite old ones. Each repo's `HANDOVER.md` is its current state. The Android and web repos keep shorter logs of their own.

## 2026-11-03 — stable releases, sync consistency check, Android revamp

**Inputs.** Adarsh's dictated brief, kept verbatim in `docs/briefs/2026-11-03 brief - sync check and Android revamp.md`. The checklist and progress log are in the same folder.

**1. Stable releases first.** Adarsh wanted everything current on stable before the next round of changes.
- Desktop `v3.6.0`, cut on `keychain-fix`: Conversations plus one Keychain item per build.
- Android `v2.3.0`, cut on `conversations`.
- Web was already live with Conversations.

**2. The missing phone conversation.** The phone's second upload of the same audio, with speakers renamed, never reached the desktop. Four causes:
- **Android echo overwrite.** Pull applied the phone's own pushed rows back as pulled copies (remote, no audio), so they stopped pushing. Likely the main cause.
- **Stuck retries.** A conversation waiting on a retry of a failed step stayed un-done, so it was never pushed.
- **Strict cursor pull.** The pull read only rows stamped after its cursor. Each client stamps rows with its own clock, so a row from a device whose clock runs behind could be skipped forever.
- **Storage cap.** Desktop's 500 MB audio cap deleted whole rows along with their audio. That's why this Mac held only the 18 rows from 3 November, though retention is 7 days.

The real server state was not inspected. That would need Adarsh's account token, which Kiro doesn't read.

**3. Refresh = consistency check.**
- **Desktop:** `SyncEngine::reconcile` compares the server's index of rows with this device's. It then fetches missing or newer rows, removes rows deleted elsewhere, re-pushes this device's rows the server lacks, and restores this device's lost rows.
- **Android:** the same check, plus repairing rows the echo bug marked as pulled.
- **Web:** it keeps no local copy of other devices' notes. Its check re-sends this tab's notes that failed to save, a failure that was being swallowed before.

**4. Android revamp** (`v2.4.0-nightly.1`).
- Dictation into other apps is opt-in. Turning it off switches the accessibility service off, which is what banking apps detect.
- 90% type scale and tighter spacing.
- Bottom bar: Speak, Upload, History, Settings.
- Upload presets, with the 3 newest Voice Recorder files to pick.
- One copy holds both transcripts: Deepgram with speakers first, then Whisper.
- History actions on the tab row, plus a Refresh button.
- Storage page that separates kept recordings from leftover copies of shared files.

**5. Models check.** Groq, Deepgram and ElevenLabs were verified live, and no changes were needed. The Gemini and OpenAI pages render client-side and couldn't be read.

**Effects.**
- After installing the desktop nightly, the first Refresh should restore this Mac's lost history from the server.
- Phone rows keep syncing after their first push.
- Banking apps stop warning while the switch is off.

**Open.**
- Nothing has been tested on the S23 Ultra or against the live account.
- Adarsh pushes `main` in all three repos himself.
- The web `sync-check` branch isn't live.

## 2026-11-04 — Mac hotkey hotfix (Option+Enter)

- **Input:** Adarsh said Option+Enter started a recording and broke Excel's new line inside a cell. He wanted Option+Space to stay the F8 equivalent and Shift+Option+Space to become the F9 equivalent.
- **Cause:** Option+Enter was the Mac Drafting default. A global shortcut always beats the app in front.
- **Done on this Mac:**
  - waited for 2 quiet minutes with no recording, quit the app, edited `user-prefs.json` (backup next to it), reopened the app and verified the change stuck;
  - Drafting is now Shift+Alt+Space;
  - Force clean moved to Ctrl+Shift+Alt+Space, since Drafting took its key;
  - the sticky versions with Cmd moved the same way.
- **In code (commit `369c215`):** new Mac defaults in `settings.rs`, a one-time migration step 5 (`macHotkeyV3Migrated`) that only touches fields still holding a default, and the README key table.

## 2026-11-23 — Whisper step on long conversations; v3.7.0 stable; release-notes cleanup

- **Input:** a 95-minute phone conversation (65 MB .m4a). Deepgram labelled the speakers, but the Whisper step failed with "file is 65 MB — too large for Groq Whisper in one request". Adarsh had assumed long files were already split.
- **Cause:** splitting only worked on WAV. Phone uploads are .m4a, and `run_accuracy_pass` rejected any non-WAV file over 24 MB before sending anything.
- **Fix (v3.7.0-nightly.2, commit `0c331eb`):**
  - a non-WAV file over 24 MB is converted with macOS `afconvert` to a temporary 16 kHz mono WAV, then split into parts of about 20 MB;
  - the deadline is scaled per part;
  - the real file converted in 2.3 s to 174 MB, which is about 9 parts.
- **Install:** after a 2-minute recording-idle check, this Mac moved to nightly.2 and the signature verified. AppleScript quit was refused (-10004), so the app was stopped with SIGTERM.
- **Stable:** v3.7.0 = v3.7.0-nightly.2, promoted on Adarsh's say-so.
- **Release notes:**
  - 51 nightly, Codex and preview notes moved to `docs/release-notes-archive/`;
  - the stable notes for 3.6.0 and 3.7.0 were rewritten short and user-facing;
  - `release.yml` now appends a short download and first-launch block instead of the long install essay and the provenance line;
  - the published v3.6.0 body was replaced with the short version.
- **Open:**
  - voice-note uploads of long .m4a files with Groq or OpenAI still fail;
  - the Whisper retry on the 95-minute file has not been confirmed;
  - Adarsh pushes `main`.

## 2026-12-21 — Groq limits, engine fallback, Gemini Transcribe, Conversations list (v3.8.0-nightly.1)

- **Input:** Adarsh's dictated brief (21 Dec): keep Groq Whisper Large v3 as the default; on a hiccup retry on Turbo, then Deepgram (about $100 of credit left); tell him each hand-over; conversations always on the most accurate Whisper, never Turbo; check whether Deepgram diarizes with Whisper; update models; fix cleanup; rework the Conversations page; ship a nightly and install it. Mid-run he added: validate Google AI Mode's provider claims, integrate Gemini Transcribe, make room for ElevenLabs.
- **Live trigger:** at 17:52 IST he uploaded a 32.5-minute .m4a (1,954 s, 20 MB) twice. Both Groq models refused it instantly with a 413: one request may not exceed the 1,800 s hourly budget.
- **Findings (primary sources, 21 Dec):**
  - Groq limits are per model (rate-limits page lists each Whisper model; the 429/413 names the model).
  - Deepgram diarizes with its hosted Whisper, but `whisper-large` is Whisper Large **v2**. Pre-recorded diarization is included; Whisper Large $0.0048/min, Nova-3 multi $0.0052/min. No Nova-4; Flux is streaming-only. Deepgram models default to English, so Nova-3 had been running English-only for his Hinglish.
  - Gemini Transcribe 1: free tier 30 RPM / 300 RPD / 100K TPM, paid $0.19/h; speakers only up to 15 minutes; free-tier content may be used by Google.
  - ElevenLabs Scribe v3: $0.20/h, 4.5 h/month free on the API, speakers on files up to 15 h.
  - Artificial Analysis AA-WER v2.2: Scribe v3 1.87%, Gemini Transcribe 1 2.14%, Groq Large v3 4.35%, Turbo 4.48%, Nova-3 5.10%. Diarization error (WDER): Scribe v3 10.4%, Nova-3 16.7%.
- **Built:** see HANDOVER 2026-12-21. Fallback chain with per-part hand-over; Gemini Transcribe engine; LLM fallback Groq ↔ Gemini; Gemini Helium default; Conversations list redesign; upload → open/flash; sidebar busy fix.
- **Shipped:** tag `v3.8.0-nightly.1` on `30f5c7c` (branch `stt-fallback-and-conversations`), CI green, installed on this Mac. `main` untouched (Adarsh pushes it).

## 2026-12-21 (evening) — stuck upload on nightly.1; nightly.2 fix; nightly.3 opening scene

- **Input 1 (18:56 IST):** Adarsh asked for a sanity check of everything just shipped (code, visual, function, Windows and Mac), and a more picturesque opening of the window with more motion.
- **Input 2 (19:03 IST, intervention):** "it seems to be stuck for some time… a bug in the current system, please fix it." He had uploaded the 32-minute .m4a as a voice note at 18:59 on nightly.1.
- **Diagnosis:** the row stayed `transcribing` with no log; the app had exited cleanly at 19:01:23 (the prefs file is saved on exit, no crash report), leaving 125 MB of part files. The cause came from the error saved on the conversation he had retried minutes before: Groq Large v3 refused part 3 ("free again in 5m2s") and Deepgram's hosted Whisper then gave no answer within 152 s. Uplink measured 234 Mbps; Groq status was green. A 153 s shortfall freeing in 302 s shows Groq's limit refills at 0.5 audio-seconds per second.
- **nightly.2 (commit `3c298c3`):** per-engine deadlines, rate-limit memory with skip-then-reuse, network failures skip the same provider, Nova-3 as the last fallback, the conversation Whisper pass waits for Groq instead of leaving Large v3, speakers saved early, event log saved live, upload dialog hideable with a clock, interrupted conversations recovered at launch, stale part files cleaned. 153 tests.
- **nightly.3 (commit `d4e20d9`):** opening scene (staggered rise, sidebar slide, fox pop, meadow rise, sky wash) that replays when the window is reopened; Conversations on Home's frame with a blue sky; date pills; dialog entrances; short engine chip.
- **How the UI was reviewed:** Kiro's window was full screen, so no app window was on screen to drive. The built frontend was rendered in the debug Chrome with a stand-in backend (`~/.kiro/crew/workspace/wisprfox-ui/`), in light and dark, including entrance frames and the replay.
- **Not verified live:** the new chain against real Groq limits, Deepgram Whisper's speed, Gemini Transcribe, Gemini Helium. Real-app visuals on WKWebView.
