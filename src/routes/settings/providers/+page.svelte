<script lang="ts">
  import { onMount } from "svelte";
  import { api, onSecretsChanged, type SecretCheck, type SecretKeyName } from "$lib/api";
  import { settings } from "$lib/settings-store.svelte";
  import {
    LLM_MODELS,
    STT_MODELS,
    applyLlmModel,
    applyLlmProvider,
    applySttModel,
    applySttProvider,
    applyTitleModel,
    applyTitleProvider,
    llmModelsFor,
    llmReady,
    providerLabel,
    sttModelsFor,
    sttReady,
  } from "$lib/provider-options";
  import { flash } from "$lib/settings-toast.svelte";
  import { askConfirm } from "$lib/dialogs";

  type TestResult =
    | { kind: "idle" }
    | { kind: "testing" }
    | { kind: "ok"; models: string[] }
    | { kind: "error"; msg: string };
  const EMPTY_SECRETS: SecretCheck = {
    stt: false,
    llm: false,
    gemini: false,
    openai_stt: false,
    openai_llm: false,
    deepgram_stt: false,
    elevenlabs_stt: false,
    any_stt: false,
  };

  let secretCheck = $state<SecretCheck>({ ...EMPTY_SECRETS });
  let saving = $state(false);

  let groqStt = $state("");
  let groqLlm = $state("");
  let openaiStt = $state("");
  let openaiLlm = $state("");
  let deepgramKey = $state("");
  let elevenlabsKey = $state("");
  let geminiKey = $state("");

  let groqTestResult = $state<TestResult>({ kind: "idle" });
  let openaiTestResult = $state<TestResult>({ kind: "idle" });
  let deepgramTestResult = $state<TestResult>({ kind: "idle" });
  let elevenlabsTestResult = $state<TestResult>({ kind: "idle" });
  let geminiTestResult = $state<TestResult>({ kind: "idle" });

  async function refreshSecrets() {
    secretCheck = await api.checkSecrets();
  }

  async function saveKey(key: SecretKeyName, value: string, clear: () => void, label: string) {
    if (!value.trim()) return;
    saving = true;
    try {
      await api.saveSecret(key, value.trim());
      clear();
      await refreshSecrets();
      flash(`${label} key saved`);
    } finally {
      saving = false;
    }
  }

  async function deleteKey(name: SecretKeyName) {
    if (!(await askConfirm(`Delete ${name}?`))) return;
    await api.deleteSecret(name);
    await refreshSecrets();
    flash("Deleted");
  }

  async function runTest(
    freshKey: string,
    hasSaved: boolean,
    setResult: (r: TestResult) => void,
    testFresh: (key: string) => Promise<string[]>,
    testSaved: () => Promise<string[]>,
    missing: string,
  ) {
    setResult({ kind: "testing" });
    try {
      const models = freshKey.trim() ? await testFresh(freshKey.trim()) : hasSaved ? await testSaved() : null;
      setResult(models ? { kind: "ok", models } : { kind: "error", msg: missing });
    } catch (e) {
      setResult({ kind: "error", msg: String(e) });
    }
  }

  async function changeSttProvider(provider: string) {
    await applySttProvider(provider);
    flash(`STT provider: ${providerLabel(provider)}`);
  }

  async function changeSttModel(modelId: string) {
    await applySttModel(modelId);
    const label = sttModelsFor(settings.s.stt_provider).find((m) => m.id === modelId)?.label ?? modelId;
    flash(`STT: ${label}`);
  }

  async function changeLlmProvider(provider: string) {
    await applyLlmProvider(provider);
    flash(`Cleanup provider: ${providerLabel(provider)}`);
  }

  async function changeLlmModel(modelId: string) {
    await applyLlmModel(modelId);
    const label = llmModelsFor(settings.s.llm_provider).find((m) => m.id === modelId)?.label ?? modelId;
    flash(`Cleanup model: ${label}`);
  }

  async function changeDraftProvider(provider: string) {
    const models = llmModelsFor(provider);
    const draft_llm_model = models.some((m) => m.id === settings.s.draft_llm_model)
      ? settings.s.draft_llm_model
      : models.find((m) => m.id.includes("120b") || m.id.includes("3.6-flash") || m.id === "gpt-5.6-sol")?.id ?? models[0].id;
    await settings.setMany({ draft_llm_provider: provider, draft_llm_model } as any);
    flash(`Draft / Meeting provider: ${providerLabel(provider)}`);
  }

  async function changeDraftModel(modelId: string) {
    await settings.set("draft_llm_model", modelId as any);
    flash(`Draft / Meeting model: ${llmModelsFor(settings.s.draft_llm_provider).find((m) => m.id === modelId)?.label ?? modelId}`);
  }

  async function changeAutoTitle(on: boolean) {
    await settings.set("auto_title", on as any);
    flash(on ? "Recording titles on" : "Recording titles off");
  }

  async function changeTitleProvider(provider: string) {
    await applyTitleProvider(provider);
    flash(`Title provider: ${providerLabel(provider)}`);
  }

  async function changeTitleModel(modelId: string) {
    await applyTitleModel(modelId);
    const label = llmModelsFor(settings.s.title_provider).find((m) => m.id === modelId)?.label ?? modelId;
    flash(`Title model: ${label}`);
  }

  onMount(() => {
    refreshSecrets();
    // Keys pulled from another device land straight in the keyring behind our
    // back, so re-read on the sync engine's signal — otherwise this page keeps
    // showing "Not set" for keys the app is already able to use.
    let unlisten: (() => void) | undefined;
    onSecretsChanged(() => {
      refreshSecrets();
    }).then((u) => (unlisten = u));
    return () => unlisten?.();
  });
