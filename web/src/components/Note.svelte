<script lang="ts">
  // One result card. Every piece of the note is rendered as text; links carry validated http(s)
  // hrefs only. Images (avatar, previews) load only with the images preference, from https URLs.
  // A kind 0 event is shown as the profile it describes, not as its JSON. A long-form article shows
  // its title and an excerpt. With a NIP-36 content warning the text and images stay hidden until
  // the reader opens them. What the post answers or quotes comes first, folded (Context).
  import { isRevealed, reveal as revealPost } from '../lib/revealed.svelte';
  import { tick } from 'svelte';
  import { feedToNaddr, hexToNevent, hexToNpub } from '../lib/bech32';
  import { clientLink, emojiMap, marked, matchedTexts, parts } from '../lib/content';
  import { t } from '../lib/i18n/index.svelte';
  import { articleExcerpt, extraTexts, kindLabel, postTitle } from '../lib/kinds';
  import { contentWarning, previewsOf } from '../lib/media';
  import { jst, profileOf, relative, sanitize, shortKey, type ProfileText } from '../lib/text';
  import type { Nostr } from '../lib/types';
  import Avatar from './Avatar.svelte';
  import Content from './Content.svelte';
  import Context, { type Item } from './Context.svelte';
  import Icon from './Icon.svelte';
  import Previews from './Previews.svelte';
  import ProfileFields from './ProfileFields.svelte';

  let {
    e,
    score,
    showScore,
    images,
    terms,
    profile,
    now,
    onopen,
    context = [],
    lookup = () => undefined
  }: {
    e: Nostr;
    score: number | null;
    showScore: boolean;
    images: boolean;
    terms: string[];
    profile: ProfileText | undefined;
    now: number;
    onopen: (e: Nostr) => void;
    context?: Item[];
    lookup?: (pubkey: string) => ProfileText | undefined;
  } = $props();

  const npub = $derived(hexToNpub(e.pubkey) ?? e.pubkey);
  const nevent = $derived(hexToNevent(e.id, e.pubkey));
  // kind 0: the event is the profile (null when its content is not a JSON object: shown as text)
  const own = $derived(e.kind === 0 ? profileOf(e.content, e.tags) : null);
  const who = $derived(own ?? profile);
  const name = $derived(who?.name ?? shortKey(npub));
  const picture = $derived(images ? who?.picture : undefined);
  const title = $derived(e.kind === 0 ? undefined : postTitle(e.tags));
  const emoji = $derived(images ? emojiMap(e.tags) : undefined);
  const nameEmoji = $derived(images ? who?.emoji : undefined);
  const text = $derived(own ? '' : e.kind === 30023 ? articleExcerpt(e.tags, e.content) : sanitize(e.content, 4000));
  // a named feed: its own page shows what it asks for
  const feed = $derived(e.kind === 31890 ? feedToNaddr(e.pubkey, e.tags.find((x) => x[0] === 'd')?.[1] ?? '') : null);
  const body = $derived(parts(text, terms, emoji));
  // why the post was found, when the words are only in its summary or image descriptions
  const extra = $derived(own ? [] : matchedTexts(extraTexts(e.tags), `${title ?? ''}\n${text}`, terms));
  // an article's images are in its Markdown, not in the excerpt: none on the card
  const previews = $derived(images && !own ? previewsOf(e.kind === 30023 ? [] : body, e.tags) : []);
  const warning = $derived(own ? null : contentWarning(e.tags));
  const revealed = $derived(isRevealed(e.id));
  const hidden = $derived(warning !== null && !revealed);
  const tags = $derived(
    [...new Set(e.tags.filter((x) => x[0] === 't' && x[1]).map((x) => sanitize((x[1] ?? '').slice(0, 64))))].slice(0, 6)
  );

  let card = $state<HTMLElement>();
  function reveal() {
    revealPost(e.id);
    // the button goes away: keep keyboard focus here, on the first image or the card
    void tick().then(() => (card?.querySelector<HTMLElement>('a.thumb') ?? card)?.focus());
  }

  function open(ev: MouseEvent) {
    // links and buttons inside the card keep their own meaning; selecting text does not open
    if ((ev.target as HTMLElement).closest('a, button, .ctx')) return;
    if (window.getSelection()?.toString()) return;
    onopen(e);
  }
</script>

<!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
<article
  bind:this={card}
  class="note"
  data-testid="result-item"
  data-id={e.id}
  tabindex="0"
  aria-label={t().note.label(name, e.kind === 0)}
  onclick={open}
  onkeydown={(ev) => {
    if (ev.key !== 'Enter' || ev.target !== ev.currentTarget) return;
    // no keypress follows: it would land on the opened dialog's first button and close it again
    ev.preventDefault();
    onopen(e);
  }}
>
  <header class="note-head">
    <Avatar pubkey={e.pubkey} name={who?.name} {picture} />
    <span class="who">
      <span class="name"><Content parts={marked(name, terms, nameEmoji)} /></span>
      {#if who?.name}<span class="handle" title={npub}>{shortKey(npub)}</span>{/if}
    </span>
    <span class="note-meta">
      {#if e.kind !== 1}<span class="kind-badge">{kindLabel(e.kind)}</span>{/if}
      <time datetime={new Date(e.created_at * 1000).toISOString()} title={jst(e.created_at)}>
        {relative(e.created_at, now)}
      </time>
    </span>
  </header>
  {#if own}
    <ProfileFields profile={own} {terms} {images} />
  {:else}
    <Context items={context} {images} who={lookup} {onopen} />
    {#if hidden}
      <button type="button" class="cw-text" data-testid="cw-text" onclick={reveal}>
        <strong>{t().common.contentWarning}</strong>{#if warning}<span>{warning}</span>{/if}
        <span class="state">{t().common.reveal(previews.length > 0)}</span>
      </button>
    {:else}
      <!-- prettier-ignore -->
      {#if title}<p class="article-title" data-testid="article-title"><Content parts={marked(title, terms, emoji)} /></p>{/if}
      <div class="content clamp" class:excerpt={e.kind === 30023} data-testid="note-body"><Content parts={body} /></div>
      {#each extra as x (x.text)}
        <p class="extra-text" data-testid="matched-text"><b>{x.label}</b> <Content parts={marked(x.text, terms)} /></p>
      {/each}
      <!-- the reader already opened the warning: the images show at once -->
      <Previews items={previews} warning={null} />
    {/if}
  {/if}
  <footer class="note-foot">
    <!-- hashtags can name what the warning is about: hidden with the text -->
    {#if !hidden}{#each tags as tag (tag)}<span class="tagchip">#{tag}</span>{/each}{/if}
    <span class="spacer"></span>
    {#if showScore && score !== null}<span class="score">score {score}</span>{/if}
    {#if feed}<a class="action" href="#feed={feed}">{t().feeds.about}</a>{/if}
    <button type="button" onclick={() => onopen(e)}>{t().note.details}</button>
    {#if nevent}
      <a class="action" href={clientLink(nevent)} target="_blank" rel="noopener noreferrer" title={t().note.openTitle}>
        <Icon name="external" size={14} />
        {t().note.open}
      </a>
    {/if}
  </footer>
</article>
