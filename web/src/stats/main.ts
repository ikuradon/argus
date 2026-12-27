// The page `/stats`: one request for `/api/stats`, then graphs of its numbers. Choosing a period or a
// language sends nothing. Names come from posts: they are text nodes, never HTML. Without Svelte, so
// that the page is small and the search page's files do not change with it.
import './stats.css';
import { LANG_NAMES, pickStatsLang, STATS_TEXTS, type StatsLang } from '../lib/i18n/stats';
import { browserStore, LANG_KEY } from '../lib/storage';
import { cut } from '../lib/visible';
import {
  axisTop,
  jst,
  loadStats,
  percent,
  perDay,
  type Period,
  type Problem,
  type Range,
  RANGES,
  type Row,
  tagLink
} from './data';

const LOADING_RETRY_MS = 15_000;
const SVG = 'http://www.w3.org/2000/svg';
/** Characters of a name that are shown. */
const NAME = 60;

type Child = Node | string | null;
type Attributes = Record<string, string | number | boolean>;

function set(e: Element, attributes: Attributes): void {
  for (const [name, value] of Object.entries(attributes)) {
    if (value === false) e.removeAttribute(name);
    else e.setAttribute(name, value === true ? '' : String(value));
  }
}
function el<K extends keyof HTMLElementTagNameMap>(tag: K, attributes: Attributes = {}, ...children: Child[]) {
  const e = document.createElement(tag);
  set(e, attributes);
  e.append(...children.filter((c) => c !== null));
  return e;
}
function shape(tag: 'svg' | 'rect' | 'line', attributes: Attributes, ...children: Node[]): SVGElement {
  const e = document.createElementNS(SVG, tag);
  set(e, attributes);
  e.append(...children);
  return e;
}

const store = browserStore();
const stored = (): string | null => {
  try {
    return store?.getItem(LANG_KEY) ?? null;
  } catch {
    return null;
  }
};
let lang: StatsLang = pickStatsLang(stored(), navigator.languages);
let t = STATS_TEXTS[lang];
let periods: Period[] = [];
let problem: Problem | null = null;
let asking = true;
let range: Range = '7d';
let tableOpen = false;

const root = document.getElementById('stats') as HTMLElement;
let numbers = new Intl.NumberFormat(t.locale);
const num = (n: number): string => numbers.format(n);
const posts = (n: number): string => t.posts(n, num(n));

function note(text: string): HTMLElement {
  return el('p', { class: 'note' }, text);
}
function card(name: string, title: string, wide: boolean, ...children: Child[]): HTMLElement {
  return el(
    'section',
    { class: wide ? 'card wide' : 'card', 'aria-label': title, 'data-testid': name },
    el('h2', {}, title),
    ...children
  );
}

