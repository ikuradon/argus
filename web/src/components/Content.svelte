<script lang="ts">
  // Display parts of a note (src/lib/content.ts). Text only: links carry validated http(s) hrefs,
  // media URLs are links that are never loaded. Custom emoji (NIP-30) are small https images, made
  // only when the images preference is on (src/lib/content.ts `emojify`). The markup is kept on one line on purpose: the
  // content is pre-wrap, so any whitespace between the tags would show.
  import type { Part } from '../lib/content';
  import { t } from '../lib/i18n/index.svelte';
  import Icon from './Icon.svelte';

  let { parts, full = false }: { parts: Part[]; full?: boolean } = $props();
</script>

<!-- prettier-ignore -->
{#each parts as p, i (i)}{#if p.kind === 'mark'}<mark>{p.text}</mark>{:else if p.kind === 'emoji'}<img class="emoji" src={p.src} alt={p.text} title={p.text} width="20" height="20" loading="lazy" decoding="async" referrerpolicy="no-referrer" />{:else if p.kind === 'tag'}<span class="hashtag">{p.text}</span>{:else if p.kind === 'ref'}<a href={p.href} target="_blank" rel="noopener noreferrer nofollow">{p.text}</a>{:else if p.kind === 'link' && p.media && !full}<a class="media" href={p.href} target="_blank" rel="noopener noreferrer nofollow ugc" title={p.text}><Icon name={p.media} size={14} />{t().common[p.media]}<span class="host">{p.host}</span></a>{:else if p.kind === 'link'}<a href={p.href} target="_blank" rel="noopener noreferrer nofollow ugc">{p.text}</a>{#if full}<span class="state"> {t().note.linkHost(p.host ?? '', p.media)}</span>{/if}{:else}{p.text}{/if}{/each}
