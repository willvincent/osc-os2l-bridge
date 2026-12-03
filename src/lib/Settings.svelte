<script module>
  // Survives closing and reopening the panel for the rest of the session.
  let lastTab = "connection";
</script>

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

  const TABS = [{ id: "connection", label: "Connection" }, { id: "lighting", label: "Lighting" }, { id: "advanced", label: "Advanced" }];
  let tab = $state(lastTab);
  let tabBtns = $state([]);
  function pick(id, focus = false) {
    tab = lastTab = id;
    if (focus) tabBtns[TABS.findIndex((t) => t.id === id)]?.focus();
  }
  function tabKey(e) {
    const i = TABS.findIndex((t) => t.id === tab);
    const to = { ArrowRight: (i + 1) % TABS.length, ArrowLeft: (i + TABS.length - 1) % TABS.length, Home: 0, End: TABS.length - 1 }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    pick(TABS[to].id, true);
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

  <div class="tabs" role="tablist" aria-label="Settings sections">
    {#each TABS as t, i (t.id)}
      <button role="tab" id="tab-{t.id}" aria-selected={tab === t.id} aria-controls="panel-{t.id}" tabindex={tab === t.id ? 0 : -1}
        bind:this={tabBtns[i]} onkeydown={tabKey} onclick={() => pick(t.id)}>{t.label}</button>
    {/each}
  </div>

  <div class="tabpanel" role="tabpanel" id="panel-connection" aria-labelledby="tab-connection" hidden={tab !== "connection"}>
    <fieldset class="plain" disabled={running}>
      <h2>SoundSwitch</h2>
      <div class="grid">
        <div class="field">
          <span class="lbl">Connection (OS2L)</span>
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
      </div>
      <h2 class="sep">djay</h2>
      <div class="grid">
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
      </div>
    </fieldset>
  </div>

  <div class="tabpanel lighting" role="tabpanel" id="panel-lighting" aria-labelledby="tab-lighting" hidden={tab !== "lighting"}>
    <fieldset class="plain" disabled={running}>
      <label class="check">
        <input type="checkbox" bind:checked={settings.midiEnabled} onchange={commit} />
        <span>Send MIDI on section change</span>
      </label>
      <p class="help">Overrides manual fader moves in SoundSwitch. Applies the next time the bridge starts.</p>
      {#if !settings.midiEnabled}
        <p class="help">When a deck's TrackSense section changes, the bridge can pick an autoloop bank and set group intensity levels in SoundSwitch for that section.</p>
      {/if}
    </fieldset>

    {#if settings.midiEnabled}
      <div class="learn">
        <h2>MIDI learn</h2>
        <p class="help">In SoundSwitch, right-click a Group Intensity fader or an Autoloop Bank button, map it to MIDI, then click its button here.{running ? "" : " Start the bridge first."}</p>
        <div class="row"><span class="lbl">Groups</span>
          {#each [1, 2, 3, 4] as g}<button class="ghost" aria-label="Send Group {g}" onclick={() => midiTest("group", g)} disabled={!running}>G{g}</button>{/each}
        </div>
        <div class="row"><span class="lbl">Autoloop banks</span>
          {#each [1, 2, 3, 4] as b}<button class="ghost" aria-label="Send Bank {b}" onclick={() => midiTest("bank", b)} disabled={!running}>{b}</button>{/each}
        </div>
        {#if testMsg}<p class="help err" role="alert">{testMsg}</p>{/if}
      </div>

      <fieldset class="plain levels" disabled={running}>
        <h2>Per section</h2>
        <p class="help">Autoloop banks: 1 Dynamic, 2 Upbeat, 3 Smooth, 4 Random. Blank sends nothing. Uses the deck that drives the beat clock.</p>
        <div class="scroll">
          <table>
            <thead><tr><th scope="col">Section</th><th scope="col">Bank</th>{#each [1, 2, 3, 4] as g}<th scope="col">G{g} <span class="unit">%</span></th>{/each}</tr></thead>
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
        </div>
        {#if errors.sectionLevels}<p class="help err">{errors.sectionLevels}</p>{/if}
      </fieldset>
    {/if}
  </div>

  <div class="tabpanel" role="tabpanel" id="panel-advanced" aria-labelledby="tab-advanced" hidden={tab !== "advanced"}>
    <fieldset class="plain" disabled={running}>
      <div class="field">
        <label for="filter">SoundSwitch service name filter</label>
        <input id="filter" bind:value={settings.serviceFilter} onchange={commit} placeholder="any" disabled={settings.target === "manual"} autocomplete="off" aria-describedby="filter-help" />
        <p id="filter-help" class="help">{settings.target === "manual" ? "Only used with auto-discover." : "Only use a service whose name contains this. Leave empty for any."}</p>
      </div>
      <div class="field">
        <label for="db">djay library database</label>
        <input id="db" bind:value={settings.dbPath} onchange={commit} placeholder="Automatic" autocomplete="off" spellcheck="false" aria-describedby="db-help" />
        <p id="db-help" class="help">Override the path to djay's library file. Leave empty to find it automatically.</p>
      </div>
      <label class="check">
        <input type="checkbox" bind:checked={settings.autoStart} onchange={commit} />
        <span>Start the bridge when the app opens</span>
      </label>
      <div class="restore"><button class="ghost danger" onclick={restore}>Restore defaults</button></div>
    </fieldset>
  </div>
</section>

<style>
  .panel { display: flex; flex-direction: column; gap: var(--s3); height: calc(100vh - 2 * var(--s4)); min-height: 0; }
  .bar { display: flex; align-items: center; gap: var(--s3); }
  .bar h1 { flex: 1; font-size: 18px; margin: 0; }
  .saved { color: var(--ok); font-size: 13px; min-width: 48px; text-align: right; }
  .lock { margin: 0; padding: var(--s2) var(--s3); border-radius: var(--r); background: var(--card); border: 1px dashed var(--line); color: var(--muted); }
  .tabs { display: flex; gap: var(--s1); border-bottom: 1px solid var(--line); }
  .tabs button { border: 0; border-bottom: 2px solid transparent; border-radius: var(--r) var(--r) 0 0; background: none; color: var(--muted); padding: var(--s2) var(--s4); margin-bottom: -1px; }
  .tabs button:hover { color: var(--text); }
  .tabs button[aria-selected="true"] { color: var(--text); font-weight: 600; border-bottom-color: var(--accent); }
  .tabpanel { flex: 1; min-height: 0; display: flex; flex-direction: column; gap: var(--s4); overflow-y: auto; padding: var(--s2) 2px 2px; }
  .tabpanel[hidden] { display: none; }
  .plain { border: 0; margin: 0; padding: 0; min-width: 0; display: grid; gap: var(--s4); align-content: start; }
  .plain:disabled { opacity: 0.65; }
  .lighting .levels { flex: 1; min-height: 0; grid-template-rows: auto auto minmax(0, 1fr) auto; }
  h2 { margin: 0; font-size: 12px; font-weight: 600; color: var(--muted); text-transform: uppercase; letter-spacing: 0.04em; }
  h2.sep { padding-top: var(--s4); border-top: 1px solid var(--line); }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(190px, 1fr)); gap: var(--s4); }
  .field { display: grid; gap: var(--s1); justify-items: start; align-content: start; }
  .field > :global(*) { max-width: 100%; }
  .field input:not([type="checkbox"]) { width: 100%; }
  .field input.narrow { width: 9em; }
  label, .lbl { font-weight: 600; }
  .help { margin: 0; font-size: 12px; color: var(--muted); }
  .help.err { color: var(--bad); }
  .check { display: flex; gap: var(--s2); align-items: center; font-weight: 400; }
  .learn { display: grid; gap: var(--s2); }
  .row { display: flex; align-items: center; gap: var(--s2); }
  .row .lbl { width: 8.5em; font-weight: 400; color: var(--muted); }
  .row button { min-width: 3em; padding: var(--s1) var(--s3); border-color: var(--line); }
  .scroll { overflow: auto; min-height: 0; border: 1px solid var(--line); border-radius: var(--r2); background: var(--card); }
  table { border-collapse: separate; border-spacing: 0; width: 100%; table-layout: fixed; }
  th:nth-child(2) { width: 56px; }
  th:nth-child(n+3) { width: 58px; }
  th, td { padding: 0 var(--s2); height: 36px; border-bottom: 1px solid var(--line); }
  tbody tr:last-child > * { border-bottom: 0; }
  thead th { position: sticky; top: 0; z-index: 1; background: var(--card); height: 32px; font-size: 12px; font-weight: 600; color: var(--muted); text-align: center; }
  thead th:first-child, tbody th { text-align: left; padding-left: var(--s3); }
  tbody th { font-weight: 400; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; font-size: 13px; }
  tbody tr:hover > * { background: var(--bg); }
  .unit { font-weight: 400; opacity: 0.8; }
  td { text-align: center; }
  td input { width: 100%; min-width: 0; padding: var(--s1) 2px; text-align: center; appearance: textfield; -moz-appearance: textfield; }
  td select { width: 100%; min-width: 0; font: inherit; padding: var(--s1) 0; }
  .dot { display: inline-block; width: 8px; height: 8px; border-radius: 50%; margin-right: var(--s2); }
  .restore { margin-top: var(--s4); padding-top: var(--s3); border-top: 1px solid var(--line); }
  .danger { color: var(--bad); }
  .danger:hover:not(:disabled) { border-color: var(--bad); }
  .note { margin: 0; padding: var(--s2) var(--s3); border-radius: var(--r); border: 1px solid var(--bad); color: var(--bad); }
  .detail { overflow-wrap: anywhere; font-size: 12px; }
</style>
