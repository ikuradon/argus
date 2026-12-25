<script lang="ts">
  // Thumbnails of a note's images (src/lib/media.ts). Each opens the image as written in the note
  // in a new tab. Boxes have a fixed shape (the imeta size, else 16:9; squares in a grid), so the
  // page does not move while they load. An image that fails to load is dropped: its link stays in
  // the text. With a NIP-36 content warning the thumbnails are blurred until the reader asks.
  import { tick } from 'svelte';
  import { t } from '../lib/i18n/index.svelte';
  import { ratioOf, type Preview } from '../lib/media';

  let { items, warning, max = 4 }: { items: Preview[]; warning: string | null; max?: number } = $props();
  let failed = $state<string[]>([]);
  let revealed = $state(false);
  let box = $state<HTMLDivElement>();
  function reveal() {
    revealed = true;
    // the button goes away: keep keyboard focus in the same place, on the first image
    void tick().then(() => box?.querySelector<HTMLElement>('a.thumb')?.focus());
  }
  const shown = $derived(items.filter((p) => !failed.includes(p.src)).slice(0, max));
  const hidden = $derived(warning !== null && !revealed);
</script>

{#if shown.length}
  <div
    bind:this={box}
    class="previews"
    class:grid={shown.length > 1}
    class:blurred={hidden}
    data-testid="previews"
    data-count={shown.length}
  >
    {#each shown as p (p.src)}
      <a
        class="thumb"
        href={p.href}
        target="_blank"
        rel="noopener noreferrer nofollow ugc"
        tabindex={hidden ? -1 : undefined}
        aria-hidden={hidden ? 'true' : undefined}
        title={p.alt || undefined}
        style:aspect-ratio={shown.length === 1 ? ratioOf(p) : undefined}
      >
        <img
          src={p.src}
          alt={p.alt || t().note.imageAlt}
          width={p.w ?? 640}
          height={p.h ?? 360}
          loading="lazy"
          decoding="async"
          referrerpolicy="no-referrer"
          onerror={() => (failed = [...failed, p.src])}
        />
      </a>
    {/each}
    {#if hidden}
      <button type="button" class="cw" data-testid="cw-reveal" onclick={reveal}>
        <strong>{t().note.imageWarning}</strong>
        {#if warning}<span>{warning}</span>{/if}
        <span class="state">{t().note.imageReveal}</span>
      </button>
    {/if}
  </div>
{/if}
