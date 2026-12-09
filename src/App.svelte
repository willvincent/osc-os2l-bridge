<script>
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { onMount, tick } from "svelte";
  import Settings from "./lib/Settings.svelte";
  import { DEFAULTS, validate } from "./lib/validate.js";
  import { pruneDismissed } from "./lib/notices.js";
  import { sectionColor, pillColors } from "./lib/sections.js";
  import { mixerOrder, pct } from "./lib/mixer.js";

  let settings = $state(structuredClone(DEFAULTS));
  let status = $state({ state: "stopped", running: false, discovering: false, target: "", service: "", oscMsgsPerSec: 0, lastOscAgeSecs: null, decks: [], crossfader: null, reconnects: 0, lastError: "", warning: "", saveWarning: "", sectionColors: {} });
  let formError = $state("");
  let busy = $state(false);
  let loaded = $state(false);
  let view = $state("main");
  let gear = $state();
  let dismissed = $state(new Set());

  // The pause can also flip from the global hotkey: follow the status so a later save does not undo it.
  $effect(() => {
    if (loaded) settings.lightingPaused = status.lightingPaused;
  });

  const invalid = $derived(Object.keys(validate(settings)).length > 0);

  onMount(() => {
    let gone = false;
    let un;
    (async () => {
      const off = await listen("bridge-status", (e) => (status = e.payload));
      if (gone) return off(); // unmounted before listen resolved
      un = off;
      settings = await invoke("get_settings");
      status = await invoke("get_status");
      loaded = true;
    })().catch((e) => (formError = String(e)));
    return () => {
      gone = true;
      un?.();
    };
  });

  async function toggle() {
    busy = true;
    formError = "";
    dismissed = new Set(); // a new attempt may fail the same way again
    try {
      if (status.running) await invoke("stop_bridge");
      else await invoke("start_bridge", { settings: { ...settings, oscPort: Number(settings.oscPort), decks: Number(settings.decks) } });
    } catch (e) {
      if (!/already running/i.test(String(e))) formError = String(e); // a second Start is a quiet no-op
    } finally {
      busy = false;
    }
  }

  async function toggleLighting() {
    const paused = !status.lightingPaused;
    try {
      await invoke("set_lighting_paused", { paused });
      settings.lightingPaused = paused; // so Start and Settings keep sending the current value
    } catch (e) {
      formError = String(e);
    }
  }

  async function closeSettings() {
    view = "main";
    await tick();
    gear?.focus();
  }

  function onkeydown(e) {
    if (e.key !== "Escape" || view !== "settings") return;
    document.activeElement?.blur(); // fires the field's change event, so the draft is saved, not dropped
    closeSettings();
  }

  const stateLabel = (s) => (s.state === "searching" && !s.discovering ? (s.target ? `Connecting to ${s.target}` : "Connecting") : { stopped: "Stopped", preparing: "Preparing song library index...", midionly: "MIDI only", searching: "Searching for SoundSwitch", connected: "Connected", reconnecting: "Reconnecting" }[s.state] ?? s.state);

  const subline = (s) => {
    if (!s.running) return settings.midiOnly ? "OS2L is off" : "Not sending to SoundSwitch";
    if (s.state === "midionly") return "Not connecting to SoundSwitch";
    if (s.state === "searching" && s.discovering) return "Looking on your network";
    if (s.state === "searching") return "";
    return [s.service, s.target].filter(Boolean).join(" ");
  };

  function ago(secs) {
    return secs < 2 ? "just now" : secs < 90 ? `${Math.round(secs)} s ago` : `${Math.round(secs / 60)} min ago`;
  }

  // Plain-language text for known problems; the raw message stays under "Details".
  function friendly(raw, kind) {
    if (/already in use/i.test(raw)) return `Another app is using OSC port ${settings.oscPort}. Close it or pick a different port in Settings.`;
    if (/cannot listen/i.test(raw)) return "Couldn't listen for djay on the OSC port. Try a different port in Settings.";
    if (/must (look like|be)|Manual target|Decks must/i.test(raw)) return "Some settings need attention.";
    if (/cannot create the MIDI port/i.test(raw)) return "Couldn't create the MIDI port, so MIDI lighting is off. Details below.";
    if (/database not found/i.test(raw)) return "djay's library database wasn't found, so track file paths can't be resolved.";
    if (/database could not be read/i.test(raw)) return "djay's library database couldn't be read, so track file paths can't be resolved.";
    return kind === "error" ? "The bridge ran into a problem." : "Notice.";
  }

  const allNotices = $derived.by(() => {
    const out = [];
    const add = (kind, raw) => raw && out.push({ kind, key: kind + raw, text: friendly(raw, kind), raw });
    add("error", formError || status.lastError);
    add("warn", status.warning);
    if (status.running && (status.state === "searching" || status.state === "reconnecting") && status.discovering)
      out.push({ kind: "info", key: "waiting", text: "Waiting for SoundSwitch. Make sure it's running and configured for VirtualDJ.", fixed: true });
    return out;
  });
  const notices = $derived(allNotices.filter((n) => !dismissed.has(n.key)));

  // A notice that clears and later returns must show again.
  $effect(() => {
    dismissed = pruneDismissed(dismissed, allNotices.map((n) => n.key));
  });

  function dismiss(n) {
    if (n.key.startsWith("error") && formError) formError = "";
    dismissed = new Set(dismissed).add(n.key);
  }

  const shownDecks = $derived(status.decks.filter((d) => d.deck <= settings.decks));
  const gotOsc = $derived(status.lastOscAgeSecs != null);
  const mixer = $derived(mixerOrder(settings.decks).map((n) => shownDecks.find((d) => d.deck === n)).filter(Boolean));
  const xf = $derived(status.crossfader);
  const two = $derived(settings.decks < 4);
  const PATH_LABEL = { matching: "Matching...", matched: "File found", missingOnDisk: "File missing", streamingOnly: "Streaming track", ambiguous: "Ambiguous match", approximate: "Approximate match" };
  const pathReason = (ps) => ({
    noMatch: "djay's library has no single local file with this title, artist and length. If you just added this track, rebuild the library index in Settings > Advanced.",
    ambiguous: `${ps.n} library entries share these tags`,
    streamingOnly: "Streaming track, no local file",
    missingOnDisk: "The library lists a file that is not on disk",
    approximate: "The artist did not match, so this file was chosen by title and length.",
  })[ps.kind] ?? "";
