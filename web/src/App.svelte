<script lang="ts">
  import { onMount } from 'svelte';
  import Advanced from './components/Advanced.svelte';
  import Chips from './components/Chips.svelte';
  import Detail from './components/Detail.svelte';
  import Results from './components/Results.svelte';
  import Saved from './components/Saved.svelte';
  import { Controller } from './lib/controller.svelte';
  import { toCsv, toJson } from './lib/csv';
  import type { FormModel } from './lib/form';
  import { addTerm, quoteV1Live } from './lib/queryops';
  import { serialize } from './lib/serialize';
  import {
    browserStore,
    DEFAULT_PREFS,
    GRAMMAR,
    hashFor,
    Persist,
    readHash,
    type Prefs,
    type Saved as SavedItem
  } from './lib/storage';
  import type { Expr, Hit, Nostr } from './lib/types';

  const c = new Controller();
  const persist = new Persist(browserStore());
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

  onMount(() => {
    prefs = persist.loadPrefs();
    const loaded = persist.loadSaved();
    saved = loaded.items;
    if (loaded.dropped) message = `保存データの ${loaded.dropped} 件は壊れていたため除外しました。`;
    const q = readHash(location.hash);
    if (q !== null) {
      c.setInput(q);
      message = '共有リンクの式を入力欄に入れました。検索ボタンで実行します。';
    } else if (location.hash.startsWith('#q=')) message = '共有リンクの式を読み込めませんでした。';
    void c.init();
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
    const onHide = () => c.dispose();
    window.addEventListener('pagehide', onHide);
    return () => {
      document.removeEventListener('visibilitychange', onVisibility);
      window.removeEventListener('pagehide', onHide);
      c.dispose();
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
  function applyAdvanced(form: FormModel, token: { at: number; ast: Expr | null }): boolean {
    const ok = c.applyForm(form, token);
    if (ok) showAdvanced = false;
    return ok;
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
    if (s.g !== GRAMMAR) {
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
    // v1 treated `live:true` as a plain word; v2 reads it as the live modifier.
    const text = mode === 'word' ? quoteV1Live(s.q) : s.q;
    c.setInput(text);
    message =
      mode === 'word'
        ? '「live:true」を引用（原文の一致）に直して入力欄に入れました。'
        : '入力欄に入れました。検索ボタンで実行するとリアルタイムが有効になります。';
  }

  function share() {
    const q = c.executedQuery || c.input;
    if (!q) return;
    history.replaceState(null, '', hashFor(q));
    message =
      'アドレスバーの URL に検索式を入れました。URL はブラウザの履歴・画面共有・コピーに残ります。URL としてサーバには送られませんが、入力した式は解析のために POST の本文で送られます。';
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
    else if (e.key === 'l') void c.setLive(!c.liveOn);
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
  const liveHint = $derived(!c.limitation ? '' : !c.liveAllowed ? 'このサーバではリアルタイムを使えません。' : '');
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
      ? `${c.hits.length} 件を表示${c.nextCursor ? '（続きあり）' : ''}`
      : c.status === 'loading'
        ? '検索中'
        : ''
  );
</script>

<svelte:window onkeydown={onKey} />
<a class="skip" href="#main">本文へ移動</a>

<header class="top">
  <div class="wrap">
    <form class="row grow" role="search" onsubmit={submit}>
      <div class="row searchrow">
        <span class="brand">Argus</span>
        <input
          bind:this={inputEl}
          type="search"
          data-testid="search-input"
          aria-label="検索式"
          placeholder="検索語 / 例: 猫 -犬 kind:1 since:今週"
          autocomplete="off"
          spellcheck="false"
          maxlength="1024"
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
      </div>
      <button type="submit" class="primary" data-testid="search-button" aria-busy={c.status === 'loading'}>検索</button>
      <button type="button" data-testid="advanced-button" onclick={() => void openAdvanced()}>詳細検索</button>
    </form>
    <div class="row toolbar">
      <label class="switch" title={liveHint}>
        <input
          type="checkbox"
          role="switch"
          data-testid="live-switch"
          checked={c.liveOn}
          disabled={!c.liveAllowed || (!c.executedQuery && !c.parse.ast)}
          onchange={async (e) => {
            const box = e.currentTarget;
            await c.setLive(box.checked);
            box.checked = c.liveOn;
          }}
        />
        リアルタイム
      </label>
      <span class="state" data-testid="live-state" data-state={c.liveState}>
        {#if c.liveOn}{stateText[c.liveState]}{/if}{#if liveHint && !c.liveOn}
          {liveHint}{/if}
      </span>
      <span class="spacer"></span>
      <button type="button" data-testid="saved-button" onclick={() => (showSaved = true)}>保存した検索</button>
      <button type="button" onclick={share} disabled={!c.input}>共有リンク</button>
      <button type="button" onclick={() => (showHelp = true)} aria-label="ヘルプと設定">?</button>
    </div>
    {#if c.liveNote}<p class="errtext" role="alert">
        {c.liveNote}
        {#if c.liveState === 'stopped' || c.liveState === 'failed'}<button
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

<main id="main" class="wrap">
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
    <section class="panel" data-testid="intro">
      <h2 class="intro-title">Nostr の投稿を検索</h2>
      <p>例（クリックで入力）:</p>
      <ul>
        {#each ['猫 写真', '猫 OR 犬 -spam', '"完全一致" kind:1 since:今週', 'from:npub1… t:nostr has:image'] as ex (ex)}
          <li>
            <button
              type="button"
              class="link"
              onclick={() => {
                c.setInput(ex);
                inputEl.focus();
              }}
            >
              {ex}
            </button>
          </li>
        {/each}
      </ul>
    </section>
  {/if}
  {#if c.status === 'loading'}<div class="banner" aria-busy="true" data-testid="loading">検索中…</div>{/if}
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
    <div class="row mt8">
      <span class="state">書き出し:</span>
      <button type="button" data-testid="export-json" onclick={() => void exportAs('json', false)}>JSON</button>
      <button type="button" data-testid="export-csv" onclick={() => void exportAs('csv', false)}>CSV</button>
      {#if c.nextCursor}
        <button type="button" onclick={() => void exportAs('csv', true)}>残りも読み込んで CSV</button>
      {/if}
    </div>
  {/if}
  <Results {c} showScore={prefs.score} onopen={(e) => (detail = e)} />
</main>

{#if showAdvanced && advanced}<Advanced
    snapshot={advanced}
    onapply={applyAdvanced}
    onreopen={() => void openAdvanced()}
    onclose={() => (showAdvanced = false)}
  />{/if}
{#if detail}<Detail event={detail} onclose={() => (detail = null)} onfilter={filterBy} />{/if}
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
      <code>"完全一致"</code>
      ・ <code>(…)</code> グループ
    </p>
    <p>
      <code>from:</code> 投稿者 ・ <code>to:</code> 宛先 ・ <code>reply:</code> ・ <code>kind:</code> ・ <code>t:</code>
      タグ ・ <code>since: until:</code>（今日・昨日・N日前・今週・先週・YYYY-MM-DD、JST）・
      <code>has:image|video|url</code>
      ・ <code>site:</code> ・ <code>live:true</code>（リアルタイム）
    </p>
    <h3>キー</h3>
    <p>
      <kbd>/</kbd> 検索欄 ・ <kbd>j</kbd> <kbd>k</kbd> 結果の移動 ・ <kbd>l</kbd> リアルタイム ・ <kbd>?</kbd>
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
        <input type="checkbox" bind:checked={prefs.score} onchange={savePrefs} /> スコアを表示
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
    </div>
    <p class="state">
      共有リンクの検索式は URL の # の後ろに入ります。URL
      としてはサーバに送られませんが、ブラウザの履歴・画面共有・コピーには残ります。 また、入力した式は解析のために（URL
      ではなく POST の本文で）サーバに送られます。
    </p>
    <button
      type="button"
      onclick={() => {
        persist.clearAll();
        saved = [];
        prefs = { ...DEFAULT_PREFS };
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
    <p>旧版では <code>live:true</code> は普通の語でした。いまの版ではリアルタイムの指定です。どうしますか？</p>
    <p><code>{pending.q}</code></p>
    <div class="row">
      <button type="button" onclick={() => resolvePending('word')}>
        語として検索（引用に直す。原文の一致に変わります）
      </button>
      <button type="button" onclick={() => resolvePending('live')}>リアルタイムの指定として使う</button>
      <button type="button" onclick={() => resolvePending('cancel')}>取り消し</button>
    </div>
  </dialog>
{/if}
