<script lang="ts">
  import { onMount, tick } from "svelte";
  import { getCurrentWebview } from "@tauri-apps/api/webview";
  import { listen } from "@tauri-apps/api/event";
  import { writeText } from "@tauri-apps/plugin-clipboard-manager";
  import { save as saveDialog } from "@tauri-apps/plugin-dialog";
  import { api, describeReconcile, onFlowState, type Recording } from "$lib/api";
  import { account } from "$lib/account-store.svelte";
  import UploadDialog from "$lib/UploadDialog.svelte";
  import SpeakerLabelsDialog from "$lib/SpeakerLabelsDialog.svelte";
  import Button from "$lib/ui/Button.svelte";
  import Segmented from "$lib/ui/Segmented.svelte";
  import { focusRequest, flashRow } from "$lib/focus-request.svelte";
  import { providerLabel, shortModel } from "$lib/provider-options";
  import {
    accuracyText,
    applySpeakerNames,
    conversationDoc,
    mmss,
    namedSpeaker,
    speakerLabels,
    speakerNames,
    speakerTurns,
    speakersAsText,
    type PassName,
    type PassState,
  } from "$lib/meeting-text";

  const AUDIO_EXTS = ["wav", "mp3", "m4a", "aac", "ogg", "oga", "opus", "flac", "webm", "mp4"];

  let list = $state<Recording[]>([]);
  let loading = $state(true);
  let search = $state("");
  let selectedId = $state<string | null>(null);
  /** The row opened a bit in the list (not the full reader). */
  let expandedId = $state<string | null>(null);
  /** The newest step the backend reported per conversation while a pass
   *  runs, e.g. "Whisper: … reached its limit. Waiting 5m02s…". */
  let stages = $state<Record<string, string>>({});
  /** The Whisper pass's own step, without its prefix; null for other steps. */
  function whisperStage(id: string): string | null {
    const s = stages[id];
    return s?.startsWith("Whisper: ") ? s.slice("Whisper: ".length) : null;
  }
  let uploadOpen = $state(false);
  let stagedPaths = $state<string[]>([]);
  let dragActive = $state(false);
  let notice = $state<{ text: string; tone: "ok" | "error" } | null>(null);
  let noticeTimer: ReturnType<typeof setTimeout> | undefined;

  function flash(text: string, tone: "ok" | "error" = "ok") {
    notice = { text, tone };
    clearTimeout(noticeTimer);
    noticeTimer = setTimeout(() => (notice = null), tone === "error" ? 8000 : 2500);
  }

  async function refresh() {
    try {
      list = await api.listConversations();
    } catch (e) {
      console.error("conversations.refresh failed", e);
    } finally {
      loading = false;
    }
  }

  // Refresh = reload + a full sync consistency check when signed in.
  let checking = $state(false);
  async function refreshAndCheck() {
    if (checking) return;
    checking = true;
    try {
      await refresh();
      if (!account.signedIn) {
        flash("Reloaded. Sign in to sync with other devices.");
        return;
      }
      const r = await api.syncReconcile();
      await refresh();
      flash(describeReconcile(r), r.error ? "error" : "ok");
    } catch (e) {
      flash(`Couldn't check sync: ${e}`, "error");
    } finally {
      checking = false;
    }
  }

  function isAudioPath(p: string): boolean {
    return AUDIO_EXTS.includes((p.split(".").pop() || "").toLowerCase());
  }

  function openUpload() {
    stagedPaths = [];
    uploadOpen = true;
  }

  onMount(() => {
    void refresh().then(applyFocus);
    const unsubs: (() => void)[] = [];
    listen("wispr:history_changed", () => void refresh()).then((u) => unsubs.push(u)).catch(() => {});
    listen<{ id: string; stage: string }>("wispr:job_stage", (e) => {
      stages = { ...stages, [e.payload.id]: e.payload.stage };
    }).then((u) => unsubs.push(u)).catch(() => {});
    onFlowState((s) => { if (s === "idle") void refresh(); }).then((u) => unsubs.push(u)).catch(() => {});
    // Dropping audio here means "this is a conversation".
    getCurrentWebview()
      .onDragDropEvent((event) => {
        const p = event.payload;
        if (p.type === "enter") {
          dragActive = (p.paths ?? []).some(isAudioPath) || dragActive;
        } else if (p.type === "leave") {
          dragActive = false;
        } else if (p.type === "drop") {
          dragActive = false;
          const audio = (p.paths ?? []).filter(isAudioPath);
          if (audio.length > 0) {
            stagedPaths = audio;
            uploadOpen = true;
          }
        }
      })
      .then((u) => unsubs.push(u))
      .catch(() => {});
    return () => {
      unsubs.forEach((u) => u());
      clearTimeout(noticeTimer);
    };
  });

  let filtered = $derived.by(() => {
    const q = search.trim().toLowerCase();
    if (!q) return list;
    return list.filter((r) =>
      [r.title, r.meeting_notes_text, r.transcript, accuracyText(r), Object.values(speakerNames(r)).join(" ")]
        .filter(Boolean)
        .join(" ")
        .toLowerCase()
        .includes(q),
    );
  });

  let selected = $derived(list.find((r) => r.id === selectedId) ?? null);

  // An upload just finished: open that one conversation in full, or
  // highlight several in the list.
  async function applyFocus() {
    const req = focusRequest.take("conversations");
    if (!req) return;
    await refresh();
    search = "";
    const first = req.ids[0];
    if (req.open && first) {
      const rec = list.find((x) => x.id === first);
      if (rec) {
        openReader(rec);
        return;
      }
    }
    selectedId = null;
    if (first) expandedId = first;
    await tick();
    setTimeout(() => req.ids.forEach((id) => flashRow(id)), 150);
  }
  $effect(() => {
    if (focusRequest.req?.page === "conversations") void applyFocus();
  });

  // Newest first, under the same date headings as Home.
  type Group = { label: string; items: Recording[] };
  let grouped = $derived.by<Group[]>(() => {
    const now = new Date();
    const today = now.toDateString();
    const y = new Date(now);
    y.setDate(now.getDate() - 1);
    const yesterday = y.toDateString();
    const weekAgo = new Date(now);
    weekAgo.setDate(now.getDate() - 7);
    const label = (r: Recording) => {
      const d = new Date(r.created_at);
      if (d.toDateString() === today) return "Today";
      if (d.toDateString() === yesterday) return "Yesterday";
      if (d.getTime() > weekAgo.getTime()) return "Earlier this week";
      if (d.getFullYear() === now.getFullYear()) return d.toLocaleDateString([], { month: "long" });
      return d.toLocaleDateString([], { year: "numeric", month: "long" });
    };
    const sorted = [...filtered].sort((a, b) => +new Date(b.created_at) - +new Date(a.created_at));
    const groups: Group[] = [];
    for (const r of sorted) {
      const l = label(r);
      const g = groups.at(-1);
      if (g && g.label === l) g.items.push(r);
      else groups.push({ label: l, items: [r] });
    }
    return groups;
  });

  // The first rows take a turn in the opening scene, after the header.
  let enterTurn = $derived(
    new Map(grouped.flatMap((g) => g.items).slice(0, 12).map((r, i) => [r.id, i + 2] as const)),
  );

  function toggleRow(r: Recording) {
    expandedId = expandedId === r.id ? null : r.id;
  }

  function plain(line: string): string {
    return line.replace(/^#+\s*/, "").replace(/^[-*•]\s+/, "").replace(/\*\*/g, "").trim();
  }

  function cut(text: string, max: number): string {
    const t = text.replace(/\s+/g, " ").trim();
    return t.length > max ? `${t.slice(0, max).trimEnd()}…` : t;
  }

  /** The notes' summary paragraph, else the opening of the conversation. */
  function summaryOf(r: Recording): string {
    const names = speakerNames(r);
    const notes = r.meeting_notes_text?.trim();
    if (notes) {
      const lines = applySpeakerNames(notes, names).split("\n").map(plain).filter(Boolean);
      const at = lines.findIndex((l) => /^summary:?$/i.test(l));
      const body = (at >= 0 ? lines.slice(at + 1) : lines).filter(
        (l) => !/^(summary|key points|decisions|action items|next steps):?$/i.test(l),
      );
      const text = body.slice(0, 3).join(" ");
      if (text) return cut(text, 420);
    }
    const turns = speakerTurns(r);
    const opening = turns.length
      ? turns.slice(0, 3).map((t) => `${namedSpeaker(t.speaker, names)}: ${t.text}`).join(" ")
      : accuracyText(r) || r.transcript || "";
    return cut(opening, 420);
  }

  /** A slice of the conversation for the opened row: the first turns only. */
  function excerpt(r: Recording): { who: string; text: string }[] {
    const names = speakerNames(r);
    const turns = speakerTurns(r);
    if (turns.length) {
      return turns.slice(0, 6).map((t) => ({ who: namedSpeaker(t.speaker, names), text: cut(t.text, 320) }));
    }
    const w = accuracyText(r)?.trim();
    return w ? [{ who: "Whisper", text: cut(w, 900) }] : [];
  }

  function moreTurns(r: Recording): number {
    return Math.max(0, speakerTurns(r).length - 6);
  }

  function whenOf(r: Recording): string {
    const d = new Date(r.created_at);
    return (
      d.toLocaleDateString([], { weekday: "short", day: "numeric", month: "short" }) +
      " · " +
      d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
    );
  }

  // ── Formatting ───────────────────────────────────────────────────────
  function titleOf(r: Recording): string {
    return r.title?.trim() || "Conversation";
  }
  function dateOf(r: Recording): string {
    const d = new Date(r.created_at);
    return d.toLocaleDateString([], { weekday: "short", day: "numeric", month: "short", year: "numeric" }) +
      " · " + d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  }
  function lengthOf(r: Recording): string {
    const total = Math.round((r.duration_ms || 0) / 1000);
    if (!total) return "";
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = total % 60;
    return h ? `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}` : `${m}:${String(s).padStart(2, "0")}`;
  }
  function chips(r: Recording): string[] {
    const names = speakerNames(r);
    return speakerLabels(r).map((l) => namedSpeaker(l, names));
  }
  const PASS_LABEL: Record<PassName, string> = { speakers: "Speakers", accuracy: "Whisper", notes: "Notes" };
  const PASS_ORDER: PassName[] = ["speakers", "accuracy", "notes"];

  function passes(r: Recording): { pass: PassName; state: PassState | null; error: string | null }[] {
    const doc = conversationDoc(r);
    return PASS_ORDER.map((pass) => {
      let state = (doc?.passes?.[pass] as PassState | undefined) ?? null;
      // Rows made before v2 carry no pass states: infer from the content.
      if (!state) {
        if (pass === "speakers" && speakerTurns(r).length) state = "done";
        if (pass === "accuracy") state = doc?.accuracy?.text ? "done" : "skipped";
        if (pass === "notes") state = r.meeting_notes_text?.trim() ? "done" : "skipped";
      }
      return { pass, state, error: doc?.errors?.[pass] ?? null };
    });
  }

  function statusLine(r: Recording): { text: string; tone: "busy" | "error" } | null {
    const ps = passes(r);
    const running = ps.filter((p) => p.state === "running");
    if (running.length) return { text: `Working on ${running.map((p) => PASS_LABEL[p.pass].toLowerCase()).join(" and ")}…`, tone: "busy" };
    const failed = ps.filter((p) => p.state === "failed");
    if (failed.length) return { text: `${failed.map((p) => PASS_LABEL[p.pass]).join(", ")} failed — open to retry`, tone: "error" };
    if (r.status === "error") return { text: r.error ? `Failed: ${r.error}` : "Failed", tone: "error" };
    if (r.status !== "done") return { text: "Working…", tone: "busy" };
    return null;
  }

  // ── Reader ───────────────────────────────────────────────────────────
  type View = "notes" | "speakers" | "whisper";
  let view = $state<View>("notes");
  let speakersOpen = $state(false);
  let focusSpeaker = $state<string | null>(null);
  let copyOpen = $state(false);
  let retrying = $state<Partial<Record<PassName, boolean>>>({});

  function openReader(r: Recording) {
    selectedId = r.id;
    view = r.meeting_notes_text?.trim() ? "notes" : "speakers";
    copyOpen = false;
    retrying = {};
  }

  let selNames = $derived(selected ? speakerNames(selected) : {});
  let selTurns = $derived(selected ? speakerTurns(selected) : []);
  let selWhisper = $derived(selected ? accuracyText(selected) : null);
  let selPasses = $derived(selected ? passes(selected) : []);
  let viewOptions = $derived([
    { value: "notes" as View, label: "Notes" },
    { value: "speakers" as View, label: "Speakers" },
    ...(selWhisper ? [{ value: "whisper" as View, label: "Whisper" }] : []),
  ]);
  $effect(() => {
    if (view === "whisper" && !selWhisper) view = "speakers";
  });

  /** Notes as blocks for display: headings, bullets and paragraphs, with
   *  **bold** runs. Built as data, never as HTML. */
  type Run = { text: string; bold: boolean };
  type Block = { kind: "h" | "li" | "p"; runs: Run[] };
  function runs(text: string): Run[] {
    return text.split(/(\*\*[^*]+\*\*)/g).filter(Boolean).map((part) =>
      part.startsWith("**") && part.endsWith("**") && part.length > 4
        ? { text: part.slice(2, -2), bold: true }
        : { text: part, bold: false },
    );
  }
  let noteBlocks = $derived.by<Block[]>(() => {
    const text = selected?.meeting_notes_text?.trim();
    if (!text) return [];
    return applySpeakerNames(text, selNames)
      .split("\n")
      .map((l) => l.trimEnd())
      .filter((l) => l.trim())
      .map((l) => {
        const h = l.match(/^\s*#{1,6}\s+(.*)$/);
        if (h) return { kind: "h", runs: runs(h[1]) };
        const li = l.match(/^\s*(?:[-*•]|\d+[.)])\s+(.*)$/);
        if (li) return { kind: "li", runs: runs(li[1]) };
        return { kind: "p", runs: runs(l.trim()) };
      });
  });

  function renameSpeaker(label: string | null) {
    focusSpeaker = label;
    speakersOpen = true;
  }

  async function retry(pass: PassName) {
    if (!selected) return;
    const id = selected.id;
    retrying = { ...retrying, [pass]: true };
    try {
      await api.retryConversationPass(id, pass);
      flash(`${PASS_LABEL[pass]} done`);
    } catch (e) {
      flash(`${PASS_LABEL[pass]} failed: ${e}`, "error");
    } finally {
      retrying = { ...retrying, [pass]: false };
      await refresh();
    }
  }

  function retryLabel(pass: PassName, state: PassState | null): string {
    if (pass === "accuracy") return state === "failed" ? "Retry Whisper transcript" : "Add Whisper transcript";
    if (pass === "notes") return state === "failed" ? "Retry notes" : state === "done" ? "Rewrite notes" : "Write notes";
    return "Retry speakers";
  }
  function canRetry(pass: PassName, state: PassState | null): boolean {
    if (!selected || state === "running") return false;
    const needsAudio = pass !== "notes";
    if (needsAudio && selected.remote) return false;
    if (pass === "notes") return true;
    return state !== "done";
  }

  async function copy(kind: "notes" | "speakers" | "whisper" | "all") {
    copyOpen = false;
    if (!selected) return;
    let text = "";
    if (kind === "notes") text = applySpeakerNames(selected.meeting_notes_text || "", selNames);
    else if (kind === "speakers") text = speakersAsText(selected);
    else if (kind === "whisper") text = selWhisper || "";
    else text = await api.conversationMarkdown(selected.id).catch(() => "");
    if (!text.trim()) {
      flash("Nothing to copy yet", "error");
      return;
    }
    await writeText(text);
    flash("Copied");
  }

  async function exportMarkdown() {
    if (!selected) return;
    try {
      const defaultPath = await api.conversationExportName(selected.id);
      const path = await saveDialog({
        defaultPath,
        filters: [{ name: "Markdown", extensions: ["md"] }],
      });
      if (!path) return;
      await api.exportConversation(selected.id, path);
      flash("Exported");
    } catch (e) {
      flash(`Export failed: ${e}`, "error");
    }
  }

  function engineLine(r: Recording): string {
    const doc = conversationDoc(r);
    const parts: string[] = [];
    // "Deepgram Nova-3", not the raw ids. A Whisper transcript that needed
    // more than one engine already carries a full line in `model`.
    const name = (provider: string, model: string) =>
      model.includes("(") ? model : `${providerLabel(provider)} ${shortModel(model)}`;
    if (doc?.engine) parts.push(`Speakers: ${name(doc.engine.provider, doc.engine.model)}`);
    if (doc?.accuracy?.text) parts.push(`Whisper: ${name(doc.accuracy.provider, doc.accuracy.model)}`);
    return parts.join(" · ");
  }
</script>

<svelte:window onclick={() => (copyOpen = false)} onkeydown={(e) => { if (e.key === "Escape") copyOpen = false; }} />

<section class="convos">
  <div class="wf-sky wf-fade" style="--wf-dur:900ms" aria-hidden="true"></div>
  {#if selected}
    <!-- Reader -->
    <header class="reader-head wf-rise">
      <Button tone="ghost" size="sm" onclick={() => (selectedId = null)} aria-label="Back to all conversations">
        <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true"><path d="M10 3.5 5.5 8 10 12.5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/></svg>
        All conversations
      </Button>
      <div class="reader-actions">
        <Button tone="secondary" size="sm" onclick={() => renameSpeaker(null)} disabled={!selTurns.length}>Name speakers</Button>
        <div class="copy-wrap">
          <Button tone="secondary" size="sm" aria-haspopup="menu" aria-expanded={copyOpen} onclick={(e) => { e.stopPropagation(); copyOpen = !copyOpen; }}>
            Copy
            <svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true"><path d="M4 6l4 4 4-4" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/></svg>
          </Button>
          {#if copyOpen}
            <div class="menu" role="menu" tabindex="-1" onclick={(e) => e.stopPropagation()} onkeydown={() => {}}>
              <button role="menuitem" onclick={() => copy("notes")} disabled={!selected.meeting_notes_text}>Notes</button>
              <button role="menuitem" onclick={() => copy("speakers")} disabled={!selTurns.length}>Speakers</button>
              <button role="menuitem" onclick={() => copy("whisper")} disabled={!selWhisper}>Whisper</button>
              <button role="menuitem" onclick={() => copy("all")}>Everything</button>
            </div>
          {/if}
        </div>
        <Button tone="primary" size="sm" onclick={exportMarkdown}>Export</Button>
      </div>
    </header>

    <div class="reader-scroll">
    <div class="reader-body">
      <div class="reader-title wf-rise" style="--i:1">
        <h1>{titleOf(selected)}</h1>
        <p class="meta">{dateOf(selected)}{#if lengthOf(selected)} · {lengthOf(selected)}{/if}</p>
        {#if engineLine(selected)}<p class="meta faint">{engineLine(selected)}</p>{/if}
        {#if selTurns.length}
          <div class="chips">
            {#each speakerLabels(selected) as label (label)}
              <button class="chip" onclick={() => renameSpeaker(label)} title="Rename {label}">{namedSpeaker(label, selNames)}</button>
            {/each}
          </div>
        {/if}
      </div>

      <div class="passes wf-rise" style="--i:2" aria-label="Passes">
        {#each selPasses as p (p.pass)}
          <div class="pass" data-state={p.state ?? "none"}>
            <span class="pass-name">{PASS_LABEL[p.pass]}</span>
            <span class="pass-state">
              {#if retrying[p.pass] || p.state === "running"}Working…
              {:else if p.state === "done"}Done
              {:else if p.state === "failed"}Failed
              {:else}Not made{/if}
            </span>
            {#if p.state === "failed" && p.error}<span class="pass-err" title={p.error}>{p.error}</span>{/if}
            {#if p.pass === "accuracy" && (retrying.accuracy || p.state === "running") && whisperStage(selected.id)}
              <span class="pass-err" title={whisperStage(selected.id)}>{whisperStage(selected.id)}</span>
            {/if}
            {#if canRetry(p.pass, p.state) && !retrying[p.pass] && (p.state !== "done" || p.pass === "notes")}
              <Button tone={p.state === "failed" ? "primary" : "ghost"} size="sm" onclick={() => retry(p.pass)}>{retryLabel(p.pass, p.state)}</Button>
            {/if}
            {#if p.pass !== "notes" && selected.remote && p.state !== "done"}
              <span class="pass-err">Audio is on another device.</span>
            {/if}
          </div>
        {/each}
      </div>

      <Segmented options={viewOptions} bind:value={view} ariaLabel="Conversation view" />

      <article class="view wf-rise" style="--i:4">
        {#if view === "notes"}
          {#if noteBlocks.length}
            <div class="notes">
              {#each noteBlocks as b, i (i)}
                {#if b.kind === "h"}
                  <h3>{#each b.runs as r, j (j)}{#if r.bold}<strong>{r.text}</strong>{:else}{r.text}{/if}{/each}</h3>
                {:else if b.kind === "li"}
                  <p class="li">{#each b.runs as r, j (j)}{#if r.bold}<strong>{r.text}</strong>{:else}{r.text}{/if}{/each}</p>
                {:else}
                  <p>{#each b.runs as r, j (j)}{#if r.bold}<strong>{r.text}</strong>{:else}{r.text}{/if}{/each}</p>
                {/if}
              {/each}
            </div>
          {:else}
            <p class="empty-view">No meeting notes yet.</p>
          {/if}
        {:else if view === "speakers"}
          {#if selTurns.length}
            <ol class="turns">
              {#each selTurns as t, i (i)}
                <li>
                  <span class="ts">{t.start != null ? mmss(t.start) : ""}</span>
                  <div>
                    <button class="who" onclick={() => renameSpeaker(t.speaker)} title="Rename {t.speaker}">{namedSpeaker(t.speaker, selNames)}</button>
                    <p>{t.text}</p>
                  </div>
                </li>
              {/each}
            </ol>
          {:else}
            <p class="empty-view">No speaker transcript yet.</p>
          {/if}
        {:else if selWhisper}
          <div class="whisper">
            {#each selWhisper.split(/\n\s*\n/) as para, i (i)}<p>{para}</p>{/each}
          </div>
        {/if}
      </article>
    </div>
    </div>

    <SpeakerLabelsDialog bind:open={speakersOpen} rec={selected} focus={focusSpeaker} onSaved={() => void refresh()} />
  {:else}
    <!-- List -->
    <header class="list-head wf-rise">
      <h1 class="page-title">Conversations</h1>
      <input type="search" class="search" placeholder="Search conversations…" bind:value={search} />
      <Button tone="secondary" onclick={openUpload} title="Upload a recorded conversation">
        <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">
          <path d="M8 10V2M5 5l3-3 3 3" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>
          <path d="M3 10v2.5a1 1 0 0 0 1 1h8a1 1 0 0 0 1-1V10" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>
        </svg>
        Upload
      </Button>
      <Button tone="ghost" iconOnly aria-label="Refresh and check sync" title="Refresh: reload and check every conversation against your other devices" onclick={refreshAndCheck} disabled={checking}>
        <svg class:spin={checking} viewBox="0 0 16 16" width="15" height="15" aria-hidden="true">
          <path d="M 13 4 L 13 8 L 9 8" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>
          <path d="M 13 8 A 5 5 0 1 1 11 4.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>
        </svg>
      </Button>
    </header>

    {#if loading && list.length === 0}
      <div class="empty"><p class="empty-title">Loading conversations…</p></div>
    {:else if list.length === 0}
      <div class="empty">
        <img class="empty-fox" src="/fox/fox-empty-state.png" alt="" />
        <p class="empty-title">No conversations yet</p>
        <p class="empty-body">Record a meeting on your phone, then drop the file here. You'll get who said what, plus meeting notes.</p>
        <Button tone="primary" onclick={openUpload}>Upload a conversation</Button>
      </div>
    {:else if filtered.length === 0}
      <div class="empty"><p class="empty-title">Nothing matches</p></div>
    {:else}
      <div class="rows">
        {#each grouped as group (group.label)}
          <div class="date-divider">
            <span class="date-label">{group.label}</span>
            <span class="date-count">{group.items.length}</span>
          </div>
          {#each group.items as r (r.id)}
            {@const status = statusLine(r)}
            {@const isOpen = expandedId === r.id}
            {@const summary = summaryOf(r)}
            <article
              class="row"
              class:wf-rise={enterTurn.has(r.id)}
              style={enterTurn.has(r.id) ? `--i:${enterTurn.get(r.id)}` : undefined}
              class:expanded={isOpen}
              class:failed={status?.tone === "error"}
              data-rec-id={r.id}
            >
              <button class="row-head" aria-expanded={isOpen} onclick={() => toggleRow(r)}>
                <span class="row-title" class:untitled={!r.title}>{titleOf(r)}</span>
                {#if chips(r).length > 1}<span class="row-chip">{chips(r).length} speakers</span>{/if}
                <span class="row-spacer"></span>
                {#if lengthOf(r)}<span class="row-dur">{lengthOf(r)}</span>{/if}
                <span class="row-when">{whenOf(r)}</span>
              </button>
              {#if summary}
                <p class="row-summary" class:clamped={!isOpen}>{summary}</p>
              {/if}
              {#if status}
                <p class="row-status" data-tone={status.tone}>
                  {status.text}{#if status.tone === "busy" && stages[r.id]} {stages[r.id]}{/if}
                </p>
              {/if}
              {#if isOpen}
                <div class="row-more wf-rise" style="--wf-y:6px; --wf-dur:240ms">
                  {#if chips(r).length}
                    <span class="chips">{#each chips(r) as c, i (i)}<span class="chip static">{c}</span>{/each}</span>
                  {/if}
                  {#if excerpt(r).length}
                    <div class="excerpt">
                      {#each excerpt(r) as t, i (i)}
                        <div class="ex-turn"><strong>{t.who}</strong><p>{t.text}</p></div>
                      {/each}
                      {#if moreTurns(r) > 0}<p class="ex-more">…and {moreTurns(r)} more turns</p>{/if}
                    </div>
                  {/if}
                  <div class="row-actions">
                    <Button tone="primary" size="sm" onclick={() => openReader(r)}>Open conversation</Button>
                    {#if engineLine(r)}<span class="row-engines">{engineLine(r)}</span>{/if}
                  </div>
                </div>
              {/if}
            </article>
          {/each}
        {/each}
      </div>
    {/if}
  {/if}

  {#if notice}
    <div class="notice" data-tone={notice.tone} role="status">{notice.text}</div>
  {/if}

  <!-- The same meadow as Home, pinned under the list. Decoration only. -->
  <div class="convo-meadow wf-rise" style="--wf-y:28px; --wf-dur:900ms; --wf-delay:150ms" aria-hidden="true">
    <img src="/fox/meadow-strip.svg" alt="" />
  </div>

  {#if dragActive}
    <div class="drag-overlay" aria-hidden="true">
      <div class="drag-card"><p>Drop to transcribe as a conversation</p></div>
    </div>
  {/if}

  <UploadDialog bind:open={uploadOpen} bind:paths={stagedPaths} kind="conversation" onDone={() => void refresh()} />
</section>

<style>
  /* Same frame as Home: the header stays put, the list (or the reader)
     scrolls under it, and the meadow sits pinned at the bottom. */
  .convos {
    --convo: #3d7fc2;
    container: convos / inline-size;
    position: relative;
    display: flex;
    flex-direction: column;
    height: 100vh;
    overflow: hidden;
    background: var(--bg-surface);
    color: var(--text-primary);
  }
  /* A cooler sky than Home's: the page's blue, so the two pages differ at
     the first glance and not only by their cards. */
  .convos :global(.wf-sky) {
    background:
      radial-gradient(52% 120% at 92% -30%, color-mix(in srgb, var(--convo) 20%, transparent), transparent 72%),
      radial-gradient(40% 90% at 60% -45%, color-mix(in srgb, var(--convo) 8%, transparent), transparent 70%);
  }
  .list-head,
  .reader-head {
    display: flex;
    align-items: center;
    gap: var(--sp-3);
    padding: 22px 28px 12px;
    flex-shrink: 0;
    position: relative;
    z-index: 1;
  }
  .reader-scroll {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    position: relative;
    z-index: 1;
  }
  .convo-meadow {
    position: absolute;
    bottom: 0;
    left: 0;
    right: 0;
    height: 130px;
    overflow: hidden;
    pointer-events: none;
    opacity: 0.8;
    z-index: 0;
    mask-image: linear-gradient(to bottom, transparent 0%, #000 45%, #000 100%);
    -webkit-mask-image: linear-gradient(to bottom, transparent 0%, #000 45%, #000 100%);
  }
  .convo-meadow img {
    width: 100%;
    height: 100%;
    display: block;
    object-fit: cover;
    object-position: center bottom;
  }
  /* Painted for the light theme; a faint silhouette on the dark ones. */
  :global(body[data-theme="dark"]) .convo-meadow { opacity: 0.22; }
  @media (prefers-color-scheme: dark) {
    :global(body[data-theme="auto"]) .convo-meadow { opacity: 0.22; }
  }
  .page-title {
    margin: 0;
    font-size: var(--fs-xl);
    font-weight: 700;
    letter-spacing: -0.02em;
    line-height: var(--lh-tight);
  }
  .search {
    flex: 1;
    max-width: 420px;
    margin-left: auto;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 9px 12px;
    font-size: var(--fs-base);
    background: var(--bg-card);
    color: var(--text-primary);
    outline: none;
  }
  .search:focus { border-color: var(--accent); box-shadow: 0 0 0 3px var(--accent-fade); }

  /* One list, newest first, laid out like Home's cards so the two pages read
     the same, but tinted blue with a blue rule so a conversation is never
     mistaken for a dictation at a glance. */
  .rows {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 10px;
    /* Room for the last row to scroll clear of the meadow. */
    padding: 2px 24px 130px;
    position: relative;
    z-index: 1;
  }
  /* A small pill that sticks while its day is on screen. It used to be a
     full-width band of the page colour, which showed as a stripe wherever it
     crossed the meadow. */
  .date-divider {
    display: inline-flex;
    align-self: flex-start;
    align-items: center;
    gap: 8px;
    padding: 5px 10px 5px 8px;
    margin: 6px 0 -2px -4px;
    border-radius: 999px;
    position: sticky;
    top: 2px;
    z-index: 2;
    background: color-mix(in srgb, var(--bg-surface) 86%, transparent);
    backdrop-filter: blur(8px);
    -webkit-backdrop-filter: blur(8px);
  }
  .date-label {
    font-size: 11px;
    font-weight: 600;
    color: var(--text-secondary);
    text-transform: uppercase;
    letter-spacing: 0.06em;
  }
  .date-count {
    font-size: 10px;
    color: var(--text-secondary);
    background: var(--bg-subtle);
    padding: 1px 7px;
    border-radius: 9999px;
  }
  .row {
    display: flex;
    flex-direction: column;
    padding: 13px 16px 13px 14px;
    background: color-mix(in srgb, var(--bg-card) 88%, var(--convo) 12%);
    color: var(--text-primary);
    border: 1px solid color-mix(in srgb, var(--border) 70%, var(--convo) 30%);
    border-left: 4px solid var(--convo);
    border-radius: 14px;
    transition: box-shadow 120ms ease, transform 120ms ease;
  }
  .row:hover { box-shadow: var(--shadow-sm); transform: translateY(-1px); }
  .row.failed { border-left-color: var(--danger); }
  .row.expanded { padding-bottom: 16px; }
  .row-head {
    display: flex;
    align-items: center;
    gap: 8px;
    width: 100%;
    padding: 0;
    background: transparent;
    border: 0;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
  }
  .row-head:focus-visible { outline: 2px solid var(--convo); outline-offset: 3px; border-radius: 6px; }
  .row-title {
    font-size: 13.5px;
    font-weight: 600;
    color: var(--text-primary);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;
  }
  .row-title.untitled { font-weight: 500; font-style: italic; color: var(--text-secondary); }
  .row-chip {
    flex-shrink: 0;
    padding: 1px 7px;
    border-radius: 999px;
    font-size: 10.5px;
    font-weight: 600;
    color: var(--convo);
    background: color-mix(in srgb, var(--bg-card) 80%, var(--convo) 20%);
  }
  .row-spacer { flex: 1 1 auto; min-width: 8px; }
  .row-dur,
  .row-when {
    flex-shrink: 0;
    font-size: 12px;
    color: var(--text-secondary);
    font-variant-numeric: tabular-nums;
  }
  .row-when { font-weight: 500; }
  .row-summary {
    margin: 8px 0 0;
    font-size: 13.5px;
    line-height: 1.55;
    color: var(--text-secondary);
  }
  .row-summary.clamped {
    display: -webkit-box;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    -webkit-box-orient: vertical;
    overflow: hidden;
  }
  .row.expanded .row-summary { color: var(--text-primary); }
  .row-status { margin: 6px 0 0; font-size: var(--fs-xs); font-weight: 600; }
  .row-status[data-tone="busy"] { color: var(--convo); }
  .row-status[data-tone="error"] { color: var(--danger); }
  .row-more { display: flex; flex-direction: column; gap: 10px; margin-top: 12px; }
  .excerpt {
    display: flex;
    flex-direction: column;
    gap: 8px;
    max-height: 320px;
    overflow-y: auto;
    padding: 10px 12px;
    background: var(--bg-card);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: 10px;
  }
  .ex-turn { display: grid; grid-template-columns: 92px minmax(0, 1fr); gap: 12px; }
  .ex-turn strong { font-size: 11px; line-height: 1.6; color: var(--convo); }
  .ex-turn p { margin: 0; font-size: 13.5px; line-height: 1.6; }
  .ex-more { margin: 0; font-size: var(--fs-xs); color: var(--text-secondary); }
  .row-actions { display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
  .row-engines { font-size: var(--fs-xs); color: var(--text-secondary); }


  .chips { display: flex; flex-wrap: wrap; gap: 6px; }
  .chip {
    font-size: var(--fs-xs);
    font-weight: 600;
    padding: 2px 9px;
    border-radius: var(--radius-pill);
    background: var(--accent-fade);
    color: var(--accent);
    border: 1px solid transparent;
    font-family: inherit;
  }
  button.chip { cursor: pointer; }
  button.chip:hover { border-color: var(--accent); }
  /* Inside a blue row the speakers are blue too. */
  .rows .chip {
    background: color-mix(in srgb, var(--bg-card) 76%, var(--convo) 24%);
    color: var(--convo);
  }
  /* The blue needs to be lighter to read on the dark themes. */
  :global(body[data-theme="dark"]) .convos { --convo: #74abe3; }
  @media (prefers-color-scheme: dark) {
    :global(body[data-theme="auto"]) .convos { --convo: #74abe3; }
  }

  /* Reader */
  .reader-actions { display: flex; gap: var(--sp-2); margin-left: auto; align-items: center; }
  .copy-wrap { position: relative; }
  .menu {
    position: absolute;
    right: 0;
    top: calc(100% + 4px);
    z-index: 30;
    min-width: 150px;
    display: flex;
    flex-direction: column;
    padding: 4px;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    box-shadow: 0 10px 30px rgba(40, 25, 10, 0.18);
  }
  .menu button {
    text-align: left;
    background: transparent;
    border: 0;
    padding: 7px 10px;
    border-radius: var(--radius-sm);
    font: inherit;
    font-size: var(--fs-base);
    color: var(--text-primary);
    cursor: pointer;
  }
  .menu button:hover:not(:disabled) { background: var(--bg-subtle); }
  .menu button:disabled { opacity: 0.45; cursor: not-allowed; }

  .reader-body {
    display: flex;
    flex-direction: column;
    gap: var(--sp-4);
    /* Bottom room so the last paragraph scrolls clear of the meadow. */
    padding: 0 28px 140px;
    max-width: 920px;
    width: 100%;
    box-sizing: border-box;
  }
  .reader-title h1 { margin: 0; font-size: var(--fs-xl); font-weight: 700; letter-spacing: -0.02em; }
  .meta { margin: 4px 0 0; font-size: var(--fs-sm); color: var(--text-secondary); }
  .meta.faint { font-size: var(--fs-xs); opacity: 0.85; }
  .reader-title .chips { margin-top: var(--sp-2); }

  .passes {
    display: grid;
    grid-template-columns: 1fr;
    gap: var(--sp-2);
  }
  @container convos (min-width: 760px) {
    .passes { grid-template-columns: repeat(3, 1fr); }
  }
  .pass {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 4px;
    padding: var(--sp-3);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    background: var(--bg-card);
  }
  .pass[data-state="failed"] { border-color: var(--danger); background: var(--danger-fade); }
  .pass-name { font-size: var(--fs-xs); font-weight: 700; text-transform: uppercase; letter-spacing: 0.05em; color: var(--text-secondary); }
  .pass-state { font-size: var(--fs-base); font-weight: 600; }
  .pass[data-state="done"] .pass-state { color: var(--text-primary); }
  .pass[data-state="running"] .pass-state { color: var(--accent); }
  .pass[data-state="failed"] .pass-state { color: var(--danger); }
  .pass-err {
    font-size: var(--fs-xs);
    color: var(--text-secondary);
    overflow: hidden;
    text-overflow: ellipsis;
    display: -webkit-box;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    -webkit-box-orient: vertical;
  }

  .view {
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: var(--radius-lg);
    padding: var(--sp-5);
    font-size: var(--fs-base);
    line-height: 1.6;
  }
  .notes h3 { margin: var(--sp-4) 0 var(--sp-1); font-size: var(--fs-md); }
  .notes h3:first-child { margin-top: 0; }
  .notes p { margin: 0 0 var(--sp-2); }
  .notes p.li { padding-left: 16px; position: relative; }
  .notes p.li::before { content: "•"; position: absolute; left: 2px; color: var(--accent); }
  .turns { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: var(--sp-3); }
  .turns li { display: grid; grid-template-columns: 48px 1fr; gap: var(--sp-2); }
  .ts { font-size: var(--fs-xs); color: var(--text-secondary); font-variant-numeric: tabular-nums; padding-top: 3px; }
  .who {
    background: transparent;
    border: 0;
    padding: 0;
    font: inherit;
    font-weight: 700;
    color: var(--accent);
    cursor: pointer;
  }
  .who:hover { text-decoration: underline; }
  .turns p { margin: 2px 0 0; }
  .whisper p { margin: 0 0 var(--sp-3); }
  .empty-view { color: var(--text-secondary); margin: 0; }

  .empty {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: var(--sp-2);
    padding: 40px;
    text-align: center;
    color: var(--text-secondary);
    position: relative;
    z-index: 1;
  }
  .empty-fox { width: 160px; height: 160px; object-fit: contain; }
  .empty-title { margin: 0; font-size: 17px; font-weight: 600; color: var(--text-primary); }
  .empty-body { margin: 0 0 var(--sp-2); max-width: 360px; font-size: var(--fs-base); line-height: 1.5; }

  .notice {
    position: fixed;
    bottom: 22px;
    left: 50%;
    transform: translateX(-50%);
    z-index: 300;
    padding: 8px 14px;
    border-radius: var(--radius-md);
    background: var(--bg-card);
    border: 1px solid var(--border);
    box-shadow: 0 10px 30px rgba(40, 25, 10, 0.2);
    font-size: var(--fs-sm);
    max-width: min(560px, 90vw);
  }
  .notice[data-tone="error"] { border-color: var(--danger); color: var(--danger); }

  .drag-overlay {
    position: absolute;
    inset: 0;
    z-index: 150;
    display: flex;
    align-items: center;
    justify-content: center;
    background: color-mix(in srgb, var(--bg-surface) 75%, transparent);
    backdrop-filter: blur(2px);
    pointer-events: none;
  }
  .drag-card {
    padding: 32px 44px;
    border: 2px dashed var(--accent);
    border-radius: 18px;
    background: var(--bg-card);
  }
  .drag-card p { margin: 0; font-size: 15px; font-weight: 700; }

  @container convos (max-width: 560px) {
    .list-head, .reader-head { padding: 18px 16px 10px; flex-wrap: wrap; }
    .rows, .reader-body { padding-inline: 16px; }
    .row-when { display: none; }
  }
  .spin { animation: sync-spin 0.9s linear infinite; }
  @keyframes sync-spin { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) { .spin { animation: none; } }
</style>
