<script lang="ts">
  import { hexToNevent, hexToNote, hexToNpub } from '../lib/bech32';
  import { jst, linkify, profileText, sanitize, shortKey } from '../lib/text';
  import type { Nostr } from '../lib/types';

  let { event, onclose, onfilter }: { event: Nostr; onclose: () => void; onfilter: (fragment: string) => void } =
    $props();
  let dialog: HTMLDialogElement;
  $effect(() => {
    dialog.showModal();
  });
  const npub = $derived(hexToNpub(event.pubkey) ?? event.pubkey);
  const nevent = $derived(hexToNevent(event.id, event.pubkey));
  const profile = $derived(event.kind === 0 ? profileText(event.content) : null);
  const segments = $derived(linkify(sanitize(event.content)));
  const tags = $derived(event.tags.filter((t) => t[0] === 't' && t[1]).map((t) => sanitize(t[1] ?? '')));
  let copied = $state('');
  async function copy(text: string | null) {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      copied = 'コピーしました';
    } catch {
      copied = 'コピーできませんでした';
    }
  }
</script>

<dialog bind:this={dialog} aria-labelledby="detail-title" {onclose} data-testid="detail">
  <div class="head">
    <h2 id="detail-title">投稿の詳細</h2>
    <button type="button" onclick={() => dialog.close()} aria-label="閉じる">×</button>
  </div>
  <p class="meta">
    <span title={npub}>投稿者 {shortKey(npub)}</span><span>{jst(event.created_at)}</span><span>kind {event.kind}</span>
  </p>
  {#if profile && (profile.name || profile.about)}
    <p><strong>{profile.name ?? ''}</strong><br />{profile.about ?? ''}</p>
  {/if}
  <div class="full" data-testid="detail-body">
    {#each segments as s, i (i)}{#if s.kind === 'link'}<a
          href={s.href}
          target="_blank"
          rel="noopener noreferrer nofollow ugc"
        >
          {s.text}
        </a> <span class="state">（{s.host}）</span>{:else}{s.text}{/if}{/each}
  </div>
  {#if tags.length}<p class="meta">
      {#each tags as t (t)}<span>#{t}</span>{/each}
    </p>{/if}
  <div class="row mt12">
    <button
      type="button"
      onclick={() => {
        onfilter(`from:${npub}`);
        dialog.close();
      }}
    >
      この投稿者で絞る
    </button>
    {#each tags.slice(0, 3) as t (t)}
      <button
        type="button"
        onclick={() => {
          onfilter(`t:"${t.replace(/["\\]/g, (c) => '\\' + c)}"`);
          dialog.close();
        }}
      >
        #{t} で絞る
      </button>
    {/each}
    <button type="button" onclick={() => copy(nevent)}>nevent をコピー</button>
    <button type="button" disabled title="意味検索は公開後に使えます">似た投稿（準備中）</button>
  </div>
  <p class="state" role="status">{copied}</p>
  <details>
    <summary>イベント ID と元の JSON</summary>
    <p><code>{hexToNote(event.id) ?? event.id}</code></p>
    <pre>{JSON.stringify(event, null, 1)}</pre>
  </details>
</dialog>
