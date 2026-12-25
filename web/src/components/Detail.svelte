<script lang="ts">
  import { isRevealed, reveal as revealPost } from '../lib/revealed.svelte';
  import { tick } from 'svelte';
  import { hexToNevent, hexToNote, hexToNpub } from '../lib/bech32';
  // The detail sheet. A kind 0 event is shown as a profile (banner, avatar, name, about, NIP-05,
  // website, lightning address); every kind gets its own title. The raw JSON is folded away.
  import { clientLink, emojiMap, marked, parts } from '../lib/content';
  import { t } from '../lib/i18n/index.svelte';
  import { detailTitle, extraTexts, kindLabel, postTitle } from '../lib/kinds';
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
    onfilter,
    thread = null,
    onsearch = () => {}
  }: {
    event: Nostr;
    author: ProfileText | undefined;
    images: boolean;
    terms: string[];
    onclose: () => void;
    onfilter: (fragment: string) => void;
    /** The thread search for this post (thread: when the server has it, else the replies to its root). */
    thread?: { label: string; query: string } | null;
    onsearch?: (query: string) => void;
  } = $props();
  let dialog: HTMLDialogElement;
  $effect(() => {
    dialog.showModal();
  });
  const npub = $derived(hexToNpub(event.pubkey) ?? event.pubkey);
  const nevent = $derived(hexToNevent(event.id, event.pubkey));
  // kind 0 with a JSON object: the profile itself; anything else falls back to the text view
  const own = $derived(event.kind === 0 ? profileOf(event.content, event.tags) : null);
  const who = $derived(own ?? author);
  const name = $derived(who?.name ?? shortKey(npub));
  const title = $derived(own ? t().detail.titles[0] : detailTitle(event.kind));
  const article = $derived(event.kind === 0 ? undefined : postTitle(event.tags));
  const extra = $derived(own ? [] : extraTexts(event.tags));
  const emoji = $derived(images ? emojiMap(event.tags) : undefined);
  const body = $derived(own ? [] : parts(sanitize(event.content), terms, emoji));
  const warning = $derived(own ? null : contentWarning(event.tags));
  const revealed = $derived(isRevealed(event.id));
  // the hashtags and the raw JSON (which holds the text) stay hidden with it
  const hidden = $derived(warning !== null && !revealed);
  let bodyEl = $state<HTMLElement>();
  function reveal() {
    revealPost(event.id);
    // the button goes away: focus stays in the sheet, on the text it uncovered
    void tick().then(() => bodyEl?.focus());
  }
  const previews = $derived(images && !own ? previewsOf(body, event.tags) : []);
  let bannerFailed = $state(false);
  const banner = $derived(images && own?.banner && !bannerFailed ? own.banner : undefined);
  const tags = $derived([...new Set(event.tags.filter((x) => x[0] === 't' && x[1]).map((x) => sanitize(x[1] ?? '')))]);
  let copied = $state<'copied' | 'copyFailed' | null>(null);
  async function copy(text: string | null) {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      copied = 'copied';
    } catch {
      copied = 'copyFailed';
    }
  }
</script>

<dialog bind:this={dialog} aria-labelledby="detail-title" {onclose} data-testid="detail">
  <div class="head">
    <h2 id="detail-title">{title}</h2>
    <button type="button" class="ghost icon-btn" onclick={() => dialog.close()} aria-label={t().common.close}>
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
        <span class="name"><Content parts={marked(name, terms, images ? who?.emoji : undefined)} /></span>
        {#if who?.name}<span class="handle" title={npub}>{shortKey(npub)}</span>{/if}
      </span>
      <span class="note-meta">
        <span class="kind-badge">{kindLabel(event.kind)}</span>
      </span>
    </div>
    {#if !own && author?.nip05}<p class="state">{t().detail.nip05}{author.nip05}</p>{/if}
    <p class="meta">
      <span title={npub}>{t().detail.author(shortKey(npub))}</span><span>{jst(event.created_at)}</span><span>
        kind {event.kind}
      </span>
    </p>
    {#if own}
      <div class="mt12" data-testid="detail-profile"><ProfileFields profile={own} {terms} {images} full /></div>
    {:else if hidden}
      <button type="button" class="cw-text mt12" data-testid="cw-text" onclick={reveal}>
        <strong>{t().common.contentWarning}</strong>{#if warning}<span>{warning}</span>{/if}
        <span class="state">{t().common.reveal(previews.length > 0)}</span>
      </button>
    {:else}
      {#if article}<h3 class="article-title"><Content parts={marked(article, terms, emoji)} /></h3>{/if}
      <!-- prettier-ignore -->
      <div class="full content-full mt12" data-testid="detail-body" tabindex="-1" bind:this={bodyEl}><Content parts={body} full /></div>
      {#each extra as x (x.text)}
        <p class="extra-text" data-testid="detail-extra"><b>{x.label}</b> <Content parts={marked(x.text, terms)} /></p>
      {/each}
      <Previews items={previews} warning={null} max={12} />
    {/if}
    {#if tags.length && !hidden}<p class="row mt12">
        {#each tags as tag (tag)}<span class="tagchip">#{tag}</span>{/each}
      </p>{/if}
    <div class="row mt12">
      <button
        type="button"
        onclick={() => {
          onfilter(`from:${npub}`);
          dialog.close();
        }}
      >
        <Icon name="user" size={16} />
        {t().detail.byAuthor}
      </button>
      {#each hidden ? [] : tags.slice(0, 3) as tag (tag)}
        <button
          type="button"
          onclick={() => {
            onfilter(`t:"${tag.replace(/["\\]/g, (c) => '\\' + c)}"`);
            dialog.close();
          }}
        >
          {t().detail.byTag(tag)}
        </button>
      {/each}
      {#if thread}
        <button
          type="button"
          data-testid="thread-button"
          onclick={() => {
            if (thread) onsearch(thread.query);
            dialog.close();
          }}
        >
          {thread.label}
        </button>
      {/if}
      <button type="button" data-testid="copy-nevent" onclick={() => copy(nevent)}>
        {t().detail.copy}
      </button>
      {#if nevent}
        <a class="action" data-testid="open-client" href={clientLink(nevent)} target="_blank" rel="noopener noreferrer">
          <Icon name="external" size={16} />
          {t().detail.openClient}
        </a>
      {/if}
      <button type="button" disabled title={t().detail.similarTitle}>{t().detail.similar}</button>
    </div>
    <p class="state" role="status">{copied ? t().detail[copied] : ''}</p>
    <details>
      <summary>{t().detail.raw}</summary>
      <p><code>{hexToNote(event.id) ?? event.id}</code></p>
      {#if hidden}<p class="state">
          {t().detail.rawHidden}
        </p>{:else}<pre>{JSON.stringify(event, null, 1)}</pre>{/if}
    </details>
  </div>
</dialog>