</script>

<svelte:window {onkeydown} />

<main>
  {#if view === "settings"}
    <Settings bind:settings running={status.running} saveWarning={status.saveWarning} midiLog={status.midiLog} index={status.index} onback={closeSettings} />
  {:else}
    <header class="top">
      <div class="state {status.state}">
        <span class="dot" aria-hidden="true"></span>
        <div class="txt">
          <h1 aria-live="polite">{stateLabel(status)}</h1>
          <p class="sub">{subline(status)}</p>
        </div>
      </div>
      <button class="primary startstop" class:stop={status.running} onclick={toggle} disabled={busy || !loaded || (!status.running && invalid)}>
        {status.running ? "Stop" : "Start"}
      </button>
      <button class="icon ghost" bind:this={gear} onclick={() => (view = "settings")} aria-label="Settings">
        <svg viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="3.2" /><path d="M19.4 15a1.7 1.7 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.7 1.7 0 0 0-1.8-.3 1.7 1.7 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.7 1.7 0 0 0-1.1-1.5 1.7 1.7 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.7 1.7 0 0 0 .3-1.8 1.7 1.7 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.7 1.7 0 0 0 1.5-1.1 1.7 1.7 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.7 1.7 0 0 0 1.8.3H9a1.7 1.7 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.7 1.7 0 0 0 1 1.5 1.7 1.7 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.7 1.7 0 0 0-.3 1.8V9a1.7 1.7 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.7 1.7 0 0 0-1.5 1z" /></svg>
      </button>
    </header>

    {#if settings.midiEnabled}
      <button class="lighting" class:paused={status.lightingPaused || status.lightingSkipped} aria-pressed={status.lightingPaused} onclick={toggleLighting} title="Pause automatic MIDI lighting">
        MIDI lighting: {status.lightingPaused ? "Paused" : status.lightingSkipped ? "Paused (scripted track)" : "On"}
      </button>
    {/if}

    {#if invalid && !status.running}
      <p class="hint">Some settings need attention. <button class="link" onclick={() => (view = "settings")}>Open settings</button></p>
    {/if}

    {#each notices as n (n.key)}
      <div class="notice {n.kind}" role={n.kind === "error" ? "alert" : "status"}>
        <div class="body">
          <p>{n.text}</p>
          {#if n.raw && n.raw !== n.text}
            <details><summary>Details</summary><p class="raw">{n.raw}</p></details>
          {/if}
        </div>
        {#if !n.fixed}<button class="ghost x" onclick={() => dismiss(n)} aria-label="Dismiss">&times;</button>{/if}
      </div>
    {/each}

    {#if status.running}
      <p class="strip">
        <span>{gotOsc ? `OSC ${status.oscMsgsPerSec} msg/s` : "No OSC yet"}</span>
        {#if gotOsc}<span>last {ago(status.lastOscAgeSecs)}</span>{/if}
        <span>{status.reconnects} {status.reconnects === 1 ? "reconnect" : "reconnects"}</span>
      </p>
    {/if}

    {#if status.running && gotOsc && shownDecks.length}
      <section class="decks" aria-label="Decks">
        {#each shownDecks as d (d.deck)}
          {@const c = sectionColor(d.section, status.sectionColors)}
          <article class="deck edge" class:playing={d.playing} style={c ? `--edge: ${c}` : undefined} aria-label="Deck {d.deck}">
            <div class="row">
              <span class="num">Deck {d.deck}</span>
              {#if d.section}<span class="section" style={c ? (({ bg, fg }) => `background: ${bg}; color: ${fg}`)(pillColors(c)) : undefined} title="TrackSense section">{d.section}</span>{/if}
              {#if d.scripted}<span class="section" title="SoundSwitch script detected (SOUNDSWITCH_ID tag)">Scripted</span>{/if}
              {#if d.driving}{@const held = settings.midiEnabled && (status.lightingPaused || status.lightingSkipped)}<span class="section driving" class:held title="This deck drives the beat clock and MIDI section lighting.">{held ? "Driving lights (MIDI paused)" : "Driving lights"}</span>{/if}
              <span class="play">{d.playing ? "Playing" : "Paused"}</span>
            </div>
            <p class="title" title={d.title}>{d.title || "No track"}</p>
            <p class="artist" title={d.artist}>{d.artist || " "}</p>
            <div class="row small">
              <span>{d.bpm ? d.bpm.toFixed(1) : "-"} BPM</span>
              <span class:ok={d.pathStatus.kind === "matched"} class:warn={d.pathStatus.kind === "missingOnDisk"} class:approx={d.pathStatus.kind === "approximate"} title={pathReason(d.pathStatus)}>{!d.title ? "-" : PATH_LABEL[d.pathStatus.kind] ?? "No library match"}</span>
            </div>
            <div class="pos" role="progressbar" aria-label="Deck {d.deck} position" aria-valuemin="0" aria-valuemax="100" aria-valuenow={d.position == null ? undefined : Math.round(d.position * 100)}>
              {#if d.position != null}<span style="width: {d.position * 100}%"></span>{/if}
            </div>
          </article>
        {/each}
        <article class="deck mixer" aria-label="Mixer">
          <div class="faders">
            {#each mixer as d (d.deck)}
              <div class="fader">
                <span class="num">Fader {d.deck}</span>
                <span class="val">{pct(d.level)}</span>
                <div class="lvl"><span style="width: {d.level == null ? 0 : d.level * 100}%"></span></div>
              </div>
            {/each}
          </div>
          <div class="xf">
            <span class="num">{two ? "1" : "1 · 3"}</span>
            <div class="line" class:dim={xf == null} role="img" aria-label={xf == null ? "Crossfader unknown" : `Crossfader ${Math.round(xf * 100)}% toward ${two ? "deck 2" : "decks 2 and 4"}`}>
              {#if xf != null}<span class="tick" style="left: {xf * 100}%"></span>{/if}
            </div>
            <span class="num">{two ? "2" : "2 · 4"}</span>
          </div>
        </article>
      </section>
    {:else}
      <p class="empty">
        {#if !status.running}
          Press Start to begin. In djay, enable OSC output to port {settings.oscPort}.
        {:else}
          Waiting for djay: enable OSC output to port {settings.oscPort}.
        {/if}
      </p>
    {/if}
  {/if}
</main>

<style>
  main { display: grid; gap: var(--s3); max-width: 520px; margin: 0 auto; }
  h1, p { margin: 0; }
  .top { display: flex; align-items: center; gap: var(--s3); }
  .state { flex: 1; min-width: 0; display: flex; gap: var(--s3); align-items: center; padding: var(--s2) 0; }
  .txt { min-width: 0; overflow-wrap: anywhere; }
  h1 { font-size: 24px; line-height: 1.2; }
  .sub { color: var(--muted); min-height: 1.4em; }
  .dot { width: 14px; height: 14px; border-radius: 50%; background: var(--muted); flex: none; }
  .connected .dot { background: var(--ok); }
  .midionly .dot { background: var(--ok); }
  .preparing .dot, .searching .dot, .reconnecting .dot { background: var(--warn); }
  .startstop { min-width: 96px; }
  .primary.stop { background: var(--card); color: var(--text); border-color: var(--muted); }
  .lighting { width: 100%; }
  .lighting.paused { border-color: var(--warn); color: var(--warn); font-weight: 600; }
  .hint { color: var(--muted); font-size: 13px; }
  .notice { display: flex; gap: var(--s2); align-items: flex-start; padding: var(--s2) var(--s3); border-radius: var(--r); border: 0; border-left: 4px solid var(--line); background: var(--card); }
  .notice.error { border-left-color: var(--bad); }
  .notice.warn { border-left-color: var(--warn); }
  .notice.info { border-left-color: var(--muted); }
  .body { flex: 1; min-width: 0; }
  .notice details { margin-top: var(--s1); font-size: 12px; color: var(--muted); }
  .notice summary { cursor: pointer; }
  .raw { overflow-wrap: anywhere; font-family: ui-monospace, monospace; margin-top: var(--s1); }
  .x { min-width: 28px; min-height: 28px; padding: 0 var(--s2); font-size: 20px; line-height: 1.2; }
  .strip { display: flex; flex-wrap: wrap; gap: var(--s1) var(--s4); font-size: 13px; color: var(--muted); font-variant-numeric: tabular-nums; }
  .decks { display: grid; gap: var(--s2); }
  .deck { background: var(--card); border: 1px solid var(--line); border-radius: var(--r2); padding: var(--s2) var(--s3); display: grid; gap: 2px; min-width: 0; }
  .deck.edge { border-left: 4px solid color-mix(in srgb, var(--edge, var(--line)) 45%, transparent); }
  .deck.edge.playing { border-left-color: var(--edge, var(--line)); }
  .row { display: flex; justify-content: flex-start; align-items: center; gap: var(--s2); }
  .row .play { margin-left: auto; }
  .small { justify-content: space-between; }
  .num { font-size: 12px; font-weight: 600; color: var(--muted); }
  .section { font-size: 12px; line-height: 1.2; padding: 0 var(--s2); border-radius: 999px; background: var(--line); color: var(--text); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; min-width: 0; }
  .section.driving { background: var(--line); color: var(--text); font-weight: 600; }
  .section.driving.held { background: transparent; color: var(--muted); border: 1px dashed var(--muted); }
  .play { font-size: 12px; color: var(--muted); }
  .playing .play { color: var(--ok); font-weight: 600; }
  .title { font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .artist { color: var(--muted); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .small { font-size: 12px; color: var(--muted); font-variant-numeric: tabular-nums; }
  .small .ok { color: var(--ok); }
  .small .warn { color: var(--warn); }
  .small .approx { color: var(--warn); }
  .pos { height: 4px; background: var(--line); border-radius: 2px; overflow: hidden; margin-top: var(--s1); }
  .pos span { display: block; height: 100%; background: var(--accent); }
  .mixer { gap: var(--s2); }
  .faders { display: grid; grid-auto-flow: column; grid-auto-columns: 1fr; gap: var(--s3); text-align: center; }
  .fader { display: grid; gap: 2px; }
  .val { font-size: 20px; font-weight: 600; line-height: 1.2; font-variant-numeric: tabular-nums; }
  .lvl { height: 3px; background: var(--line); border-radius: 2px; overflow: hidden; }
  .lvl span { display: block; height: 100%; background: var(--accent); }
  .xf { display: flex; align-items: center; gap: var(--s2); }
  .line { flex: 1; position: relative; height: 16px; }
  .line::before { content: ""; position: absolute; left: 0; right: 0; top: 50%; height: 2px; margin-top: -1px; background: var(--muted); border-radius: 1px; }
  .line.dim::before { background: var(--line); }
  .tick { position: absolute; top: 0; bottom: 0; width: 3px; margin-left: -1.5px; border-radius: 2px; background: var(--accent); }
  .empty { padding: var(--s5) var(--s4); text-align: center; color: var(--muted); }
</style>
