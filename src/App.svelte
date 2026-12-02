<script>
  let oscPort = $state(8000);
  let os2lHost = $state("127.0.0.1");
  let os2lPort = $state(9996);
  let running = $state(false);
  let status = $state({ osc: false, os2l: false });

  async function toggle() {
    // TODO(M4): start_bridge / stop_bridge commands; status polling
    running = !running;
  }
</script>

<main>
  <h1>Djay → SoundSwitch Bridge</h1>

  <label>OSC listen port <input type="number" bind:value={oscPort} /></label>
  <label>OS2L host <input bind:value={os2lHost} /></label>
  <label>OS2L port <input type="number" bind:value={os2lPort} /></label>

  <button onclick={toggle}>{running ? "Stop" : "Start"}</button>

  <p>OSC receiving: {status.osc ? "yes" : "no"}</p>
  <p>OS2L connected: {status.os2l ? "yes" : "no"}</p>
</main>

<style>
  main { display: grid; gap: 8px; max-width: 360px; }
  label { display: grid; gap: 2px; }
</style>
