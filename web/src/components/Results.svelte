<script lang="ts">
  import type { Controller } from '../lib/controller.svelte';
  import { t } from '../lib/i18n/index.svelte';
  import type { ProfileText } from '../lib/text';
  import type { Nostr } from '../lib/types';
  import type { ZeroHelp } from '../lib/zerohelp';
  import type { Item } from './Context.svelte';
  import Note from './Note.svelte';
  import Rich from './Rich.svelte';

  let {
    c,
    showScore,
    images,
    terms,
    who,
    now,
    onopen,
    onfresh,
    contextOf = () => [],
    help = null,
    onquery = () => {}
  }: {
    c: Controller;
    showScore: boolean;
    images: boolean;
    terms: string[];
    who: (pubkey: string) => ProfileText | undefined;
    now: number;
    onopen: (e: Nostr) => void;
    onfresh: () => void;
    contextOf?: (e: Nostr) => Item[];
    help?: ZeroHelp | null;
    /** Puts an expression in the box and runs it (the zero-hit suggestions). */
    onquery?: (text: string) => void;
  } = $props();

  // newest order reads on as the reader nears the end of the list (v3 §4); the button stays for
  // keyboards, errors and relevance order
  let sentinel = $state<HTMLElement | null>(null);
  let near = $state(false);
  $effect(() => {
    const el = sentinel;
    // observed afresh after each page: the first report then says where the sentinel is now (the
    // last report, from before the page landed, would ask for a second page at once)
    if (!el || c.busyMore || typeof IntersectionObserver === 'undefined') return;
    const io = new IntersectionObserver((entries) => (near = entries.some((e) => e.isIntersecting)), {
      rootMargin: '800px 0px'
    });
    io.observe(el);
    return () => {
      io.disconnect();
      near = false;
    };
  });
  // a page that added nothing stops the automatic reading (the button can still ask)
  // (per executed search: a new search reads on again even with the same number of items)
  let readAt = '';
  $effect(() => {
    if (!near || !c.timeline || !c.hasMore || c.busyMore || c.error || c.status !== 'ready') return;
    const at = `${c.executions}:${c.hits.length}`;
    if (at === readAt) return;
    readAt = at;
    void c.more();
  });
</script>

{#snippet row(e: Nostr, score: number | null)}
  <li>
    <Note
      {e}
      {score}
      {showScore}
      {images}
      {terms}
      profile={who(e.pubkey)}
      {now}
      {onopen}
      context={contextOf(e)}
      lookup={who}
    />
  </li>
{/snippet}

{#if c.fresh.length > 0}
  <div class="fresh">
    <button type="button" class="primary" data-testid="fresh-button" onclick={onfresh}>
      {t().results.fresh(c.fresh.length)}
    </button>
  </div>
{/if}
{#if c.gapUncertain}
  <div class="banner warn" data-testid="gap-warning">
    {t().results.gap(c.freshTruncated)}
    <button type="button" class="link" onclick={() => void c.restart()}>{t().results.again}</button>
  </div>
{/if}
{#if c.status === 'ready' && c.hits.length === 0}
  <div class="panel hero" data-testid="empty">
    <p><strong>{t().results.none}</strong></p>
    {#if help}
      <div class="zero" data-testid="zero-help">
        {#each help.spelling as s (s.written)}
          <p data-testid="zero-spelling">
            <Rich text={t().results.spelling} values={{ written: s.written }} /><button
              type="button"
              class="link"
              onclick={() => onquery(s.text)}
            >
              <Rich text={t().results.searchFixed} values={{ fixed: s.fixed }} />
            </button>
          </p>
        {/each}
        {#each help.unknown as note, i (i)}
          <p data-testid="zero-unknown">{note}</p>
        {/each}
        {#if help.lowerOr}<p data-testid="zero-or">
            <Rich text={t().results.lowerOr} />
          </p>{/if}
        {#if help.drops.length}
          <p>{t().results.drop}</p>
          <ul class="zero-list">
            {#each help.drops as d (d.label)}
              <li>
                <button type="button" class="small" data-testid="zero-drop" onclick={() => onquery(d.text)}>
                  <Rich text={t().results.dropOne} values={{ term: d.label }} />
                </button>
              </li>
            {/each}
          </ul>
        {/if}
        {#if help.sort}<p>
            <button
              type="button"
              class="small"
              data-testid="zero-sort"
              onclick={() => help?.sort && onquery(help.sort.text)}
            >
              {t().results.otherOrder[help.sort.value]}
            </button>
          </p>{/if}
        <p class="state">
          <Rich text={t().results.tips} />
        </p>
      </div>
    {:else}
      <p class="state">{t().results.tipsShort}</p>
    {/if}
  </div>
{/if}
{#if c.hits.length > 0}
  <ol class="results" data-testid="results" aria-label={t().results.list}>
    {#each c.hits as h (h.event.id)}{@render row(h.event, h.score)}{/each}
  </ol>
  {#if c.hasMore}
    <div class="sentinel" bind:this={sentinel} aria-hidden="true"></div>
    <div class="more">
      <button
        type="button"
        data-testid="more-button"
        disabled={c.busyMore || c.retrying !== null}
        onclick={() => void c.more()}
      >
        {c.busyMore ? t().common.loading : t().results.more}
      </button>
    </div>
  {:else if c.full}
    <p class="state end-note" data-testid="full">
      {c.timeline ? t().results.fullNewest : t().results.fullRelevance}
    </p>
  {:else if c.ended}
    <p class="state end-note" data-testid="end">{t().results.end}</p>
  {/if}
{/if}
