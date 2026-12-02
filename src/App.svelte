<script>
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { onMount } from "svelte";

  const LABELS = {
    stopped: "Stopped",
    searching: "Searching for SoundSwitch",
    connected: "Connected",
    reconnecting: "Reconnecting",
  };

  let settings = $state({ oscPort: 8000, decks: 4, target: "auto", serviceFilter: "", manualAddr: "", dbPath: "", autoStart: false });
  let status = $state({ state: "stopped", running: false, discovering: false, target: "", service: "", oscMsgsPerSec: 0, lastOscAgeSecs: null, decks: [], reconnects: 0, lastError: "", warning: "" });
  let formError = $state("");
  let busy = $state(false);
  let loaded = $state(false);

  const error = $derived(formError || status.lastError);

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
    try {
      if (status.running) await invoke("stop_bridge");
      else await invoke("start_bridge", { settings: { ...settings, oscPort: Number(settings.oscPort), decks: Number(settings.decks) } });
    } catch (e) {
      formError = String(e);
    } finally {
      busy = false;
    }
  }

  async function save() {
    formError = "";
    try {
      await invoke("save_settings", { settings: { ...settings, oscPort: Number(settings.oscPort), decks: Number(settings.decks) } });
    } catch (e) {
      formError = String(e);
    }
  }

  function stateLabel(s) {
    if (s.state === "searching" && !s.discovering) return s.target ? `Connecting to ${s.target}` : "Connecting";
    return LABELS[s.state] ?? s.state;
  }

  function oscText(s) {
    if (!s.running) return "-";
    if (s.lastOscAgeSecs == null) return "no OSC received yet";
    const age = s.lastOscAgeSecs < 2 ? "just now" : `${Math.round(s.lastOscAgeSecs)} s ago`;
    return `${s.oscMsgsPerSec} msg/s, last ${age}`;
  }
</script>

<main>
  <header class="state {status.state}">
    <span class="dot" aria-hidden="true"></span>
    <div aria-live="polite">
      <h1>{stateLabel(status)}</h1>
      {#if status.target}<p class="muted">{status.service ? `${status.service} ` : ""}{status.target}</p>{/if}
    </div>
    <button class="primary" onclick={toggle} disabled={busy || !loaded}>{status.running ? "Stop" : "Start"}</button>
  </header>

  {#if error}<p class="msg bad" role="alert">{error}</p>{/if}
  {#if status.warning}<p class="msg warn">{status.warning}</p>{/if}

  <dl class="facts">
    <div><dt>OSC from djay</dt><dd>{oscText(status)}</dd></div>
    <div><dt>Reconnects</dt><dd>{status.reconnects}</dd></div>
  </dl>

  {#if status.running}
    <section class="decks" aria-label="Decks">
      {#each status.decks as d (d.deck)}
        <article class="deck" class:playing={d.playing}>
          <h2>Deck {d.deck} <span class="tag">{d.playing ? "playing" : "paused"}</span></h2>
          <p class="title">{d.title || "No track"}</p>
          <p class="muted">{d.artist || " "}</p>
          <p class="muted small">{d.bpm ? d.bpm.toFixed(1) : "-"} BPM | file path {d.pathResolved ? "found" : "not found"}</p>
          <div class="meter" role="meter" aria-label="Deck {d.deck} level" aria-valuemin="0" aria-valuemax="1" aria-valuenow={Math.round(d.level * 100) / 100} aria-valuetext="{Math.round(d.level * 100)} percent">
            <span style="width: {Math.round(d.level * 100)}%"></span>
          </div>
        </article>
      {/each}
    </section>
  {/if}

  <details class="settings">
    <summary>Settings</summary>
    <p class="muted small">Changes apply the next time the bridge is started.</p>
    <label>OSC listen port
      <input type="number" min="1" max="65535" bind:value={settings.oscPort} onchange={save} disabled={status.running} />
    </label>
    <label>Decks
      <select bind:value={settings.decks} onchange={save} disabled={status.running}>
        <option value={2}>2</option>
        <option value={4}>4</option>
      </select>
    </label>
    <fieldset disabled={status.running}>
      <legend>SoundSwitch (OS2L)</legend>
      <label class="inline"><input type="radio" value="auto" bind:group={settings.target} onchange={save} /> Auto-discover</label>
      <label class="inline"><input type="radio" value="manual" bind:group={settings.target} onchange={save} /> Manual</label>
      {#if settings.target === "auto"}
        <label>Service name filter (optional)
          <input bind:value={settings.serviceFilter} onchange={save} placeholder="any" />
        </label>
      {:else}
        <label>HOST:PORT
          <input bind:value={settings.manualAddr} onchange={save} placeholder="192.168.1.20:5000" />
        </label>
      {/if}
    </fieldset>
    <label>djay library database (optional)
      <input bind:value={settings.dbPath} onchange={save} placeholder="automatic" disabled={status.running} />
    </label>
    <label class="inline"><input type="checkbox" bind:checked={settings.autoStart} onchange={save} /> Start the bridge when the app opens</label>
  </details>
</main>

<style>
  main { display: grid; gap: 12px; max-width: 520px; margin: 0 auto; }
  h1, h2, p { margin: 0; }
  h1 { font-size: 22px; }
  h2 { font-size: 13px; display: flex; justify-content: space-between; color: var(--muted); font-weight: 600; }
  .muted { color: var(--muted); }
  .small { font-size: 12px; }
  .state { display: flex; align-items: center; gap: 12px; padding: 14px; background: var(--card); border: 1px solid var(--line); border-radius: 10px; }
  .state > div { flex: 1; min-width: 0; overflow-wrap: anywhere; }
  .dot { width: 14px; height: 14px; border-radius: 50%; background: var(--muted); flex: none; }
  .connected .dot { background: var(--ok); }
  .searching .dot, .reconnecting .dot { background: var(--warn); }
  button { font: inherit; padding: 8px 18px; border-radius: 8px; border: 1px solid var(--line); background: var(--card); color: var(--text); cursor: pointer; }
  button.primary { background: var(--accent); color: var(--accent-text); border-color: var(--accent); font-weight: 600; min-width: 80px; }
  button:disabled { opacity: 0.5; cursor: default; }
  .msg { padding: 8px 10px; border-radius: 8px; border: 1px solid currentColor; overflow-wrap: anywhere; }
  .msg.bad { color: var(--bad); }
  .msg.warn { color: var(--warn); }
  .facts { display: flex; gap: 24px; margin: 0; }
  .facts dt { font-size: 12px; color: var(--muted); }
  .facts dd { margin: 0; font-weight: 600; }
  .decks { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 8px; }
  .deck { background: var(--card); border: 1px solid var(--line); border-radius: 10px; padding: 10px; display: grid; gap: 3px; }
  .deck.playing { border-color: var(--ok); }
  .tag { font-weight: 400; }
  .title { font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .meter { height: 6px; background: var(--line); border-radius: 3px; overflow: hidden; margin-top: 4px; }
  .meter span { display: block; height: 100%; background: var(--accent); }
  .settings { background: var(--card); border: 1px solid var(--line); border-radius: 10px; padding: 10px 14px; }
  .settings summary { cursor: pointer; font-weight: 600; }
  .settings > * { margin-top: 10px; }
  label { display: grid; gap: 3px; }
  label.inline { display: flex; gap: 6px; align-items: center; }
  input:not([type="radio"], [type="checkbox"]), select { font: inherit; padding: 6px 8px; border-radius: 6px; border: 1px solid var(--line); background: var(--bg); color: var(--text); }
  fieldset { border: 1px solid var(--line); border-radius: 8px; display: grid; gap: 8px; }
</style>
