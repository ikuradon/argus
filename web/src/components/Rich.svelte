<script lang="ts">
  // A dictionary text with `code` and [[Key]] in it (src/lib/i18n/rich.ts), as text nodes.
  import { rich } from '../lib/i18n/rich';

  let { text, values = {} }: { text: string; values?: Record<string, string> } = $props();
</script>

<!-- prettier-ignore -->
{#each rich(text, values) as p, i (i)}{#if p.kind === 'code'}<code>{p.text}</code>{:else if p.kind === 'kbd'}<kbd>{p.text}</kbd>{:else}{p.text}{/if}{/each}
