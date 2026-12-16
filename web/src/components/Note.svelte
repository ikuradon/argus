<script lang="ts">
  // One result card. Every piece of the note is rendered as text; links carry validated http(s)
  // hrefs only. Images (avatar, previews) load only with the images preference, from https URLs.
  // A kind 0 event is shown as the profile it describes, not as its JSON.
  import { hexToNevent, hexToNpub } from '../lib/bech32';
  import { clientLink, marks, parts } from '../lib/content';
  import { articleTitle, kindLabel } from '../lib/kinds';
  import { contentWarning, previewsOf } from '../lib/media';
  import { jst, profileOf, relative, sanitize, shortKey, type ProfileText } from '../lib/text';
  import type { Nostr } from '../lib/types';
  import Avatar from './Avatar.svelte';
  import Content from './Content.svelte';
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
    onopen
  }: {
    e: Nostr;
    score: number | null;
    showScore: boolean;
    images: boolean;
    terms: string[];
    profile: ProfileText | undefined;
    now: number;
    onopen: (e: Nostr) => void;
  } = $props();

  const npub = $derived(hexToNpub(e.pubkey) ?? e.pubkey);
  const nevent = $derived(hexToNevent(e.id, e.pubkey));
  // kind 0: the event is the profile (null when its content is not a JSON object: shown as text)
  const own = $derived(e.kind === 0 ? profileOf(e.content) : null);
  const who = $derived(own ?? profile);
  const name = $derived(who?.name ?? shortKey(npub));
  const picture = $derived(images ? who?.picture : undefined);
  const title = $derived(e.kind === 30023 ? articleTitle(e.tags) : undefined);
  const body = $derived(own ? [] : parts(sanitize(e.content, 4000), terms));
  const previews = $derived(images && !own ? previewsOf(body, e.tags) : []);
  const tags = $derived(
    [...new Set(e.tags.filter((t) => t[0] === 't' && t[1]).map((t) => sanitize((t[1] ?? '').slice(0, 64))))].slice(0, 6)
  );

  function open(ev: MouseEvent) {
    // links and buttons inside the card keep their own meaning; selecting text does not open
    if ((ev.target as HTMLElement).closest('a, button')) return;
    if (window.getSelection()?.toString()) return;
    onopen(e);
  }
</script>

<!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
<article
  class="note"
  data-testid="result-item"
  data-id={e.id}
  tabindex="0"
  aria-label="{name} の{e.kind === 0 ? 'プロフィール' : '投稿'}"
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
      <span class="name"><Content parts={marks(name, terms)} /></span>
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
    <ProfileFields profile={own} {terms} />
  {:else}
    {#if title}<p class="article-title"><Content parts={marks(title, terms)} /></p>{/if}
    <div class="content clamp"><Content parts={body} /></div>
    <Previews items={previews} warning={contentWarning(e.tags)} />
  {/if}
  <footer class="note-foot">
    {#each tags as t (t)}<span class="tagchip">#{t}</span>{/each}
    <span class="spacer"></span>
    {#if showScore && score !== null}<span class="score">score {score}</span>{/if}
    <button type="button" onclick={() => onopen(e)}>詳細</button>
    {#if nevent}
      <a
        class="action"
        href={clientLink(nevent)}
        target="_blank"
        rel="noopener noreferrer"
        title="Nostr クライアント（njump.me）で開く"
      >
        <Icon name="external" size={14} /> 開く
      </a>
    {/if}
  </footer>
</article>
