<script lang="ts">
  import { resolveDates } from '../lib/dates';
  import { t } from '../lib/i18n/index.svelte';
  import { makeSaved, parseImport, type Saved } from '../lib/storage';

  let {
    items,
    current,
    available,
    onchange,
    onuse,
    onclose,
    onfeed
  }: {
    items: Saved[];
    current: string;
    available: boolean;
    onchange: (items: Saved[]) => void;
    onuse: (s: Saved) => void;
    onclose: () => void;
    /** Publish the current search as a named feed; absent when the server has none. */
    onfeed?: (() => void) | undefined;
  } = $props();
  let dialog: HTMLDialogElement;
  let name = $state('');
  // a function, so it follows a change of the language
  let say = $state.raw<(() => string) | null>(null);
  $effect(() => {
    dialog.showModal();
  });

  function save() {
    if (!current.trim()) {
      say = () => t().saved.nothing;
      return;
    }
    // relative date words are saved as the days they mean now, like a search or a shared link
    onchange([makeSaved(name.trim(), resolveDates(current)), ...items].slice(0, 100));
    name = '';
    say = () => t().saved.done;
  }
  function download() {
    const url = URL.createObjectURL(new Blob([JSON.stringify(items, null, 1)], { type: 'application/json' }));
    const a = document.createElement('a');
    a.href = url;
    a.download = 'argus-saved-searches.json';
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }
  async function upload(e: Event) {
    const file = (e.currentTarget as HTMLInputElement).files?.[0];
    if (!file) return;
    if (file.size > 256 * 1024) {
      say = () => t().saved.too_big;
      return;
    }
    const r = parseImport(await file.text());
    if ('error' in r) {
      say = () => t().saved[r.error];
      return;
    }
    onchange([...r.items, ...items].slice(0, 100));
    say = () => t().saved.imported(r.items.length, r.dropped);
  }
  function rename(s: Saved, value: string) {
    onchange(items.map((i) => (i.id === s.id ? { ...i, name: value.slice(0, 80) } : i)));
  }
</script>

<dialog bind:this={dialog} aria-labelledby="saved-title" {onclose} data-testid="saved">
  <div class="head">
    <h2 id="saved-title">{t().common.savedSearches}</h2>
    <button type="button" onclick={() => dialog.close()} aria-label={t().common.close}>×</button>
  </div>
  {#if !available}<p class="banner warn">
      {t().saved.unavailable}
    </p>{/if}
  <div class="row grow">
    <input
      type="text"
      bind:value={name}
      placeholder={t().saved.namePlaceholder}
      aria-label={t().saved.nameLabel}
      maxlength="80"
    />
    <button type="button" class="primary" onclick={save} data-testid="saved-save">{t().saved.save}</button>
  </div>
  <p class="state" role="status" data-testid="saved-message">{say?.() ?? ''}</p>
  {#if onfeed}<p>
      <button
        type="button"
        class="link"
        data-testid="saved-feed"
        onclick={() => {
          dialog.close();
          onfeed();
        }}
      >
        {t().saved.asFeed}
      </button>
    </p>{/if}
  <ul class="plain">
    {#each items as s (s.id)}
      <li class="itemrow" data-testid="saved-item">
        <button
          type="button"
          class="grow1"
          onclick={() => {
            onuse(s);
            dialog.close();
          }}
          title={s.q}
        >
          {s.name} <code>{s.q}</code>
        </button>
        <button
          type="button"
          onclick={() => {
            const v = prompt(t().saved.newName, s.name);
            if (v !== null) rename(s, v);
          }}
        >
          {t().saved.rename}
        </button>
        <button
          type="button"
          onclick={() => onchange(items.filter((i) => i.id !== s.id))}
          aria-label={t().saved.removeNamed(s.name)}
        >
          {t().saved.remove}
        </button>
      </li>
    {:else}
      <li class="state">{t().saved.empty}</li>
    {/each}
  </ul>
  <div class="row">
    <button type="button" onclick={download} disabled={items.length === 0}>{t().saved.export}</button>
    <label class="field">
      {t().saved.import} <input type="file" accept="application/json,.json" onchange={upload} />
    </label>
  </div>
</dialog>
