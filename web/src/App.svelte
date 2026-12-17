<script lang="ts">
  import { onMount } from 'svelte';
  import Advanced from './components/Advanced.svelte';
  import Chips from './components/Chips.svelte';
  import Detail from './components/Detail.svelte';
  import Results from './components/Results.svelte';
  import Icon from './components/Icon.svelte';
  import Logo from './components/Logo.svelte';
  import Saved from './components/Saved.svelte';
  import { positiveTerms } from './lib/content';
  import { Controller } from './lib/controller.svelte';
  import { toCsv, toJson } from './lib/csv';
  import type { FormModel } from './lib/form';
  import { Profiles } from './lib/profiles';
  import { addTerm, chipsOf, quoteV1Live, sortOf, withSort } from './lib/queryops';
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

  const c = new Controller();
  const persist = new Persist(browserStore());
  // Author names: one kind 0 REQ per batch of new authors over the page's own WebSocket.
  let profileVersion = $state(0);
  const profiles = new Profiles({
    url: () => `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/`,
    // the upgrade and the REQ are each charged by the server: two tokens per lookup
    allow: () => prefs.names && c.gate.take('background') && c.gate.take('background'),
    onrated: (ms) => c.gate.pause(ms),
    onchange: () => queueMicrotask(() => (profileVersion += 1))
  });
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
  // relative times are refreshed once a minute
  let now = $state(Date.now());
  $effect(() => {
    const timer = setInterval(() => (now = Date.now()), 60_000);
    return () => clearInterval(timer);
  });
  const terms = $derived(positiveTerms(c.parse.error ? null : c.parse.ast));
  const sort = $derived(sortOf(c.parse.error ? null : c.parse.ast));
  const conditionCount = $derived(c.parse.error ? 0 : chipsOf(c.parse.ast).length);
  let prefs = $state<Prefs>({ ...DEFAULT_PREFS });
  let saved = $state<SavedItem[]>([]);
  let showAdvanced = $state(false);
  let showSaved = $state(false);
  let showHelp = $state(false);
  let detail = $state<Nostr | null>(null);
  let pending = $state<SavedItem | null>(null);
  let message = $state('');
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
    if (loaded.dropped) message = `保存データの ${loaded.dropped} 件は壊れていたため除外しました。`;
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
    };
    window.addEventListener('pagehide', onHide);
    return () => {
      window.removeEventListener('hashchange', onHash);
      document.removeEventListener('visibilitychange', onVisibility);
      window.removeEventListener('pagehide', onHide);
      c.dispose();
      profiles.dispose();
    };
  });

  function savePrefs() {
    persist.savePrefs($state.snapshot(prefs));
  }
  function updateSaved(items: SavedItem[]) {
    saved = items;
    if (!persist.saveSaved(items)) message = '保存できませんでした（このタブの間だけ有効です）。';
  }

  async function submit(e: Event) {
    e.preventDefault();
    message = '';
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
      message = '';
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
    message = '保存した検索を入力欄に入れました。検索ボタンで実行します。';
  }
  function resolvePending(mode: 'word' | 'live' | 'cancel') {
    const s = pending;
    pending = null;
    confirmDialog?.close();
    if (!s || mode === 'cancel') return;
    // v1 treated `live:true` as a plain word; later grammars read it as the (now ignored) live modifier.
    const text = mode === 'word' ? quoteV1Live(s.q) : s.q;
    c.setInput(text);
    message =
      mode === 'word'
        ? '「live:true」を引用（並びどおりの一致）に直して入力欄に入れました。'
        : '入力欄に入れました。live: の指定は無視され、新着を受け取るかはスイッチで決まります。';
  }

  /** Puts the expression of a `#q=` link into the box; true when there is one to run. */
  function fromHash(pasted = false): boolean {
    const q = readHash(location.hash);
    if (q !== null) {
      c.setInput(q);
      if (pasted) message = '';
      return q.trim() !== '';
    }
    if (location.hash.startsWith('#q=')) message = '共有リンクの式を読み込めませんでした。';
    return false;
  }

  // Every search that runs writes its expression into the hash, so the address bar is always the share link.
  $effect(() => {
    void c.executions; // every execution, also of the same text: a link pasted or a fragment followed meanwhile is replaced
    const q = c.executedQuery;
    if (!q) return;
    const hash = hashFor(q);
    if (location.hash !== hash) history.replaceState(history.state, '', hash);
  });

  async function share() {
    const q = c.executedQuery || c.input;
    if (!q) return;
    const url = `${location.origin}${location.pathname}${hashFor(q)}`;
    try {
      await navigator.clipboard.writeText(url);
      message = '共有リンクをコピーしました。';
    } catch {
      history.replaceState(history.state, '', hashFor(q));
      message = 'アドレスバーの URL が共有リンクです。';
    }
  }

  async function exportAs(kind: 'json' | 'csv', all: boolean) {
    let note = '';
    // the export owns the hits of the search version it started in
    let hits: Hit[] = [...c.hits];
    if (all) {
      const loaded = await c.loadAll();
      if (loaded.stale) {
        message = '検索が変わったため、書き出しを中止しました。';
        return;
      }
      hits = loaded.hits;
      if (!loaded.complete) note = `途中までの ${loaded.loaded} 件です。`;
    }
    const r = kind === 'json' ? toJson(hits) : toCsv(hits, prefs.bom);
    if (r.truncated) note = `サイズの上限のため ${r.included} 件までを書き出しました。`;
    const blob = new Blob([r.text], { type: kind === 'json' ? 'application/json' : 'text/csv;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `argus-results.${kind}`;
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
    message = `${r.included} 件を書き出しました。${note}`;
  }

  function onKey(e: KeyboardEvent) {
    if (!prefs.shortcuts || e.ctrlKey || e.metaKey || e.altKey) return;
    if (document.querySelector('dialog[open]')) return;
    const t = e.target as HTMLElement;
    if (t.closest('input, textarea, select, [contenteditable]')) return;
    if (e.key === '/') {
      e.preventDefault();
      inputEl.focus();
    } else if (e.key === '?') showHelp = true;
    else if (e.key === 'l' && c.liveAllowed) void setLive(!c.keepLive);
    else if (e.key === 'j' || e.key === 'k') {
      const items = Array.from(document.querySelectorAll<HTMLElement>('[data-testid=result-item]'));
      const at = items.indexOf(document.activeElement as HTMLElement);
      const next = items[at < 0 ? 0 : Math.min(items.length - 1, Math.max(0, at + (e.key === 'j' ? 1 : -1)))];
      next?.focus();
    }
  }

  const stateText: Record<string, string> = {
    idle: '停止',
    connecting: '接続中…',
    syncing: '購読を開始中…',
    live: '受信中',
    backoff: '再接続待ち',
    paused: '一時停止（操作が速すぎました）',
    stopped: '停止',
    failed: '停止（エラー）'
  };
  const liveHint = $derived(
    !c.limitation
      ? ''
      : !c.liveAllowed
        ? 'このサーバではリアルタイムを使えません。'
        : c.executedQuery && !c.timeline
          ? '関連度順では新着を受け取りません。'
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
      ? `サーバの指定により、送信を約 ${startedLeft} 秒間、一時停止しています。`
      : phase === 'soon'
        ? '送信の再開まで、あと 10 秒以内です。'
        : phase === 'done'
          ? '送信を再開できます。'
          : ''
  );
  const countText = $derived(
    c.status === 'ready'
      ? `${c.hits.length} 件を表示${c.hasMore ? '（続きあり）' : ''}`
      : c.status === 'loading'
        ? '検索中'
        : ''
  );
</script>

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
  本文へ移動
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
          data-testid="search-input"
          aria-label="検索式"
          placeholder="Nostr を検索（例: 猫 -犬 since:今週）"
          autocomplete="off"
          spellcheck="false"
          maxlength="1024"
          enterkeyhint="search"
          value={c.input}
          oninput={(e) => c.setInput(e.currentTarget.value)}
          oncompositionstart={() => (c.composing = true)}
          oncompositionend={(e) => {
            c.composing = false;
            c.setInput(e.currentTarget.value);
          }}
          onkeydown={(e) => {
            if (e.key === 'Enter' && (e.isComposing || e.keyCode === 229)) e.preventDefault();
          }}
        />
        <button
          type="button"
          class="adv"
          data-testid="advanced-button"
          onclick={() => void openAdvanced()}
          title="詳細検索"
        >
          <Icon name="sliders" /><span class="sr">詳細検索</span>
          {#if conditionCount > 0}<span class="badge" aria-hidden="true">{conditionCount}</span>{/if}
        </button>
        <button type="submit" class="primary" data-testid="search-button" aria-busy={c.status === 'loading'}>
          検索
        </button>
      </form>
      <div class="actions">
        <button
          type="button"
          class="ghost icon-btn"
          data-testid="saved-button"
          onclick={() => (showSaved = true)}
          aria-label="保存した検索"
          title="保存した検索"
        >
          <Icon name="bookmark" />
        </button>
        <button
          type="button"
          class="ghost icon-btn"
          onclick={share}
          disabled={!c.input}
          aria-label="共有リンク"
          title="共有リンク"
        >
          <Icon name="link" />
        </button>
        <button
          type="button"
          class="ghost icon-btn"
          onclick={() => (showHelp = true)}
          aria-label="ヘルプと設定"
          title="ヘルプと設定"
        >
          <Icon name="help" />
        </button>
      </div>
    </div>
    <div class="toolbar">
      <div class="segmented" role="group" aria-label="並び順">
        <button
          type="button"
          aria-pressed={sort === 'newest'}
          data-testid="sort-newest"
          disabled={!!c.parse.error}
          onclick={() => void setSort('newest')}
        >
          新しい順
        </button>
        <button
          type="button"
          aria-pressed={sort === 'relevance'}
          data-testid="sort-relevance"
          disabled={!!c.parse.error}
          onclick={() => void setSort('relevance')}
        >
          関連度順
        </button>
      </div>
      <!-- relevance order is always a one-shot search: no switch -->
      {#if sort !== 'relevance'}<label class="switch" title={liveHint}>
          <input
            type="checkbox"
            role="switch"
            data-testid="live-switch"
            checked={c.keepLive}
            disabled={!c.liveAllowed}
            onchange={(e) => void setLive(e.currentTarget.checked)}
          />
          新着を受け取る
        </label>{/if}
      <span class="live-state" data-testid="live-state" data-state={c.liveState}>
        {#if c.liveOn}{stateText[c.liveState]}{/if}{#if liveHint && !c.liveOn}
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
            再接続する
          </button>{/if}
      </p>{/if}
    {#if c.parse.error}
      <p class="errtext" role="alert" data-testid="parse-error">
        {c.parse.error.title}
        {#if c.parse.span}（「{c.input.slice(
            c.parse.span.start,
            Math.max(c.parse.span.end, c.parse.span.start + 1)
          )}」付近）{/if}
      </p>
    {/if}
    <Chips ast={c.parse.error ? null : c.parse.ast} stale={c.parsedAt !== c.inputVersion} onchange={fromChips} />
    {#if c.parse.warnings.length > 0}<p class="state">無視される指定があります（灰色のチップ）。</p>{/if}
  </div>
</header>

<main id="main" class="wrap" tabindex="-1">
  <h1 class="sr">Argus 検索</h1>
  <div class="sr" role="status" aria-live="polite" data-testid="count">{countText}</div>
  {#if message}<div class="banner" role="status" data-testid="message">{message}</div>{/if}
  {#if c.notice}<div class="banner warn" role="status" data-testid="notice">
      {c.notice}
      <button type="button" class="link" onclick={() => void c.restart()}>最初から検索し直す</button>
    </div>{/if}
  {#if c.limitation && !c.nip11Ok}<div class="banner warn">
      サーバの上限を取得できませんでした。標準の値で動作します（リアルタイムは無効）。
    </div>{/if}
  {#if c.status === 'idle' && c.hits.length === 0}
    <section class="hero" data-testid="intro">
      <div class="hero-mark"><Logo size={64} /></div>
      <h2><span>Nostr</span> の投稿を検索</h2>
      <p>日本語の全文検索。語・フレーズ・投稿者・期間・ハッシュタグを組み合わせて探せます。</p>
      <div class="examples">
        {#each ['猫 写真', '"今日は寒い" since:今週', 't:nostr has:image', '猫 OR 犬 -spam'] as ex (ex)}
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
        <li><code>猫 犬</code><br />すべて含む</li>
        <li><code>猫 OR 犬</code><br />どちらか</li>
        <li><code>-spam</code><br />除外</li>
        <li><code>"今日は寒い"</code><br />並びどおり</li>
        <li><code>from:npub1…</code><br />投稿者</li>
        <li><code>since:今週</code><br />期間（JST）</li>
        <li><code>t:nostr</code><br />ハッシュタグ</li>
        <li><code>sort:relevance</code><br />関連度順</li>
      </ul>
    </section>
  {/if}
  {#if c.status === 'loading' && c.hits.length === 0}
    <div class="skeleton" aria-busy="true" data-testid="loading">
      <span class="sr">検索中…</span>
      <div></div>
      <div></div>
      <div></div>
    </div>
  {:else if c.status === 'loading'}<div class="banner" aria-busy="true" data-testid="loading">検索中…</div>{/if}
  {#if left > 0}
    <div class="banner warn" data-testid="countdown">
      サーバの指定により、送信を一時停止しています。<span aria-hidden="true" data-testid="countdown-seconds">
        あと {left} 秒
      </span>
    </div>
  {/if}
  <!-- announced only at the start, at 10 seconds and when sending is possible again, not every second -->
  <div class="sr" role="status" aria-live="polite" data-testid="countdown-announce">{announcement}</div>
  {#if c.retrying}<div class="banner warn" role="status" data-testid="retrying">
      混み合っています。{Math.ceil(c.retrying.inMs / 1000)} 秒後に再試行します（{c.retrying.attempt}/2）。
    </div>{/if}
  {#if c.error}
    <div class="banner error" role="alert" data-testid="error">
      <strong>{c.error.title}</strong>
      {#if c.error.hint}<div>{c.error.hint}</div>{/if}
      <div class="row">
        {#if c.error.retry === 'manual'}<button type="button" data-testid="retry-button" onclick={() => void c.retry()}>
            再試行
          </button>{/if}
        {#if c.error.retry === 'restart'}<button type="button" onclick={() => void c.restart()}>
            最初から検索し直す
          </button>{/if}
      </div>
      <details>
        <summary>技術詳細</summary><code>{c.error.code ?? 'unknown'} / HTTP {c.error.status ?? '-'}</code>
      </details>
    </div>
  {/if}
  {#if c.hits.length > 0}
    <div class="results-head">
      <h2 class="group-title">
        結果 {c.hits.length} 件{#if c.shownTotal}<span class="total" data-testid="total">
            （{c.shownTotal.approximate ? '約 ' : ''}{c.shownTotal.count.toLocaleString('ja-JP')} 件中）
          </span>{/if}<span class="state">{c.hasMore ? '続きあり' : ''}</span>
      </h2>
      <span class="spacer"></span>
      <button type="button" class="small ghost" data-testid="export-json" onclick={() => void exportAs('json', false)}>
        <Icon name="download" size={14} /> JSON
      </button>
      <button type="button" class="small ghost" data-testid="export-csv" onclick={() => void exportAs('csv', false)}>
        <Icon name="download" size={14} /> CSV
      </button>
      {#if c.hasMore}
        <button type="button" class="small ghost" onclick={() => void exportAs('csv', true)}>
          残りも読み込んで CSV
        </button>
      {/if}
    </div>
  {/if}
  <!-- REQ results carry no score (v3 §5): the stored preference and the score line stay for S4,
       which brings scores back; until then every score is null and nothing shows -->
  <Results
    {c}
    showScore={prefs.score}
    images={prefs.images}
    {terms}
    {who}
    {now}
    onopen={(e) => (detail = e)}
    onfresh={showFresh}
  />
</main>

{#if showAdvanced && advanced}<Advanced
    snapshot={advanced}
    onapply={applyAdvanced}
    onreopen={() => void openAdvanced()}
    onclose={() => (showAdvanced = false)}
  />{/if}
{#if detail}<Detail
    event={detail}
    author={who(detail.pubkey)}
    images={prefs.images}
    {terms}
    onclose={() => (detail = null)}
    onfilter={filterBy}
  />{/if}
{#if showSaved}<Saved
    items={saved}
    current={c.input}
    available={persist.available}
    onchange={updateSaved}
    onuse={useSaved}
    onclose={() => (showSaved = false)}
  />{/if}

{#if showHelp}
  <dialog bind:this={helpDialog} aria-labelledby="help-title" onclose={() => (showHelp = false)} data-testid="help">
    <div class="head">
      <h2 id="help-title">ヘルプと設定</h2>
      <button type="button" onclick={() => helpDialog?.close()} aria-label="閉じる">×</button>
    </div>
    <h3>演算子</h3>
    <p>
      <code>猫 犬</code> すべて含む ・ <code>猫 OR 犬</code> どちらか ・ <code>-犬</code> 除外 ・
      <code>"今日は寒い"</code> 並びどおり（大小・全角半角・かな・空白の数は区別しない） ・ <code>(…)</code> グループ
    </p>
    <p>
      <code>from:</code> 投稿者 ・ <code>to:</code> 宛先 ・ <code>reply:</code> ・ <code>kind:</code> ・ <code>t:</code>
      タグ ・ <code>since: until:</code>（YYYY-MM-DD、JST。今日・昨日・N日前・今週・先週は検索のときに日付へ直します）・
      <code>has:image|video|url</code>
      ・ <code>site:</code> ・ <code>sort:relevance</code>（関連度順）
    </p>
    <h3>キー</h3>
    <p>
      <kbd>/</kbd> 検索欄 ・ <kbd>j</kbd> <kbd>k</kbd> 結果の移動 ・ <kbd>l</kbd> 新着を受け取る ・ <kbd>?</kbd>
      このヘルプ ・ <kbd>Esc</kbd> 閉じる
    </p>
    <h3>設定</h3>
    <div class="grid2">
      <label class="field">
        1 回の取得件数
        <select bind:value={prefs.limit} onchange={savePrefs}>
          <option value={20}>20</option><option value={50}>50</option><option value={100}>100</option>
        </select>
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.bom} onchange={savePrefs} /> CSV に BOM を付ける
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.hiddenPause} onchange={savePrefs} /> 非表示のタブでリアルタイムを止める
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.shortcuts} onchange={savePrefs} /> 1 文字のショートカット
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.names} onchange={savePrefs} /> 投稿者の名前を表示（このサーバから kind
        0 を読む）
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={prefs.images} onchange={savePrefs} /> 画像とアイコンを表示（投稿者が指定した画像サーバから直接読み込むため、そのサーバに閲覧者の
        IP アドレスが伝わります）
      </label>
    </div>
    <p class="state">
      検索するたびに、検索式が URL の # の後ろに入ります（アドレスバーの URL
      がそのまま共有リンクです。開くと検索を実行します）。URL
      としてはサーバに送られませんが、ブラウザの履歴・画面共有・コピーには残ります。 また、入力した式は解析のために（URL
      ではなく POST の本文で）サーバに送られます。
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
        message = '保存データを削除しました。';
      }}
    >
      保存データをすべて削除
    </button>
    <p class="state">意味検索（つまみ・mode・似た投稿・プロフィール検索）は公開後に使えるようになります。</p>
    <fieldset disabled class="dashed">
      <legend>意味検索（準備中）</legend>
      <label>キーワード ⇄ 意味 <input type="range" min="0" max="100" value="50" /></label>
      <select aria-label="mode"><option>keyword</option><option>hybrid</option><option>semantic</option></select>
    </fieldset>
    <p><a href="/THIRD_PARTY.txt" target="_blank" rel="noopener noreferrer">ライセンス</a></p>
  </dialog>
{/if}

{#if pending}
  <dialog
    bind:this={confirmDialog}
    aria-labelledby="confirm-title"
    onclose={() => (pending = null)}
    data-testid="confirm-v1"
  >
    <h2 id="confirm-title">旧い形式の保存された検索</h2>
    <p>
      旧版では <code>live:true</code> は普通の語でした。いまの版では廃止された指定として無視します（新着を受け取るかはスイッチで決まります）。どうしますか？
    </p>
    <p><code>{pending.q}</code></p>
    <div class="row">
      <button type="button" onclick={() => resolvePending('word')}>
        語として検索（引用に直す。並びどおりの一致に変わります）
      </button>
      <button type="button" onclick={() => resolvePending('live')}>そのまま使う（指定は無視されます）</button>
      <button type="button" onclick={() => resolvePending('cancel')}>取り消し</button>
    </div>
  </dialog>
{/if}
