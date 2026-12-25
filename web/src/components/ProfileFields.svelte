<script lang="ts">
  // The text of a kind 0 profile: about (as note text: escaped, links, hashtags, highlights), then
  // NIP-05 (never verified here, so marked so), the website link and the lightning address.
  import { parts } from '../lib/content';
  import { t } from '../lib/i18n/index.svelte';
  import { linkLabel, type ProfileText } from '../lib/text';
  import Content from './Content.svelte';

  let {
    profile,
    terms,
    full = false,
    images = false
  }: { profile: ProfileText; terms: string[]; full?: boolean; images?: boolean } = $props();
  const about = $derived(profile.about ? parts(profile.about, terms, images ? profile.emoji : undefined) : []);
</script>

{#if about.length}<div
    class:content={!full}
    class:clamp={!full}
    class:full
    class:content-full={full}
    data-testid="profile-about"
  >
    <Content parts={about} {full} />
  </div>{/if}
{#if profile.nip05 || profile.website || profile.lud16}
  <ul class="profile-facts" data-testid="profile-facts">
    {#if profile.nip05}<li>
        <span class="fact-key">NIP-05</span>
        {profile.nip05} <span class="state">{t().common.unverified}</span>
      </li>{/if}
    {#if profile.website}<li>
        <span class="fact-key">{t().note.website}</span>
        <a href={profile.website} target="_blank" rel="noopener noreferrer nofollow ugc">
          {linkLabel(profile.website)}
        </a>
      </li>{/if}
    {#if profile.lud16}<li><span class="fact-key">⚡</span> {profile.lud16}</li>{/if}
  </ul>
{/if}
