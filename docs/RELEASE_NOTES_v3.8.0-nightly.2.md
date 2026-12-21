# wispr-fox v3.8.0-nightly.2

**Fixes the upload that sat on "Transcribing" in nightly.1.**

What happened: Groq transcribed the first 2 parts of a 32-minute file and refused the 3rd (its hourly limit). nightly.1 then handed that part to Deepgram's hosted Whisper, which gave no answer for 2.5 minutes. The dialog could not be closed while it waited.

What changes:

- **The last fallback is Deepgram Nova-3**, which transcribes an hour of audio in seconds. Deepgram's Whisper is still available in Settings → Providers, with a note that it takes minutes per 10 minutes of audio.
- **Every engine has a deadline that fits its speed.** Groq gets 45 seconds per part (it normally needs 1 to 5). An engine that stays silent hands over instead of holding the run.
- **An engine at its limit is skipped, then used again.** When Groq says "try again in 5 minutes", requests of that size go to the next engine until then, without asking Groq each time. Shorter dictations still try Groq, because they may fit.
- **A conversation's Whisper transcript stays on Large v3.** If Groq's limit is reached part-way, it waits a few minutes and continues, and says so. The speakers are saved as soon as they are ready, so the conversation is readable while Whisper finishes.
- **You can hide the upload dialog while it works.** It shows a clock and the current step. The result is announced by the floater, and the row shows what the run is doing.
- A run that was interrupted by closing the app now keeps its details, an interrupted conversation keeps its speakers and offers a retry for the unfinished part, and leftover temporary audio is cleaned up at the next launch.
- Rerun shows each engine hand-over, and offers Gemini for speaker labels.
