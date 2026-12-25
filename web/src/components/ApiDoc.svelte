<script lang="ts">
  // The public API page (`/#api`): docs/public-api*.md, one per language, bundled as text and rendered by the small
  // parser of src/lib/markdown.ts. Everything is a text node; links are in-page anchors or https.
  // The build reads web/ only (Docker, the reproducibility check), so the page bundles its
  // copies src/public-api*.md; a unit test keeps each pair identical.
  import { t } from '../lib/i18n/index.svelte';
  import { parseMarkdown, type Inline } from '../lib/markdown';

  let { onback }: { onback: () => void } = $props();
  // one document per language, each a chunk of its own
  const DOCS = import.meta.glob<string>('../public-api*.md', { query: '?raw', import: 'default' });
  let doc = $state('');
  let failed = $state(false);
  $effect(() => {
    const path = `../public-api${t().apiDoc}.md`;
    let current = true;
    failed = false;
    DOCS[path]?.().then(
      (text) => {
        if (current) doc = text;
      },
      () => {
        if (current) failed = true;
      }
    );
    return () => (current = false);
  });
  const blocks = $derived(parseMarkdown(doc));
  const toc = $derived(blocks.filter((b) => b.kind === 'heading' && b.level === 2));
  const plain = (xs: Inline[]) => xs.map((x) => x.text).join('');
  function jump(e: MouseEvent, href: string) {
    // the address bar keeps #api: scroll to the section instead of changing the fragment
    if (!href.startsWith('#')) return;
    // a new tab or window (modifier or middle button) keeps the browser's own handling
    if (e.ctrlKey || e.metaKey || e.shiftKey || e.altKey || e.button !== 0) return;
    e.preventDefault();
    document.getElementById(`api-${href.slice(1)}`)?.scrollIntoView();
  }
</script>

{#snippet text(xs: Inline[])}{#each xs as x, i (i)}{#if x.kind === 'code'}<code>
        {x.text}
      </code>{:else if x.kind === 'strong'}<strong>{x.text}</strong>{:else if x.kind === 'link'}<a
        href={x.href}
        onclick={(e) => jump(e, x.href)}
        target={x.href.startsWith('#') ? undefined : '_blank'}
        rel={x.href.startsWith('#') ? undefined : 'noopener noreferrer'}
      >
        {x.text}
      </a>{:else}{x.text}{/if}{/each}{/snippet}

<article class="apidoc" data-testid="api-doc">
  <p><button type="button" class="link" onclick={onback}>{t().api.back}</button></p>
  {#if failed}<p class="state" role="alert">{t().api.failed}</p>{/if}
  <nav aria-label={t().api.contents}>
    <ul class="api-toc">
      {#each toc as h (h.kind === 'heading' ? h.id : '')}
        {#if h.kind === 'heading'}<li>
            <a href="#{h.id}" onclick={(e) => jump(e, `#${h.id}`)}>{plain(h.text)}</a>
          </li>{/if}
      {/each}
    </ul>
  </nav>
  {#each blocks as b, i (i)}
    {#if b.kind === 'heading'}
      {#if b.level === 1}<h1 id="api-{b.id}">{@render text(b.text)}</h1>
      {:else if b.level === 2}<h2 id="api-{b.id}">{@render text(b.text)}</h2>
      {:else if b.level === 3}<h3 id="api-{b.id}">{@render text(b.text)}</h3>
      {:else}<h4 id="api-{b.id}">{@render text(b.text)}</h4>{/if}
    {:else if b.kind === 'para'}<p>{@render text(b.text)}</p>
    {:else if b.kind === 'list'}<ul>
        {#each b.items as item, j (j)}<li>{@render text(item)}</li>{/each}
      </ul>
    {:else if b.kind === 'code'}
      <!-- a wide block scrolls: reachable by keyboard -->
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <pre tabindex="0"><code>{b.text}</code></pre>
    {:else}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="table-wrap" tabindex="0">
        <table>
          <thead>
            <tr>
              {#each b.head as c, j (j)}<th>{@render text(c)}</th>{/each}
            </tr>
          </thead>
          <tbody>
            {#each b.rows as row, j (j)}<tr>
                {#each row as c, k (k)}<td>{@render text(c)}</td>{/each}
              </tr>{/each}
          </tbody>
        </table>
      </div>
    {/if}
  {/each}
</article>
