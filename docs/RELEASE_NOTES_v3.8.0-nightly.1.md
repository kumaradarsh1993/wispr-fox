# wispr-fox v3.8.0-nightly.1

**Transcription no longer fails when Groq hits its limit.**

Groq's free tier allows 30 minutes of audio an hour for each Whisper model, and refuses any single file longer than that. When that happens now, the next engine takes over and the floater says so:

1. Groq Whisper Large v3 (the default again)
2. Groq Whisper Large v3 Turbo, which has its own 30 minutes an hour
3. Deepgram, paid from your Deepgram credit (Whisper Large by default, or Nova-3)

Long notes are sent in parts of about 10 minutes, so a note that runs out of budget halfway keeps the parts already done and only the rest moves to the next engine. A card that needed a fallback shows which engine finished it. Turn this off, or choose the Deepgram model, in Settings → Providers.

**Conversations always get the most accurate Whisper.** The Whisper transcript uses Large v3, then Deepgram's Whisper if Groq runs out. It never uses Turbo.

**New engines.**
- Gemini Transcribe 1, using your Gemini key. It labels speakers on recordings up to 15 minutes. On Google's free tier, Google may use the audio to improve its products.
- Deepgram Whisper Large as a speaker engine: speakers and Whisper wording in one call. Deepgram's Whisper is v2, not v3.
- ElevenLabs Scribe v3 replaces v2 as the ElevenLabs default (4.5 hours a month free).
- Deepgram Nova-3 now listens for Hindi and English mixed when no language is set.

**Cleanup, notes and titles fall back too.** If Groq refuses a request (its free tier caps GPT-OSS at 8,000 tokens a minute, which a 10-minute transcript exceeds), Gemini answers instead of the raw text coming back. Gemini's default is now Gemini Helium, and the retired 2.5 Flash models are gone from the list. A title that fails is now noted in the card's details.

**Conversations page.**
- One list, newest first, under the same date headings as Home, in blue so it never looks like a dictation.
- Each row shows the title, a short summary, the length and the date. Click a row to open it a little and read the first turns; **Open conversation** shows the whole thing.
- When an upload finishes, the file reads "Transcription done" and the conversation opens. Several uploads are highlighted in the list instead.

**Fixed:** the sidebar's Polish switch and microphone picker could stay greyed out after a rerun from History.
