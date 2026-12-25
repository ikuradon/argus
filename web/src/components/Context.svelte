<script lang="ts">
  // The posts a result answers or quotes (src/lib/context.ts), shown before its own text and folded
  // to one line. Opening one shows its text (a content warning hides even the line until then).
  import { hexToNevent, hexToNpub } from '../lib/bech32';
  import { clientLink, emojiMap, marked, parts } from '../lib/content';
  import type { Looked } from '../lib/events';
  import { t } from '../lib/i18n/index.svelte';
  import { articleExcerpt, postTitle } from '../lib/kinds';
  import { contentWarning } from '../lib/media';
  import { profileOf, sanitize, shortKey, type ProfileText } from '../lib/text';
  import type { Nostr } from '../lib/types';
  import Content from './Content.svelte';

  export interface Item {
    relation: 'reply' | 'quote';
    id: string;
    looked: Looked;
  }
  let {
    items,
    images,
    who,
    onopen
  }: {
    items: Item[];
    images: boolean;
    who: (pubkey: string) => ProfileText | undefined;
    onopen: (e: Nostr) => void;
  } = $props();
  let open = $state<string[]>([]);
  const toggle = (id: string) => (open = open.includes(id) ? open.filter((x) => x !== id) : [...open, id]);
  const label = (r: Item['relation']) => (r === 'reply' ? t().note.replyTo : t().note.quoted);

  function view(e: Nostr) {
    const own = e.kind === 0 ? profileOf(e.content, e.tags) : null;
    const author = own ?? who(e.pubkey);
    const text =
      e.kind === 30023
        ? `${postTitle(e.tags) ?? ''} ${articleExcerpt(e.tags, e.content)}`.trim()
        : own
          ? (own.about ?? '')
          : sanitize(e.content, 4000);
    const line = Array.from(text.replace(/\s+/g, ' ').trim()).slice(0, 80).join('');
    return {
      name: author?.name ?? shortKey(hexToNpub(e.pubkey) ?? e.pubkey),
      emoji: images ? author?.emoji : undefined,
      cw: contentWarning(e.tags),
      line,
      body: parts(text, [], images ? emojiMap(e.tags) : undefined)
    };
  }
</script>

{#if items.length}
  <div class="ctx" data-testid="context">
    {#each items as it (it.relation + it.id)}
      {@const nevent = hexToNevent(it.id)}
      <div class="ctx-item" data-testid="context-{it.relation}" data-state={it.looked.state}>
        {#if it.looked.state === 'found'}
          {@const v = view(it.looked.event)}
          {@const shown = open.includes(it.id)}
          <button type="button" class="ctx-head" aria-expanded={shown} onclick={() => toggle(it.id)}>
            <span class="ctx-rel">{label(it.relation)}</span>
            <span class="ctx-name"><Content parts={marked(v.name, [], v.emoji)} /></span>
            <span class="ctx-line">
              {#if v.cw !== null && !shown}{t().common.contentWarning}{v.cw ? `: ${v.cw}` : ''}{:else}{v.line}{/if}
            </span>
          </button>
          {#if shown}
            <div class="ctx-body" data-testid="context-body">
              <div class="content clamp"><Content parts={v.body} /></div>
              <button type="button" class="link" onclick={() => it.looked.state === 'found' && onopen(it.looked.event)}>
                {t().note.contextDetails}
              </button>
            </div>
          {/if}
        {:else}
          <p class="ctx-head ctx-note">
            <span class="ctx-rel">{label(it.relation)}</span>
            {#if it.looked.state === 'loading'}<span class="ctx-line">
                {t().common.loading}
              </span>{:else if it.looked.state === 'failed'}<span class="ctx-line">
                {t().note.contextFailed}
              </span>{:else}<span class="ctx-line">{t().note.contextMissing}</span>{/if}
            {#if nevent}<a href={clientLink(nevent)} target="_blank" rel="noopener noreferrer">{t().note.open}</a>{/if}
          </p>
        {/if}
      </div>
    {/each}
  </div>
{/if}
