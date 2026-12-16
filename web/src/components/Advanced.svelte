<script lang="ts">
  import { applyForm, SINGLE, type FieldName, type FormModel } from '../lib/form';
  import { KIND_LABELS } from '../lib/kinds';
  import { LIMITS, wordFragment } from '../lib/queryops';
  import { countOperators, serialize } from '../lib/serialize';
  import type { Expr } from '../lib/types';
  import Icon from './Icon.svelte';

  type Token = { at: number; ast: Expr | null };
  let {
    snapshot,
    onapply,
    onreopen,
    onclose
  }: {
    snapshot: { form: FormModel; opaque: number; token: Token };
    /** `search`: run the search after the text is replaced. */
    onapply: (form: FormModel, token: Token, search: boolean) => boolean;
    onreopen: () => void;
    onclose: () => void;
  } = $props();
  let dialog: HTMLDialogElement;
  // The form is a snapshot of the parse it was opened on (input version + AST); it is never
  // re-derived from a later parse.
  // svelte-ignore state_referenced_locally
  const token = snapshot.token;
  // svelte-ignore state_referenced_locally
  let form = $state<FormModel>(snapshot.form);
  // svelte-ignore state_referenced_locally
  const opaque = snapshot.opaque;
  let refused = $state(false);

  // Text fields always show one input; an empty input adds nothing.
  const TEXT: FieldName[] = [
    'all',
    'phrases',
    'anyOf',
    'exclude',
    'from',
    'to',
    'reply',
    'tags',
    'since',
    'until',
    'site'
  ];
  for (const f of TEXT) if (form[f].length === 0) form[f].push({ text: '' });

  type Field = { f: FieldName; label: string; sub?: string; placeholder?: string };
  const KEYWORDS: Field[] = [
    { f: 'all', label: 'すべての語', sub: 'AND', placeholder: '猫' },
    { f: 'phrases', label: 'フレーズ', sub: '並びどおり', placeholder: '今日は寒い' },
    { f: 'anyOf', label: 'いずれかの語', sub: 'OR', placeholder: '犬' },
    { f: 'exclude', label: '除外する語', sub: 'NOT', placeholder: 'spam' }
  ];
  const PEOPLE: Field[] = [
    { f: 'from', label: '投稿者', sub: 'npub・hex・NIP-05', placeholder: 'npub1… / name@example.com' },
    { f: 'to', label: '宛先・言及', sub: 'npub・note・nevent', placeholder: 'npub1…' },
    { f: 'reply', label: '返信先', sub: 'note・nevent', placeholder: 'note1…' }
  ];
  const PRESETS = ['今日', '昨日', '今週', '先週', '7日前', '30日前'];
  const HAS: { value: string; label: string }[] = [
    { value: 'image', label: '画像' },
    { value: 'video', label: '動画' },
    { value: 'url', label: 'リンク' }
  ];

  $effect(() => {
    dialog.showModal();
  });

  function add(f: FieldName) {
    form[f].push({ text: '' });
  }
  function drop(f: FieldName, i: number) {
    form[f].splice(i, 1);
    if (TEXT.includes(f) && form[f].length === 0) form[f].push({ text: '' });
  }
  function toggle(f: FieldName, value: string, on: boolean) {
    const at = form[f].findIndex((i) => i.text === value);
    if (on && at < 0) form[f].push({ text: value });
    if (!on && at >= 0) form[f].splice(at, 1);
  }
  function setDate(f: 'since' | 'until', text: string) {
    const item = form[f][0];
    if (item) item.text = text;
    else form[f].push({ text });
  }
  const sortValue = $derived(form.sort[0]?.text === 'relevance' ? 'relevance' : 'newest');
  function setSort(v: 'newest' | 'relevance') {
    if (v === sortValue) return;
    form.sort.splice(0, form.sort.length, ...(v === 'relevance' ? [{ text: 'relevance' }] : []));
  }
  const kindChoices = $derived([
    ...KIND_LABELS,
    ...[...new Set(form.kinds.map((i) => Number(i.text.trim())))]
      .filter((k) => Number.isInteger(k) && !KIND_LABELS.some((l) => l.kind === k))
      .map((kind) => ({ kind, label: `kind ${kind}` }))
  ]);
  const quoted = (f: FieldName, t: string) =>
    (f === 'all' || f === 'anyOf' || f === 'exclude') && t.trim() !== '' && wordFragment(t).quoted;

  const preview = $derived.by(() => {
    const ast = applyForm(token.ast, form);
    return { text: ast ? serialize(ast) : '', operators: ast ? countOperators(ast) : 0 };
  });

  function submit(search: boolean) {
    if (onapply(form, token, search)) dialog.close();
    else refused = true;
  }
</script>

