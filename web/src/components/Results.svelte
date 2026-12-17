<script lang="ts">
  import type { Controller } from '../lib/controller.svelte';
  import type { ProfileText } from '../lib/text';
  import type { Nostr } from '../lib/types';
  import Note from './Note.svelte';

  let {
    c,
    showScore,
    images,
    terms,
    who,
    now,
    onopen,
    onfresh
  }: {
    c: Controller;
    showScore: boolean;
    images: boolean;
    terms: string[];
    who: (pubkey: string) => ProfileText | undefined;
    now: number;
    onopen: (e: Nostr) => void;
    onfresh: () => void;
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
  <li><Note {e} {score} {showScore} {images} {terms} profile={who(e.pubkey)} {now} {onopen} /></li>
{/snippet}

{#if c.fresh.length > 0}
  <div class="fresh">
    <button type="button" class="primary" data-testid="fresh-button" onclick={onfresh}>
      新着 {c.fresh.length} 件
    </button>
  </div>
{/if}
{#if c.gapUncertain}
  <div class="banner warn" data-testid="gap-warning">
    取りこぼしの可能性があります{c.freshTruncated ? '（新着が多く、古い分を省きました）' : ''}。
    <button type="button" class="link" onclick={() => void c.restart()}>検索し直す</button>
  </div>
{/if}
{#if c.status === 'ready' && c.hits.length === 0}
  <div class="panel hero" data-testid="empty">
    <p><strong>該当する投稿がありません</strong></p>
    <p class="state">条件を減らす・OR を足す・期間を広げるなどをお試しください。</p>
  </div>
{/if}
{#if c.hits.length > 0}
  <ol class="results" data-testid="results" aria-label="検索結果">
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
        {c.busyMore ? '読み込み中…' : 'もっと見る'}
      </button>
    </div>
  {:else if c.full}
    <p class="state end-note" data-testid="full">
      {c.timeline
        ? '表示は 1,000 件までです。古い投稿は条件を絞って検索してください。'
        : '関連度順で表示できるのは上位 1,000 件までです。条件を絞って検索してください。'}
    </p>
  {:else if c.ended}
    <p class="state end-note" data-testid="end">これ以上の結果はありません。</p>
  {/if}
{/if}
