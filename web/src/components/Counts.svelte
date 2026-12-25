<script lang="ts">
  // The count graph of the executed search: posts per hour or JST day over a chosen range, and
  // per kind. Asked while the panel is open, when it opens and when the range or the executed
  // search changes (one request each, from the shared rate budget). One series, so no legend; the numbers are in the line under the chart and in a table.
  import { untrack } from 'svelte';
  import { ApiError } from '../lib/api';
  import { RANGES, bucketInstant, bucketLabel, loadCounts, niceMax, type Counts, type Range } from '../lib/aggregate';
  import { t } from '../lib/i18n/index.svelte';
  import { kindLabel } from '../lib/kinds';
  import { Shown } from '../lib/messages';

  let {
    q,
    allow,
    onpause,
    onnarrow
  }: {
    /** The executed search, or null when there is none. */
    q: string | null;
    /** Whether a request may go out now (the shared budget). */
    allow: () => boolean;
    onpause: (ms: number) => void;
    /** Limits the search to one bucket (grammar-5 instants, both inclusive). */
    onnarrow: (since: string, until: string) => void;
  } = $props();

  let range = $state<Range>(RANGES[1] as Range);
  let counts = $state<Counts | null>(null);
  let shownFor = $state('');
  let loading = $state(false);
  let failure = $state<Shown | null>(null);
  let selected = $state<number | null>(null);
  let attempt = $state(0);

  // depends on the search, the range and "try again" only: the rest is read untracked, so an answer or
  // an error never asks again by itself
  $effect(() => {
    const text = q;
    const r = range;
    void attempt;
    if (!text) return;
    return untrack(() => request(text, r));
  });

  function request(text: string, r: Range): (() => void) | undefined {
    const key = `${r.id}\n${text}`;
    if (key === shownFor && counts) return;
    const ctl = new AbortController();
    failure = null;
    if (!allow()) {
      failure = new Shown('page_wait');
      return;
    }
    loading = true;
    loadCounts(text, r, ctl.signal)
      .then((c) => {
        counts = c;
        shownFor = key;
        selected = null;
      })
      .catch((e: unknown) => {
        if (ctl.signal.aborted) return;
        counts = null;
        shownFor = '';
        if (e instanceof ApiError) {
          if (e.status === 429) onpause(e.retryAfterMs ?? 10_000);
          failure = e.shown;
        } else failure = new Shown('page_counts_failed');
      })
      .finally(() => {
        if (!ctl.signal.aborted) loading = false;
      });
    return () => {
      ctl.abort();
      loading = false;
    };
  }

  const total = $derived(counts ? counts.times.reduce((s, [, n]) => s + n, 0) : 0);
  const top = $derived(counts ? niceMax(Math.max(0, ...counts.times.map(([, n]) => n))) : 1);
  const kindTop = $derived(counts ? Math.max(1, counts.otherKinds, ...counts.kinds.map(([, n]) => n)) : 1);
  const step = $derived(counts?.bucket === 'hour' ? 3600 : 86_400);
  // geometry in SVG units: each bucket is 10 wide with a 2-unit gap (the surface shows between bars)
  const W = 10;
  const H = 100;
  const pick = $derived(counts && selected !== null ? counts.times[selected] : undefined);

  function choose(i: number | null) {
    if (!counts || i === null) return void (selected = null);
    selected = Math.max(0, Math.min(counts.times.length - 1, i));
  }
  function fromPointer(e: PointerEvent, svg: HTMLElement) {
    if (!counts) return;
    const box = svg.getBoundingClientRect();
    choose(Math.floor(((e.clientX - box.left) / box.width) * counts.times.length));
  }
  function keys(e: KeyboardEvent) {
    if (!counts) return;
    const last = counts.times.length - 1;
    const at = selected ?? last + 1;
    // a page is a day of hours or a week of days
    const page = counts.bucket === 'hour' ? 24 : 7;
    const moves: Record<string, number> = {
      ArrowRight: (selected ?? -1) + 1,
      ArrowUp: (selected ?? -1) + 1,
      ArrowLeft: at - 1,
      ArrowDown: at - 1,
      PageUp: (selected ?? -1) + page,
      PageDown: at - page,
      Home: 0,
      End: last
    };
    if (e.key === 'Escape' && selected !== null) {
      e.preventDefault();
      e.stopPropagation();
      return choose(null);
    }
    const next = moves[e.key];
    if (next === undefined) return;
    e.preventDefault();
    choose(next);
  }
  function narrow() {
    if (!pick) return;
    const [start] = pick;
    const end = start + step - 1;
    onnarrow(bucketInstant(start), bucketInstant(end));
  }
</script>