/** Posts over time: a slider that the pointer and the keys move, and the same numbers as a table. */
function timesCard(p: Period): HTMLElement {
  const { times, bucket } = p;
  const last = times.length - 1;
  const width = times.length * 10;
  const top = axisTop(Math.max(...times.map(([, n]) => n)));
  const short = (i: number): string => t[bucket](jst((times[i] as Row<number>)[0]));
  const when = (i: number): string =>
    (bucket === 'week' ? t.weekOf(short(i)) : short(i)) + (i === last ? t.unfinished : '');
  const say = (i: number): string => t.bar(when(i), posts((times[i] as Row<number>)[1]));

  const rule = (y: number) => shape('line', { class: 'rule', x1: 0, x2: width, y1: y, y2: y });
  const mark = shape('rect', { class: 'mark', y: 0, width: 10, height: 100, visibility: 'hidden' });
  const bars = times.map(([, n], i) => {
    const height = (n / top) * 100;
    return shape('rect', {
      class: i === last ? 'bar now' : 'bar',
      x: i * 10 + 1,
      y: 100 - height,
      width: 8,
      height
    });
  });
  const picked = el('p', { class: 'pick', 'data-testid': 'pick' }, t.pick);
  const plot = el(
    'div',
    {
      class: 'plot',
      role: 'slider',
      tabindex: 0,
      'aria-label': t.slider,
      'aria-valuemin': 0,
      'aria-valuemax': last,
      'aria-valuenow': last,
      'aria-valuetext': say(last),
      'data-testid': 'plot'
    },
    shape(
      'svg',
      { viewBox: `0 0 ${width} 100`, preserveAspectRatio: 'none', 'aria-hidden': 'true' },
      mark,
      rule(0),
      rule(50),
      ...bars,
      rule(100)
    )
  );
  let at = last;
  const choose = (i: number) => {
    at = Math.max(0, Math.min(last, i));
    set(mark, { x: at * 10, visibility: 'visible' });
    set(plot, { 'aria-valuenow': at, 'aria-valuetext': say(at) });
    picked.textContent = say(at);
  };
  const point = (e: PointerEvent) => {
    const box = plot.getBoundingClientRect();
    choose(Math.floor(((e.clientX - box.left) / box.width) * times.length));
  };
  plot.addEventListener('pointermove', point);
  plot.addEventListener('pointerdown', point);
  plot.addEventListener('keydown', (e) => {
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    // a page is a day of hours, a week of days or about a quarter of weeks
    const page = { hour: 24, day: 7, week: 13 }[bucket];
    const to = {
      ArrowRight: at + 1,
      ArrowUp: at + 1,
      ArrowLeft: at - 1,
      ArrowDown: at - 1,
      PageUp: at + page,
      PageDown: at - page,
      Home: 0,
      End: last
    }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    choose(to);
  });

  const table = el(
    'details',
    { open: tableOpen },
    el('summary', {}, t.asTable),
    el(
      'div',
      { class: 'scroll', tabindex: 0, role: 'region', 'aria-label': t.timesTable },
      el(
        'table',
        {},
        el('thead', {}, el('tr', {}, column(t.interval), column(t.count, true))),
        el(
          'tbody',
          {},
          ...times.map(([, n], i) =>
            el('tr', {}, el('th', { scope: 'row' }, when(i)), el('td', { class: 'num' }, num(n)))
          )
        )
      )
    )
  );
  table.addEventListener('toggle', () => (tableOpen = table.open));
  return card(
    'times',
    t.times,
    true,
    note(t.barsNote(t.bars[bucket])),
    el(
      'div',
      { class: 'chart' },
      el('div', { class: 'y', 'aria-hidden': 'true' }, ...[top, top / 2, 0].map((n) => el('span', {}, num(n)))),
      plot,
      el('div', { class: 'x', 'aria-hidden': 'true' }, el('span', {}, short(0)), el('span', {}, short(last)))
    ),
    picked,
    table
  );
}

function column(text: string, numeric = false): HTMLElement {
  return el('th', numeric ? { scope: 'col', class: 'num' } : { scope: 'col' }, text);
}

interface Ranking {
  name: string;
  title: string;
  head: string;
  note: string;
  rows: Row<Node | string>[];
  /** What the shares are of. */
  of: number;
  /** The rest that has no row of its own. */
  other?: number;
  /** Said when there is no row at all. */
  empty?: string;
}

/** A ranking: a table with a bar in each row, so the graph and its table are one. */
function ranking(r: Ranking): HTMLElement {
  const other = r.other ?? 0;
  if (r.rows.length === 0 && other === 0) return card(r.name, r.title, false, note(r.note), nothing(r.empty));
  const top = Math.max(1, other, ...r.rows.map(([, n]) => n));
  const row = ([name, n]: Row<Node | string>, rest = false) =>
    el(
      'tr',
      rest ? { class: 'rest' } : {},
      el('th', { scope: 'row' }, name),
      el(
        'td',
        { class: 'track', 'aria-hidden': 'true' },
        shape(
          'svg',
          { viewBox: '0 0 100 10', preserveAspectRatio: 'none' },
          shape('rect', { class: 'bar', width: n === 0 ? 0 : Math.max(0.5, (n / top) * 100), height: 10 })
        )
      ),
      el('td', { class: 'num' }, num(n)),
      el('td', { class: 'num' }, percent(n, r.of))
    );
  return card(
    r.name,
    r.title,
    false,
    note(r.note),
    el(
      'table',
      {},
      el('caption', {}, r.title),
      el(
        'thead',
        {},
        el('tr', {}, column(r.head), el('td', { 'aria-hidden': 'true' }), column(t.count, true), column(t.share, true))
      ),
      el('tbody', {}, ...r.rows.map((x) => row(x)), other ? row([t.other, other], true) : null)
    )
  );
}
const nothing = (text = t.nothing): HTMLElement => el('p', { class: 'nothing' }, text);

