<script>
  import { invoke } from "@tauri-apps/api/core";
  import { onMount, onDestroy } from "svelte";
  import Segmented from "./Segmented.svelte";
  import { DEFAULTS, validate } from "./validate.js";

  let { settings = $bindable(), running, onback } = $props();

  let saved = $state(false);
  let saveError = $state("");
  let timer;
  let backBtn = $state();

  const errors = $derived(validate(settings));
  const hasErrors = $derived(Object.keys(errors).length > 0);

  onMount(() => backBtn?.focus());
  onDestroy(() => clearTimeout(timer));

  // Saves on every committed change; invalid drafts are shown inline and not sent.
  let seq = 0;
  async function commit() {
    const mine = ++seq; // only the newest save may update the indicator
    saveError = "";
    if (hasErrors) return (saved = false);
    try {
      await invoke("save_settings", { settings: { ...settings, oscPort: Number(settings.oscPort), decks: Number(settings.decks) } });
      if (mine !== seq) return;
      saved = true;
      clearTimeout(timer);
      timer = setTimeout(() => (saved = false), 2000);
    } catch (e) {
      if (mine !== seq) return;
      saved = false;
      saveError = String(e);
    }
  }

  function restore() {
    settings = { ...DEFAULTS };
    commit();
  }
</script>

<section class="panel" aria-labelledby="settings-title">
  <header class="bar">
    <button class="ghost" bind:this={backBtn} onclick={onback} aria-label="Back to status">&larr; Back</button>
    <h1 id="settings-title">Settings</h1>
    <span class="saved" role="status">{saved ? "Saved" : ""}</span>
  </header>

  {#if running}<p class="lock">Stop the bridge to change these. Changes apply the next time it starts.</p>{/if}
  {#if saveError}<p class="note bad" role="alert">Couldn't save settings. <span class="detail">{saveError}</span></p>{/if}

  <fieldset class="group" disabled={running}>
    <legend>Connection</legend>
    <div class="field">
      <span class="lbl" id="lbl-target">SoundSwitch (OS2L)</span>
      <Segmented name="target" label="SoundSwitch connection" bind:value={settings.target} onchange={commit}
        options={[{ value: "auto", label: "Auto-discover" }, { value: "manual", label: "Manual" }]} />
      <p class="help">{settings.target === "auto" ? "Finds SoundSwitch on your network automatically." : "Connect to a specific address instead of searching."}</p>
    </div>
    {#if settings.target === "manual"}
      <div class="field">
        <label for="addr">Address</label>
        <input id="addr" bind:value={settings.manualAddr} onchange={commit} placeholder="192.168.1.20:5000" autocomplete="off" spellcheck="false"
          aria-invalid={!!errors.manualAddr} aria-describedby="addr-help" />
        <p id="addr-help" class="help" class:err={errors.manualAddr}>{errors.manualAddr || "HOST:PORT of SoundSwitch's OS2L listener."}</p>
      </div>
    {/if}
  </fieldset>

  <fieldset class="group" disabled={running}>
    <legend>djay</legend>
    <div class="field">
      <label for="port">OSC listen port</label>
      <input id="port" type="number" inputmode="numeric" min="1" max="65535" bind:value={settings.oscPort} onchange={commit}
        aria-invalid={!!errors.oscPort} aria-describedby="port-help" class="narrow" />
      <p id="port-help" class="help" class:err={errors.oscPort}>{errors.oscPort || "The port djay sends OSC to."}</p>
    </div>
    <div class="field">
      <span class="lbl">Decks</span>
      <Segmented name="decks" label="Number of decks" bind:value={settings.decks} onchange={commit}
        options={[{ value: 2, label: "2" }, { value: 4, label: "4" }]} />
      <p class="help">How many decks to show and send.</p>
    </div>
  </fieldset>

  <details class="group adv">
    <summary>Advanced</summary>
    <div class="field">
      <label for="filter">SoundSwitch service name filter</label>
      <input id="filter" bind:value={settings.serviceFilter} onchange={commit} placeholder="any" disabled={running || settings.target === "manual"} autocomplete="off" aria-describedby="filter-help" />
      <p id="filter-help" class="help">{settings.target === "manual" ? "Only used with auto-discover." : "Only use a service whose name contains this. Leave empty for any."}</p>
    </div>
    <div class="field">
      <label for="db">djay library database</label>
      <input id="db" bind:value={settings.dbPath} onchange={commit} placeholder="Automatic" disabled={running} autocomplete="off" spellcheck="false" aria-describedby="db-help" />
      <p id="db-help" class="help">Override the path to djay's library file. Leave empty to find it automatically.</p>
    </div>
    <label class="check">
      <input type="checkbox" bind:checked={settings.autoStart} onchange={commit} disabled={running} />
      <span>Start the bridge when the app opens</span>
    </label>
  </details>

  <button class="ghost restore" onclick={restore} disabled={running}>Restore defaults</button>
</section>

<style>
  .panel { display: grid; gap: var(--s3); }
  .bar { display: flex; align-items: center; gap: var(--s3); }
  .bar h1 { flex: 1; font-size: 18px; margin: 0; }
  .saved { color: var(--ok); font-size: 13px; min-width: 48px; text-align: right; }
  .lock { margin: 0; padding: var(--s2) var(--s3); border-radius: var(--r); background: var(--card); border: 1px dashed var(--line); color: var(--muted); }
  .group { border: 1px solid var(--line); border-radius: var(--r2); background: var(--card); margin: 0; padding: var(--s2) var(--s4) var(--s4); display: grid; gap: var(--s4); min-width: 0; }
  legend { padding: 0 var(--s2); font-weight: 600; font-size: 13px; color: var(--muted); text-transform: uppercase; letter-spacing: 0.04em; }
  .group:disabled { opacity: 0.65; }
  .field { display: grid; gap: var(--s1); justify-items: start; }
  .field > :global(*) { max-width: 100%; }
  .field input:not([type="checkbox"]) { width: 100%; box-sizing: border-box; }
  .field input.narrow { width: 9em; }
  label, .lbl { font-weight: 600; }
  .help { margin: 0; font-size: 12px; color: var(--muted); }
  .help.err { color: var(--bad); }
  .adv summary { cursor: pointer; font-weight: 600; }
  .adv[open] { padding-bottom: var(--s4); }
  .adv[open] summary { margin-bottom: var(--s3); }
  .adv .field { margin-bottom: var(--s3); }
  .check { display: flex; gap: var(--s2); align-items: center; font-weight: 400; }
  .restore { justify-self: start; }
  .note { margin: 0; padding: var(--s2) var(--s3); border-radius: var(--r); border: 1px solid var(--bad); color: var(--bad); }
  .detail { overflow-wrap: anywhere; font-size: 12px; }
</style>
