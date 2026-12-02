<script>
  // Radio group drawn as a segmented control (arrow keys work natively).
  let { name, label, options, value = $bindable(), disabled = false, onchange } = $props();
</script>

<div class="seg" role="radiogroup" aria-label={label}>
  {#each options as o (o.value)}
    <label class:on={value === o.value}>
      <input type="radio" {name} value={o.value} checked={value === o.value} {disabled}
        onchange={() => { value = o.value; onchange?.(); }} />
      <span>{o.label}</span>
    </label>
  {/each}
</div>

<style>
  .seg { display: inline-flex; border: 1px solid var(--line); border-radius: var(--r); background: var(--bg); padding: 2px; gap: 2px; }
  label { position: relative; }
  input { position: absolute; opacity: 0; inset: 0; margin: 0; cursor: pointer; }
  span { display: block; padding: 6px 14px; border-radius: calc(var(--r) - 2px); color: var(--muted); min-width: 56px; text-align: center; }
  .on span { background: var(--card); color: var(--text); font-weight: 600; box-shadow: 0 0 0 1px var(--line); }
  input:focus-visible + span { outline: 2px solid var(--accent); outline-offset: 1px; }
  input:disabled { cursor: default; }
  input:disabled + span { opacity: 0.6; }
</style>