/** A name from a post. `<bdi>`: its writing direction must not move the numbers beside it. */
const nameOf = (name: string): HTMLElement => el('bdi', {}, cut(name, NAME));

function languageName(code: string): string {
  try {
    return new Intl.DisplayNames([lang], { type: 'language' }).of(code) ?? code;
  } catch {
    return code; // not a language code
  }
}

function hashtagsCard(p: Period): HTMLElement {
  const own = t.hashtags;
  if (!p.hashtags) return card('hashtags', own.title, false, nothing(own.notHere));
  return ranking({
    name: 'hashtags',
    title: own.title,
    head: own.head,
    note: own.note,
    rows: p.hashtags.map(([tag, n]) => {
      const name = el('bdi', {}, `#${cut(tag, NAME)}`);
      const href = tagLink(tag);
      return [href ? el('a', { href, title: own.link }, name) : name, n];
    }),
    of: p.total - p.bots,
    empty: own.empty
  });
}

function cards(p: Period): HTMLElement[] {
  const { languages, clients, media } = p;
  const texts = <T extends { title: string; head: string }>({ title, head }: T) => ({ title, head });
  return [
    card(
      'total',
      t.total,
      true,
      el('p', { class: 'hero' }, num(p.total), el('small', {}, t.unit)),
      p.range === '24h' ? null : note(t.perDay(num(perDay(p))))
    ),
    timesCard(p),
    ranking({
      name: 'kinds',
      ...texts(t.kinds),
      note: t.kinds.note,
      rows: p.kinds.map(([kind, n]) => [t.kindNames[kind] ?? `kind ${kind}`, n]),
      of: p.total
    }),
    hashtagsCard(p),
    ranking({
      name: 'languages',
      ...texts(t.languages),
      note: t.languages.note(posts(languages.none)),
      rows: languages.top.map(([code, n]) => [nameOf(languageName(code)), n]),
      of: p.total - languages.none,
      other: languages.other
    }),
    ranking({
      name: 'clients',
      ...texts(t.clients),
      note: t.clients.note(posts(clients.none)),
      rows: clients.top.map(([name, n]) => [nameOf(name), n]),
      of: p.total - clients.none,
      other: clients.other
    }),
    ranking({
      name: 'media',
      ...texts(t.media),
      note: t.media.note,
      rows: [
        [t.media.image, media.image],
        [t.media.video, media.video],
        [t.media.none, media.none]
      ],
      of: p.total
    }),
    ranking({
      name: 'bots',
      ...texts(t.bots),
      note: t.bots.note,
      rows: [
        [t.bots.bots, p.bots],
        [t.bots.others, p.total - p.bots]
      ],
      of: p.total
    }),
    card('about', t.about.title, true, el('ul', {}, ...t.about.lines.map((line) => el('li', {}, line))))
  ];
}

// The parts that stay in the page while what they say changes: a message is read out only then, and a
// button keeps the focus.
const choices = el('div', { class: 'periods', role: 'group', 'data-testid': 'periods' });
const status = el('p', { class: 'note', role: 'status', 'data-testid': 'status' });
const missing = el('p', { class: 'note', 'data-testid': 'missing' });
const again = el('button', { type: 'button', class: 'again', 'data-testid': 'again' });
again.addEventListener('click', () => void ask());
const controls = el('div', {}, choices, status, missing, again);
const grid = el('div', { class: 'grid' });

