<script lang="ts">
  // Named feeds (`/#feeds`, `/#feed=naddr1…`): find, look at, open, publish, edit and delete. A chunk of
  // its own, loaded when first opened. The list is no stream of everybody's new feeds: it shows the reader's
  // own, those opened on this device and those by followed people; others are found by words only. Every text
  // of a feed is shown as text, and nothing it names is loaded.
  import { onDestroy, onMount, untrack } from 'svelte';
  import { ApiError, parseQuery } from '../lib/api';
  import { hexToNpub, listToNaddr, naddrToFeed } from '../lib/bech32';
  import { resolveDates } from '../lib/dates';
  import { ANY } from '../lib/events';
  import {
    ask,
    deleteEvent,
    feedEvent,
    MAX_DESCRIPTION,
    MAX_TITLE,
    publicRelay,
    publish,
    readFeed,
    wordsSearch,
    written,
    type Asked,
    type Feed,
    type Wire
  } from '../lib/feeds';
  import { t } from '../lib/i18n/index.svelte';
  import { connect, sign, viewer } from '../lib/nip07';
  import { withoutMe } from '../lib/queryops';
  import { hashFor, type OpenedFeed, type Persist } from '../lib/storage';
  import { shortKey, type ProfileText } from '../lib/text';
  import Rich from './Rich.svelte';

  let {
    enabled,
    target,
    compose,
    oncomposed,
    current,
    url,
    persist,
    allow,
    onpause,
    onsearch,
    onback,
    who,
    want,
    listName,
    wantLists
  }: {
    /** The server has feeds; null while its limits are not known yet. */
    enabled: boolean | null;
    /** The feed to show (`naddr1…`), or null for the list. */
    target: string | null;
    /** Start with the form, filled with the current search. */
    compose: boolean;
    /** The form is open: the next visit starts with the list. */
    oncomposed: () => void;
    current: string;
    url: () => string;
    persist: Persist;
    /** Waits for the shared budget of one lookup; false when the server asked for a longer pause. */
    allow: () => Promise<boolean>;
    onpause: (ms: number) => void;
    onsearch: (q: string) => void;
    onback: () => void;
    who: (pubkey: string) => ProfileText | undefined;
    want: (pubkeys: string[]) => void;
    /** How a list of people is shown, and the lookup of what is shown. */
    listName: (address: string) => string;
    wantLists: (addresses: string[]) => void;
  } = $props();

  const POLL_MS = 3_000;
  const POLLS = 12;

  type List = Feed[] | 'loading' | { failure: 'limited' | 'refused' | 'unreachable' };
  let me = $state(viewer());
  let own = $state.raw<List | null>(null);
  let followed = $state.raw<List | null>(null);
  let found = $state.raw<List | null>(null);
  let opened = $state.raw<OpenedFeed[]>(untrack(() => persist).loadFeeds());
  /** Feeds seen on this page, by address: what was just published shows before the index has it. */
  let seen = $state.raw<Record<string, Feed>>({});
  /** Deleted here: hidden before the index has followed. */
  let gone = $state.raw<string[]>([]);
  let failure = $state.raw<'missing' | 'limited' | 'refused' | 'unreachable' | null>(null);
  let words = $state('');
  interface Form {
    edited: Feed | null;
    title: string;
    description: string;
    query: string;
  }
  const blank = (): Form => ({ edited: null, title: '', description: '', query: withoutMe(resolveDates(current)) });
  let form = $state<Form | null>(untrack(() => (compose ? blank() : null)));
  onMount(() => oncomposed());
  let busy = $state(false);
  // a function, so it follows a change of the language
  let say = $state.raw<{ text: () => string; bad: boolean } | null>(null);
  let closed = false;
  onDestroy(() => (closed = true));

  const ownRelay = publicRelay(document.querySelector<HTMLMetaElement>('meta[property="og:url"]')?.content);
  const wire: Wire = { url: () => url() };
  const shown = $derived(target && !gone.includes(target) ? seen[target] : undefined);
  const mine = $derived(shown !== undefined && shown.event.pubkey === me);

  const note = (text: () => string) => (say = { text, bad: false });
  const wrong = (text: () => string): void => void (say = { text, bad: true });
  const npubOf = (pubkey: string) => hexToNpub(pubkey) ?? pubkey;

  /** The newest version of each feed, by address. */
  function newest(feeds: Feed[]): Record<string, Feed> {
    const out: Record<string, Feed> = {};
    for (const f of feeds) if ((out[f.naddr]?.event.created_at ?? -1) <= f.event.created_at) out[f.naddr] = f;
    return out;
  }
  function learn(feeds: Feed[]) {
    seen = newest([...Object.values(seen), ...feeds]);
    want(feeds.map((f) => f.event.pubkey));
  }

  async function read(
    filter: Record<string, unknown>
  ): Promise<Feed[] | { failure: 'limited' | 'refused' | 'unreachable' }> {
    const got: Asked = (await allow()) ? await ask(wire, [filter]) : { failure: 'limited' };
    if ('failure' in got) {
      if (got.failure === 'limited' && !closed) onpause(10_000);
      return got;
    }
    const feeds = Object.values(newest(got.events.flatMap((e) => readFeed(e, ownRelay) ?? [])));
    learn(feeds);
    return feeds;
  }

  // a form belongs to the address it was opened at
  let at = untrack(() => target);
  $effect(() => {
    if (target !== at) form = null;
    at = target;
  });
  // the feed of the link
  $effect(() => {
    const naddr = target;
    window.scrollTo(0, 0);
    if (!enabled || naddr === null) return;
    return untrack(() => {
      let wanted = true;
      failure = null;
      if (seen[naddr] || gone.includes(naddr)) return;
      const address = naddrToFeed(naddr);
      if (!address) {
        failure = 'missing';
        return;
      }
      void read({ authors: [address.pubkey], '#d': [address.d], search: ANY, limit: 5 }).then((got) => {
        if (!wanted) return;
        if ('failure' in got) failure = got.failure;
        else if (!seen[naddr]) failure = 'missing';
      });
      return () => (wanted = false);
    });
  });
  // seen on this device: kept newest first, under the title it has now
  $effect(() => {
    const f = shown;
    if (!f) return;
    untrack(() => {
      opened = [{ naddr: f.naddr, title: f.title }, ...opened.filter((o) => o.naddr !== f.naddr)];
      persist.saveFeeds(opened);
    });
  });
  $effect(() => wantLists(shown?.lists ?? []));
  $effect(() => {
    if (enabled && me) untrack(() => void loadMine());
  });

  async function loadMine() {
    if (!me) return;
    own = followed = 'loading';
    own = await read({ authors: [me], search: ANY, limit: 100 });
    followed = await read({ search: `following:${npubOf(me)} -is:bot per_author:2`, limit: 30 });
  }
  let finds = 0;
  async function find(e: Event) {
    e.preventDefault();
    const q = wordsSearch(words);
    if (!q) return;
    const asked = (finds += 1);
    found = 'loading';
    const got = await read({ search: `${q} -is:bot per_author:2`, limit: 30 });
    if (asked === finds) found = got;
  }
  /** The reader's key, asked for once per visit. */
  async function signIn(): Promise<string | null> {
    const got = await connect();
    if ('failure' in got) {
      wrong(() => t().feeds.sign[got.failure]);
      return null;
    }
    me = got.pubkey;
    return got.pubkey;
  }

  async function open(f: Feed) {
    let reader = me;
    if (f.usesMe && !reader) reader = await signIn();
    // the page has to know the order before it asks: it cannot see it in `feed:`
    const parts = [`feed:${f.naddr}`, f.sort ? `sort:${f.sort}` : '', f.usesMe && reader ? `me:${npubOf(reader)}` : ''];
    onsearch(parts.filter(Boolean).join(' '));
  }
  async function copy(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      note(() => t().feeds.copied);
    } catch {
      wrong(() => t().feeds.copyFailed);
    }
  }
  function edit(f: Feed) {
    say = null;
    form = { edited: f, ...written(f.event), query: f.query ?? '' };
  }

  /** Signs and sends; true when the relay took it. Says what went wrong otherwise. */
  async function send(event: Parameters<typeof sign>[0], pubkey: string) {
    const signed = await sign(event, pubkey);
    if ('failure' in signed) {
      wrong(() => t().feeds.sign[signed.failure]);
      return null;
    }
    const answer = await publish(wire, signed.event);
    if (answer.ok) return signed.event;
    const { reason } = answer;
    wrong(() => (reason === null ? t().feeds.noAnswer : t().feeds.relayRefused(reason)));
    return null;
  }
  async function act(work: () => Promise<void>) {
    if (busy) return;
    busy = true;
    say = null;
    try {
      await work();
    } finally {
      busy = false;
    }
  }

  const submit = (e: Event) => {
    e.preventDefault();
    void act(async () => {
      if (!form) return;
      // read before anything is waited for: another address closes the form
      const { edited, query: typed } = form;
      const title = form.title.trim();
      const description = form.description.trim();
      if (!title) return wrong(() => t().feeds.needName);
      if (!(await allow())) return wrong(() => t().feeds.failed.limited);
      let query: string;
      try {
        // checked by the server first: a feed nobody can open is not published
        query = withoutMe((await parseQuery(withoutMe(resolveDates(typed)), new AbortController().signal)).canonical);
      } catch (error) {
        if (!(error instanceof ApiError)) throw error;
        if (error.status === 429) onpause(error.retryAfterMs ?? 10_000);
        return wrong(() => error.shown.title);
      }
      const pubkey = await signIn();
      if (!pubkey) return;
      if (edited && edited.event.pubkey !== pubkey) return wrong(() => t().feeds.otherKey);
      if (edited && query.includes(`a:31890:${pubkey}:${edited.d}`)) return wrong(() => t().feeds.self);
      const draft = { title, description, query };
      const sent = await send(feedEvent(draft, ownRelay, Math.floor(Date.now() / 1000), edited?.event), pubkey);
      const feed = sent && readFeed(sent, ownRelay);
      // the reader may have left while the extension asked
      if (!feed || closed) return;
      learn([feed]);
      form = null;
      note(() => t().feeds.published);
      location.hash = `#feed=${feed.naddr}`;
      void untilFound(feed.event.id);
    });
  };
  /** Waits until the index has the event, then says so. */
  async function untilFound(id: string) {
    const about = say;
    for (let i = 0; i < POLLS; i += 1) {
      await new Promise((r) => setTimeout(r, POLL_MS));
      if (closed || say !== about) return;
      const got = (await allow()) ? await ask(wire, [{ ids: [id], search: ANY, limit: 1 }]) : null;
      if (closed || say !== about) return;
      if (got && 'events' in got && got.events.some((e) => e.id === id)) {
        note(() => t().feeds.ready);
        return;
      }
    }
    note(() => t().feeds.late);
  }
  const remove = (f: Feed) =>
    void act(async () => {
      if (!confirm(t().feeds.removeAsk(f.title || t().feeds.untitled))) return;
      const pubkey = await signIn();
      if (!pubkey) return;
      if (f.event.pubkey !== pubkey) return wrong(() => t().feeds.otherKey);
      if (!(await send(deleteEvent(f, Math.floor(Date.now() / 1000)), pubkey))) return;
      gone = [...gone, f.naddr];
      opened = opened.filter((o) => o.naddr !== f.naddr);
      persist.saveFeeds(opened);
      if (closed) return;
      note(() => t().feeds.removed);
      location.hash = '#feeds';
    });

  /** As they are now: published, edited and deleted here counts before the index has followed. */
  const now = (list: Feed[]) => list.map((f) => seen[f.naddr] ?? f).filter((f) => !gone.includes(f.naddr));
  const ownNow = $derived(
    Array.isArray(own)
      ? Object.values(newest([...own, ...Object.values(seen).filter((f) => f.event.pubkey === me)]))
      : own
  );