{#snippet textField(d: Field)}
  <div class="fieldrow">
    <div class="flabel" id="lbl-{d.f}">
      {d.label}{#if d.sub}<small>{d.sub}</small>{/if}
    </div>
    <div class="items">
      {#each form[d.f] as item, i (i)}
        <div class="itemrow">
          <input
            type="text"
            bind:value={item.text}
            aria-label="{d.label} {i + 1}"
            data-field={d.f}
            placeholder={i === 0 ? d.placeholder : ''}
            autocomplete="off"
            spellcheck="false"
          />
          {#if form[d.f].length > 1 || item.text !== ''}
            <button
              type="button"
              class="ghost icon-btn"
              onclick={() => drop(d.f, i)}
              aria-label="{d.label} {i + 1} を削除"
            >
              <Icon name="close" size={16} />
            </button>
          {/if}
        </div>
        {#if quoted(d.f, item.text)}<p class="hint">
            引用（並びどおりの一致。大小・全角半角・かな・空白の数は区別しない）として検索されます。
          </p>{/if}
      {/each}
      {#if !SINGLE.includes(d.f)}
        <button type="button" class="small add" onclick={() => add(d.f)} data-add={d.f}>＋ 追加</button>
      {/if}
    </div>
  </div>
{/snippet}

{#snippet dateField(f: 'since' | 'until', label: string)}
  <div class="fieldrow">
    <div class="flabel">{label}<small>JST</small></div>
    <div class="items">
      {#each form[f] as item, i (i)}
        <div class="daterow">
          <input
            type="text"
            bind:value={item.text}
            aria-label={label}
            data-field={f}
            placeholder="YYYY-MM-DD・今週 など"
            autocomplete="off"
          />
          <input
            type="date"
            aria-label="{label}をカレンダーで選ぶ"
            onchange={(e) => {
              if (e.currentTarget.value) setDate(f, e.currentTarget.value);
            }}
          />
        </div>
      {/each}
      <div class="presets">
        {#each PRESETS as p (p)}<button type="button" onclick={() => setDate(f, p)}>{p}</button>{/each}
      </div>
    </div>
  </div>
{/snippet}

<dialog bind:this={dialog} class="sheet-right" aria-labelledby="adv-title" {onclose} data-testid="advanced">
  <form
    method="dialog"
    onsubmit={(e) => {
      e.preventDefault();
      submit(true);
    }}
  >
    <div class="head">
      <h2 id="adv-title">詳細検索</h2>
      <button type="button" class="ghost icon-btn" onclick={() => dialog.close()} aria-label="閉じる">
        <Icon name="close" />
      </button>
    </div>
    {#if refused}
      <p class="banner error" role="alert" data-testid="advanced-stale">
        式が変わったため、このフォームは反映できません。
        <button type="button" class="link" onclick={onreopen}>開き直す</button>
      </p>
    {/if}
    {#if opaque > 0}
      <p class="banner warn">
        フォームで表せない条件が {opaque} 個あります。それらは式の同じ位置にそのまま残ります（検索欄で編集してください）。
      </p>
    {/if}

    <section class="adv-section">
      <h3>キーワード</h3>
      {#each KEYWORDS as d (d.f)}{@render textField(d)}{/each}
    </section>

    <section class="adv-section">
      <h3>人</h3>
      {#each PEOPLE as d (d.f)}{@render textField(d)}{/each}
    </section>

    <section class="adv-section">
      <h3>期間</h3>
      {@render dateField('since', '開始日')}
      {@render dateField('until', '終了日')}
    </section>

    <section class="adv-section">
      <h3>絞り込み</h3>
      <div class="fieldrow">
        <div class="flabel">種類<small>どれか</small></div>
        <div class="pills" role="group" aria-label="種類">
          {#each kindChoices as k (k.kind)}
            <label class="pill">
              <input
                type="checkbox"
                data-kind={k.kind}
                checked={form.kinds.some((i) => i.text.trim() === String(k.kind))}
                onchange={(e) => toggle('kinds', String(k.kind), e.currentTarget.checked)}
              />
              <span>{k.label}</span>
            </label>
          {/each}
        </div>
      </div>
      {@render textField({ f: 'tags', label: 'ハッシュタグ', sub: '# は不要', placeholder: 'nostr' })}
      <div class="fieldrow">
        <div class="flabel">含む<small>すべて</small></div>
        <div class="pills" role="group" aria-label="含む">
          {#each HAS as h (h.value)}
            <label class="pill">
              <input
                type="checkbox"
                data-has={h.value}
                checked={form.has.some((i) => i.text.trim() === h.value)}
                onchange={(e) => toggle('has', h.value, e.currentTarget.checked)}
              />
              <span>{h.label}</span>
            </label>
          {/each}
        </div>
      </div>
      {@render textField({ f: 'site', label: 'サイト', sub: 'リンク先のドメイン', placeholder: 'example.com' })}
    </section>

    <section class="adv-section">
      <h3>並び順</h3>
      <div class="pills" role="radiogroup" aria-label="並び順">
        {#each [{ v: 'newest', label: '新しい順' }, { v: 'relevance', label: '関連度順' }] as const as s (s.v)}
          <label class="pill">
            <input
              type="radio"
              name="adv-sort"
              data-sort={s.v}
              checked={sortValue === s.v}
              onchange={() => setSort(s.v)}
            />
            <span>{s.label}</span>
          </label>
        {/each}
      </div>
      <p class="hint mt8">言語とフォロー中の人での絞り込みは、検索サーバがまだ対応していないためありません。</p>
    </section>

    <div class="preview">
      <span class="state">
        生成される検索式 ・ 演算子
        <span class:over={preview.operators > LIMITS.operators} data-testid="advanced-ops">
          {preview.operators}/{LIMITS.operators}
        </span>
        {#if preview.operators > LIMITS.operators}（多すぎます。条件を減らしてください）{/if}
      </span>
      <code class="q" data-testid="advanced-preview">{preview.text || '（空）'}</code>
      <div class="row end">
        <button type="button" onclick={() => dialog.close()}>キャンセル</button>
        <button type="button" data-testid="advanced-apply" onclick={() => submit(false)}>式に反映</button>
        <button type="submit" class="primary" data-testid="advanced-search">
          <Icon name="search" size={16} /> 検索
        </button>
      </div>
    </div>
  </form>
</dialog>
