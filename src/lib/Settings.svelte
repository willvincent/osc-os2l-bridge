<script module>
  // Survives closing and reopening the panel for the rest of the session.
  let lastTab = "connection";
</script>

<script>
  import { invoke } from "@tauri-apps/api/core";
  import { onMount, onDestroy } from "svelte";
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import Segmented from "./Segmented.svelte";
  import { DEFAULTS, validate, levelError, bpmRangesError, testBpmError, testBeats } from "./validate.js";
  import { SECTIONS, sectionColor } from "./sections.js";
  import { bankNote } from "./bankNote.js";

  let { settings = $bindable(), running, saveWarning = "", midiLog = [], index = { building: false, entries: 0, millis: 0 }, onback } = $props();

  let saved = $state(false);
  let saveError = $state("");
  let timer;
  let backBtn = $state();

  const errors = $derived(validate(settings));
  // An invalid or overlapping range stays in the draft with its inline error but is left out of what is saved,
  // so it never blocks the other settings.
  const savedRanges = $derived((settings.bpmRanges ?? []).reduce((kept, r) => (bpmRangesError([...kept, r]) ? kept : [...kept, r]), []));
  const hasErrors = $derived(Object.keys(validate({ ...settings, bpmRanges: savedRanges })).length > 0);

  onMount(() => backBtn?.focus());
  onDestroy(() => clearTimeout(timer));

  // Saves on every committed change; invalid drafts are shown inline and not sent.
  let seq = 0;
  async function commit() {
    const mine = ++seq; // only the newest save may update the indicator
    saveError = "";
    if (hasErrors) return (saved = false);
    try {
      await invoke("save_settings", { settings: { ...settings, bpmRanges: $state.snapshot(savedRanges), oscPort: Number(settings.oscPort), decks: Number(settings.decks) } });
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

  // Which table the Sections tab edits: -1 = the default table, else an index into settings.bpmRanges.
  let sel = $state(-1);
  const idx = $derived(sel < (settings.bpmRanges?.length ?? 0) ? sel : -1);
  const table = $derived(idx < 0 ? settings.sectionLevels : settings.bpmRanges[idx].sections);
  function setTable(sections) {
    if (idx < 0) settings.sectionLevels = sections;
    else settings.bpmRanges = settings.bpmRanges.map((r, i) => (i === idx ? { ...r, sections } : r));
  }
  const rangeLabel = (r) => (r.min == null ? (r.max == null ? "New range" : `Below ${r.max}`) : r.max == null ? `${r.min} and up` : `${r.min}-${r.max}`);
  function addRange() {
    const sections = structuredClone($state.snapshot(settings.sectionLevels));
    settings.bpmRanges = [...(settings.bpmRanges ?? []), { min: null, max: null, sections }];
    sel = settings.bpmRanges.length - 1;
    openLoops = {};
    commit();
  }
  function removeRange() {
    settings.bpmRanges = settings.bpmRanges.filter((_, i) => i !== idx);
    sel = -1;
    openLoops = {};
    commit();
  }
  const bound = (el) => (Number.isFinite(el.valueAsNumber) ? el.valueAsNumber : null); // partial input reads as blank
  function setBound(key, v) {
    settings.bpmRanges = settings.bpmRanges.map((r, i) => (i === idx ? { ...r, [key]: v } : r));
    commit();
  }
  const cell = (name, g) => table?.[name]?.groups?.[g] ?? null;
  const bank = (name) => table?.[name]?.bank ?? null;
  const loops = (name) => table?.[name]?.loops ?? [];
  const chosen = (name, k) => !loops(name).length || loops(name).includes(k);
  const LOOPS = Array.from({ length: 32 }, (_, i) => i + 1);
  // Expanded by default when a subset is active, so a hidden subset is not invisible; a click overrides.
  let openLoops = $state({});
  const loopsOpen = (name) => openLoops[name] ?? loops(name).length > 0;
  function toggleLoop(name, k) {
    const next = LOOPS.filter((n) => (n === k ? !chosen(name, n) : chosen(name, n)));
    if (next.length) setCfg(name, undefined, undefined, undefined, next.length === 32 ? [] : next);
  }
  // Test sends go out even while paused or the bridge is stopped.
  let testError = $state("");
  const SLOTS = Array.from({ length: 32 }, (_, i) => i + 1);
  async function testSend(cmd, args) {
    try {
      await invoke(cmd, args);
      testError = "";
    } catch (e) {
      testError = String(e);
    }
  }
  // Test MIDI Clock: a per-session tempo, not a setting. The command returns when the test is over.
  let testBpm = $state(120);
  let clockTesting = $state(false);
  let clockBpm = $state(120);
  const bpmBad = $derived(testBpmError(testBpm));
  async function testClock() {
    clockBpm = Number(testBpm);
    clockTesting = true;
    await testSend("test_midi_clock", { bpm: clockBpm });
    clockTesting = false;
  }
  function setCfg(name, bank, g, v, picked) {
    const cur = table?.[name];
    const cfg = { bank: cur?.bank ?? null, groups: [...(cur?.groups ?? [null, null, null, null])], loops: [...loops(name)] };
    if (picked !== undefined) cfg.loops = picked;
    else if (bank !== undefined) {
      cfg.bank = bank;
      if (bank === null) {
        cfg.loops = []; // a subset only means something with a bank
        delete openLoops[name];
      }
    }
    else cfg.groups[g] = v;
    const levels = { ...table, [name]: cfg };
    if (cfg.bank === null && cfg.groups.every((x) => x === null) && !cfg.loops.length) delete levels[name];
    setTable(levels);
    commit();
  }

  // Pause hotkey capture: the next modifier+key press becomes a Tauri accelerator.
  let recording = $state(false);
  const isMac = /Mac/.test(navigator.platform);
  const MAC = { Ctrl: "⌃", Alt: "⌥", Shift: "⇧", Super: "⌘", Cmd: "⌘", CmdOrCtrl: "⌘", Command: "⌘", Control: "⌃", Option: "⌥" };
  const MAC_ORDER = ["⌃", "⌥", "⇧", "⌘"];
  // Display only; the stored accelerator string is unchanged.
  function showHotkey(v) {
    if (!isMac) return v;
    const parts = v.split("+").map((p) => MAC[p] ?? p);
    const mods = parts.filter((p) => MAC_ORDER.includes(p)).sort((a, b) => MAC_ORDER.indexOf(a) - MAC_ORDER.indexOf(b));
    return mods.join("") + parts.filter((p) => !MAC_ORDER.includes(p)).join("");
  }
  function setHotkey(v) {
    settings.pauseHotkey = v;
    commit();
  }
  function keyName(code) {
    return code.match(/^Key([A-Z])$|^Digit(\d)$|^(F\d+)$/)?.slice(1).find(Boolean) ?? code.match(/^Arrow(\w+)$/)?.[1] ?? (["Space", "Enter", "Tab", "Home", "End", "PageUp", "PageDown"].includes(code) ? code : "");
  }
  function record() {
    if (recording) return stop?.();
    recording = true;
    const on = (e) => {
      e.preventDefault();
      e.stopPropagation(); // Esc must not also close the panel
      if (e.code === "Escape") return stop();
      const key = keyName(e.code);
      if (!key || !(e.ctrlKey || e.altKey || e.metaKey)) return; // keep waiting for a usable combination
      setHotkey([e.ctrlKey && "Ctrl", e.altKey && "Alt", e.shiftKey && "Shift", e.metaKey && "Super", key].filter(Boolean).join("+"));
      stop();
    };
    stop = () => {
      window.removeEventListener("keydown", on, true);
      recording = false;
      stop = null;
    };
    window.addEventListener("keydown", on, true);
  }
  let stop = null;
  onDestroy(() => stop?.());

  // Pause MIDI note: a controller note-on on the chosen input port toggles the pause (on the channel it was learned from).
  let inputs = $state([]);
  let learning = $state(false);
  let learnError = $state("");
  const NOTES = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
  const noteLabel = (n, ch) => `Note ${n} / ${NOTES[n % 12]}${Math.floor(n / 12) - 1}${ch == null ? "" : `, ch ${ch + 1}`}`;
  async function refreshInputs() {
    try {
      inputs = await invoke("list_midi_inputs");
      learnError = "";
    } catch (e) {
      learnError = String(e);
    }
  }
  function setPort(v) {
    settings.pauseMidiPort = v;
    if (!v) clearNote();
    commit();
  }
  function clearNote() {
    settings.pauseMidiNote = settings.pauseMidiChannel = null;
  }
  async function learn() {
    if (learning) return invoke("cancel_learn_midi_note");
    learning = true;
    learnError = "";
    try {
      [settings.pauseMidiNote, settings.pauseMidiChannel] = await invoke("learn_midi_note");
      commit();
    } catch (e) {
      if (e !== "Cancelled") learnError = String(e);
    }
    learning = false;
  }
  // MIDI output: the default (our virtual port, or loopMIDI on Windows) or any other port by id, else name.
  let outputs = $state([]);
  let outputError = $state("");
  async function refreshOutputs() {
    try {
      outputs = await invoke("list_midi_outputs");
      outputError = "";
    } catch (e) {
      outputError = String(e);
    }
  }
  const chosenOutput = () => settings.midiOutput && (outputs.find((o) => o.id === settings.midiOutput.id) ?? outputs.find((o) => o.name === settings.midiOutput.name));
  function setOutput(v) {
    if (v === "__missing") return;
    const o = outputs.find((o) => o.id === v);
    settings.midiOutput = o ? { name: o.name, id: o.id } : null;
    commit();
  }
  onMount(() => { refreshInputs(); refreshOutputs(); });
  onDestroy(() => invoke("cancel_learn_midi_note"));

  let exportPath = $state("");
  let exportErr = $state("");
  async function exportMapping() {
    exportPath = exportErr = "";
    try {
      exportPath = await invoke("export_soundswitch_mapping");
    } catch (e) {
      exportErr = String(e);
    }
  }

  const TABS = [{ id: "connection", label: "Connection" }, { id: "midi", label: "MIDI" }, { id: "sections", label: "Sections" }, { id: "advanced", label: "Advanced" }];
  let tab = $state(lastTab);
  let tabBtns = $state([]);
  function pick(id, focus = false) {
    tab = lastTab = id;
    if (focus) tabBtns[TABS.findIndex((t) => t.id === id)]?.focus();
  }
  // Native title tracks the pane; the browser dev-mock has no window, so failures are ignored.
  const setTitle = (t) => { try { getCurrentWindow().setTitle(t)?.catch?.(() => {}); } catch {} };
  $effect(() => setTitle(`Settings – ${TABS.find((t) => t.id === tab).label}`));
  onDestroy(() => setTitle("OSC to OS2L Bridge"));
  function tabKey(e) {
    const i = TABS.findIndex((t) => t.id === tab);
    const to = { ArrowRight: (i + 1) % TABS.length, ArrowLeft: (i + TABS.length - 1) % TABS.length, Home: 0, End: TABS.length - 1 }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    pick(TABS[to].id, true);
  }

  // Clone DEFAULTS, never the state proxy (structuredClone cannot copy a proxy).
  function resetSections() {
    // The default table goes back to the factory table; a range goes back to a copy of the current default.
    setTable(structuredClone(idx < 0 ? DEFAULTS.sectionLevels : $state.snapshot(settings.sectionLevels)));
    openLoops = {};
    commit();
  }

  function restore() {
    settings = structuredClone(DEFAULTS);
    commit();
  }
</script>

<section class="panel" aria-labelledby="settings-title">
  <header class="bar">
    <button class="ghost" bind:this={backBtn} onclick={onback} aria-label="Back to status">&larr; Back</button>
    <h1 id="settings-title">Settings</h1>
    <span class="saved" role="status">{saved ? "Saved" : ""}</span>
  </header>

  {#if saveError}<p class="note bad" role="alert">Couldn't save settings. <span class="detail">{saveError}</span></p>{/if}
  {#if saveWarning}<p class="note soft" role="status">Settings couldn't be saved, but they still apply until you quit. <span class="detail">{saveWarning}</span></p>{/if}

  <div class="tabs" role="tablist" aria-label="Settings sections">
    {#each TABS as t, i (t.id)}
      <button role="tab" id="tab-{t.id}" aria-selected={tab === t.id} aria-controls="panel-{t.id}" tabindex={tab === t.id ? 0 : -1}
        bind:this={tabBtns[i]} onkeydown={tabKey} onclick={() => pick(t.id)}>{t.label}</button>
    {/each}
  </div>

  <div class="tabpanel" role="tabpanel" id="panel-connection" aria-labelledby="tab-connection" hidden={tab !== "connection"}>
    <div class="body">
      {#if running}<p class="lock">Stop the bridge to change these. Changes apply the next time it starts.</p>{/if}
      <fieldset class="plain" disabled={running}>
        <h2>SoundSwitch</h2>
        <div class="card">
          <label class="check">
            <input type="checkbox" bind:checked={settings.midiOnly} onchange={commit} />
            <span>MIDI only (don't connect to OS2L / SoundSwitch)</span>
          </label>
          <p class="help">Section lighting and tempo still go out as MIDI; nothing is sent over OS2L and SoundSwitch isn't searched for.</p>
          <fieldset class="plain" disabled={settings.midiOnly}>
          <div class="row2">
            <span class="lbl">Connection (OS2L)</span>
            <div class="ctl">
              <Segmented name="target" label="SoundSwitch connection" bind:value={settings.target} onchange={commit}
                options={[{ value: "auto", label: "Auto-discover" }, { value: "manual", label: "Manual" }]} />
              <p class="help">{settings.target === "auto" ? "Finds SoundSwitch on your network automatically." : "Connect to a specific address instead of searching."}</p>
            </div>
          </div>
          {#if settings.target === "manual"}
            <div class="row2">
              <label for="addr">Address</label>
              <div class="ctl">
                <input id="addr" bind:value={settings.manualAddr} onchange={commit} placeholder="192.168.1.20:5000" autocomplete="off" spellcheck="false"
                  aria-invalid={!!errors.manualAddr} aria-describedby="addr-help" />
                <p id="addr-help" class="help" class:err={errors.manualAddr}>{errors.manualAddr || "HOST:PORT of SoundSwitch's OS2L listener."}</p>
              </div>
            </div>
          {/if}
          </fieldset>
        </div>
        <h2>djay</h2>
        <div class="card">
          <div class="row2">
            <label for="port">OSC listen port</label>
            <div class="ctl">
              <input id="port" type="number" inputmode="numeric" min="1" max="65535" bind:value={settings.oscPort} onchange={commit}
                aria-invalid={!!errors.oscPort} aria-describedby="port-help" class="narrow" />
              <p id="port-help" class="help" class:err={errors.oscPort}>{errors.oscPort || "The port djay sends OSC to."}</p>
            </div>
          </div>
          <div class="row2">
            <span class="lbl">Decks</span>
            <div class="ctl">
              <Segmented name="decks" label="Number of decks" bind:value={settings.decks} onchange={commit}
                options={[{ value: 2, label: "2" }, { value: 4, label: "4" }]} />
              <p class="help">How many decks to show and send.</p>
            </div>
          </div>
        </div>
      </fieldset>
    </div>
  </div>

  <div class="tabpanel" role="tabpanel" id="panel-midi" aria-labelledby="tab-midi" hidden={tab !== "midi"}>
    <div class="body">
      <h2>Section lighting</h2>
      <div class="card">
        <label class="check">
          <input type="checkbox" bind:checked={settings.midiEnabled} onchange={commit} />
          <span>Send MIDI on section change</span>
        </label>
        <p class="help">Overrides manual fader moves in SoundSwitch.</p>
        {#if settings.midiEnabled}
          <label class="check">
            <input type="checkbox" bind:checked={settings.lightingPaused} onchange={commit} />
            <span>Pause MIDI lighting</span>
          </label>
          <p class="help">Pause by hand, e.g. for a scripted track the bridge can't detect.</p>
          <details class="more"><summary>More</summary><p class="help">MIDI lighting overrides SoundSwitch scripts, even with its "override scripted tracks" setting off. Also available on the main screen. The port stays open for MIDI learn.</p></details>
          <div class="row2">
            <span class="lbl">Pause hotkey</span>
            <div class="ctl">
              <div class="btns">
                <code>{recording ? "Press a combination..." : showHotkey(settings.pauseHotkey) || "None"}</code>
                <button onclick={record} aria-pressed={recording}>{recording ? "Cancel" : "Record"}</button>
                <button onclick={() => setHotkey("")} disabled={!settings.pauseHotkey}>Clear</button>
              </div>
              <p class="help">Toggles the pause from any app. Needs Ctrl, Alt or Cmd; Esc cancels.</p>
            </div>
          </div>
          <div class="row2">
            <label for="pause-in">Pause MIDI input</label>
            <div class="ctl">
              <div class="btns">
                <select id="pause-in" value={settings.pauseMidiPort} onchange={(e) => setPort(e.currentTarget.value)}>
                  <option value="">None</option>
                  {#each inputs as n}<option value={n}>{n}</option>{/each}
                  {#if settings.pauseMidiPort && !inputs.includes(settings.pauseMidiPort)}<option value={settings.pauseMidiPort}>{settings.pauseMidiPort} (not found)</option>{/if}
                </select>
                <button onclick={refreshInputs}>Refresh</button>
              </div>
              <div class="btns">
                <code>{learning ? "Press a note..." : settings.pauseMidiNote == null ? "No note" : noteLabel(settings.pauseMidiNote, settings.pauseMidiChannel)}</code>
                <button onclick={learn} aria-pressed={learning} disabled={!settings.pauseMidiPort}>{learning ? "Cancel" : "Learn"}</button>
                <button onclick={() => { clearNote(); commit(); }} disabled={settings.pauseMidiNote == null}>Clear</button>
              </div>
              <p class="help" class:err={learnError}>{learnError || "That note, on the channel it was learned from, toggles the pause. Learn waits 15 s."}</p>
            </div>
          </div>
          <label class="check">
            <input type="checkbox" bind:checked={settings.skipScriptedTracks} onchange={commit} disabled={settings.midiOnly} />
            <span>Leave scripted tracks to their script</span>
          </label>
          <p class="help">{settings.midiOnly ? "Not used in MIDI only mode: MIDI lighting always runs." : "When on, the bridge sends no MIDI lighting while the driving deck plays a SoundSwitch-scripted track."}</p>
          <details class="more"><summary>More</summary><p class="help">The track is detected by SoundSwitch's SOUNDSWITCH_ID tag in the file. When off, MIDI lighting also runs over scripted tracks.</p></details>
          <div class="row2">
            <label for="ease">Group fader easing (ms)</label>
            <div class="ctl">
              <span class="unit"><input id="ease" type="number" inputmode="numeric" min="0" max="10000" step="50" bind:value={settings.groupEaseMs} onchange={commit}
                aria-invalid={!!errors.groupEaseMs} aria-describedby="ease-help" class="narrow" /> ms</span>
              <p id="ease-help" class="help" class:err={errors.groupEaseMs}>{errors.groupEaseMs || "0 snaps the group faders; more glides them to each section's level."}</p>
            </div>
          </div>
        {/if}
        {#if settings.midiEnabled}
          <p class="port">Port: <strong>OSC to OS2L Bridge</strong></p>
        {:else}
          <p class="help">Turn this on to create the MIDI port.</p>
          <details class="more"><summary>More</summary><p class="help">When the driving deck's TrackSense section changes, the bridge can pick an autoloop bank and set group intensity levels in SoundSwitch.</p></details>
        {/if}
      </div>

      <h2>MIDI output</h2>
      <div class="card">
        <div class="row2">
          <label for="midi-out">MIDI output</label>
          <div class="ctl">
            <div class="btns">
              <select id="midi-out" value={chosenOutput()?.id ?? (settings.midiOutput ? "__missing" : "")} onchange={(e) => setOutput(e.currentTarget.value)}>
                <option value="">Default (OSC to OS2L Bridge port)</option>
                {#each outputs as o}<option value={o.id}>{o.name}</option>{/each}
                {#if settings.midiOutput && !chosenOutput()}<option value="__missing">{settings.midiOutput.name} (not found)</option>{/if}
              </select>
              <button onclick={refreshOutputs}>Refresh</button>
            </div>
            <p class="help" class:err={outputError}>{outputError || "The default is a virtual port on Mac and Linux, or the loopMIDI port on Windows. Pick a hardware interface to send to a MIDI cable."}</p>
          </div>
        </div>
        <label class="check">
          <input type="checkbox" bind:checked={settings.midiClock} onchange={commit} />
          <span>Send MIDI Clock</span>
        </label>
        <p class="help">24 clock ticks per beat, in step with the lights, from the deck that drives the beat clock. Works without section lighting. Each beat sends one beat's worth of ticks, so the clock goes quiet when beats stop unless you keep it running below.</p>
        <label class="check">
          <input type="checkbox" bind:checked={settings.midiTransport} onchange={commit} disabled={!settings.midiClock} />
          <span>Send Start / Stop / Continue and Song Position</span>
        </label>
        <p class="help">Tells a clock follower (a lighting desk, a drum machine) when to play and stop, and where in the track to resume. Stop is sent when the beats end.</p>
        <label class="check">
          <input type="checkbox" bind:checked={settings.midiClockFreeRun} onchange={commit} disabled={!settings.midiClock} />
          <span>Keep the clock running between beats</span>
        </label>
        <p class="help">Keeps ticking at the last tempo and re-syncs on each beat, instead of going quiet when beats stop. With Start / Stop on, Stop is sent when the deck stops playing.</p>
      </div>

      <h2>SoundSwitch mapping</h2>
      <div class="card">
        <p class="help">Writes a ready-made SoundSwitch MIDI mapping. Experimental: based on SoundSwitch's undocumented file format.</p>
        <details class="more"><summary>More</summary><p class="help">The mapping covers autoloops 1-128 (notes 0-127), Group Intensity 1-4 (CC 102-105) and Override Scripted Tracks (note 0 on channel 2).</p></details>
        <div class="btns"><button onclick={exportMapping}>Export SoundSwitch mapping</button></div>
        {#if exportErr}<p class="help err" role="alert">{exportErr}</p>{/if}
        {#if exportPath}
          <p class="help">Written to {exportPath}</p>
          <details class="more"><summary>How to install the mapping</summary>
          <ol class="steps">
            <li>Quit SoundSwitch.</li>
            <li>Open your SoundSwitch project's folder (Music > SoundSwitch on macOS, Documents > SoundSwitch on Windows). On macOS right click the .ssproj package > Show Package Contents. Then open recordable.</li>
            <li>Back up the existing 7ce5eb8b689a957b8032d703a1ace534.dat if there is one (copy it somewhere safe).</li>
            <li>Copy the exported file there, replacing it.</li>
            <li>Start SoundSwitch. Notes 0-127 and Group CCs 102-105 should show as mapped. If it doesn't load, re-run the export with SoundSwitch closed.</li>
          </ol>
          </details>
        {/if}
        <p class="help err">Replaces SoundSwitch's whole MIDI mapping for that project. Back up the existing file first.</p>
      </div>

      <h2>Test / learn</h2>
      <div class="card">
        <p class="help">Sends one message now, even while paused, so another device can learn it. Needs the MIDI port open.</p>
        <h3 class="sub">Intensity sliders</h3>
        <div class="btns">
          {#each [0, 1, 2, 3] as g}
            <button class="tst" onclick={() => testSend("test_midi_group", { group: g, percent: 100 })} aria-label="Send Group {g + 1} at 100% (CC {102 + g})" title="CC {102 + g}"><svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true"><path d="M9 1 3 9h4l-1 6 7-9H9z" fill="currentColor"/></svg> Group {g + 1}</button>
          {/each}
        </div>
        <h3 class="sub">Override Scripted Tracks</h3>
        <div class="btns">
          <button class="tst" onclick={() => testSend("test_midi_override")}>Override Scripted Tracks</button>
        </div>
        <p class="help">Toggles SoundSwitch's Override Scripted Tracks; map it with Learn.</p>
        <h3 class="sub">MIDI Clock</h3>
        <div class="btns">
          <input type="number" class="narrow" min="20" max="300" step="0.1" bind:value={testBpm} aria-label="Test tempo in BPM" aria-invalid={!!bpmBad} title={bpmBad} disabled={clockTesting} />
          <span>BPM</span>
          <button class="tst" onclick={testClock} disabled={clockTesting || !!bpmBad}>{clockTesting ? `Sending ${clockBpm} BPM...` : "Test MIDI Clock"}</button>
        </div>
        <p class="help">Sends about 16 s of clock at this tempo{bpmBad ? "" : ` (${testBeats(testBpm)} beats, ${((testBeats(testBpm) * 60) / testBpm).toFixed(1)} s)`}: the receiver should settle on this BPM. Turn on Send MIDI Clock or section lighting so the port is open.</p>
        <h3 class="sub">Banks</h3>
        {#each [1, 2, 3, 4] as b}
          <h4 class="sub">Bank {b}</h4>
          <div class="slots">
            {#each SLOTS as s}
              <button class="tst" style:grid-column={Math.floor((s - 1) / 8) + 1} style:grid-row={((s - 1) % 8) + 1}
                onclick={() => testSend("test_midi_note", { note: bankNote(b, s) })} aria-label="Send Bank {b} slot {s} (note {bankNote(b, s)})" title="Note {bankNote(b, s)}">{s}</button>
            {/each}
          </div>
        {/each}
        {#if testError}<p class="help err" role="alert">{testError}</p>{/if}
      </div>

      {#if settings.midiEnabled}
        <h2>Recent MIDI</h2>
        <div class="card">
          {#if midiLog.length}
            <ol class="log">{#each midiLog as line}<li>{line}</li>{/each}</ol>
          {:else}
            <p class="help">Nothing sent yet.</p>
          {/if}
        </div>
      {/if}
    </div>
  </div>

  <div class="tabpanel" role="tabpanel" id="panel-sections" aria-labelledby="tab-sections" hidden={tab !== "sections"}>
    <div class="body">
      {#if !settings.midiEnabled}<p class="help off">Section lighting is off. Turn it on in the MIDI tab.</p>{/if}
      <div class="toolbar">
        <label for="tbl">Table</label>
        <select id="tbl" value={idx} onchange={(e) => { sel = Number(e.currentTarget.value); openLoops = {}; }}>
          <option value={-1}>Default (all BPM)</option>
          {#each settings.bpmRanges ?? [] as r, i}<option value={i}>{rangeLabel(r)}</option>{/each}
        </select>
        <button class="small" onclick={addRange}>Add BPM range</button>
        <button class="small" onclick={resetSections}>Reset to defaults</button>
      </div>
      {#if idx >= 0}
        {@const r = settings.bpmRanges[idx]}
        <div class="toolbar">
          <label for="bpm-from">From</label>
          <input id="bpm-from" type="number" min="1" max="999" step="0.1" class="narrow" value={r.min} aria-invalid={!!errors.bpmRanges}
            oninput={(e) => setBound("min", bound(e.currentTarget))} />
          <label for="bpm-to">To</label>
          <input id="bpm-to" type="number" min="1" max="999" step="0.1" class="narrow" value={r.max} aria-invalid={!!errors.bpmRanges}
            oninput={(e) => setBound("max", bound(e.currentTarget))} />
          <span>BPM</span>
          <button class="small" onclick={removeRange}>Remove range</button>
        </div>
      {/if}
      <p class="help">Ranges apply by tempo; any other BPM uses the default table.</p>
      {#if errors.bpmRanges}<p class="help err" role="alert">{errors.bpmRanges} This range is not saved until it is valid.</p>{/if}
      <p class="help">Bank N plays a random autoloop from bank N (32 autoloops each): 1 Dynamic, 2 Upbeat, 3 Smooth, 4 Random. Blank sends nothing. Uses the deck that drives the beat clock. G1–G4 are group intensity levels in percent.</p>
      <div class="table">
        <table>
          <thead><tr><th scope="col">Section</th><th scope="col">Bank</th>{#each [1, 2, 3, 4] as g}<th scope="col" title="Group {g} intensity (%)" aria-label="Group {g} intensity (%)">G{g}</th>{/each}</tr></thead>
          {#each SECTIONS as name}
            <tbody>
              <tr class:grouped={bank(name) !== null}>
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
              {#if bank(name) !== null}
                <tr class="loops">
                  <td colspan="6">
                    <button type="button" class="disclose" aria-expanded={loopsOpen(name)} aria-label="{name} choose loops"
                      onclick={() => (openLoops[name] = !loopsOpen(name))}>
                      <span><span class="chev" aria-hidden="true">{loopsOpen(name) ? "▾" : "▸"}</span> Choose loops</span>
                      <span class="count">({loops(name).length || 32} of 32)</span>
                    </button>
                    {#if loopsOpen(name)}
                      <div class="loopgrid">
                        {#each LOOPS as k}
                          <label><input type="checkbox" aria-label="{name} loop {k}" checked={chosen(name, k)} disabled={chosen(name, k) && (loops(name).length || 32) === 1}
                            onchange={() => toggleLoop(name, k)} />{k}</label>
                        {/each}
                      </div>
                    {/if}
                  </td>
                </tr>
              {/if}
            </tbody>
          {/each}
        </table>
      </div>
      {#if errors.sectionLevels}<p class="help err">{errors.sectionLevels}</p>{/if}
    </div>
  </div>

  <div class="tabpanel" role="tabpanel" id="panel-advanced" aria-labelledby="tab-advanced" hidden={tab !== "advanced"}>
    <div class="body">
      <h2>Light timing</h2>
      <div class="card">
        <div class="row2">
          <label for="offset">Timing offset</label>
          <div class="ctl">
            <span class="unit"><input id="offset" type="number" inputmode="numeric" min="-200" max="500" step="5" bind:value={settings.lightOffsetMs} onchange={commit}
              aria-invalid={!!errors.lightOffsetMs} aria-describedby="offset-help" class="narrow" /> ms</span>
            <p id="offset-help" class="help" class:err={errors.lightOffsetMs}>{errors.lightOffsetMs || "Negative sends beats earlier, positive delays them."}</p>
            {#if !errors.lightOffsetMs}<details class="more"><summary>More</summary><p class="help">Negative suits lights lagging the music; positive suits lights ahead (e.g. slow speakers). Section changes can only be delayed: negative values leave them as they are. Applies immediately.</p></details>{/if}
          </div>
        </div>
      </div>
      <h2>Library</h2>
      <div class="card">
        <div class="row2">
          <button onclick={() => invoke("rebuild_library_index")} disabled={!running || index.building}>Rebuild library index</button>
          <div class="ctl">
            <p class="help" role="status">{index.building ? "Indexing..." : running && index.entries ? `Indexed ${index.entries.toLocaleString()} tracks in ${(index.millis / 1000).toFixed(1)} s` : ""}</p>
          </div>
        </div>
        <p class="help">Use this after adding tracks to djay while the bridge is running. Streaming tracks don't need it.</p>
      </div>
      {#if running}<p class="lock">Stop the bridge to change the settings below. Changes apply the next time it starts.</p>{/if}
      <fieldset class="plain" disabled={running}>
        <h2>Discovery and library</h2>
        <div class="card">
          <div class="row2">
            <label for="filter">Service name filter</label>
            <div class="ctl">
              <input id="filter" bind:value={settings.serviceFilter} onchange={commit} placeholder="any" disabled={settings.target === "manual"} autocomplete="off" aria-describedby="filter-help" />
              <p id="filter-help" class="help">{settings.target === "manual" ? "Only used with auto-discover." : "Only use a SoundSwitch service whose name contains this. Leave empty for any."}</p>
            </div>
          </div>
          <div class="row2">
            <label for="db">djay library database</label>
            <div class="ctl">
              <input id="db" bind:value={settings.dbPath} onchange={commit} placeholder="Automatic" autocomplete="off" spellcheck="false" aria-describedby="db-help" />
              <p id="db-help" class="help">Override the path to djay's library file. Leave empty to find it automatically.</p>
            </div>
          </div>
        </div>
        <h2>Streaming tracks</h2>
        <div class="card">
          <label class="check">
            <input type="checkbox" bind:checked={settings.placeholderPaths} onchange={commit} />
            <span>Send a placeholder file path for tracks without a local file</span>
          </label>
          <p class="help">SoundSwitch may treat a deck with no file path as empty and skip autoloops for it.</p>
          <details class="more"><summary>More</summary><p class="help">The bridge sends a made-up path for streaming tracks (and any track it can't find on disk) so SoundSwitch plays lights normally. SoundSwitch will log that the file isn't found. Turn off if it causes problems. Applies the next time the bridge starts.</p></details>
        </div>
        <h2>Library matching</h2>
        <div class="card">
          <label class="check">
            <input type="checkbox" bind:checked={settings.titleLengthMatch} onchange={commit} />
            <span>Match by title and length when the artist differs</span>
          </label>
          <p class="help">Last resort when no track matches title and artist: use the one file with the same title and a similar length.</p>
          <details class="more"><summary>More</summary><p class="help">The length must be within half a second. The deck card shows "Approximate match". Never used when several files fit. Applies the next time the bridge starts.</p></details>
        </div>
        <h2>Startup</h2>
        <div class="card">
          <label class="check">
            <input type="checkbox" bind:checked={settings.autoStart} onchange={commit} />
            <span>Start the bridge when the app opens</span>
          </label>
        </div>
        <div class="restore"><button class="danger" onclick={restore}>Restore defaults</button><p class="help">Resets every setting, including MIDI and the section table.</p></div>
      </fieldset>
    </div>
  </div>
</section>

<style>
  /* App's <main> caps the status view at 520px; settings use the wider window. */
  :global(main):has(> .panel) { max-width: 640px; }
  .panel { display: flex; flex-direction: column; gap: var(--s3); height: calc(100vh - 2 * var(--s4)); min-height: 0; }
  .bar { display: flex; align-items: center; gap: var(--s3); }
  .bar h1 { flex: 1; font-size: 18px; margin: 0; }
  .saved { color: var(--ok); font-size: 13px; min-width: 48px; text-align: right; }

  .tabs { display: inline-flex; align-self: center; gap: 2px; padding: 2px; border: 1px solid var(--line); border-radius: var(--r); background: var(--bg); }
  .tabs button { border: 0; border-radius: calc(var(--r) - 2px); background: none; color: var(--muted); padding: 6px 14px; }
  .tabs button:hover { color: var(--text); }
  .tabs button[aria-selected="true"] { background: var(--card); color: var(--text); font-weight: 600; box-shadow: 0 0 0 1px var(--line); }

  /* The tab body is the only scroller; header and tab bar stay put. */
  .tabpanel { flex: 1; min-height: 0; overflow-y: auto; padding: var(--s2) 2px var(--s4); }
  .tabpanel[hidden] { display: none; }
  .body { display: grid; gap: var(--s3); align-content: start; }
  .plain { border: 0; margin: 0; padding: 0; min-width: 0; display: grid; gap: var(--s3); align-content: start; }
  .plain:disabled { opacity: 0.65; }

  h2 { margin: var(--s2) 0 calc(-1 * var(--s1)); font-size: 12px; font-weight: 600; color: var(--muted); text-transform: uppercase; letter-spacing: 0.05em; }
  h2:first-child { margin-top: 0; }
  .card { display: grid; gap: var(--s4); padding: var(--s4); background: var(--card); border: 1px solid var(--line); border-radius: var(--r2); }

  /* Label column + control column; stacks on narrow windows. */
  .row2 { display: grid; grid-template-columns: 10.5rem minmax(0, 1fr); column-gap: var(--s4); align-items: start; }
  .row2 > label, .row2 > .lbl { padding-top: var(--s2); }
  .ctl { display: grid; gap: var(--s1); justify-items: start; min-width: 0; }
  .ctl > :global(*) { max-width: 100%; }
  .ctl input:not([type="checkbox"]) { width: 100%; }
  .ctl input.narrow { width: 9em; }
  @media (max-width: 540px) {
    .row2 { grid-template-columns: minmax(0, 1fr); row-gap: var(--s1); }
    .row2 > label, .row2 > .lbl { padding-top: 0; }
  }

  label, .lbl { font-weight: 600; }
  .help { margin: 0; font-size: 12px; color: var(--muted); }
  .help.err { color: var(--bad); }
  .check { display: flex; gap: var(--s2); align-items: center; }
  .check input { width: 16px; height: 16px; margin: 0; accent-color: var(--accent); }
  .check + .help { margin-top: calc(-1 * var(--s3)); padding-left: calc(16px + var(--s2)); }
  .port { margin: 0; font-size: 13px; color: var(--muted); }
  .port strong { color: var(--text); font-weight: 600; }
  .lock { margin: 0; padding: var(--s2) var(--s3); border-radius: var(--r); background: var(--card); border: 1px dashed var(--line); color: var(--muted); }

  .more { font-size: 12px; color: var(--muted); }
  .more summary { cursor: pointer; }
  .more .help, .more .steps { margin-top: var(--s1); }
  .card > .more { margin-top: calc(-1 * var(--s3)); }
  .check + .help + .more { padding-left: calc(16px + var(--s2)); }
  .steps { margin: 0; padding-left: 1.4em; display: grid; gap: var(--s1); color: var(--muted); }
  .log { margin: 0; padding: 0; list-style: none; font: 11px/1.5 ui-monospace, monospace; color: var(--muted); overflow-wrap: anywhere; }
  .btns { display: flex; flex-wrap: wrap; gap: var(--s2); }
  .btns button { min-height: 28px; min-width: 3.25em; padding: var(--s1) var(--s3); background: var(--bg); }
  .btns button:hover { border-color: var(--accent); }
  .btns select { appearance: none; min-height: 28px; max-width: 16em; padding: var(--s1) 28px var(--s1) var(--s3); font: inherit; color: var(--text); background: var(--bg) url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='10' height='6'%3E%3Cpath d='M1 1l4 4 4-4' fill='none' stroke='%238b93a3' stroke-width='1.5' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E") no-repeat right 10px center; border: 1px solid var(--line); border-radius: var(--r); text-overflow: ellipsis; cursor: pointer; }
  .btns select:hover { border-color: var(--accent); }
  .btns code { align-self: center; min-width: 10em; }
  .btns { align-items: center; }
  .btns input.narrow { width: 6em; height: 28px; padding: 0 var(--s2); }

  .off { padding: var(--s2) var(--s3); border-radius: var(--r); background: var(--card); border: 1px dashed var(--line); }
  .toolbar { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s4); }
  .toolbar input.narrow { width: 6em; }
  .small { min-height: 28px; padding: var(--s1) var(--s3); white-space: nowrap; }
  .small:hover { border-color: var(--accent); }

  /* No scroll of its own: the tab body scrolls, so the sticky header sticks to it. clip keeps the corners round. */
  .table { overflow: clip; border: 1px solid var(--line); border-radius: var(--r2); background: var(--card); }
  table { border-collapse: separate; border-spacing: 0; width: 100%; table-layout: fixed; }
  th:nth-child(n+2) { width: 14%; }
  th, td { padding: 0 var(--s2); height: 40px; border-bottom: 1px solid var(--line); }
  tbody:last-child > tr:last-child > * { border-bottom: 0; }
  /* A section row and its loops row read as one group: the divider sits under the pair. */
  tr.grouped > * { border-bottom: 0; }
  thead th { position: sticky; top: 0; z-index: 1; background: var(--card); height: 36px; font-size: 12px; font-weight: 600; color: var(--muted); text-align: center; text-transform: uppercase; letter-spacing: 0.04em; }
  thead th:first-child, tbody th { text-align: left; padding-left: var(--s4); }
  tbody th { font-weight: 500; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  tbody:hover > tr > * { background: var(--bg); }
  .unit { font-weight: 400; text-transform: none; opacity: 0.8; }
  td { text-align: center; }
  .sub { margin: var(--s2) 0 var(--s1); font-size: 13px; font-weight: 600; }
  .tst { min-width: 0; height: 28px; padding: 0 var(--s2); font-size: 12px; display: inline-flex; align-items: center; justify-content: center; gap: 4px; }
  .slots { display: grid; grid-template-columns: repeat(4, 1fr); grid-template-rows: repeat(8, auto); gap: 4px; }
  .slots .tst { padding: 0; }
  td input, td select { width: 100%; max-width: 64px; min-width: 0; height: 30px; font: inherit; border-radius: var(--r); border: 1px solid var(--line); background: var(--bg); color: var(--text); text-align: center; }
  td input { padding: 0 2px; appearance: textfield; -moz-appearance: textfield; }
  td select { padding: 0 var(--s1); }
  td[colspan] { text-align: left; height: auto; padding: 0 var(--s4) var(--s2); }
  .disclose { display: flex; justify-content: space-between; align-items: center; width: 100%; height: 28px; padding: 0; border: 0; background: none; color: var(--muted); font: inherit; font-size: 13px; cursor: pointer; }
  .count { font-variant-numeric: tabular-nums; }
  .loopgrid { display: grid; grid-template-rows: repeat(8, auto); grid-auto-flow: column; grid-template-columns: repeat(4, 1fr); gap: var(--s1) var(--s3); padding: var(--s1) 0 var(--s2); }
  .loopgrid label { display: flex; align-items: center; gap: var(--s2); font-size: 13px; }
  .loopgrid input { appearance: auto; -moz-appearance: auto; width: 16px; height: 16px; margin: 0; accent-color: var(--accent); }
  .dot { display: inline-block; width: 8px; height: 8px; border-radius: 50%; margin-right: var(--s2); vertical-align: 1px; }

  .restore { display: flex; align-items: center; gap: var(--s3); margin-top: var(--s2); }
  .danger { color: var(--bad); }
  .danger:hover:not(:disabled) { border-color: var(--bad); }
  .note { margin: 0; padding: var(--s2) var(--s3); border-radius: var(--r); border: 1px solid var(--bad); color: var(--bad); }
  .note.soft { border-color: var(--line); color: var(--muted); }
  .detail { overflow-wrap: anywhere; font-size: 12px; }
</style>
