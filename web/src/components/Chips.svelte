<script lang="ts">
  import { t } from '../lib/i18n/index.svelte';
  import { chipsOf, getAt, rawFragment, replaceAt, type Chip } from '../lib/queryops';
  import { serialize } from '../lib/serialize';
  import type { Expr } from '../lib/types';

  let {
    ast,
    stale,
    onchange,
    listName
  }: {
    ast: Expr | null;
    stale: boolean;
    onchange: (text: string) => void;
    /** How a list of people (`in:`) is shown; its address is what is edited. */
    listName: (address: string) => string;
  } = $props();
  let editing = $state<string | null>(null);
  let draft = $state('');
  const chips = $derived(chipsOf(ast));
  const shown = (c: Chip) => (c.list === undefined ? c.text : listName(c.list));
  const key = (c: Chip) => c.path.join('.');

  function remove(c: Chip) {
    if (!ast || stale) return;
    const next = replaceAt(ast, c.path, null);
    onchange(next ? serialize(next) : '');
  }
  function edit(c: Chip) {
    editing = key(c);
    draft = c.negated && c.kind !== 'or' && c.text.startsWith('-') ? c.text.slice(1) : c.text;
  }
  function commit(c: Chip) {
    if (!ast || stale) return;
    const node = getAt(ast, c.path);
    const text = draft.trim();
    editing = null;
    if (!node || text === '') return;
    const fragment = node.type === 'not' ? `-${text}` : text;
    const next = replaceAt(ast, c.path, rawFragment(fragment));
    onchange(next ? serialize(next) : '');
  }
  function arrows(e: KeyboardEvent) {
    if (e.key !== 'ArrowRight' && e.key !== 'ArrowLeft') return;
    const buttons = Array.from(
      (e.currentTarget as HTMLElement).querySelectorAll<HTMLButtonElement>('button[data-edit]')
    );
    const at = buttons.indexOf(document.activeElement as HTMLButtonElement);
    if (at < 0) return;
    const next = buttons[at + (e.key === 'ArrowRight' ? 1 : -1)];
    if (next) {
      next.focus();
      e.preventDefault();
    }
  }
</script>

{#snippet chip(c: Chip, nested: boolean)}
  <li
    class="chip"
    class:ignored={c.ignored}
    class:negated={c.negated}
    class:group={!!c.branches}
    data-testid="chip"
    data-kind={c.kind}
  >
    <span class="label">{c.label}</span>
    {#if editing === key(c)}
      <input
        type="text"
        bind:value={draft}
        aria-label={t().chips.edit(c.label)}
        onkeydown={(e) => {
          if (e.key === 'Enter') {
            e.preventDefault();
            commit(c);
          }
          if (e.key === 'Escape') {
            editing = null;
          }
        }}
      />
      <button type="button" onclick={() => commit(c)}>{t().chips.done}</button>
    {:else if c.branches}
      <ul class="chips nested">
        {#each c.branches as b (key(b))}{@render chip(b, true)}{/each}
      </ul>
    {:else}
      <button
        type="button"
        data-edit
        disabled={c.opaque || stale}
        onclick={() => edit(c)}
        aria-label={t().chips.edit(c.label, shown(c))}
      >
        {#if c.list === undefined}{c.text}{:else}<bdi>{shown(c)}</bdi>{/if}
      </button>
    {/if}
    {#if !c.opaque}
      <button
        type="button"
        disabled={stale}
        onclick={() => remove(c)}
        aria-label={t().chips.remove(`${c.label} ${shown(c)}`)}
      >
        ×
      </button>
    {/if}
  </li>
{/snippet}

{#if chips.length > 0}
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <ul class="chips" aria-label={t().chips.list} data-testid="chips" onkeydown={arrows}>
    {#each chips as c (key(c))}{@render chip(c, false)}{/each}
  </ul>
{/if}
