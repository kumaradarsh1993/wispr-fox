# Transcription providers and free tiers (21 Dec 2026)

Checked on 21 Dec 2026 from each provider's own pricing or docs page (in a browser where the page needed one). "Not checked" means the page didn't render or needed a sign-in.

## Why Groq throttles

Groq's own 429 reply on 16 Dec (from the app's log) says `service tier on_demand`, `seconds of audio per hour (ASPH): Limit 1800`, `Upgrade to Dev Tier`. Groq's rate-limits page lists the same for both Whisper models:
- 1,800 audio seconds an hour (30 min);
- 7,200 a day (2 h);
- 10 requests a minute;
- 100 requests a day.

Its speech-to-text docs add a 25 MB file cap on the free tier (100 MB on Developer). The prices are Whisper Large v3 $0.111/h and Turbo $0.04/h, with real-time speed factors of 189x and 216x. This is policy, not an outage and not an app bug. The Developer-tier audio limits are on the signed-in limits page, which I couldn't open. Groq's changelog does not record when the limits changed.

## Providers

| Provider | Model | Free | Paid rate | Source |
|---|---|---|---|---|
| Cloudflare Workers AI | whisper-large-v3-turbo | 10,000 Neurons a day, every day. Turbo costs 46.63 Neurons/min, so about 214 min (3.5 h) a day | $0.0005/min ($0.03/h) on Workers Paid | developers.cloudflare.com/workers-ai/platform/pricing |
| Deepgram | Whisper Large (pre-recorded) and Nova-3 | $200 one-time credit, no expiry, no card | Whisper Large $0.0048/min ($0.29/h); Nova-3 $0.0043/min | deepgram.com/pricing |
| Speechmatics | Melia 1 | $100 credit, 12 months | $0.24/h (pre-recorded) | speechmatics.com/pricing |
| Gladia | Solaria-3 / Solaria-1 | €50 credit, 1 year (about 294 h / 178 h); trains on data unless you opt out | €0.17/h / €0.28/h | gladia.io/pricing |
| AssemblyAI | AssemblyAI-STT-3.7 | $50 credit, no card (about 238 h) | $0.21/h | assemblyai.com/pricing |
| ElevenLabs | Scribe v3 / v2 | 4.5 h batch a month on the Free plan | $0.20/h | elevenlabs.io/pricing/api |
| Groq Developer | Whisper Large v3 / Turbo | none | $0.111/h / $0.04/h | console.groq.com/docs/speech-to-text |
| DeepInfra | whisper-large-v3-turbo | not shown | $0.0002/min ($0.012/h) | deepinfra.com model page |
| Soniox | async STT | not checked | about $0.10/h | soniox.com/pricing |
| OpenAI | GPT-Transcribe | none | price didn't render | openai.com/api/pricing |
| Mistral | Voxtral Mini Transcribe 3 | not checked | not checked | docs.mistral.ai (model list only) |
| Gemini API | audio input to Flash models | free tier exists; audio limits not checked | not checked | aistudio.google.com/docs |
| Anthropic (Claude) | none found | not checked | not checked | not checked |
