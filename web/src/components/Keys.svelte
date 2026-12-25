<script lang="ts">
  // The keyboard help (`?`). Single-letter keys work outside text fields while the setting is on.
  import { t } from '../lib/i18n/index.svelte';

  let { onclose, onhelp }: { onclose: () => void; onhelp: () => void } = $props();
  let dialog: HTMLDialogElement;
  $effect(() => {
    dialog.showModal();
  });
  const KEYS = [
    [['/'], 'box'],
    [['j'], 'next'],
    [['k'], 'previous'],
    [['Enter'], 'open'],
    [['o'], 'client'],
    [['l'], 'live'],
    [['↑', '↓'], 'suggestions'],
    [['Esc'], 'escape'],
    [['?'], 'list']
  ] as const;
</script>

<dialog bind:this={dialog} aria-labelledby="keys-title" {onclose} data-testid="keys" class="keys">
  <div class="head">
    <h2 id="keys-title">{t().keys.title}</h2>
    <button type="button" onclick={() => dialog.close()} aria-label={t().common.close}>×</button>
  </div>
  <dl class="keylist">
    {#each KEYS as [keys, text] (text)}
      <dt>
        {#each keys as k (k)}<kbd>{k}</kbd>{/each}
      </dt>
      <dd>{t().keys[text]}</dd>
    {/each}
  </dl>
  <p class="state">{t().keys.note}</p>
  <p>
    <button
      type="button"
      class="link"
      onclick={() => {
        dialog.close();
        onhelp();
      }}
    >
      {t().keys.openHelp}
    </button>
  </p>
</dialog>
