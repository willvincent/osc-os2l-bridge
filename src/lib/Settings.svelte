<script>
  import { invoke } from "@tauri-apps/api/core";
  import { onMount, onDestroy } from "svelte";
  import Segmented from "./Segmented.svelte";
  import { DEFAULTS, validate, levelError } from "./validate.js";
  import { SECTIONS, sectionColor } from "./sections.js";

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

  const cell = (name, g) => settings.sectionLevels?.[name]?.groups?.[g] ?? null;
  const bank = (name) => settings.sectionLevels?.[name]?.bank ?? null;
  function setCfg(name, bank, g, v) {
    const cur = settings.sectionLevels?.[name];
    const cfg = { bank: cur?.bank ?? null, groups: [...(cur?.groups ?? [null, null, null, null])] };
    if (bank !== undefined) cfg.bank = bank;
    else cfg.groups[g] = v;
    const levels = { ...settings.sectionLevels, [name]: cfg };
    if (cfg.bank === null && cfg.groups.every((x) => x === null)) delete levels[name];
    settings.sectionLevels = levels;
    commit();
  }

  let testMsg = $state("");
  async function midiTest(kind, n) {
    testMsg = "";
    try {
      await invoke(kind === "bank" ? "midi_test_bank" : "midi_test", kind === "bank" ? { bank: n } : { group: n });
    } catch (e) {
      testMsg = String(e);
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

  <fieldset class="group" disabled={running}>
    <legend>Section lighting</legend>
    <label class="check">
      <input type="checkbox" bind:checked={settings.midiEnabled} onchange={commit} />
      <span>Send MIDI on section change</span>
    </label>
    <p class="help">Overrides manual fader moves in SoundSwitch. Applies the next time the bridge starts.</p>
    {#if settings.midiEnabled}
      <details class="levels">
        <summary>Per section: autoloop bank and group levels (%)</summary>
        <p class="help">Autoloop banks: 1 Dynamic, 2 Upbeat, 3 Smooth, 4 Random. Blank sends nothing. Uses the deck that drives the beat clock.</p>
        <table>
          <thead><tr><th></th><th>Bank</th>{#each [1, 2, 3, 4] as g}<th>G{g}</th>{/each}</tr></thead>
          <tbody>
            {#each SECTIONS as name}
              <tr>
                <th scope="row"><span class="dot" style:background={sectionColor(name)}></span>{name}</th>
                <td><select aria-label="{name} autoloop bank" value={bank(name) ?? ""}
                  onchange={(e) => setCfg(name, e.currentTarget.value === "" ? null : Number(e.currentTarget.value))}>
                  <option value="">-</option>{#each [1, 2, 3, 4] as b}<option value={b}>{b}</option>{/each}
                </select></td>
                {#each [0, 1, 2, 3] as g}
                  <td><input type="number" min="0" max="100" step="1" aria-label="{name} Group {g + 1} percent" value={cell(name, g)}
                    oninput={(e) => setCfg(name, undefined, g, e.currentTarget.value === "" ? null : e.currentTarget.valueAsNumber)} aria-invalid={!!levelError(cell(name, g))} /></td>
                {/each}
              </tr>
            {/each}
          </tbody>
        </table>
        {#if errors.sectionLevels}<p class="help err">{errors.sectionLevels}</p>{/if}
      </details>
    {/if}
  </fieldset>

  {#if settings.midiEnabled}
    <div class="learn">
      <span class="lbl">MIDI learn</span>
      <p class="help">In SoundSwitch, right-click a Group Intensity fader or an Autoloop Bank button, map it to MIDI, then click its button here.{running ? "" : " Start the bridge first."}</p>
      <div class="btns">
        {#each [1, 2, 3, 4] as g}<button class="ghost" onclick={() => midiTest("group", g)} disabled={!running}>Send Group {g}</button>{/each}
        {#each [1, 2, 3, 4] as b}<button class="ghost" onclick={() => midiTest("bank", b)} disabled={!running}>Send Bank {b}</button>{/each}
      </div>
      {#if testMsg}<p class="help err" role="alert">{testMsg}</p>{/if}
    </div>
  {/if}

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
  .levels table { border-collapse: collapse; margin-top: var(--s2); }
  .levels th { font-weight: 400; text-align: left; padding: 2px var(--s2) 2px 0; font-size: 13px; }
  .levels thead th { text-align: center; color: var(--muted); }
  .levels td input { width: 4.5em; box-sizing: border-box; }
  .levels td select { width: 3.5em; }
  .dot { display: inline-block; width: 8px; height: 8px; border-radius: 50%; margin-right: var(--s2); }
  .learn { display: grid; gap: var(--s1); }
  .btns { display: flex; flex-wrap: wrap; gap: var(--s2); }
  .restore { justify-self: start; }
  .note { margin: 0; padding: var(--s2) var(--s3); border-radius: var(--r); border: 1px solid var(--bad); color: var(--bad); }
  .detail { overflow-wrap: anywhere; font-size: 12px; }
</style>
