<script lang="ts">
  // Inline stroke icons (no icon font, no external files). Decorative: the button carries the label.
  type Name =
    | 'search'
    | 'sliders'
    | 'bookmark'
    | 'link'
    | 'help'
    | 'close'
    | 'external'
    | 'image'
    | 'video'
    | 'user'
    | 'download'
    | 'clock'
    | 'filter'
    | 'radio'
    | 'globe';
  let { name, size = 18 }: { name: Name; size?: number } = $props();
</script>

<svg
  class="icon"
  width={size}
  height={size}
  viewBox="0 0 24 24"
  fill="none"
  stroke="currentColor"
  stroke-width="2"
  stroke-linecap="round"
  stroke-linejoin="round"
  aria-hidden="true"
  focusable="false"
>
  {#if name === 'search'}<circle cx="11" cy="11" r="7" /><path d="m20 20-3.5-3.5" />
  {:else if name === 'sliders'}<path d="M4 6h10M18 6h2M4 12h4M12 12h8M4 18h12M20 18h0" /><circle
      cx="16"
      cy="6"
      r="2"
    /><circle cx="10" cy="12" r="2" /><circle cx="18" cy="18" r="2" />
  {:else if name === 'bookmark'}<path d="M6 4h12v16l-6-4-6 4z" />
  {:else if name === 'link'}<path d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1" /><path
      d="M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1"
    />
  {:else if name === 'globe'}<circle cx="12" cy="12" r="9" /><path
      d="M3 12h18M12 3c2.5 2.6 3.8 5.6 3.8 9s-1.3 6.4-3.8 9c-2.5-2.6-3.8-5.6-3.8-9S9.5 5.6 12 3z"
    />
  {:else if name === 'help'}<circle cx="12" cy="12" r="9" /><path
      d="M9.5 9a2.5 2.5 0 1 1 3.5 2.3c-.6.3-1 .9-1 1.7"
    /><path d="M12 17h0" />
  {:else if name === 'close'}<path d="M6 6l12 12M18 6 6 18" />
  {:else if name === 'external'}<path d="M14 4h6v6" /><path d="M20 4 11 13" /><path
      d="M19 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V6a1 1 0 0 1 1-1h5"
    />
  {:else if name === 'image'}<rect x="3" y="4" width="18" height="16" rx="2" /><circle cx="9" cy="10" r="2" /><path
      d="m21 16-5-5-9 9"
    />
  {:else if name === 'video'}<rect x="3" y="5" width="13" height="14" rx="2" /><path d="m16 10 5-3v10l-5-3z" />
  {:else if name === 'user'}<circle cx="12" cy="8" r="4" /><path d="M4 20a8 8 0 0 1 16 0" />
  {:else if name === 'download'}<path d="M12 4v11" /><path d="m7 10 5 5 5-5" /><path d="M5 20h14" />
  {:else if name === 'clock'}<circle cx="12" cy="12" r="9" /><path d="M12 7v5l3 2" />
  {:else if name === 'filter'}<path d="M4 5h16l-6 8v5l-4 2v-7z" />
  {:else if name === 'radio'}<circle cx="12" cy="12" r="2" /><path
      d="M8.5 8.5a5 5 0 0 0 0 7M15.5 8.5a5 5 0 0 1 0 7"
    /><path d="M5.6 5.6a9 9 0 0 0 0 12.8M18.4 5.6a9 9 0 0 1 0 12.8" />
  {/if}
</svg>