</script>

{#snippet author(pubkey: string)}
  {@const name = who(pubkey)?.name}
  <span class="by">
    {t().feeds.by}
    {#if name}{name}{/if} <span class="handle">{shortKey(npubOf(pubkey))}</span>
  </span>
{/snippet}
{#snippet section(title: string, list: List | null, testid: string)}
  {#if list !== null}
    <section data-testid={testid} aria-busy={list === 'loading'}>
      <h3>{title}</h3>
      {#if list === 'loading'}<p class="state">{t().common.loading}</p>
      {:else if 'failure' in list}<p class="state" role="alert">{t().feeds.failed[list.failure]}</p>
      {:else}
        <ul class="plain">
          {#each now(list) as f (f.naddr)}
            <li class="feed" data-testid="feed-item">
              <a href="#feed={f.naddr}">{f.title || t().feeds.untitled}</a>
              {@render author(f.event.pubkey)}
              {#if f.description}<p class="state">{f.description}</p>{/if}
            </li>
          {:else}<li class="state">{t().feeds.none}</li>{/each}
        </ul>
      {/if}
    </section>
  {/if}
{/snippet}

<section class="feeds" data-testid="feeds">
  <p class="row">
    <button type="button" class="link" onclick={onback}>{t().api.back}</button>
    {#if target}<a href="#feeds">{t().feeds.list}</a>{/if}
  </p>
  <p class={say?.bad ? 'errtext' : 'state'} role={say?.bad ? 'alert' : 'status'} data-testid="feeds-message">
    {say?.text() ?? ''}
  </p>
  {#if enabled === false}
    <p class="banner warn" data-testid="feeds-off">{t().feeds.off}</p>
  {:else if enabled === null}
    <p class="state">{t().common.loading}</p>
  {:else if form}
    <h2>{form.edited ? t().feeds.editTitle : t().feeds.create}</h2>
    <form class="form" onsubmit={submit} data-testid="feed-form">
      <label class="field">
        {t().feeds.name}
        <input
          type="text"
          bind:value={form.title}
          maxlength={Math.max(MAX_TITLE, form.edited ? written(form.edited.event).title.length : 0)}
          required
          data-testid="feed-name"
        />
      </label>
      <label class="field">
        {t().feeds.description}
        <!-- lines are kept, and a longer text written elsewhere stays whole -->
        <textarea
          rows="3"
          bind:value={form.description}
          maxlength={Math.max(MAX_DESCRIPTION, form.edited ? written(form.edited.event).description.length : 0)}
          data-testid="feed-description"></textarea>
      </label>
      <label class="field">
        {t().feeds.query}
        <input
          type="text"
          bind:value={form.query}
          maxlength="1024"
          required
          spellcheck="false"
          autocomplete="off"
          data-testid="feed-query"
        />
      </label>
      <p class="state"><Rich text={t().feeds.dates} /></p>
      <p class="state">{t().feeds.public} {t().feeds.connectNote}</p>
      <div class="row">
        <button type="submit" class="primary" disabled={busy} data-testid="feed-publish">
          {busy ? t().feeds.publishing : t().feeds.publish}
        </button>
        <button type="button" disabled={busy} onclick={() => (form = null)}>{t().feeds.cancel}</button>
      </div>
    </form>
  {:else if target}
    {#if shown}
      <article data-testid="feed">
        <h2 data-testid="feed-title">{shown.title || t().feeds.untitled}</h2>
        {@render author(shown.event.pubkey)}
        {#if shown.description}<p class="description" data-testid="feed-text">{shown.description}</p>{/if}
        <h3>{shown.query === null ? t().feeds.definition : t().feeds.query}</h3>
        <pre data-testid="feed-definition">{shown.definition}</pre>
        {#if shown.lists.length > 0}
          <h3>{t().feeds.lists}</h3>
          <ul class="plain" data-testid="feed-lists">
            {#each shown.lists as address (address)}
              {@const naddr = listToNaddr(address)}
              <li>
                {#if naddr}<a href={hashFor(`in:${naddr}`)}><bdi>{listName(address)}</bdi></a>{/if}
              </li>
            {/each}
          </ul>
        {/if}
        {#if shown.usesMe}<p class="state"><Rich text={t().feeds.usesMe} /></p>{/if}
        <p class="state">{t().feeds.unchecked}</p>
        <div class="row">
          <button type="button" class="primary" data-testid="feed-open" onclick={() => void open(shown)}>
            {t().feeds.open}
          </button>
          <button type="button" data-testid="feed-copy" onclick={() => void copy(`feed:${shown.naddr}`)}>
            <Rich text={t().feeds.copyFeed} />
          </button>
          <button
            type="button"
            data-testid="feed-link"
            onclick={() => void copy(`${location.origin}/#feed=${shown.naddr}`)}
          >
            {t().feeds.copyLink}
          </button>
          {#if mine}
            {#if shown.query !== null}<button type="button" data-testid="feed-edit" onclick={() => edit(shown)}>
                {t().feeds.edit}
              </button>{/if}
            <button type="button" disabled={busy} data-testid="feed-delete" onclick={() => remove(shown)}>
              {t().feeds.remove}
            </button>
          {/if}
        </div>
        {#if mine && shown.query === null}<p class="state">{t().feeds.notEditable}</p>{/if}
      </article>
    {:else if gone.includes(target) || failure === 'missing'}
      <p class="state" role="alert" data-testid="feed-missing">{t().feeds.notFound}</p>
    {:else if failure}
      <p class="state" role="alert">{t().feeds.failed[failure]}</p>
    {:else}<p class="state">{t().common.loading}</p>{/if}
  {:else}
    <h2>{t().feeds.title}</h2>
    <p><Rich text={t().feeds.lead} /></p>
    <div class="row">
      <button
        type="button"
        class="primary"
        data-testid="feed-new"
        onclick={() => {
          say = null;
          form = blank();
        }}
      >
        {t().feeds.create}
      </button>
      {#if !me}<button type="button" data-testid="feeds-connect" onclick={() => void signIn()}>
          {t().feeds.connect}
        </button>{/if}
    </div>
    <p class="state">{t().feeds.connectNote}</p>
    <form class="row grow" onsubmit={find}>
      <input
        type="search"
        bind:value={words}
        maxlength="100"
        aria-label={t().feeds.findLabel}
        placeholder={t().feeds.findLabel}
        data-testid="feeds-words"
      />
      <button type="submit" data-testid="feeds-find">{t().feeds.find}</button>
    </form>
    {@render section(t().feeds.found, found, 'feeds-found')}
    {@render section(t().feeds.own, ownNow, 'feeds-own')}
    <section data-testid="feeds-opened">
      <h3>{t().feeds.opened}</h3>
      <ul class="plain">
        {#each opened as o (o.naddr)}
          <li class="feed"><a href="#feed={o.naddr}">{o.title || t().feeds.untitled}</a></li>
        {:else}<li class="state">{t().feeds.none}</li>{/each}
      </ul>
      {#if opened.length > 0}<button type="button" class="small ghost" onclick={() => persist.saveFeeds((opened = []))}>
          {t().feeds.forget}
        </button>{/if}
    </section>
    {@render section(t().feeds.followed, followed, 'feeds-followed')}
  {/if}
</section>

<style>
  .feeds {
    overflow-wrap: anywhere;
  }
  .form {
    display: grid;
    gap: 0.75rem;
  }
  .form input,
  .form textarea {
    width: 100%;
  }
  .feed {
    padding: 0.5rem 0;
    border-bottom: 1px solid var(--line);
  }
  .feed p {
    margin: 0.25rem 0 0;
  }
  .by {
    font-size: 13px;
    color: var(--muted);
  }
  .description {
    white-space: pre-line;
  }
  h3 {
    font-size: 1rem;
    margin: 1rem 0 0.25rem;
  }
</style>