<section class="counts" data-testid="counts" aria-label={t().counts.label}>
  <div class="row counts-head">
    <div class="segmented" role="group" aria-label={t().counts.period}>
      {#each RANGES as r (r.id)}
        <button
          type="button"
          aria-pressed={range.id === r.id}
          data-testid="counts-range-{r.id}"
          onclick={() => (range = r)}
        >
          {t().common.ranges[r.id]}
        </button>
      {/each}
    </div>
    <span class="state" role="status">
      {#if loading}{t().counts.loading}{:else if counts}{t().counts.total(total, counts.bucket)}{/if}
    </span>
  </div>
  {#if failure}
    <div class="counts-error" data-testid="counts-error" role="alert">
      <p>
        <strong>{failure.title}</strong>{#if failure.hint}<span> {failure.hint}</span>{/if}
      </p>
      {#if failure.retry !== 'none'}<button type="button" class="small" onclick={() => (attempt += 1)}>
          {t().common.retry}
        </button>{/if}
    </div>
  {:else if counts}
    <div class="chart">
      <div class="axis-y" aria-hidden="true"><span>{t().number(top)}</span><span>0</span></div>
      <div
        class="plot"
        role="slider"
        tabindex="0"
        aria-label={t().counts.chart}
        aria-valuemin={0}
        aria-valuemax={counts.times.length - 1}
        aria-valuenow={selected ?? undefined}
        aria-valuetext={pick
          ? t().counts.picked(bucketLabel(pick[0], counts.bucket), pick[1])
          : t().counts.fromTotal(bucketLabel(counts.since, counts.bucket), total)}
        data-testid="counts-chart"
        onpointermove={(e) => fromPointer(e, e.currentTarget)}
        onpointerdown={(e) => fromPointer(e, e.currentTarget)}
        onkeydown={keys}
      >
        <svg viewBox="0 0 {counts.times.length * W} {H}" preserveAspectRatio="none" aria-hidden="true">
          {#if selected !== null}<rect class="sel" x={selected * W} y="0" width={W} height={H} />{/if}
          <line class="grid" x1="0" x2={counts.times.length * W} y1={H / 2} y2={H / 2} />
          {#each counts.times as [start, n], i (start)}
            {@const h = n > 0 ? Math.max(1.5, (n / top) * H) : 0}
            <rect class="bar" class:on={selected === i} x={i * W + 1} y={H - h} width={W - 2} height={h} rx="1" />
          {/each}
          <line class="base" x1="0" x2={counts.times.length * W} y1={H} y2={H} />
        </svg>
      </div>
      <div class="axis-x" aria-hidden="true">
        <span>{bucketLabel(counts.since, counts.bucket)}</span>
        <span>{bucketLabel(counts.times.at(-1)?.[0] ?? counts.until, counts.bucket)}</span>
      </div>
    </div>
    <p class="counts-pick" data-testid="counts-pick">
      {#if pick}
        <span role="status">
          {t().counts.pickedLine(bucketLabel(pick[0], counts.bucket), pick[1], counts.bucket === 'hour')}
        </span>
        <button type="button" class="small ghost" data-testid="counts-narrow" onclick={narrow}>
          {t().counts.narrow[counts.bucket]}
        </button>
      {:else}<span class="state">{t().counts.pickHint}</span>{/if}
    </p>
    {#if counts.kinds.length}
      <h3 class="counts-sub">{t().counts.byKind}</h3>
      <ul class="kind-bars" data-testid="counts-kinds">
        {#each counts.kinds as [kind, n] (kind)}
          <li>
            <span class="kind-name">{kindLabel(kind)}</span>
            <svg class="kind-bar" viewBox="0 0 100 10" preserveAspectRatio="none" aria-hidden="true">
              <rect x="0" y="1" width={Math.max(0.5, (n / kindTop) * 100)} height="8" rx="1" />
            </svg>
            <span class="num">{t().number(n)}</span>
          </li>
        {/each}
        {#if counts.otherKinds > 0}
          <li>
            <span class="kind-name">{t().counts.otherKinds}</span>
            <svg class="kind-bar" viewBox="0 0 100 10" preserveAspectRatio="none" aria-hidden="true">
              <rect x="0" y="1" width={Math.max(0.5, (counts.otherKinds / kindTop) * 100)} height="8" rx="1" />
            </svg>
            <span class="num">{t().number(counts.otherKinds)}</span>
          </li>
        {/if}
      </ul>
    {/if}
    {#if counts.warnings.includes('following_unknown')}
      <p class="state">{t().counts.followingUnknown}</p>
    {/if}
    <p class="state">{t().counts.note}</p>
    <details data-testid="counts-table">
      <summary>{t().counts.table}</summary>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="table-wrap" tabindex="0" role="region" aria-label={t().counts.tableLabel}>
        <table>
          <thead>
            <tr><th scope="col">{t().counts.bucketHead}</th><th scope="col">{t().counts.countHead}</th></tr>
          </thead>
          <tbody>
            {#each counts.times as [start, n] (start)}
              <tr><td>{bucketLabel(start, counts.bucket)}</td><td class="num">{t().number(n)}</td></tr>
            {/each}
          </tbody>
        </table>
      </div>
    </details>
  {/if}
</section>
