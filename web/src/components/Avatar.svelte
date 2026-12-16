<script lang="ts">
  // An author's avatar: the generated initial (colour from the pubkey), with the kind 0 picture
  // over it once it has loaded. The initial stays as the placeholder and as the fallback when the
  // picture is missing or fails; the box has a fixed size, so nothing moves.
  import { avatarOf } from '../lib/text';

  let {
    pubkey,
    name,
    picture,
    large = false
  }: { pubkey: string; name?: string; picture?: string; large?: boolean } = $props();
  const a = $derived(avatarOf(pubkey, name));
  const size = $derived(large ? 52 : 40);
  let loaded = $state<string | null>(null);
  let failed = $state<string | null>(null);
</script>

<span class="avatar" class:large style:--h={a.hue} aria-hidden="true" data-testid="avatar">
  {a.letter}{#if picture && failed !== picture}<img
      src={picture}
      alt=""
      width={size}
      height={size}
      loading="lazy"
      decoding="async"
      referrerpolicy="no-referrer"
      class:loaded={loaded === picture}
      onload={() => (loaded = picture ?? null)}
      onerror={() => (failed = picture ?? null)}
    />{/if}
</span>
