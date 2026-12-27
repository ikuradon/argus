<script lang="ts">
  import { onMount } from 'svelte';
  import Chips from './components/Chips.svelte';
  import type { Item } from './components/Context.svelte';
  import Detail from './components/Detail.svelte';
  import Keys from './components/Keys.svelte';
  import Results from './components/Results.svelte';
  import Icon from './components/Icon.svelte';
  import Logo from './components/Logo.svelte';
  import Rich from './components/Rich.svelte';
  import Saved from './components/Saved.svelte';
  import { ApiError, parseQuery } from './lib/api';
  import {
    addressToNaddr,
    feedToNaddr,
    hexToNevent,
    hexToNpub,
    listToNaddr,
    naddrToFeed,
    pastedList
  } from './lib/bech32';
  import { accept, complete, typedValues, type Completion } from './lib/complete';
  import { clientLink, positiveTerms } from './lib/content';
  import { refsOf } from './lib/context';
  import { Events } from './lib/events';
  import { threadSearch, threadSupported } from './lib/thread';
  import { shortKey } from './lib/text';
  import { asWritten, unknownNote, withSuggestion, zeroHelp } from './lib/zerohelp';
  import { Controller } from './lib/controller.svelte';
  import { toCsv, toJson } from './lib/csv';
  import type { FormModel } from './lib/form';
  import { lang, LANGS, langName, setLang, t } from './lib/i18n/index.svelte';
  import type { Lists } from './lib/lists';
  import { connect } from './lib/nip07';
  import { Profiles } from './lib/profiles';
  import { addTerm, chipsOf, feedsOf, listsOf, quoteV1Live, sortOf, withoutMe, withSort } from './lib/queryops';
  import { serialize } from './lib/serialize';
  import {
    browserStore,
    DEFAULT_PREFS,
    hashFor,
    Persist,
    readHash,
    type Prefs,
    type Saved as SavedItem
  } from './lib/storage';
  import type { Expr, Hit, Nostr } from './lib/types';
  const wsUrl = () => `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/`;

  const c = new Controller();
  const persist = new Persist(browserStore());
  // Author names: one kind 0 REQ per batch of new authors over the page's own WebSocket.
  let profileVersion = $state(0);
  const profiles = new Profiles({
    url: wsUrl,
    // the upgrade and the REQ are each charged by the server: two tokens per lookup
    allow: () => prefs.names && c.gate.take('background') && c.gate.take('background'),
    onrated: (ms) => c.gate.pause(ms),
    onchange: () => queueMicrotask(() => (profileVersion += 1))
  });
  /** The budget of one lookup the reader waits for (two tokens, as above): short waits are waited out. */
  async function lookup(): Promise<boolean> {
    for (let taken = 0; taken < 2;) {
      const wait = c.gate.delay('user');
      if (wait > 5_000) return false;
      if (wait > 0) await new Promise((r) => setTimeout(r, wait));
      else if (c.gate.take('user')) taken += 1;
    }
    return true;
  }
  const who = (pubkey: string) => {
    void profileVersion; // re-read when names arrive
    return prefs.names ? profiles.get(pubkey) : undefined;
  };
  $effect(() => {
    if (!prefs.names) return;
    const events = c.hits.map((h) => h.event);
    let learned = false;
    for (const e of events) learned = profiles.learn(e) || learned;
    // bumped outside this effect's tracking, so the effect never reads what it writes
    if (learned) queueMicrotask(() => (profileVersion += 1));
    profiles.want(events.map((e) => e.pubkey));
  });
  // The names of the lists of people in the expression (`in:`), one REQ each, by address. The code
  // for them is loaded with the first list.
  let listVersion = $state(0);
  let lists: Lists | undefined;
  let loading: Promise<Lists> | undefined;
  const loadLists = async () => {
    const { ask, Lists } = await import('./lib/feeds');
    return (lists = new Lists({
      read: async (filters, kinds) => {
        if (!(await lookup())) return { failure: 'limited' };
        const got = await ask({ url: wsUrl }, filters, kinds);
        if ('failure' in got && got.failure === 'limited') c.gate.pause(10_000);
        return got;
      },
      onchange: () => (listVersion += 1)
    }));
  };
  const listName = (address: string): string => {
    void listVersion; // re-read when names arrive
    const known = prefs.names ? lists?.get(address) : undefined;
    return known?.title ? t().chips.people(known.title, known.people) : shortKey(listToNaddr(address) ?? address);
  };
  const wantLists = (addresses: string[]) => {
    if (!prefs.names || !c.limitation?.lists || (addresses.length === 0 && !loading)) return;
    void (loading ??= loadLists()).then((l) => l.want(addresses)).catch(() => (loading = undefined));
  };
  $effect(() => {
    if (view === 'search') wantLists(listsOf(c.parse.error ? null : c.parse.ast));
  });
  // What results answer or quote: one REQ by id per batch, like the names (two tokens per lookup).
  let contextVersion = $state(0);
  const events = new Events({
    url: wsUrl,
    allow: () => prefs.context && c.gate.take('background') && c.gate.take('background'),
    onrated: (ms) => c.gate.pause(ms),
    onchange: () => queueMicrotask(() => (contextVersion += 1))
  });
  $effect(() => {
    if (!prefs.context) return;
    const ids: string[] = [];
    for (const h of c.hits) {
      events.learn(h.event);
      const r = refsOf(h.event);
      if (r.reply) ids.push(r.reply);
      ids.push(...r.quotes);
    }
    events.want(ids);
  });
  // the authors of the posts shown first get their names too
  $effect(() => {
    void contextVersion;
    if (!prefs.names || !prefs.context) return;
    const authors: string[] = [];
    for (const h of c.hits) {
      const r = refsOf(h.event);
      for (const id of [r.reply, ...r.quotes]) {
        const got = id ? events.get(id) : undefined;
        if (got?.state === 'found') authors.push(got.event.pubkey);
      }
    }
    profiles.want(authors);
  });
  function contextOf(e: Nostr): Item[] {
    void contextVersion; // re-read when posts arrive
    if (!prefs.context) return [];
    const r = refsOf(e);
    return [
      ...(r.reply ? [{ relation: 'reply' as const, id: r.reply, looked: events.get(r.reply) }] : []),
      ...r.quotes.map((id) => ({ relation: 'quote' as const, id, looked: events.get(id) }))
    ];
  }
  // relative times are refreshed once a minute
  let now = $state(Date.now());
  $effect(() => {
    const timer = setInterval(() => (now = Date.now()), 60_000);
    return () => clearInterval(timer);
  });
  const terms = $derived([
    ...positiveTerms(c.parse.error ? null : c.parse.ast),
    ...c.parse.synonyms.flatMap((s) => s.words)
  ]);
  const sort = $derived(sortOf(c.parse.error ? null : c.parse.ast));
  const conditionCount = $derived(c.parse.error ? 0 : chipsOf(c.parse.ast).length);
  let prefs = $state<Prefs>({ ...DEFAULT_PREFS });
  let saved = $state<SavedItem[]>([]);
  let showAdvanced = $state(false);
  let showSaved = $state(false);
  let showHelp = $state(false);
  let showKeys = $state(false);
  // `/#api`: the public API page instead of the results; `/#feeds` and `/#feed=naddr1…`: named feeds
  let view = $state<'search' | 'api' | 'feeds'>('search');
  let feed = $state<string | null>(null);
  // "publish this search as a feed" opens the page with its form; each time a fresh one
  let compose = $state({ n: 0, form: false });
  // ---- completion of operators in the box ----
  let comp = $state<Completion | null>(null);
  let active = $state(-1);
  // values the reader typed this tab (never stored) and in saved searches: from:, t:, site: …
  let typedTexts = $state<string[]>([]);
  const typed = $derived(typedValues([...typedTexts, ...saved.map((x) => x.q)]));
  function suggest() {
    if (!inputEl || c.composing || document.activeElement !== inputEl) {
      comp = null;
      return;
    }
    const caret = inputEl.selectionStart ?? c.input.length;
    comp =
      inputEl.selectionEnd === caret
        ? complete(
            c.input,
            caret,
            typed,
            new Date(),
            c.limitation?.reaction_counts ?? false,
            c.limitation?.feeds ?? false,
            c.limitation?.lists ?? false
          )
        : null;
    active = -1;
  }
  function choose(i: number) {
    const item = comp?.items[i];
    if (!comp || !item) return;
    const next = accept(c.input, comp, item);
    c.setInput(next.text);
    inputEl.value = next.text;
    inputEl.setSelectionRange(next.caret, next.caret);
    inputEl.focus();
    suggest();
  }
  function compKey(e: KeyboardEvent): boolean {
    if (!comp || e.isComposing) return false;
    const n = comp.items.length;
    if (e.key === 'ArrowDown') active = (active + 1) % n;
    else if (e.key === 'ArrowUp') active = active <= 0 ? n - 1 : active - 1;
    else if ((e.key === 'Enter' || e.key === 'Tab') && active >= 0) choose(active);
    else if (e.key === 'Escape') comp = null;
    else return false;
    e.preventDefault();
    return true;
  }
  const help = $derived(
    c.status === 'ready' && c.hits.length === 0 && !c.parse.error && c.parsedAt === c.inputVersion
      ? zeroHelp(c.parse.ast, c.input, c.parse.unknown)
      : null
  );
  function runQuery(text: string) {
    view = 'search';
    c.setInput(text);
    say = null;
    void c.search();
  }
  // the count graph: closed by default, asked only when opened (POST /api/aggregate)
  let showCounts = $state(false);
  let showTopics = $state(false);
  let detail = $state<Nostr | null>(null);
  // `thread:` arrives with a later server: asked once per tab (by parsing a probe), the fallback until then
  let threadOk = $state<boolean | null>(null);
  $effect(() => {
    if (!detail || threadOk !== null || !c.gate.take('background')) return;
    const probe = new AbortController();
    // a failure decides nothing: the next sheet opened asks again
    void threadSupported(
      (q) => parseQuery(q, probe.signal),
      (e) => {
        if (e instanceof ApiError && e.status === 429) c.gate.pause(e.retryAfterMs ?? 10_000);
      }
    ).then((ok) => {
      if (ok !== null) threadOk = ok;
    });
  });
  const thread = $derived(detail ? threadSearch(detail, threadOk === true) : null);
  let pending = $state<SavedItem | null>(null);
  // what the page says after an action: kept as a function, so it follows a change of the language
  let say = $state.raw<(() => string) | null>(null);
  const message = $derived(say?.() ?? '');
  let inputEl: HTMLInputElement;
  let helpDialog = $state<HTMLDialogElement>();
  let confirmDialog = $state<HTMLDialogElement>();
  let hiddenTimer: ReturnType<typeof setTimeout> | null = null;

  $effect(() => {
    if (showHelp) helpDialog?.showModal();
  });
  $effect(() => {
    if (pending) confirmDialog?.showModal();
  });
  $effect(() => {
    c.limit = prefs.limit;
  });
  $effect(() => {
    c.keepLive = prefs.live;
  });
  // timeline: at the top, new posts go straight into the list; scrolled down, they wait behind a button
  $effect(() => {
    const onScroll = () => c.setAtTop(window.scrollY < 64);
    window.addEventListener('scroll', onScroll, { passive: true });
    return () => window.removeEventListener('scroll', onScroll);
  });
  function showFresh() {
    c.showFresh();
    window.scrollTo({ top: 0 });
  }
  async function setLive(on: boolean) {
    prefs.live = on;
    savePrefs();
    await c.setLive(on);
  }

  onMount(() => {
    prefs = persist.loadPrefs();
    const loaded = persist.loadSaved();
    saved = loaded.items;
    if (loaded.dropped) say = () => t().app.savedDropped(loaded.dropped);
    // A card link (`/?q=`, the share button and link previews) becomes the # form at once: the address
    // bar keeps the expression out of later requests.
    const card = new URLSearchParams(location.search).get('q');
    if (card !== null) history.replaceState(history.state, '', `${location.pathname}${hashFor(card)}`);
    // A shared link runs its search once the server's limits are known (the hash never reaches the server).
    const ready = c.init();
    const runShared = () => {
      // nothing the user did meanwhile (typing, a search, a saved search) is overwritten or run
      const input = c.inputVersion;
      const version = c.currentVersion;
      void ready.then(() => {
        if (c.inputVersion === input && c.currentVersion === version) void c.search();
      });
    };
    if (fromHash()) runShared();
    const onHash = () => {
      // a link pasted into this tab's address bar; our own replaceState never fires hashchange
      if (fromHash(true)) runShared();
    };
    window.addEventListener('hashchange', onHash);
    const onVisibility = () => {
      if (document.hidden) {
        if (prefs.hiddenPause) hiddenTimer = setTimeout(() => c.pauseLive(), 60_000);
      } else {
        if (hiddenTimer) clearTimeout(hiddenTimer);
        hiddenTimer = null;
        c.resumeLive();
      }
    };
    document.addEventListener('visibilitychange', onVisibility);
    const onHide = () => {
      c.dispose();
      profiles.dispose();
      events.dispose();
    };
    window.addEventListener('pagehide', onHide);
    return () => {
      window.removeEventListener('hashchange', onHash);
      document.removeEventListener('visibilitychange', onVisibility);
      window.removeEventListener('pagehide', onHide);
      c.dispose();
      profiles.dispose();
      events.dispose();
    };
  });

  /** The display language: changed at once, remembered on this device, never part of a search or its link. */
  async function changeLang(code: string) {
    // what is shown is kept: a later switch may have overtaken this one
    if (await setLang(code)) persist.saveLang(lang());
    else say = () => t().app.langFailed;
  }
  function savePrefs() {
    persist.savePrefs($state.snapshot(prefs));
  }
  function updateSaved(items: SavedItem[]) {
    saved = items;
    if (!persist.saveSaved(items)) say = () => t().app.saveFailed;
  }

  async function submit(e: Event) {
    e.preventDefault();
    say = null;
    comp = null;
    view = 'search';
    const q = c.input.trim();
    if (q && !typedTexts.includes(q)) typedTexts = [q, ...typedTexts].slice(0, 50);
    await c.search();
  }

  // The form is a snapshot of the parse that answered the text in the box at the time it opened.
  let advanced = $state<ReturnType<typeof c.openForm> | null>(null);
  async function openAdvanced() {
    showAdvanced = false;
    await c.ensureParsed();
    advanced = c.openForm();
    showAdvanced = true;
  }
  function applyAdvanced(form: FormModel, token: { at: number; ast: Expr | null }, run: boolean): boolean {
    const ok = c.applyForm(form, token);
    if (ok) showAdvanced = false;
    if (ok && run && c.input) {
      say = null;
      void c.search();
    }
    return ok;
  }
  async function setSort(value: 'newest' | 'relevance') {
    await c.ensureParsed();
    // the box may have changed while the parse was waiting: never overwrite newer text
    if (c.parse.error || c.parsedAt !== c.inputVersion) return;
    // a lone sort: is not a search (no positive term): leave an empty box alone
    if (!withSort(c.parse.ast, 'newest')) return;
    const next = withSort(c.parse.ast, value);
    c.setInput(next ? serialize(next) : '');
    if (c.executedQuery && next) await c.search();
    else void c.parseNow('user');
  }
  function fromChips(text: string) {
    c.setInput(text);
    void c.parseNow('user');
  }
  async function filterBy(fragment: string) {
    await c.ensureParsed();
    const next = addTerm(c.parse.ast, fragment);
    c.setInput(serialize(next));
    void c.parseNow('user');
    detail = null;
    // the closing dialog gives focus back to its opener; take it after that
    setTimeout(() => inputEl?.focus(), 0);
  }

  function useSaved(s: SavedItem) {
    if (s.g < 2) {
      pending = s;
      return;
    }
    c.setInput(s.q);
    say = () => t().app.savedInBox;
  }
  function resolvePending(mode: 'word' | 'live' | 'cancel') {
    const s = pending;
    pending = null;
    confirmDialog?.close();
    if (!s || mode === 'cancel') return;
    // v1 treated `live:true` as a plain word; later grammars read it as the (now ignored) live modifier.
    const text = mode === 'word' ? quoteV1Live(s.q) : s.q;
    c.setInput(text);
    say = () => (mode === 'word' ? t().app.v1Quoted : t().app.v1Kept);
  }

  /** Puts the expression of a `#q=` link into the box; true when there is one to run. */
  function fromHash(pasted = false): boolean {
    const address = location.hash.startsWith('#feed=') ? naddrToFeed(location.hash.slice(6)) : undefined;
    // without the relay hints other apps add, so it is the address the page knows the feed by
    const linked = address === undefined ? null : (address && feedToNaddr(address.pubkey, address.d)) || '';
    view = location.hash === '#api' ? 'api' : linked !== null || location.hash === '#feeds' ? 'feeds' : 'search';
    feed = linked;
    if (view === 'feeds') {
      if (linked !== '') return false;
      say = () => t().app.badLink;
      feed = null;
    }
    if (view !== 'search') return false;
    const q = readHash(location.hash);
    if (q !== null) {
      // back to the search this visit ran: with the reader's key, which is never in the address
      const ran = c.executedQuery;
      c.setInput(ran && q === withoutMe(ran) ? ran : q);
      if (pasted) say = null;
      return q.trim() !== '';
    }
    if (location.hash.startsWith('#q=')) say = () => t().app.badLink;
    return false;
  }

  // Every search that runs writes its expression into the hash, so the address bar is always the share link.
  $effect(() => {
    void c.executions; // every execution, also of the same text: a link pasted or a fragment followed meanwhile is replaced
    const q = c.executedQuery;
    if (!q || view !== 'search') return;
    const hash = linkTo(q);
    if (location.hash !== hash) history.replaceState(history.state, '', hash);
  });

  /** The search of `me_required` with the key of the reader's extension. */
  async function addMe() {
    const got = await connect();
    const npub = 'pubkey' in got ? hexToNpub(got.pubkey) : null;
    if (!npub) {
      say = () => t().app.noMe;
      return;
    }
    await c.ensureParsed();
    if (c.parse.ast) runQuery(serialize(addTerm(c.parse.ast, `me:${npub}`)));
  }

  /** A link says what is searched, never who searched: without `me:`. */
  const linkTo = (q: string) => hashFor(withoutMe(q));
  async function share() {
    const q = withoutMe(c.executedQuery || c.input);
    if (!q) return;
    // the card form: link previews show the expression as their title (never any post)
    const url = `${location.origin}/?q=${encodeURIComponent(q)}`;
    try {
      await navigator.clipboard.writeText(url);
      say = () => t().app.shareCopied;
    } catch {
      history.replaceState(history.state, '', hashFor(q));
      say = () => t().app.shareInBar;
    }
  }

  async function exportAs(kind: 'json' | 'csv', all: boolean) {
    let note = () => '';
    // the export owns the hits of the search version it started in
    let hits: Hit[] = [...c.hits];
    if (all) {
      const loaded = await c.loadAll();
      if (loaded.stale) {
        say = () => t().app.exportStopped;
        return;
      }
      hits = loaded.hits;
      if (!loaded.complete) note = () => t().app.exportPartial(loaded.loaded);
    }
    const r = kind === 'json' ? toJson(hits) : toCsv(hits, prefs.bom);
    if (r.truncated) note = () => t().app.exportTruncated(r.included);
    const blob = new Blob([r.text], { type: kind === 'json' ? 'application/json' : 'text/csv;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `argus-results.${kind}`;
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
    say = () => t().app.exported(r.included) + note();
  }

  function onKey(e: KeyboardEvent) {
    if (!prefs.shortcuts || e.ctrlKey || e.metaKey || e.altKey) return;
    if (document.querySelector('dialog[open]')) return;
    if ((e.target as HTMLElement).closest('input, textarea, select, [contenteditable]')) return;
    if (e.key === '/') {
      e.preventDefault();
      inputEl.focus();
    } else if (e.key === '?') showKeys = true;
    else if (e.key === 'o') {
      const id = (document.activeElement as HTMLElement | null)?.closest<HTMLElement>('[data-testid=result-item]')
        ?.dataset.id;
      const hit = id ? c.hits.find((h) => h.event.id === id) : undefined;
      const nevent = hit ? hexToNevent(hit.event.id, hit.event.pubkey) : null;
      if (nevent) window.open(clientLink(nevent), '_blank', 'noopener,noreferrer');
    } else if (e.key === 'l' && c.liveAllowed) void setLive(!c.keepLive);
    else if (e.key === 'j' || e.key === 'k') {
      const items = Array.from(document.querySelectorAll<HTMLElement>('[data-testid=result-item]'));
      const at = items.indexOf(document.activeElement as HTMLElement);
      const next = items[at < 0 ? 0 : Math.min(items.length - 1, Math.max(0, at + (e.key === 'j' ? 1 : -1)))];
      next?.focus();
      next?.scrollIntoView({ block: 'nearest' });
    }
  }
  function backToSearch() {
    view = 'search';
    const q = c.executedQuery;
    history.replaceState(history.state, '', q ? linkTo(q) : location.pathname);
  }

  const liveHint = $derived(
    !c.limitation
      ? ''
      : !c.liveAllowed
        ? t().app.liveOff
        : c.executedQuery && !c.timeline
          ? t().app.liveNotRelevance
          : ''
  );
  // ---- countdown of a server-requested pause (display only; sending is decided by RateGate) ----
  let nowMs = $state(Date.now());
  let startedLeft = $state(0);
  $effect(() => {
    const until = c.pauseUntil;
    if (until <= Date.now()) return;
    const started = Date.now(); // local: reading nowMs here would re-run this effect every second
    nowMs = started;
    startedLeft = Math.ceil((until - started) / 1000);
    const timer = setInterval(() => {
      nowMs = Date.now();
      if (nowMs >= until) clearInterval(timer);
    }, 1000);
    return () => clearInterval(timer);
  });
  const left = $derived(Math.max(0, Math.ceil((c.pauseUntil - nowMs) / 1000)));
  const phase = $derived(c.pauseUntil === 0 ? 'none' : left === 0 ? 'done' : left <= 10 ? 'soon' : 'wait');
  const announcement = $derived(
    phase === 'wait'
      ? t().app.pauseStarted(startedLeft)
      : phase === 'soon'
        ? t().app.pauseSoon
        : phase === 'done'
          ? t().app.pauseDone
          : ''
  );
  const countText = $derived(
    c.status === 'ready'
      ? t().app.countShown(c.hits.length, c.hasMore)
      : c.status === 'loading'
        ? t().app.countSearching
        : ''
  );
</script>

{#snippet langSelect(testid: string)}
  <select
    data-testid={testid}
    aria-label={t().common.language}
    value={lang()}
    onchange={(e) => {
      const select = e.currentTarget;
      // back to the language in use when the other could not be loaded
      void changeLang(select.value).then(() => (select.value = lang()));
    }}
  >
    {#each LANGS as code (code)}<option value={code} lang={code}>{langName(code)}</option>{/each}
  </select>
{/snippet}
{#snippet langSwitch()}
  <span class="lang-switch" title={t().common.language}>
    <Icon name="globe" /><span aria-hidden="true">{lang().toUpperCase()}</span>
    {@render langSelect('lang-switch')}
  </span>
{/snippet}

<svelte:window onkeydown={onKey} />
<a
  class="skip"
  href="#main"
  onclick={(e) => {
    // the address bar is the share link: move focus without replacing the fragment
    e.preventDefault();
    document.getElementById('main')?.focus();
  }}
>
  {t().app.skip}
</a>

<header class="top">
  <div class="wrap">
    <div class="bar">
      <a
        class="brand"
        href="/"
        onclick={(e) => {
          e.preventDefault();
          inputEl.focus();
        }}
      >
        <Logo /><span class="brand-text">Argus</span>
      </a>
      <form class="searchbox" role="search" onsubmit={submit}>
        <Icon name="search" />
        <input
          bind:this={inputEl}
          type="search"
          role="combobox"
          aria-autocomplete="list"
          aria-expanded={comp !== null}
          aria-controls={comp ? 'op-suggest' : undefined}
          aria-activedescendant={comp && active >= 0 ? `op-suggest-${active}` : undefined}
          data-testid="search-input"
          aria-label={t().app.boxLabel}
          placeholder={t().app.placeholder}
          autocomplete="off"
          spellcheck="false"
          maxlength="1024"
          enterkeyhint="search"
          value={c.input}
          oninput={(e) => {
            // the address of a list alone, as other apps copy it, is a search for its members
            const list = c.limitation?.lists && !c.composing ? pastedList(e.currentTarget.value) : null;
            if (list) e.currentTarget.value = list;
            c.setInput(e.currentTarget.value);
            suggest();
          }}
          oncompositionstart={() => {
            c.composing = true;
            comp = null;
          }}
          oncompositionend={(e) => {
            c.composing = false;
            c.setInput(e.currentTarget.value);
            suggest();
          }}
          onkeydown={(e) => {
            if (e.key === 'Enter' && (e.isComposing || e.keyCode === 229)) {
              e.preventDefault();
              return;
            }
            if (compKey(e)) return;
            // Esc leaves the box (the keys work again) instead of clearing it
            if (e.key === 'Escape') {
              e.preventDefault();
              inputEl.blur();
            }
          }}
          onkeyup={(e) => {
            if (e.key === 'ArrowLeft' || e.key === 'ArrowRight' || e.key === 'Home' || e.key === 'End') suggest();
          }}
          onclick={suggest}
          onblur={() => (comp = null)}
        />
        {#if comp}
          <ul class="suggest" id="op-suggest" role="listbox" aria-label={t().app.suggestions} data-testid="suggest">
            {#each comp.items as item, i (item.insert)}
              <li
                id="op-suggest-{i}"
                role="option"
                aria-selected={i === active}
                class:active={i === active}
                onmousedown={(e) => {
                  // keep the focus in the box
                  e.preventDefault();
                  choose(i);
                }}
              >
                <code>{item.label}</code><span class="hint">{item.hint}</span>
              </li>
            {/each}
          </ul>
        {/if}
        <button
          type="button"
          class="adv"
          data-testid="advanced-button"
          onclick={() => void openAdvanced()}
          title={t().common.advanced}
        >
          <Icon name="sliders" /><span class="sr">{t().common.advanced}</span>
          {#if conditionCount > 0}<span class="badge" aria-hidden="true">{conditionCount}</span>{/if}
        </button>
        <button type="submit" class="primary" data-testid="search-button" aria-busy={c.status === 'loading'}>
          {t().common.search}
        </button>
      </form>
      <div class="actions">
        <button
          type="button"
          class="ghost icon-btn"
          data-testid="saved-button"
          onclick={() => (showSaved = true)}
          aria-label={t().common.savedSearches}
          title={t().common.savedSearches}
        >
          <Icon name="bookmark" />
        </button>
        <button
          type="button"
          class="ghost icon-btn"
          onclick={share}
          disabled={!c.input}
          aria-label={t().app.share}
          title={t().app.share}
        >
          <Icon name="link" />
        </button>
        <button
          type="button"
          class="ghost icon-btn"
          onclick={() => (showHelp = true)}
          aria-label={t().common.helpAndSettings}
          title={t().common.helpAndSettings}
        >
          <Icon name="help" />
        </button>
        {@render langSwitch()}
      </div>
    </div>
    <div class="toolbar">
      <div class="segmented" role="group" aria-label={t().common.order}>
        <button
          type="button"
          aria-pressed={sort === 'newest'}
          data-testid="sort-newest"
          disabled={!!c.parse.error}
          onclick={() => void setSort('newest')}
        >
          {t().common.newest}
        </button>
        <button
          type="button"
          aria-pressed={sort === 'relevance'}
          data-testid="sort-relevance"
          disabled={!!c.parse.error}
          onclick={() => void setSort('relevance')}
        >
          {t().common.relevance}
        </button>
      </div>
      <!-- the other orders are always one-shot searches: no switch -->
      {#if sort === 'newest'}<label class="switch" title={liveHint}>
          <input
            type="checkbox"
            role="switch"
            data-testid="live-switch"
            checked={c.keepLive}
            disabled={!c.liveAllowed}
            onchange={(e) => void setLive(e.currentTarget.checked)}
          />
          {t().app.live}
        </label>{/if}
      <span class="live-state" data-testid="live-state" data-state={c.liveState}>
        {#if c.liveOn}{t().app.liveState[c.liveState]}{/if}{#if liveHint && !c.liveOn}
          {liveHint}{/if}
      </span>
    </div>
    {#if c.liveNote}<p class="errtext" role="alert">
        {c.liveNote}
        {#if c.liveOn && (c.liveState === 'stopped' || c.liveState === 'failed')}<button
            type="button"
            class="link"
            onclick={() => c.restartLive()}
          >
            {t().app.reconnect}
          </button>{/if}
      </p>{/if}
    {#if c.parse.error}
      <p class="errtext" role="alert" data-testid="parse-error">
        {c.parse.error.title}
        {#if c.parse.span}{t().app.errorNear(
            c.input.slice(c.parse.span.start, Math.max(c.parse.span.end, c.parse.span.start + 1))
          )}{/if}
      </p>
    {/if}
    <Chips
      ast={c.parse.error ? null : c.parse.ast}
      stale={c.parsedAt !== c.inputVersion}
      onchange={fromChips}
      {listName}
    />
    {#each c.parsedAt === c.inputVersion ? c.parse.unknown : [] as u (u.span.start)}
      <p class="state" data-testid="unknown-operator">
        {unknownNote(u)}
        {#if u.suggestion}<button type="button" class="link" onclick={() => fromChips(withSuggestion(c.input, u))}>
            <Rich text={t().app.fixOperator} values={{ key: u.suggestion }} />
          </button>{/if}
      </p>
    {/each}
    {#each c.parsedAt === c.inputVersion ? c.parse.synonyms : [] as s (s.span.start)}
      <p class="state" data-testid="synonyms">
        {t().app.synonyms(c.input.slice(s.span.start, s.span.end), s.words)}
        <button type="button" class="link" onclick={() => fromChips(asWritten(c.input, s))}>
          {t().app.onlyThisWord}
        </button>
      </p>
    {/each}
    {#each c.parsedAt === c.inputVersion && !c.parse.error ? feedsOf(c.parse.ast) : [] as address (address)}
      {@const naddr = addressToNaddr(address)}
      {#if naddr}<p class="state" data-testid="feed-about">
          <a href="#feed={naddr}">{t().app.aboutFeed}</a>
        </p>{/if}
    {/each}
    {#if c.parse.warnings.some((w) => w.startsWith('ignored_'))}<p class="state">
        {t().app.ignored}
      </p>{/if}
  </div>
</header>

<main id="main" class="wrap" tabindex="-1">
  <h1 class="sr">{t().app.h1}</h1>
  <div class="sr" role="status" aria-live="polite" data-testid="count">{countText}</div>
  {#if message}<div class="banner" role="status" data-testid="message">{message}</div>{/if}
  {#if c.notice}<div class="banner warn" role="status" data-testid="notice">
      {c.notice}
      <button type="button" class="link" onclick={() => void c.restart()}>{t().common.restart}</button>
    </div>{/if}
  {#if c.limitation && !c.nip11Ok}<div class="banner warn">
      {t().app.limitsUnknown}
    </div>{/if}
  {#if c.status === 'idle' && c.hits.length === 0 && view === 'search'}
    <section class="hero" data-testid="intro">
      <div class="hero-mark"><Logo size={64} /></div>
      <h2>{t().intro.title[0]}<span>{t().intro.title[1]}</span>{t().intro.title[2]}</h2>
      <p>{t().intro.lead}</p>
      <div class="examples">
        {#each t().intro.examples as ex (ex)}
          <button
            type="button"
            onclick={() => {
              c.setInput(ex);
              inputEl.focus();
            }}
          >
            {ex}
          </button>
        {/each}
      </div>
      <ul class="cheats">
        {#each t().intro.cheats as [example, meaning] (example)}
          <li><code>{example}</code><br />{meaning}</li>
        {/each}
      </ul>
      <p class="hero-links">
        <a href="#api" data-testid="api-link">{t().intro.api}</a>
        {#if c.limitation?.feeds}<a href="#feeds" data-testid="feeds-open">{t().intro.feeds}</a>{/if}
        {#if c.limitation?.stats}<a href="/stats" data-testid="stats-link">{t().intro.stats}</a>{/if}
        <button
          type="button"
          class="small ghost"
          data-testid="topics-toggle"
          aria-expanded={showTopics}
          onclick={() => (showTopics = !showTopics)}
        >
          {t().topics.title}
        </button>
      </p>
      <!-- recent topics are a chunk of their own, loaded when first opened -->
      {#if showTopics}
        {#await import('./components/Topics.svelte') then m}<m.default
            allow={() => c.gate.take('user')}
            onpause={(ms) => c.gate.pause(ms)}
            onsearch={(q) => runQuery(q)}
          />{/await}
      {/if}
    </section>
  {/if}
  {#if c.status === 'loading' && c.hits.length === 0}
    <div class="skeleton" aria-busy="true" data-testid="loading">
      <span class="sr">{t().common.searching}</span>
      <div></div>
      <div></div>
      <div></div>
    </div>
  {:else if c.status === 'loading'}<div class="banner" aria-busy="true" data-testid="loading">
      {t().common.searching}
    </div>{/if}
  {#if left > 0}
    <div class="banner warn" data-testid="countdown">
      {t().app.paused}
      <span aria-hidden="true" data-testid="countdown-seconds">
        {t().app.secondsLeft(left)}
      </span>
    </div>
  {/if}
  <!-- announced only at the start, at 10 seconds and when sending is possible again, not every second -->
  <div class="sr" role="status" aria-live="polite" data-testid="countdown-announce">{announcement}</div>
  {#if c.retrying}<div class="banner warn" role="status" data-testid="retrying">
      {t().app.retrying(Math.ceil(c.retrying.inMs / 1000), c.retrying.attempt)}
    </div>{/if}
  {#if c.error}
    <div class="banner error" role="alert" data-testid="error">
      <strong>{c.error.title}</strong>
      {#if c.error.hint}<div>{c.error.hint}</div>{/if}
      <div class="row">
        {#if c.error.retry === 'manual'}<button type="button" data-testid="retry-button" onclick={() => void c.retry()}>
            {t().common.retry}
          </button>{/if}
        {#if c.error.retry === 'restart'}<button type="button" onclick={() => void c.restart()}>
            {t().common.restart}
          </button>{/if}
        {#if c.error.code === 'me_required'}<button type="button" data-testid="add-me" onclick={() => void addMe()}>
            {t().app.addMe}
          </button>{/if}
      </div>
      <details>
        <summary>{t().app.technical}</summary><code>{c.error.code ?? 'unknown'} / HTTP {c.error.status ?? '-'}</code>
      </details>
    </div>
  {/if}
  {#if c.hits.length > 0 && view !== 'feeds'}
    <div class="results-head">
      <h2 class="group-title">
        {t().app.results(c.hits.length)}{#if c.shownTotal}<span class="total" data-testid="total">
            {t().app.total(c.shownTotal.count, c.shownTotal.approximate)}
          </span>{/if}<span class="state">{c.hasMore ? t().app.more : ''}</span>
      </h2>
      <span class="spacer"></span>
      {#if c.countable}<button
          type="button"
          class="small ghost"
          data-testid="counts-toggle"
          aria-expanded={showCounts}
          onclick={() => (showCounts = !showCounts)}
        >
          {t().app.countGraph}
        </button>{/if}
      <button type="button" class="small ghost" data-testid="export-json" onclick={() => void exportAs('json', false)}>
        <Icon name="download" size={14} /> JSON
      </button>
      <button type="button" class="small ghost" data-testid="export-csv" onclick={() => void exportAs('csv', false)}>
        <Icon name="download" size={14} /> CSV
      </button>
      {#if c.hasMore}
        <button type="button" class="small ghost" onclick={() => void exportAs('csv', true)}>
          {t().app.csvAll}
        </button>
      {/if}
    </div>
    <!-- the count graph is a chunk of its own, loaded when first opened -->
    {#if showCounts && view === 'search' && c.countable}
      {#await import('./components/Counts.svelte') then m}<m.default
          q={c.countQuery}
          allow={() => c.gate.take('user')}
          onpause={(ms) => c.gate.pause(ms)}
          onnarrow={(since, until) => {
            const text = c.narrowQuery(since, until);
            if (text) runQuery(text);
            else say = () => t().app.tooManyToNarrow;
          }}
        />{/await}
    {/if}
  {/if}
  <!-- REQ results carry no score (v3 §5): the stored preference and the score line stay for S4,
       which brings scores back; until then every score is null and nothing shows -->
  {#if view === 'api'}
    {#await import('./components/ApiDoc.svelte') then m}<m.default onback={backToSearch} />{/await}
  {:else if view === 'feeds'}
    {#await import('./components/Feeds.svelte') then m}
      {#key compose.n}<m.default
          enabled={c.limitation ? (c.limitation.feeds ?? false) : null}
          target={feed}
          compose={compose.form}
          oncomposed={() => (compose.form = false)}
          current={c.executedQuery || c.input}
          url={wsUrl}
          {persist}
          allow={lookup}
          onpause={(ms) => c.gate.pause(ms)}
          onsearch={runQuery}
          onback={backToSearch}
          {who}
          want={(keys) => prefs.names && profiles.want(keys)}
          {listName}
          {wantLists}
        />{/key}{/await}
  {:else}
    <Results
      {c}
      showScore={prefs.score}
      images={prefs.images}
      {terms}
      {who}
      {now}
      onopen={(e) => (detail = e)}
      onfresh={showFresh}
      {contextOf}
      {help}
      onquery={runQuery}
    />
  {/if}
</main>

<!-- the form is a chunk of its own, loaded when first opened -->
{#if showAdvanced && advanced}
  {#await import('./components/Advanced.svelte') then m}<m.default
      snapshot={advanced}
      counts={c.limitation?.reaction_counts ?? false}
      onapply={applyAdvanced}
      onreopen={() => void openAdvanced()}
      onclose={() => (showAdvanced = false)}
    />{:catch}<p class="banner error" role="alert">
      {t().app.advancedFailed}
    </p>{/await}
{/if}
{#if detail}<Detail
    event={detail}
    author={who(detail.pubkey)}
    images={prefs.images}
    {terms}
    onclose={() => (detail = null)}
    onfilter={filterBy}
    {thread}
    onsearch={runQuery}
  />{/if}
{#if showKeys}<Keys onclose={() => (showKeys = false)} onhelp={() => (showHelp = true)} />{/if}
{#if showSaved}<Saved
    items={saved}
    current={c.input}
    available={persist.available}
    onchange={updateSaved}
    onuse={useSaved}
    onclose={() => (showSaved = false)}
    onfeed={c.limitation?.feeds
      ? () => {
          // the form is not of the feed that may be open
          feed = null;
          compose = { n: compose.n + 1, form: true };
          location.hash = '#feeds';
        }
      : undefined}
  />{/if}

{#if showHelp}
  <dialog bind:this={helpDialog} aria-labelledby="help-title" onclose={() => (showHelp = false)} data-testid="help">
    <div class="head">
      <h2 id="help-title">{t().common.helpAndSettings}</h2>
      <button type="button" onclick={() => helpDialog?.close()} aria-label={t().common.close}>×</button>
    </div>
    <h3>{t().help.operators}</h3>
    <p><Rich text={t().help.basics} /></p>
    <p><Rich text={t().help.keys} /></p>
    <p><Rich text={t().help.more} /></p>
    {#if c.limitation?.reaction_counts}<p><Rich text={t().help.reactions} /></p>{/if}
    {#if c.limitation?.feeds}<p><Rich text={t().help.feeds} /></p>{/if}
    {#if c.limitation?.lists}<p><Rich text={t().help.lists} /></p>{/if}
    <p>{t().help.where}</p>
    <p><Rich text={t().help.synonyms} /></p>
    <h3>{t().help.keyboard}</h3>
    <p><Rich text={t().help.keyboardList} /></p>
    <p><Rich text={t().help.completion} /></p>
    <h3>{t().help.settings}</h3>
    <div class="grid2">
      <label class="field">
        {t().common.language}
        {@render langSelect('help-language')}
      </label>
      <label class="field">
        {t().help.limit}
        <select bind:value={prefs.limit} onchange={savePrefs}>
          <option value={20}>20</option><option value={50}>50</option><option value={100}>100</option>
        </select>
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.bom} onchange={savePrefs} />
        {t().help.bom}
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.hiddenPause} onchange={savePrefs} />
        {t().help.hiddenPause}
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.shortcuts} onchange={savePrefs} />
        {t().help.shortcuts}
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.names} onchange={savePrefs} />
        {t().help.names}
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.context} onchange={savePrefs} />
        {t().help.context}
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.images} onchange={savePrefs} />
        {t().help.images}
      </label>
    </div>
    <p class="state">
      <Rich text={t().help.privacy} />
    </p>
    <button
      type="button"
      onclick={() => {
        persist.clearAll();
        saved = [];
        // the images choice survives: clearing must not start loading remote images again
        const live = c.keepLive;
        prefs = { ...DEFAULT_PREFS, images: prefs.images };
        if (!prefs.images) savePrefs();
        // the switch is back to its default: the shown search follows it as if it was flipped
        if (live !== prefs.live) void c.setLive(prefs.live);
        say = () => t().app.cleared;
      }}
    >
      {t().help.clearAll}
    </button>
    <p class="state">{t().help.semanticNote}</p>
    <fieldset disabled class="dashed">
      <legend>{t().help.semantic}</legend>
      <label>{t().help.semanticRange} <input type="range" min="0" max="100" value="50" /></label>
      <select aria-label="mode"><option>keyword</option><option>hybrid</option><option>semantic</option></select>
    </fieldset>
    <p>
      <a href="#api" onclick={() => helpDialog?.close()}>{t().help.api}</a> ·
      {#if c.limitation?.feeds}<a href="#feeds" onclick={() => helpDialog?.close()}>{t().feeds.title}</a> ·{/if}
      <a href="/THIRD_PARTY.txt" target="_blank" rel="noopener noreferrer">{t().help.licenses}</a>
    </p>
  </dialog>
{/if}

{#if pending}
  <dialog
    bind:this={confirmDialog}
    aria-labelledby="confirm-title"
    onclose={() => (pending = null)}
    data-testid="confirm-v1"
  >
    <h2 id="confirm-title">{t().v1.title}</h2>
    <p>
      <Rich text={t().v1.text} />
    </p>
    <p><code>{pending.q}</code></p>
    <div class="row">
      <button type="button" onclick={() => resolvePending('word')}>
        {t().v1.asWord}
      </button>
      <button type="button" onclick={() => resolvePending('live')}>{t().v1.asIs}</button>
      <button type="button" onclick={() => resolvePending('cancel')}>{t().v1.cancel}</button>
    </div>
  </dialog>
{/if}
