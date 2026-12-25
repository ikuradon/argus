<script lang="ts">
  import { applyForm, SINGLE, type FieldName, type FormModel } from '../lib/form';
  import { dateValue, DATE_WORDS, type DateWord } from '../lib/dates';
  import { t } from '../lib/i18n/index.svelte';
  import { KINDS, kindLabel } from '../lib/kinds';
  import { LIMITS, wordFragment } from '../lib/queryops';
  import { countOperators, serialize } from '../lib/serialize';
  import type { Expr } from '../lib/types';
  import Icon from './Icon.svelte';

  type Token = { at: number; ast: Expr | null };
  let {
    snapshot,
    counts,
    onapply,
    onreopen,
    onclose
  }: {
    snapshot: { form: FormModel; opaque: number; token: Token };
    /** The server counts reactions. */
    counts: boolean;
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
  const TEXT = [
    'all',
    'phrases',
    'anyOf',
    'exclude',
    'from',
    'following',
    'to',
    'reply',
    'tags',
    'since',
    'until',
    'site',
    'title',
    'url',
    'quote',
    'client',
    'geo',
    'len'
  ] as const satisfies FieldName[];
  for (const f of TEXT) if (form[f].length === 0) form[f].push({ text: '' });

  /** Fields whose label, note and example are in the dictionary (`form.<name>`). */
  type TextField = Exclude<(typeof TEXT)[number], 'since' | 'until'>;
  const KEYWORDS: TextField[] = ['all', 'phrases', 'anyOf', 'exclude'];
  const PEOPLE: TextField[] = ['from', 'following', 'to', 'reply'];
  const PRESETS = Object.keys(DATE_WORDS) as DateWord[];
  /** Post languages offered (ISO 639-1); another code in the expression is listed too. */
  const LANGUAGES = ['ja', 'en', 'ko', 'zh', 'es', 'pt', 'fr', 'de', 'ru'] as const;
  const HAS = ['image', 'video', 'url', 'audio', 'cw', 'emoji', 'hashtag'] as const;

  $effect(() => {
    dialog.showModal();
  });

  function add(f: FieldName) {
    form[f].push({ text: '' });
  }
  function drop(f: FieldName, i: number) {
    form[f].splice(i, 1);
    if ((TEXT as readonly FieldName[]).includes(f) && form[f].length === 0) form[f].push({ text: '' });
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
  const SORTS = ['newest', 'relevance', 'top', 'hot'] as const;
  const sortValue = $derived(form.sort[0]?.text ?? 'newest');
  function setSort(v: string) {
    if (v === sortValue) return;
    form.sort.splice(0, form.sort.length, ...(v === 'newest' ? [] : [{ text: v }]));
  }
  const langValue = $derived(form.language[0]?.text.trim() ?? '');
  const langChoices = $derived([
    ...LANGUAGES,
    ...(langValue && !(LANGUAGES as readonly string[]).includes(langValue) ? [langValue] : [])
  ]);
  const languageName = (code: string) => (t().form.languages as Record<string, string>)[code] ?? code;
  function setLanguage(v: string) {
    form.language.splice(0, form.language.length, ...(v ? [{ text: v }] : []));
  }
  /** Posts of authors whose profile says bot (NIP-24): all, without them (`-is:bot`), only them. */
  const botValue = $derived(form.bots[0]?.text ?? '');
  function setBots(v: string) {
    form.bots.splice(0, form.bots.length, ...(v ? [{ text: v }] : []));
  }
  /** `per_author:`: at most this many posts of one author in a page. */
  const PER_AUTHOR = ['1', '2', '3', '5', '10'];
  const perAuthorValue = $derived(form.perAuthor[0]?.text.trim() ?? '');
  const perAuthorChoices = $derived(
    perAuthorValue && !PER_AUTHOR.includes(perAuthorValue) ? [...PER_AUTHOR, perAuthorValue] : PER_AUTHOR
  );
  function setPerAuthor(v: string) {
    form.perAuthor.splice(0, form.perAuthor.length, ...(v ? [{ text: v }] : []));
  }
  /** `likes:`: at least this many people liked it. */
  const LIKES = ['>=1', '>=3', '>=10', '>=30', '>=100'];
  const likesValue = $derived(form.likes[0]?.text.trim() ?? '');
  const likesChoices = $derived(likesValue && !LIKES.includes(likesValue) ? [...LIKES, likesValue] : LIKES);
  function setLikes(v: string) {
    form.likes.splice(0, form.likes.length, ...(v ? [{ text: v }] : []));
  }
  const kindChoices = $derived([
    ...KINDS,
    ...[...new Set(form.kinds.map((i) => Number(i.text.trim())))].filter(
      (k) => Number.isInteger(k) && !(KINDS as readonly number[]).includes(k)
    )
  ]);
  const quoted = (f: FieldName, text: string) =>
    (f === 'all' || f === 'anyOf' || f === 'exclude') && text.trim() !== '' && wordFragment(text).quoted;

  const preview = $derived.by(() => {
    const ast = applyForm(token.ast, form);
    return { text: ast ? serialize(ast) : '', operators: ast ? countOperators(ast) : 0 };
  });

  function submit(search: boolean) {
    if (onapply(form, token, search)) dialog.close();
    else refused = true;
  }
</script>

{#snippet textField(f: TextField)}
  {@const d = t().form[f]}
  <div class="fieldrow">
    <div class="flabel" id="lbl-{f}">
      {d.label}<small>{d.sub}</small>
    </div>
    <div class="items">
      {#each form[f] as item, i (i)}
        <div class="itemrow">
          <input
            type="text"
            bind:value={item.text}
            aria-label="{d.label} {i + 1}"
            data-field={f}
            placeholder={i === 0 ? d.placeholder : ''}
            autocomplete="off"
            spellcheck="false"
          />
          {#if form[f].length > 1 || item.text !== ''}
            <button
              type="button"
              class="ghost icon-btn"
              onclick={() => drop(f, i)}
              aria-label={t().form.remove(`${d.label} ${i + 1}`)}
            >
              <Icon name="close" size={16} />
            </button>
          {/if}
        </div>
        {#if quoted(f, item.text)}<p class="hint">
            {t().form.quotedHint}
          </p>{/if}
      {/each}
      {#if !SINGLE.includes(f)}
        <button type="button" class="small add" onclick={() => add(f)} data-add={f}>{t().form.add}</button>
      {/if}
    </div>
  </div>
{/snippet}

{#snippet dateField(f: 'since' | 'until')}
  {@const label = t().form[f]}
  <div class="fieldrow">
    <div class="flabel">{label}<small>{t().form.dateZone}</small></div>
    <div class="items">
      {#each form[f] as item, i (i)}
        <div class="daterow">
          <input
            type="text"
            bind:value={item.text}
            aria-label={label}
            data-field={f}
            placeholder={t().form.datePlaceholder}
            autocomplete="off"
          />
          <input
            type="date"
            aria-label={t().form.calendar(label)}
            onchange={(e) => {
              if (e.currentTarget.value) setDate(f, e.currentTarget.value);
            }}
          />
        </div>
      {/each}
      <div class="presets">
        {#each PRESETS as p (p)}<button type="button" onclick={() => setDate(f, dateValue(p, f))}>
            {t().form.presets[p]}
          </button>{/each}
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
      <h2 id="adv-title">{t().common.advanced}</h2>
      <button type="button" class="ghost icon-btn" onclick={() => dialog.close()} aria-label={t().common.close}>
        <Icon name="close" />
      </button>
    </div>
    {#if refused}
      <p class="banner error" role="alert" data-testid="advanced-stale">
        {t().form.stale}
        <button type="button" class="link" onclick={onreopen}>{t().form.reopen}</button>
      </p>
    {/if}
    {#if opaque > 0}
      <p class="banner warn">
        {t().form.opaque(opaque)}
      </p>
    {/if}

    <section class="adv-section">
      <h3>{t().form.keywords}</h3>
      {#each KEYWORDS as f (f)}{@render textField(f)}{/each}
    </section>

    <section class="adv-section">
      <h3>{t().form.people}</h3>
      {#each PEOPLE as f (f)}{@render textField(f)}{/each}
    </section>

    <section class="adv-section">
      <h3>{t().form.period}</h3>
      {@render dateField('since')}
      {@render dateField('until')}
    </section>

    <section class="adv-section">
      <h3>{t().form.filters}</h3>
      <div class="fieldrow">
        <div class="flabel">{t().form.kinds}<small>{t().form.anyKind}</small></div>
        <div class="pills" role="group" aria-label={t().form.kinds}>
          {#each kindChoices as k (k)}
            <label class="pill">
              <input
                type="checkbox"
                data-kind={k}
                checked={form.kinds.some((i) => i.text.trim() === String(k))}
                onchange={(e) => toggle('kinds', String(k), e.currentTarget.checked)}
              />
              <span>{kindLabel(k)}</span>
            </label>
          {/each}
        </div>
      </div>
      {@render textField('tags')}
      <div class="fieldrow">
        <div class="flabel">{t().form.has}<small>{t().form.hasAll}</small></div>
        <div class="pills" role="group" aria-label={t().form.has}>
          {#each HAS as h (h)}
            <label class="pill">
              <input
                type="checkbox"
                data-has={h}
                checked={form.has.some((i) => i.text.trim() === h)}
                onchange={(e) => toggle('has', h, e.currentTarget.checked)}
              />
              <span>{t().form.hasValues[h]}</span>
            </label>
          {/each}
        </div>
      </div>
      {@render textField('site')}
      {@render textField('url')}
      {@render textField('title')}
      {@render textField('quote')}
      {@render textField('len')}
      {@render textField('geo')}
      <p class="hint">
        {t().form.geoHint}
      </p>
      {@render textField('client')}
      <div class="fieldrow">
        <label class="flabel" for="adv-language">{t().form.language}<small>{t().form.languageSub}</small></label>
        <div class="items">
          <select
            id="adv-language"
            data-field="language"
            value={langValue}
            onchange={(e) => setLanguage(e.currentTarget.value)}
          >
            <option value="">{t().form.any}</option>
            {#each langChoices as l (l)}<option value={l}>{languageName(l)}</option>{/each}
          </select>
          <p class="hint">{t().form.languageHint}</p>
        </div>
      </div>
      <div class="fieldrow">
        <label class="flabel" for="adv-bots">{t().form.bots}<small>{t().form.botsSub}</small></label>
        <div class="items">
          <select id="adv-bots" data-field="bots" value={botValue} onchange={(e) => setBots(e.currentTarget.value)}>
            <option value="">{t().form.botsInclude}</option>
            <option value="exclude">{t().form.botsExclude}</option>
            <option value="only">{t().form.botsOnly}</option>
          </select>
        </div>
      </div>
    </section>

    {#if counts || likesValue}<section class="adv-section">
        <h3>{t().form.reactions}</h3>
        <div class="fieldrow">
          <label class="flabel" for="adv-likes">{t().form.likes}<small>{t().form.likesSub}</small></label>
          <div class="items">
            <select
              id="adv-likes"
              data-field="likes"
              value={likesValue}
              onchange={(e) => setLikes(e.currentTarget.value)}
            >
              <option value="">{t().form.any}</option>
              {#each likesChoices as n (n)}<option value={n}>
                  {n.startsWith('>=') ? t().form.atLeast(n.slice(2)) : t().form.fewerThan(n.slice(1))}
                </option>{/each}
            </select>
          </div>
        </div>
      </section>{/if}

    <section class="adv-section">
      <h3>{t().form.perAuthor}</h3>
      <div class="fieldrow">
        <label class="flabel" for="adv-per-author">{t().form.perAuthorMax}<small>{t().form.perAuthorSub}</small></label>
        <div class="items">
          <select
            id="adv-per-author"
            data-field="perAuthor"
            value={perAuthorValue}
            onchange={(e) => setPerAuthor(e.currentTarget.value)}
          >
            <option value="">{t().form.noLimit}</option>
            {#each perAuthorChoices as n (n)}<option value={n}>{t().form.perAuthorN(n)}</option>{/each}
          </select>
        </div>
      </div>
    </section>

    <section class="adv-section">
      <h3>{t().common.order}</h3>
      <div class="pills" role="radiogroup" aria-label={t().common.order}>
        {#each SORTS.filter((s) => counts || s === sortValue || s === 'newest' || s === 'relevance') as s (s)}
          <label class="pill">
            <input type="radio" name="adv-sort" data-sort={s} checked={sortValue === s} onchange={() => setSort(s)} />
            <span>{t().common[s]}</span>
          </label>
        {/each}
      </div>
    </section>

    <div class="preview">
      <span class="state">
        {t().form.preview}
        <span class:over={preview.operators > LIMITS.operators} data-testid="advanced-ops">
          {preview.operators}/{LIMITS.operators}
        </span>
        {#if preview.operators > LIMITS.operators}{t().form.tooMany}{/if}
      </span>
      <code class="q" data-testid="advanced-preview">{preview.text || t().form.empty}</code>
      <div class="row end">
        <button type="button" onclick={() => dialog.close()}>{t().form.cancel}</button>
        <button type="button" data-testid="advanced-apply" onclick={() => submit(false)}>
          {t().form.apply}
        </button>
        <button type="submit" class="primary" data-testid="advanced-search">
          <Icon name="search" size={16} />
          {t().common.search}
        </button>
      </div>
    </div>
  </form>
</dialog>
