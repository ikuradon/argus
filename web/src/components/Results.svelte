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
    onopen
  }: {
    c: Controller;
    showScore: boolean;
    images: boolean;
    terms: string[];
    who: (pubkey: string) => ProfileText | undefined;
    now: number;
    onopen: (e: Nostr) => void;
  } = $props();
</script>

{#snippet row(e: Nostr, score: number | null)}
  <li><Note {e} {score} {showScore} {images} {terms} profile={who(e.pubkey)} {now} {onopen} /></li>
{/snippet}

{#if c.fresh.length > 0}
  <div class="more">
    <button type="button" class="primary" data-testid="fresh-button" onclick={() => c.showFresh()}>
      新着 {c.fresh.length} 件を表示
    </button>
  </div>
{/if}
{#if c.gapUncertain}
  <div class="banner warn" data-testid="gap-warning">
    取りこぼしの可能性があります{c.freshTruncated ? '（新着が多く、古い分を省きました）' : ''}。
    <button type="button" class="link" onclick={() => void c.restart()}>通常の検索で確認する</button>
  </div>
{/if}
{#if c.gapUnverified}
  <div class="banner warn" data-testid="gap-unverified">
    新着の取りこぼしがないかは確認できていません（確認した範囲の後ろにも結果があります）。
    <button type="button" class="link" onclick={() => void c.restart()}>通常の検索で確認する</button>
  </div>
{/if}
{#if c.shownFresh.length > 0}
  <h2 class="group-title mt12">新着</h2>
  <ol class="results mt8" data-testid="fresh-list">
    {#each c.shownFresh as e (e.id)}{@render row(e, null)}{/each}
  </ol>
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
  {#if c.page?.partial}
    <div class="banner warn" data-testid="partial">
      一部の結果です{c.page.reason ? `（理由コード: ${c.page.reason}）` : ''}。
      {#if c.page.coverage?.ratio != null}意味検索の対象 {Math.round(c.page.coverage.ratio * 100)}%{/if}
    </div>
  {/if}
  {#if c.nextCursor}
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
  {:else if c.ended}
    <p class="state end-note" data-testid="end">これ以上の結果はありません。</p>
  {/if}
{/if}
