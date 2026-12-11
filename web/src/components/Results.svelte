<script lang="ts">
  import { hexToNpub } from '../lib/bech32';
  import { jst, sanitize, shortKey } from '../lib/text';
  import type { Controller } from '../lib/controller.svelte';
  import type { Nostr } from '../lib/types';

  let { c, showScore, onopen }: { c: Controller; showScore: boolean; onopen: (e: Nostr) => void } = $props();
</script>

{#snippet row(e: Nostr, score: number | null)}
  <li>
    <button type="button" class="item" data-testid="result-item" data-id={e.id} onclick={() => onopen(e)}>
      <span class="meta">
        <span>{shortKey(hexToNpub(e.pubkey) ?? e.pubkey)}</span><span>{jst(e.created_at)}</span><span>
          kind {e.kind}
        </span>
        {#if showScore && score !== null}<span>score {score}</span>{/if}
      </span>
      <span class="body">{sanitize(e.content, 2000)}</span>
    </button>
  </li>
{/snippet}

{#if c.fresh.length > 0}
  <div class="banner" role="status">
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
  <h2 class="group-title">新着</h2>
  <ol class="results" data-testid="fresh-list">
    {#each c.shownFresh as e (e.id)}{@render row(e, null)}{/each}
  </ol>
{/if}
{#if c.status === 'ready' && c.hits.length === 0}
  <div class="banner" data-testid="empty">
    該当する投稿がありません。条件を減らす・OR を足す・期間を広げるなどをお試しください。
  </div>
{/if}
{#if c.hits.length > 0}
  <h2 class="group-title">結果 {c.hits.length} 件</h2>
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
    <button
      type="button"
      data-testid="more-button"
      disabled={c.busyMore || c.retrying !== null}
      onclick={() => void c.more()}
    >
      {c.busyMore ? '読み込み中…' : 'もっと見る'}
    </button>
  {:else if c.ended}
    <p class="state" data-testid="end">これ以上の結果はありません。</p>
  {/if}
{/if}
