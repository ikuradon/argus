// The texts of the statistics page (src/stats/), apart from the dictionaries: that page loads none of
// them, and the search page does not load these. Both languages are in one file, a visit loads both.

import type { JstTime, Problem, Range } from '../../stats/data';

const two = (n: number) => String(n).padStart(2, '0');
const time = (t: JstTime) => `${two(t.hour)}:${two(t.minute)}`;
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const monthDay = (t: JstTime) => `${MONTHS[t.month - 1] ?? ''} ${t.day}`;

const ja = {
  locale: 'ja-JP',
  title: '投稿の統計',
  documentTitle: '投稿の統計 — Argus',
  lead: 'Argus で検索できる投稿の数です。人ごとの集計はありません。',
  skip: '本文へ',
  back: '検索へ戻る',
  language: '表示言語',
  period: '期間',
  ranges: { '24h': '24 時間', '7d': '7 日', '30d': '30 日', '1y': '1 年' } as Record<Range, string>,
  at: (t: JstTime, range: Range) =>
    `${t.month}/${t.day} ${time(t)} 時点（${{ '24h': '5 分', '7d': '15 分', '30d': '1 時間', '1y': '1 時間' }[range]}ごとに数え直します）`,
  missing: (names: string[]) => `${names.join('・')}の数はまだありません。しばらくしてから読み込み直してください。`,
  asking: '読み込んでいます…',
  problems: {
    loading: 'まだ数えている途中です。数え終わると、このページに自動で表示します。',
    unavailable: 'いま統計を出せません。しばらくしてから試してください。',
    busy: 'アクセスが続いたため、少し待ってから試してください。',
    failed: '統計を読み込めませんでした。'
  } as Record<Problem, string>,
  retry: 'もう一度試す',

  posts: (_n: number, shown: string) => `${shown} 件`,
  total: '合計',
  unit: '件',
  perDay: (shown: string) => `1 日あたり 約 ${shown} 件`,
  times: '投稿数の推移',
  bars: { hour: '1 時間ごと', day: '1 日ごと', week: '1 週間ごと' },
  barsNote: (bars: string) => `${bars}。右端の薄い棒は、まだ途中の区間です。`,
  hour: (t: JstTime) => `${t.month}/${t.day} ${t.hour}時`,
  day: (t: JstTime) => `${t.month}/${t.day}`,
  week: (t: JstTime) => `${t.year}/${t.month}/${t.day}`,
  weekOf: (day: string) => `${day} からの週`,
  bar: (when: string, count: string) => `${when}: ${count}`,
  unfinished: '（途中）',
  pick: '棒を指すか、グラフで矢印キーを押すと件数が出ます。',
  slider: '区間ごとの件数（矢印キーで区間を選ぶ）',
  asTable: '表で見る',
  timesTable: '区間ごとの件数の表',
  interval: '区間（JST）',
  count: '件数',
  share: '割合',
  other: 'その他',
  nothing: 'この期間にはありません。',

  kinds: { title: '種類別', head: '種類', note: 'プロフィール、人のリスト、フィードは含みません。' },
  kindNames: { 1: '投稿', 20: '画像投稿', 42: 'チャンネル', 1111: 'コメント', 30023: '長文記事' } as Record<
    number,
    string
  >,
  languages: {
    title: '言語別',
    head: '言語',
    note: (none: string) => `言語を判定できた投稿だけ。ほかに ${none}。`
  },
  clients: {
    title: 'クライアント別',
    head: 'クライアント',
    note: (none: string) => `クライアント名の付いた投稿だけ。ほかに ${none}。`
  },
  hashtags: {
    title: 'ハッシュタグ',
    head: 'ハッシュタグ',
    note: '多い順に 20 まで。bot の投稿は数えず、割合は bot 以外の投稿に対するものです。1 つの投稿に複数付くことがあります。',
    notHere: 'ハッシュタグは 7 日以上の期間で出します。',
    empty: 'この期間に出せるハッシュタグはありません。11 人以上が使ったものだけを出します。',
    link: '検索で見る'
  },
  media: {
    title: '画像・動画のある投稿',
    head: '内容',
    note: '画像と動画の両方がある投稿は、どちらにも数えます。',
    image: '画像あり',
    video: '動画あり',
    none: 'どちらもなし'
  },
  bots: {
    title: 'bot とそれ以外',
    head: '投稿者',
    note: 'プロフィールで bot と名乗る投稿者の投稿です。',
    bots: 'bot',
    others: 'bot 以外'
  },
  about: {
    title: '数え方',
    lines: [
      'いま検索できる投稿だけを数えます。消えた投稿は、次に数え直したときに数からも消えます。',
      '使った人が 10 人以下の言語とクライアントは「その他」にまとめ、ハッシュタグは出しません（bot は人数に入れません）。',
      '不適切な名前は、運用者の判断で出さないことがあります。',
      '人ごとの件数、順位、人数は出しません。',
      '日付と時刻は日本時間です。'
    ]
  }
};

