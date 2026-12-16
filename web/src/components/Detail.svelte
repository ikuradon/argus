<script lang="ts">
  import { hexToNevent, hexToNote, hexToNpub } from '../lib/bech32';
  // The detail sheet. A kind 0 event is shown as a profile (banner, avatar, name, about, NIP-05,
  // website, lightning address); every kind gets its own title. The raw JSON is folded away.
  import { clientLink, marks, parts } from '../lib/content';
  import { articleTitle, detailTitle, kindLabel } from '../lib/kinds';
  import { contentWarning, previewsOf } from '../lib/media';
  import { jst, profileOf, sanitize, shortKey, type ProfileText } from '../lib/text';
  import type { Nostr } from '../lib/types';
  import Avatar from './Avatar.svelte';
  import Content from './Content.svelte';
  import Icon from './Icon.svelte';
  import Previews from './Previews.svelte';
  import ProfileFields from './ProfileFields.svelte';

  let {
    event,
    author,
    images,
    terms,
    onclose,
    onfilter
  }: {
    event: Nostr;
    author: ProfileText | undefined;
    images: boolean;
    terms: string[];
    onclose: () => void;
    onfilter: (fragment: string) => void;
  } = $props();
  let dialog: HTMLDialogElement;
  $effect(() => {
    dialog.showModal();
  });
  const npub = $derived(hexToNpub(event.pubkey) ?? event.pubkey);
  const nevent = $derived(hexToNevent(event.id, event.pubkey));
  // kind 0 with a JSON object: the profile itself; anything else falls back to the text view
  const own = $derived(event.kind === 0 ? profileOf(event.content) : null);
  const who = $derived(own ?? author);
  const name = $derived(who?.name ?? shortKey(npub));
  const title = $derived(own ? 'プロフィール' : detailTitle(event.kind));
  const article = $derived(event.kind === 30023 ? articleTitle(event.tags) : undefined);
  const body = $derived(own ? [] : parts(sanitize(event.content), terms));
  const previews = $derived(images && !own ? previewsOf(body, event.tags) : []);
  let bannerFailed = $state(false);
  const banner = $derived(images && own?.banner && !bannerFailed ? own.banner : undefined);
  const tags = $derived([...new Set(event.tags.filter((t) => t[0] === 't' && t[1]).map((t) => sanitize(t[1] ?? '')))]);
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
    <h2 id="detail-title">{title}</h2>
    <button type="button" class="ghost icon-btn" onclick={() => dialog.close()} aria-label="閉じる">
      <Icon name="close" />
    </button>
  </div>
  <div class="body">
    {#if banner}<div class="profile-banner" data-testid="banner">
        <img
          src={banner}
          alt=""
          width="900"
          height="300"
          loading="lazy"
          decoding="async"
          referrerpolicy="no-referrer"
          onerror={() => (bannerFailed = true)}
        />
      </div>{/if}
    <div class="author">
      <Avatar pubkey={event.pubkey} name={who?.name} picture={images ? who?.picture : undefined} large />
      <span class="who">
        <span class="name"><Content parts={marks(name, terms)} /></span>
        {#if who?.name}<span class="handle" title={npub}>{shortKey(npub)}</span>{/if}
      </span>
      <span class="note-meta">
        <span class="kind-badge">{kindLabel(event.kind)}</span>
      </span>
    </div>
    {#if !own && author?.nip05}<p class="state">NIP-05（未検証）: {author.nip05}</p>{/if}
    <p class="meta">
      <span title={npub}>投稿者 {shortKey(npub)}</span><span>{jst(event.created_at)}</span><span>
        kind {event.kind}
      </span>
    </p>
    {#if own}
      <div class="mt12" data-testid="detail-profile"><ProfileFields profile={own} {terms} full /></div>
    {:else}
      {#if article}<h3 class="article-title"><Content parts={marks(article, terms)} /></h3>{/if}
      <div class="full content-full mt12" data-testid="detail-body"><Content parts={body} full /></div>
      <Previews items={previews} warning={contentWarning(event.tags)} max={12} />
    {/if}
    {#if tags.length}<p class="row mt12">
        {#each tags as t (t)}<span class="tagchip">#{t}</span>{/each}
      </p>{/if}
    <div class="row mt12">
      <button
        type="button"
        onclick={() => {
          onfilter(`from:${npub}`);
          dialog.close();
        }}
      >
        <Icon name="user" size={16} /> この投稿者で絞る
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
      {#if nevent}
        <a class="action" href={clientLink(nevent)} target="_blank" rel="noopener noreferrer">
          <Icon name="external" size={16} /> クライアントで開く
        </a>
      {/if}
      <button type="button" disabled title="意味検索は公開後に使えます">似た投稿（準備中）</button>
    </div>
    <p class="state" role="status">{copied}</p>
    <details>
      <summary>生データ（イベント ID と JSON）</summary>
      <p><code>{hexToNote(event.id) ?? event.id}</code></p>
      <pre>{JSON.stringify(event, null, 1)}</pre>
    </details>
  </div>
</dialog>
