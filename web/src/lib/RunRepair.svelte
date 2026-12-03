<script lang="ts">
  // What a failed run's driver repairs it from (the run detail's `repair`):
  // the node the run failed at, its status, the tail of its output, the
  // steps that fed it, and why the playbook cannot be patched when it
  // cannot. The repair actions themselves are in the next-actions panel.
  // Every text from the run renders as plain text.
  import type { RepairView } from './api.gen'

  let { repair = null }: { repair?: RepairView | null } = $props()
</script>

{#if repair}
  <section class="repair" data-testid="run-repair">
    <div class="cap">What failed</div>
    {#if repair.node}
      <p class="line" data-testid="run-repair-node">
        Node <code>{repair.node}</code> ended <span class="status">{repair.status}</span>{#if repair.fed_by.length}, fed by
          {#each repair.fed_by as source, i (source)}{i ? ', ' : ''}<code>{source}</code>{/each}{/if}.
      </p>
      {#if repair.output}
        <pre class="output" data-testid="run-repair-output">{repair.output}</pre>
      {/if}
    {:else}
      <p class="line" data-testid="run-repair-node">No failed node is named: the run failed its goal or could not go on.</p>
    {/if}
    <p class="line muted" data-testid="run-repair-playbook">
      Playbook <code>{repair.playbook_id}</code>
      {repair.playbook_version} ({repair.scope})
    </p>
    {#if repair.why_not}
      <p class="line muted" data-testid="run-repair-why-not">{repair.why_not}</p>
    {/if}
  </section>
{/if}

<style>
  .repair {
    display: grid;
    gap: 4px;
    padding: 8px 10px;
    border: 1px solid color-mix(in oklab, var(--destructive) 50%, transparent);
    background: color-mix(in oklab, var(--destructive) 6%, transparent);
  }
  .cap {
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.08em;
    text-transform: uppercase;
    color: var(--destructive);
  }
  .line {
    margin: 0;
    font-size: 12px;
    overflow-wrap: anywhere;
  }
  .muted {
    color: var(--muted-foreground);
  }
  .status {
    font-weight: 600;
  }
  .output {
    margin: 0;
    max-height: 12rem;
    overflow: auto;
    font-size: 12px;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
</style>