export type StatsTexts = typeof ja;

const en: StatsTexts = {
  locale: 'en-US',
  title: 'Post statistics',
  documentTitle: 'Post statistics — Argus',
  lead: 'How many posts Argus can search. Nothing is counted per person.',
  skip: 'Skip to content',
  back: 'Back to search',
  language: 'Language',
  period: 'Period',
  ranges: { '24h': '24 hours', '7d': '7 days', '30d': '30 days', '1y': '1 year' },
  at: (t, range) =>
    `As of ${monthDay(t)}, ${time(t)} JST, counted again every ${{ '24h': '5 minutes', '7d': '15 minutes', '30d': 'hour', '1y': 'hour' }[range]}.`,
  missing: (names) => `No numbers yet for ${names.join(', ')}. Reload the page in a while.`,
  asking: 'Loading…',
  problems: {
    loading: 'Still counting. The numbers appear here by themselves when they’re ready.',
    unavailable: 'Statistics aren’t available right now. Try again in a while.',
    busy: 'Too many requests. Wait a moment, then try again.',
    failed: 'Couldn’t load the statistics.'
  },
  retry: 'Try again',

  posts: (n, shown) => `${shown} ${n === 1 ? 'post' : 'posts'}`,
  total: 'Total',
  unit: 'posts',
  perDay: (shown) => `About ${shown} per day`,
  times: 'Posts over time',
  bars: { hour: 'By hour', day: 'By day', week: 'By week' },
  barsNote: (bars) => `${bars}. The pale bar on the right isn’t over yet.`,
  hour: (t) => `${monthDay(t)}, ${two(t.hour)}:00`,
  day: monthDay,
  week: (t) => `${monthDay(t)}, ${t.year}`,
  weekOf: (day) => `Week of ${day}`,
  bar: (when, count) => `${when}: ${count}`,
  unfinished: ' (not over yet)',
  pick: 'Point at a bar, or press the arrow keys on the graph, to see its count.',
  slider: 'Posts per interval (arrow keys choose one)',
  asTable: 'Show as a table',
  timesTable: 'Table of posts per interval',
  interval: 'Interval (JST)',
  count: 'Posts',
  share: 'Share',
  other: 'Others',
  nothing: 'None in this period.',

  kinds: { title: 'Kinds', head: 'Kind', note: 'Profiles, lists of people and feeds aren’t included.' },
  kindNames: { 1: 'Post', 20: 'Picture', 42: 'Channel', 1111: 'Comment', 30023: 'Article' },
  languages: {
    title: 'Languages',
    head: 'Language',
    note: (none) => `Only posts whose language could be told. Besides these: ${none}.`
  },
  clients: {
    title: 'Clients',
    head: 'Client',
    note: (none) => `Only posts that name their client. Besides these: ${none}.`
  },
  hashtags: {
    title: 'Hashtags',
    head: 'Hashtag',
    note: 'The top 20 at most. Posts by bots aren’t counted, and shares are of the posts by everyone else. A post can have several hashtags.',
    notHere: 'Hashtags are listed for periods of 7 days or longer.',
    empty: 'No hashtag to list in this period. Only those used by 11 or more people are listed.',
    link: 'Search for it'
  },
  media: {
    title: 'Posts with pictures or videos',
    head: 'Content',
    note: 'A post with both is counted in both rows.',
    image: 'Pictures',
    video: 'Videos',
    none: 'Neither'
  },
  bots: {
    title: 'Bots and everyone else',
    head: 'Author',
    note: 'Bots are authors whose profile says they’re one.',
    bots: 'Bots',
    others: 'Everyone else'
  },
  about: {
    title: 'How it’s counted',
    lines: [
      'Only posts that can be searched now are counted. A deleted post leaves the numbers at the next count.',
      'Languages and clients used by 10 people or fewer are in “Others”, and such hashtags aren’t listed. Bots don’t count as people here.',
      'The operator can leave out inappropriate names.',
      'No counts per person, rankings of people or numbers of people are published.',
      'Dates and times are in Japan time (JST).'
    ]
  }
};

export const STATS_TEXTS = { ja, en };
export type StatsLang = keyof typeof STATS_TEXTS;
export const LANG_NAMES: Record<StatsLang, string> = { ja: '日本語', en: 'English' };

/** As `pickLang` of the search page: the reader's choice, else the browser's first known language, else English. */
export function pickStatsLang(stored: string | null, browser: readonly string[]): StatsLang {
  const known = [stored, ...browser.map((l) => l.toLowerCase().split('-')[0])];
  return known.find((l): l is StatsLang => l === 'ja' || l === 'en') ?? 'en';
}