</script>

<section>
  <h2>AI engines &amp; keys</h2>
  <p class="lede">Choose who transcribes your audio and who handles cleanup.</p>

  <div class="settings-card model-choice-card">
    <h3>Speech-to-text</h3>
    <div class="provider-model-row">
      <div class="field-block field-half">
        <label for="stt-provider">Service</label>
        <select id="stt-provider" value={settings.s.stt_provider} onchange={(e) => changeSttProvider((e.currentTarget as HTMLSelectElement).value)}>
          {#each Object.keys(STT_MODELS) as provider}
            <option value={provider} disabled={!sttReady(secretCheck, provider)}>
              {providerLabel(provider)} {sttReady(secretCheck, provider) ? "" : "(add key first)"}
            </option>
          {/each}
        </select>
      </div>
      <div class="field-block field-half">
        <label for="stt-model">Model</label>
        <select id="stt-model" value={settings.s.stt_model} onchange={(e) => changeSttModel((e.currentTarget as HTMLSelectElement).value)}>
          {#each sttModelsFor(settings.s.stt_provider) as m (m.id)}
            <option value={m.id}>{m.label} - {m.quality}</option>
          {/each}
        </select>
      </div>
    </div>

    <div class="field-block">
      <label for="language-hint">Language hint <span class="hint-inline">(blank = auto-detect)</span></label>
      <input
        id="language-hint"
        type="text"
        placeholder="auto"
        value={settings.s.language_hint ?? ""}
        onchange={(e) => {
          const v = (e.currentTarget as HTMLInputElement).value.trim();
          settings.set("language_hint", v.length ? v : null);
        }}
      />
      <p class="hint">Use ISO codes like <code>en</code> or <code>hi</code>. Leave blank for code-switching.</p>
    </div>

    <label class="check-row">
      <input
        type="checkbox"
        checked={settings.s.stt_fallback}
        onchange={(e) => settings.set("stt_fallback", (e.currentTarget as HTMLInputElement).checked)}
      />
      <span>When an engine fails, try the next one instead of failing the note</span>
    </label>
    {#if settings.s.stt_fallback}
      <div class="fallback-box">
      <p class="hint">
        Order with Groq: {settings.s.stt_model === "whisper-large-v3-turbo" ? "Whisper Turbo → Whisper Large v3" : "Whisper Large v3 → Whisper Turbo"} → Deepgram.
        Groq's free tier allows 30 minutes of audio an hour per Whisper model, so the second Groq model usually takes over first.
        An engine that is at its limit is skipped until it frees up, then used again; the card shows which engine did the work.
        A conversation's Whisper transcript stays on Large v3, never Turbo: it waits a few minutes for Groq when it has to.
      </p>
      <div class="field-block">
        <label for="stt-fallback-model">Last fallback (Deepgram)</label>
        <select
          id="stt-fallback-model"
          value={settings.s.stt_fallback_model}
          disabled={!sttReady(secretCheck, "deepgram")}
          onchange={(e) => settings.set("stt_fallback_model", (e.currentTarget as HTMLSelectElement).value)}
        >
          <option value="nova-3">Nova-3: seconds, even for an hour of audio (recommended)</option>
          <option value="whisper-large">Whisper Large (v2): closer to Groq's wording, but minutes per 10 minutes of audio</option>
        </select>
        {#if !sttReady(secretCheck, "deepgram")}<p class="hint">Add a Deepgram key to use it.</p>{/if}
      </div>
      </div>
    {/if}
  </div>

  <div class="settings-card model-choice-card">
    <h3>LLM cleanup</h3>
    <div class="provider-model-row">
      <div class="field-block field-half">
        <label for="llm-provider">Service</label>
        <select id="llm-provider" value={settings.s.llm_provider} onchange={(e) => changeLlmProvider((e.currentTarget as HTMLSelectElement).value)}>
          {#each Object.keys(LLM_MODELS) as provider}
            <option value={provider} disabled={!llmReady(secretCheck, provider)}>
              {providerLabel(provider)} {llmReady(secretCheck, provider) ? "" : "(add key first)"}
            </option>
          {/each}
        </select>
      </div>
      <div class="field-block field-half">
        <label for="llm-model">Model</label>
        <select id="llm-model" value={settings.s.llm_model} onchange={(e) => changeLlmModel((e.currentTarget as HTMLSelectElement).value)}>
          {#each llmModelsFor(settings.s.llm_provider) as m (m.id)}
            <option value={m.id}>{m.label} - {m.quality}</option>
          {/each}
        </select>
      </div>
    </div>
  </div>

  <div class="settings-card model-choice-card">
    <h3>Draft &amp; meeting notes</h3>
    <p class="hint">Separate from cleanup so longer, higher-stakes outputs can use a stronger model without making everyday cleanup expensive.</p>
    <div class="provider-model-row">
      <div class="field-block field-half">
        <label for="draft-llm-provider">Service</label>
        <select id="draft-llm-provider" value={settings.s.draft_llm_provider} onchange={(e) => changeDraftProvider((e.currentTarget as HTMLSelectElement).value)}>
          {#each Object.keys(LLM_MODELS) as provider}
            <option value={provider} disabled={!llmReady(secretCheck, provider)}>{providerLabel(provider)} {llmReady(secretCheck, provider) ? "" : "(add key first)"}</option>
          {/each}
        </select>
      </div>
      <div class="field-block field-half">
        <label for="draft-llm-model">Model</label>
        <select id="draft-llm-model" value={settings.s.draft_llm_model} onchange={(e) => changeDraftModel((e.currentTarget as HTMLSelectElement).value)}>
          {#each llmModelsFor(settings.s.draft_llm_provider) as m (m.id)}
            <option value={m.id}>{m.label} - {m.quality}</option>
          {/each}
        </select>
      </div>
    </div>
  </div>

  <!-- Recording titles. Its own provider/model pick rather than riding on the
       cleanup choice: a title is five words, so it should be free to run on
       the cheapest fast model while cleanup uses whatever you actually want.
       The toggle lives here (not in General) so everything about titles is in
       one place. -->
  <div class="settings-card model-choice-card">
    <h3>Recording titles</h3>
    <label class="check-row">
      <input
        type="checkbox"
        checked={settings.s.auto_title}
        onchange={(e) => changeAutoTitle((e.currentTarget as HTMLInputElement).checked)}
      />
      <span>Name each recording automatically — a 3-7 word title on every history card</span>
    </label>
    {#if settings.s.auto_title}
      <div class="provider-model-row">
        <div class="field-block field-half">
          <label for="title-provider">Service</label>
          <select id="title-provider" value={settings.s.title_provider} onchange={(e) => changeTitleProvider((e.currentTarget as HTMLSelectElement).value)}>
            {#each Object.keys(LLM_MODELS) as provider}
              <option value={provider} disabled={!llmReady(secretCheck, provider)}>
                {providerLabel(provider)} {llmReady(secretCheck, provider) ? "" : "(add key first)"}
              </option>
            {/each}
          </select>
        </div>
        <div class="field-block field-half">
          <label for="title-model">Model</label>
          <select id="title-model" value={settings.s.title_model} onchange={(e) => changeTitleModel((e.currentTarget as HTMLSelectElement).value)}>
            {#each llmModelsFor(settings.s.title_provider) as m (m.id)}
              <option value={m.id}>{m.label} - {m.quality}</option>
            {/each}
          </select>
        </div>
      </div>
      <p class="hint">
        Runs as a separate call after each recording — it never delays your paste, and a
        failure just leaves the card unnamed. A small fast model is the right call here.
      </p>
    {/if}
  </div>

  <details class="key-manager">
    <summary>
      <span>Manage API keys</span>
      <em>{secretCheck.any_stt ? "STT ready" : "Add an STT key to start"}</em>
    </summary>
    <div class="provider-grid">
    <div class="provider-card">
      <div class="provider-head">
        <div>
          <div class="provider-name">Groq</div>
          <div class="provider-meta">Whisper STT and Llama cleanup</div>
        </div>
        <a class="link-out" href="https://console.groq.com/keys" target="_blank" rel="noopener">Get key</a>
      </div>

      <div class="key-row">
        <label for="groq-stt-key">STT key</label>
        <div class="input-row">
          <input id="groq-stt-key" type="password" placeholder={secretCheck.stt ? "saved" : "gsk_..."} bind:value={groqStt} />
          <button class="btn-primary" onclick={() => saveKey("groq_stt", groqStt, () => (groqStt = ""), "Groq STT")} disabled={saving}>Save</button>
          {#if secretCheck.stt}<button class="btn-danger" onclick={() => deleteKey("groq_stt")}>Delete</button>{/if}
        </div>
      </div>

      <div class="key-row">
        <label for="groq-cleanup-key">Cleanup key</label>
        <div class="input-row">
          <input id="groq-cleanup-key" type="password" placeholder={secretCheck.llm ? "saved" : "gsk_... (or reuse STT)"} bind:value={groqLlm} />
          <button class="btn-primary" onclick={() => saveKey("groq_llm", groqLlm, () => (groqLlm = ""), "Groq cleanup")} disabled={saving}>Save</button>
          {#if secretCheck.llm}<button class="btn-danger" onclick={() => deleteKey("groq_llm")}>Delete</button>{/if}
        </div>
        <p class="hint">If no cleanup key is saved, the Groq STT key is reused.</p>
      </div>

      <div class="test-block">
        <button
          class="btn-secondary"
          onclick={() => runTest(groqStt || groqLlm, secretCheck.stt || secretCheck.llm, (r) => (groqTestResult = r), api.testGroqKey, api.testSavedGroqKey, "No saved Groq key.")}
        >Test connection</button>
        {#if groqTestResult.kind === "testing"}<span class="test-msg testing">Testing...</span>{/if}
        {#if groqTestResult.kind === "ok"}<span class="test-msg ok">Key works - {groqTestResult.models.length} models</span>{/if}
        {#if groqTestResult.kind === "error"}<span class="test-msg error">{groqTestResult.msg}</span>{/if}
      </div>
    </div>

    <div class="provider-card">
      <div class="provider-head">
        <div>
          <div class="provider-name">OpenAI</div>
          <div class="provider-meta">GPT transcription and cleanup</div>
        </div>
        <a class="link-out" href="https://platform.openai.com/api-keys" target="_blank" rel="noopener">Get key</a>
      </div>

      <div class="key-row">
        <label for="openai-stt-key">STT key</label>
        <div class="input-row">
          <input id="openai-stt-key" type="password" placeholder={secretCheck.openai_stt ? "saved" : "sk-..."} bind:value={openaiStt} />
          <button class="btn-primary" onclick={() => saveKey("openai_stt", openaiStt, () => (openaiStt = ""), "OpenAI STT")} disabled={saving}>Save</button>
          {#if secretCheck.openai_stt}<button class="btn-danger" onclick={() => deleteKey("openai_stt")}>Delete</button>{/if}
        </div>
      </div>

      <div class="key-row">
        <label for="openai-cleanup-key">Cleanup key</label>
        <div class="input-row">
          <input id="openai-cleanup-key" type="password" placeholder={secretCheck.openai_llm ? "saved" : "sk-... (or reuse STT)"} bind:value={openaiLlm} />
          <button class="btn-primary" onclick={() => saveKey("openai_llm", openaiLlm, () => (openaiLlm = ""), "OpenAI cleanup")} disabled={saving}>Save</button>
          {#if secretCheck.openai_llm}<button class="btn-danger" onclick={() => deleteKey("openai_llm")}>Delete</button>{/if}
        </div>
      </div>

      <div class="test-block">
        <button
          class="btn-secondary"
          onclick={() => runTest(openaiStt || openaiLlm, secretCheck.openai_stt || secretCheck.openai_llm, (r) => (openaiTestResult = r), api.testOpenAiKey, api.testSavedOpenAiKey, "No saved OpenAI key.")}
        >Test connection</button>
        {#if openaiTestResult.kind === "testing"}<span class="test-msg testing">Testing...</span>{/if}
        {#if openaiTestResult.kind === "ok"}<span class="test-msg ok">Key works - {openaiTestResult.models.length} models</span>{/if}
        {#if openaiTestResult.kind === "error"}<span class="test-msg error">{openaiTestResult.msg}</span>{/if}
      </div>
    </div>

    <div class="provider-card">
      <div class="provider-head">
        <div>
          <div class="provider-name">Deepgram</div>
          <div class="provider-meta">Nova transcription</div>
        </div>
        <a class="link-out" href="https://console.deepgram.com/" target="_blank" rel="noopener">Get key</a>
      </div>
      <div class="key-row">
        <label for="deepgram-stt-key">STT key</label>
        <div class="input-row">
          <input id="deepgram-stt-key" type="password" placeholder={secretCheck.deepgram_stt ? "saved" : "Deepgram token"} bind:value={deepgramKey} />
          <button class="btn-primary" onclick={() => saveKey("deepgram_stt", deepgramKey, () => (deepgramKey = ""), "Deepgram")} disabled={saving}>Save</button>
          {#if secretCheck.deepgram_stt}<button class="btn-danger" onclick={() => deleteKey("deepgram_stt")}>Delete</button>{/if}
        </div>
      </div>
      <div class="test-block">
        <button
          class="btn-secondary"
          onclick={() => runTest(deepgramKey, secretCheck.deepgram_stt, (r) => (deepgramTestResult = r), api.testDeepgramKey, api.testSavedDeepgramKey, "No saved Deepgram key.")}
        >Test connection</button>
        {#if deepgramTestResult.kind === "testing"}<span class="test-msg testing">Testing...</span>{/if}
        {#if deepgramTestResult.kind === "ok"}<span class="test-msg ok">Key works</span>{/if}
        {#if deepgramTestResult.kind === "error"}<span class="test-msg error">{deepgramTestResult.msg}</span>{/if}
      </div>
    </div>

    <div class="provider-card">
      <div class="provider-head">
        <div>
          <div class="provider-name">ElevenLabs</div>
          <div class="provider-meta">Scribe transcription</div>
        </div>
        <a class="link-out" href="https://elevenlabs.io/app/settings/api-keys" target="_blank" rel="noopener">Get key</a>
      </div>
      <div class="key-row">
        <label for="elevenlabs-stt-key">STT key</label>
        <div class="input-row">
          <input id="elevenlabs-stt-key" type="password" placeholder={secretCheck.elevenlabs_stt ? "saved" : "xi-api-key"} bind:value={elevenlabsKey} />
          <button class="btn-primary" onclick={() => saveKey("elevenlabs_stt", elevenlabsKey, () => (elevenlabsKey = ""), "ElevenLabs")} disabled={saving}>Save</button>
          {#if secretCheck.elevenlabs_stt}<button class="btn-danger" onclick={() => deleteKey("elevenlabs_stt")}>Delete</button>{/if}
        </div>
      </div>
      <div class="test-block">
        <button
          class="btn-secondary"
          onclick={() => runTest(elevenlabsKey, secretCheck.elevenlabs_stt, (r) => (elevenlabsTestResult = r), api.testElevenLabsKey, api.testSavedElevenLabsKey, "No saved ElevenLabs key.")}
        >Test connection</button>
        {#if elevenlabsTestResult.kind === "testing"}<span class="test-msg testing">Testing...</span>{/if}
        {#if elevenlabsTestResult.kind === "ok"}<span class="test-msg ok">Key works</span>{/if}
        {#if elevenlabsTestResult.kind === "error"}<span class="test-msg error">{elevenlabsTestResult.msg}</span>{/if}
      </div>
    </div>

    <div class="provider-card">
      <div class="provider-head">
        <div>
          <div class="provider-name">Google Gemini</div>
          <div class="provider-meta">Cleanup and drafting</div>
        </div>
        <a class="link-out" href="https://aistudio.google.com/app/apikey" target="_blank" rel="noopener">Get key</a>
      </div>
      <div class="key-row">
        <label for="gemini-api-key">API key</label>
        <div class="input-row">
          <input id="gemini-api-key" type="password" placeholder={secretCheck.gemini ? "saved" : "AIza..."} bind:value={geminiKey} />
          <button class="btn-primary" onclick={() => saveKey("gemini_llm", geminiKey, () => (geminiKey = ""), "Gemini")} disabled={saving}>Save</button>
          {#if secretCheck.gemini}<button class="btn-danger" onclick={() => deleteKey("gemini_llm")}>Delete</button>{/if}
        </div>
      </div>
      <div class="test-block">
        <button
          class="btn-secondary"
          onclick={() => runTest(geminiKey, Boolean(secretCheck.gemini), (r) => (geminiTestResult = r), api.testGeminiKey, api.testSavedGeminiKey, "No saved Gemini key.")}
        >Test connection</button>
        {#if geminiTestResult.kind === "testing"}<span class="test-msg testing">Testing...</span>{/if}
        {#if geminiTestResult.kind === "ok"}<span class="test-msg ok">Key works - {geminiTestResult.models.length} models</span>{/if}
        {#if geminiTestResult.kind === "error"}<span class="test-msg error">{geminiTestResult.msg}</span>{/if}
      </div>
    </div>
    </div>
  </details>

  <p class="tip">Per-mode prompts live in <strong>Modes</strong>; key storage status in <strong>Security</strong>.</p>
</section>

<style>
  /* The fallback details hang under their checkbox, lined up with its text. */
  .fallback-box {
    display: flex;
    flex-direction: column;
    gap: 12px;
    margin: 8px 0 0 24px;
    max-width: 620px;
  }
  .fallback-box :global(.hint) { margin: 0; }
  .fallback-box :global(.field-block) { margin-bottom: 0; }

  .provider-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(310px, 1fr));
    gap: 16px;
    max-width: 1040px;
  }
  .model-choice-card {
    max-width: 860px;
  }
  .key-manager {
    max-width: 1040px;
    margin-top: 6px;
    border: 1px solid var(--border);
    border-radius: 12px;
    background: var(--bg-card);
    overflow: hidden;
  }
  .key-manager > summary {
    list-style: none;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 14px 18px;
    cursor: pointer;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-primary);
  }
  .key-manager > summary::-webkit-details-marker {
    display: none;
  }
  .key-manager > summary::before {
    content: "";
    width: 0;
    height: 0;
    border-top: 4px solid transparent;
    border-bottom: 4px solid transparent;
    border-left: 6px solid var(--text-secondary);
    transform-origin: 3px 4px;
    transition: transform 120ms ease;
  }
  .key-manager[open] > summary::before {
    transform: rotate(90deg);
  }
  .key-manager > summary em {
    margin-left: auto;
    font-size: 11px;
    font-style: normal;
    font-weight: 500;
    color: var(--text-secondary);
  }
  .key-manager[open] > summary {
    border-bottom: 1px solid var(--border-subtle);
  }
  .key-manager .provider-grid {
    padding: 16px;
  }
  .provider-card {
    min-width: 0;
  }
  .tip {
    background: var(--bg-subtle);
    border: 1px dashed var(--border);
    border-radius: 10px;
    padding: 10px 14px;
    font-size: 12px;
    color: var(--text-secondary);
    line-height: 1.5;
    margin: 24px 0 0;
    max-width: 720px;
  }
</style>