function show(): void {
  // the chosen period, else the nearest there is
  const p = periods.find((x) => x.range === range) ?? periods[0];
  const without = RANGES.filter((r) => !periods.some((x) => x.range === r));
  controls.className = p ? 'controls' : 'controls card';
  choices.hidden = !p;
  again.hidden = p !== undefined || problem === null;
  again.textContent = t.retry;
  missing.hidden = !p || without.length === 0;
  missing.textContent = t.missing(without.map((r) => t.ranges[r]));
  if (!p) {
    status.textContent = asking || !problem ? t.asking : t.problems[problem];
    grid.replaceChildren();
    return;
  }
  status.textContent = t.at(jst(p.at), p.range);
  set(choices, { 'aria-label': t.period });
  choices.replaceChildren(
    ...RANGES.map((r) => {
      const b = el(
        'button',
        { type: 'button', 'aria-pressed': String(r === p.range), disabled: without.includes(r), 'data-range': r },
        t.ranges[r]
      );
      b.addEventListener('click', () => {
        range = r;
        show();
        choices.querySelector<HTMLElement>(`[data-range="${r}"]`)?.focus();
      });
      return b;
    })
  );
  grid.replaceChildren(...cards(p));
}

/** The whole page in the current language. */
function draw(): void {
  document.documentElement.lang = lang;
  document.title = t.documentTitle;
  const select = el(
    'select',
    { 'aria-label': t.language, 'data-testid': 'lang' },
    ...Object.entries(LANG_NAMES).map(([code, name]) => el('option', { value: code, lang: code }, name))
  );
  select.value = lang;
  select.addEventListener('change', () => {
    lang = select.value as StatsLang;
    t = STATS_TEXTS[lang];
    numbers = new Intl.NumberFormat(t.locale);
    try {
      store?.setItem(LANG_KEY, lang);
    } catch {
      /* unavailable: the choice holds for this visit */
    }
    draw();
    root.querySelector('select')?.focus();
  });
  root.replaceChildren(
    el('a', { class: 'skip', href: '#main' }, t.skip),
    el(
      'header',
      {},
      el(
        'div',
        { class: 'wrap' },
        el(
          'a',
          { class: 'brand', href: '/' },
          el('img', { src: '/favicon.svg', width: 28, height: 28, alt: '' }),
          'Argus'
        ),
        el('a', { class: 'back', href: '/' }, t.back),
        select
      )
    ),
    el(
      'main',
      { id: 'main', class: 'wrap', tabindex: -1 },
      el('h1', {}, t.title),
      el('p', { class: 'note' }, t.lead),
      controls,
      grid
    )
  );
  show();
}

let sent = false;
let timer: ReturnType<typeof setTimeout> | undefined;

/** Asks for the numbers. `quiet`: the page's own retry, which leaves the message as it is. */
async function ask(quiet = false): Promise<void> {
  asking = !quiet;
  if (!quiet) show();
  if (sent) return;
  sent = true;
  clearTimeout(timer);
  const answer = await loadStats();
  sent = false;
  asking = false;
  if (typeof answer === 'string') {
    problem = answer;
    if (answer === 'loading') timer = setTimeout(() => whenSeen(() => void ask(true)), LOADING_RETRY_MS);
    return show();
  }
  problem = null;
  periods = answer;
  const focused = document.activeElement === again;
  show();
  // the button that had the focus is gone
  if (focused) document.getElementById('main')?.focus();
}

/** A page in the background does not ask again until somebody looks at it. */
function whenSeen(act: () => void): void {
  if (!document.hidden) return act();
  const seen = () => {
    if (document.hidden) return;
    document.removeEventListener('visibilitychange', seen);
    act();
  };
  document.addEventListener('visibilitychange', seen);
}

draw();
void ask();
