<script lang="ts">
  // Recent topics (add-ons D): the words that stand out in a random sample of a range, each a
  // search. Asked when the panel opens and when the range changes (one request each, from the
  // shared rate budget). A chunk of its own, loaded when first opened.
  import { untrack } from 'svelte';
  import { ApiError } from '../lib/api';
  import { t } from '../lib/i18n/index.svelte';
  import { Shown } from '../lib/messages';
  import { TOPIC_RANGES, loadTopics, topicQuery, type TopicRange, type Topics } from '../lib/topics';

  let {
    allow,
    onpause,
    onsearch
  }: {
    /** Whether a request may go out now (the shared budget). */
    allow: () => boolean;
    onpause: (ms: number) => void;
    /** Searches for one topic. */
    onsearch: (q: string) => void;
  } = $props();

  let range = $state<TopicRange>('24h');
  let topics = $state<Topics | null>(null);
  let loading = $state(false);
  let failure = $state<Shown | null>(null);
  let attempt = $state(0);

  $effect(() => {
    const r = range;
    void attempt;
    return untrack(() => request(r));
  });

  function request(r: TopicRange): (() => void) | undefined {
    if (topics?.range === r) return;
    const ctl = new AbortController();
    failure = null;
    if (!allow()) {
      failure = new Shown('page_wait');
      return;
    }
    loading = true;
    loadTopics(r, ctl.signal)
      .then((loaded) => (topics = loaded))
      .catch((e: unknown) => {
        if (ctl.signal.aborted) return;
        if (e instanceof ApiError) {
          if (e.status === 429) onpause(e.retryAfterMs ?? 10_000);
          failure = e.shown;
        } else failure = new Shown('page_topics_failed');
      })
      .finally(() => {
        if (!ctl.signal.aborted) loading = false;
      });
    return () => ctl.abort();
  }
</script>

<section class="topics" data-testid="topics" aria-busy={loading}>
  <div class="topics-head">
    <h3>{t().topics.title}</h3>
    <span class="spacer"></span>
    {#each TOPIC_RANGES as r (r)}
      <button
        type="button"
        class="small ghost"
        aria-pressed={range === r}
        data-testid={`topics-range-${r}`}
        onclick={() => (range = r)}
      >
        {t().common.ranges[r]}
      </button>
    {/each}
  </div>
  {#if failure}
    <p class="state" role="alert">
      {failure.title}{#if failure.hint}<br />{failure.hint}{/if}
      {#if failure.retry !== 'none'}<button type="button" class="small" onclick={() => (attempt += 1)}>
          {t().common.retry}
        </button>{/if}
    </p>
  {:else if topics && topics.range === range}
    {#if topics.topics.length === 0}
      <p class="state">{t().topics.none}</p>
    {:else}
      <div class="examples">
        {#each topics.topics as topic (topic.text)}
          <button
            type="button"
            data-testid="topic"
            title={t().topics.share(topic.count, topics.sampled)}
            onclick={() => onsearch(topicQuery(topic.text))}
          >
            {topic.text}
          </button>
        {/each}
      </div>
      <p class="state">{t().topics.note(topics.sampled)}</p>
    {/if}
  {:else}
    <p class="state">{t().common.loading}</p>
  {/if}
</section>

<style>
  .topics {
    margin-top: 1rem;
    text-align: left;
  }
  .topics-head {
    display: flex;
    align-items: center;
    gap: 0.25rem;
    flex-wrap: wrap;
  }
  .topics-head h3 {
    margin: 0;
    font-size: 1rem;
  }
  .spacer {
    flex: 1;
  }
  button[aria-pressed='true'] {
    font-weight: 700;
    text-decoration: underline;
  }
</style>
