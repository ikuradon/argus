// Japanese texts. This file gives the shape of every dictionary (`Dict`): add a key here first, then
// in the other languages. `code` and [[Key]] are markup in the texts that Rich.svelte shows.

const count = new Intl.NumberFormat('ja-JP');

const people = { '>=1': '1 人以上', '>=10': '10 人以上', '>=100': '100 人以上' };

const ja = {
  meta: {
    title: 'Argus — Nostr 検索',
    description: 'Nostr の投稿を日本語で全文検索。語・フレーズ・投稿者・期間・ハッシュタグを組み合わせて探せます。'
  },
  /** Which `docs/public-api*.md` the API page shows: '' or a suffix such as '.en'. */
  apiDoc: '',
  /** The date buttons and suggestions write the words the box understands (今日・今週 …), not days. */
  dateWords: true,

  number: (n: number) => count.format(n),
  /** Dates are JST days; the arguments are plain numbers (month 1-12). */
  date: {
    monthDay: (month: number, day: number) => `${month}月${day}日`,
    full: (year: number, month: number, day: number) => `${year}年${month}月${day}日`,
    bucketDay: (year: number, month: number, day: number) => `${year}/${month}/${day}`,
    bucketHour: (month: number, day: number, hour: number) => `${month}/${day} ${hour}時`,
    now: 'たった今',
    minutesAgo: (n: number) => `${n}分前`,
    hoursAgo: (n: number) => `${n}時間前`,
    daysAgo: (n: number) => `${n}日前`
  },

  common: {
    close: '閉じる',
    search: '検索',
    searching: '検索中…',
    loading: '読み込み中…',
    retry: '再試行',
    restart: '最初から検索し直す',
    language: '表示言語',
    helpAndSettings: 'ヘルプと設定',
    advanced: '詳細検索',
    savedSearches: '保存した検索',
    order: '並び順',
    newest: '新しい順',
    relevance: '関連度順',
    top: '反応の多い順',
    hot: '最近反応の多い順',
    contentWarning: '閲覧注意',
    /** Shows the text a content warning hides. */
    reveal: (withImages: boolean) => `本文${withImages ? 'と画像' : ''}を表示する`,
    image: '画像',
    video: '動画',
    unverified: '（未検証）',
    ranges: { '1h': '1 時間', '6h': '6 時間', '24h': '24 時間', '7d': '7 日', '30d': '30 日', '1y': '1 年' }
  },

  app: {
    skip: '本文へ移動',
    h1: 'Argus 検索',
    boxLabel: '検索式',
    placeholder: 'Nostr を検索（例: 猫 -犬 since:今週）',
    suggestions: '演算子の候補',
    share: '共有リンク',
    live: '新着を受け取る',
    liveState: {
      idle: '停止',
      connecting: '接続中…',
      syncing: '購読を開始中…',
      live: '受信中',
      backoff: '再接続待ち',
      paused: '一時停止（操作が速すぎました）',
      stopped: '停止',
      failed: '停止（エラー）'
    },
    liveOff: 'このサーバではリアルタイムを使えません。',
    liveNotRelevance: '関連度順では新着を受け取りません。',
    reconnect: '再接続する',
    errorNear: (text: string) => `（「${text}」付近）`,
    fixOperator: '`{key}:` に直す',
    synonyms: (word: string, others: string[]) => `「${word}」は ${others.join('・')} も探します。`,
    onlyThisWord: 'この語だけにする',
    ignored: '無視される指定があります（灰色のチップ）。',
    limitsUnknown: 'サーバの上限を取得できませんでした。標準の値で動作します（リアルタイムは無効）。',
    countShown: (n: number, more: boolean) => `${n} 件を表示${more ? '（続きあり）' : ''}`,
    countSearching: '検索中',
    pauseStarted: (s: number) => `サーバの指定により、送信を約 ${s} 秒間、一時停止しています。`,
    pauseSoon: '送信の再開まで、あと 10 秒以内です。',
    pauseDone: '送信を再開できます。',
    paused: 'サーバの指定により、送信を一時停止しています。',
    secondsLeft: (s: number) => `あと ${s} 秒`,
    retrying: (s: number, attempt: number) => `混み合っています。${s} 秒後に再試行します（${attempt}/2）。`,
    technical: '技術詳細',
    results: (n: number) => `結果 ${n} 件`,
    total: (n: number, approximate: boolean) => `（${approximate ? '約 ' : ''}${count.format(n)} 件中）`,
    more: '続きあり',
    countGraph: '件数グラフ',
    csvAll: '残りも読み込んで CSV',
    advancedFailed: '詳細検索を読み込めませんでした。ページを再読み込みしてください。',
    // messages after an action
    savedDropped: (n: number) => `保存データの ${n} 件は壊れていたため除外しました。`,
    saveFailed: '保存できませんでした（このタブの間だけ有効です）。',
    savedInBox: '保存した検索を入力欄に入れました。検索ボタンで実行します。',
    v1Quoted: '「live:true」を引用（並びどおりの一致）に直して入力欄に入れました。',
    v1Kept: '入力欄に入れました。live: の指定は無視され、新着を受け取るかはスイッチで決まります。',
    badLink: '共有リンクの式を読み込めませんでした。',
    shareCopied: '共有リンクをコピーしました（リンクのプレビューに検索式が表示されます）。',
    shareInBar: 'アドレスバーの URL が共有リンクです。',
    exportStopped: '検索が変わったため、書き出しを中止しました。',
    exported: (n: number) => `${n} 件を書き出しました。`,
    exportPartial: (n: number) => `途中までの ${n} 件です。`,
    exportTruncated: (n: number) => `サイズの上限のため ${n} 件までを書き出しました。`,
    addMe: '拡張機能から自分の公開鍵を入れる',
    noMe: '公開鍵を読めませんでした。NIP-07 対応の拡張機能を確かめるか、me:npub1… を検索欄に書いてください。',
    aboutFeed: 'このフィードの内容と作者',
    tooManyToNarrow: '条件が多すぎて、この期間に絞れません（演算子は 8 個まで）。',
    cleared: '保存データを削除しました。',
    langFailed: '表示言語を切り替えられませんでした。ページを再読み込みしてください。'
  },

  intro: {
    /** Before, the part drawn in colour, after. */
    title: ['', 'Nostr', ' の投稿を検索'],
    lead: '日本語の全文検索。語・フレーズ・投稿者・期間・ハッシュタグを組み合わせて探せます。',
    examples: ['猫 写真', '"今日は寒い" since:今週', 't:nostr has:image', '猫 OR 犬 -spam'],
    cheats: [
      ['猫 犬', 'すべて含む'],
      ['猫 OR 犬', 'どちらか'],
      ['-spam', '除外'],
      ['"今日は寒い"', '並びどおり'],
      ['from:npub1…', '投稿者'],
      ['since:今週', '期間（JST）'],
      ['t:nostr', 'ハッシュタグ'],
      ['sort:relevance', '関連度順']
    ] as [string, string][],
    api: 'API の説明（NIP-50・HTTP）',
    feeds: 'フィード',
    stats: '統計'
  },

  help: {
    operators: '演算子',
    basics:
      '`猫 犬` すべて含む ・ `猫 OR 犬` どちらか ・ `-犬` 除外 ・ `"今日は寒い"` 並びどおり（大小・全角半角・かな・空白の数は区別しない） ・ `(…)` グループ',
    keys: '`from:` 投稿者 ・ `to:` 宛先 ・ `reply:` ・ `kind:` ・ `t:` タグ ・ `since: until:`（YYYY-MM-DD、JST。今日・昨日・N日前・今週・先週は検索のときに日付へ直します）・ `has:image|video|url` ・ `site:` ・ `-is:bot`（プロフィールで bot と名乗る投稿者を除く。`is:bot` でその投稿だけ） ・ `sort:relevance`（関連度順）',
    more: '`title:` タイトル ・ `url:` リンク先（途中まででも可） ・ `quote:` この投稿を引用した投稿 ・ `len:>=280` 文字数（URL も数える） ・ `images:>=2` 画像の数 ・ `-has:cw` 閲覧注意を除く ・ `geo:xn76u~5km`（投稿が付けた位置と、その細かさのまま比べます） ・ `client:` ・ `per_author:2`（1 人 2 件まで）',
    reactions:
      '`likes:>=10` いいねした人の数 ・ `reposts:` ・ `zaps:` ・ `replies:` （`>=N` か `<N`。N は 1・2・3・5・10・20・30・50・100…） ・ `sort:top`（反応の多い順） ・ `sort:hot`（最近反応の多い順）。Argus が数えた目安です。だれが反応したかは探せず、表示もしません。',
    feeds:
      '`feed:naddr1…` 名前付きフィード（保存して公開した検索。`feed:naddr1… -from:npub1…` や `feed:… OR feed:…` のように組み合わせられます） ・ `me:npub1…` この検索での自分（`from:me`・`to:me`・`following:me` が指す人。共有リンクとアドレスバーには入りません）',
    lists:
      '`in:naddr1…` 人のリスト（フォローセットかスターターパック）のメンバーの投稿。`-in:` で除けます。リストの naddr だけを貼り付けても検索できます。非公開のメンバーは対象になりません。',
    where: '語は、本文のほかにタイトル・概要・画像の説明からも探します。',
    synonyms:
      '`寿司`（鮨・sushi）のように同じ意味の語が決まっている語は、その語も探し、検索欄の下に示します。`"寿司"` と引用すると書いた語だけを探します。',
    keyboard: 'キー',
    keyboardList:
      '[[/]] 検索欄 ・ [[j]] [[k]] 結果の移動 ・ [[Enter]] 詳細 ・ [[o]] クライアントで開く ・ [[l]] 新着を受け取る ・ [[?]] キーの一覧 ・ [[Esc]] 閉じる',
    completion:
      '検索欄では演算子（`si` → `since:` など）と値を補完します（[[↑]] [[↓]] で選び、[[Enter]] か [[Tab]] で入れる）。',
    settings: '設定',
    limit: '1 回の取得件数',
    bom: 'CSV に BOM を付ける',
    hiddenPause: '非表示のタブでリアルタイムを止める',
    shortcuts: '1 文字のショートカット',
    names: '投稿者の名前を表示（このサーバから kind 0 を読む）',
    context: '返信先・引用元を先に表示（このサーバから読む）',
    images:
      '画像とアイコンを表示（投稿者が指定した画像サーバから直接読み込むため、そのサーバに閲覧者の IP アドレスが伝わります）',
    privacy:
      '検索するたびに、検索式が URL の # の後ろに入ります（開くと検索を実行します）。この形の URL はサーバに送られませんが、ブラウザの履歴・画面共有・コピーには残ります。共有ボタンがコピーするリンク（`/?q=…`）は、リンクのプレビュー（カード）に検索式を出すため、開いたときに検索式がサーバに届きます（開くと # の形に直します）。 また、入力した式は解析のために（URL ではなく POST の本文で）サーバに送られます。',
    clearAll: '保存データをすべて削除',
    semanticNote: '意味検索（つまみ・mode・似た投稿・プロフィール検索）は公開後に使えるようになります。',
    semantic: '意味検索（準備中）',
    semanticRange: 'キーワード ⇄ 意味',
    api: 'API の説明',
    licenses: 'ライセンス'
  },

  v1: {
    title: '旧い形式の保存された検索',
    text: '旧版では `live:true` は普通の語でした。いまの版では廃止された指定として無視します（新着を受け取るかはスイッチで決まります）。どうしますか？',
    asWord: '語として検索（引用に直す。並びどおりの一致に変わります）',
    asIs: 'そのまま使う（指定は無視されます）',
    cancel: '取り消し'
  },

  keys: {
    title: 'キーボード操作',
    box: '検索欄へ',
    next: '次の結果',
    previous: '前の結果',
    open: '選んだ結果の詳細を開く（検索欄では検索）',
    client: '選んだ結果をクライアントで開く',
    live: '新着を受け取るの入り切り',
    suggestions: '検索欄の候補を選ぶ（Enter か Tab で入れる）',
    escape: '候補・画面を閉じる、検索欄から出る',
    list: 'このキーの一覧',
    note: '1 文字のキーはヘルプと設定で止められます。',
    openHelp: 'ヘルプと設定を開く'
  },

  results: {
    fresh: (n: number) => `新着 ${n} 件`,
    gap: (truncated: boolean) =>
      `取りこぼしの可能性があります${truncated ? '（新着が多く、古い分を省きました）' : ''}。`,
    again: '検索し直す',
    none: '該当する投稿がありません',
    spelling: '「`{written}`」は演算子ではなく語として探しました。',
    searchFixed: '`{fixed}` で検索',
    lowerOr: '「どちらか」の `OR` は大文字で書きます（小文字の or は語として探します）。',
    drop: '条件を一つ外して検索:',
    dropOne: '`{term}` を外す',
    otherOrder: { newest: '新しい順で検索し直す', relevance: '関連度順で検索し直す' },
    tips: '語を減らす・`OR` で言い換えを足す・期間を広げる・表記（ひらがな・カタカナ・漢字）を変えるのもお試しください。',
    tipsShort: '条件を減らす・OR を足す・期間を広げるなどをお試しください。',
    list: '検索結果',
    more: 'もっと見る',
    fullNewest: '表示は 1,000 件までです。古い投稿は条件を絞って検索してください。',
    fullRelevance: '関連度順で表示できるのは上位 1,000 件までです。条件を絞って検索してください。',
    end: 'これ以上の結果はありません。',
    unknownOperator: (key: string, planned: boolean, suggestion?: string) =>
      `${key}${planned ? ': はまだ使えません。' : ': は演算子ではありません。'}${suggestion ? `${suggestion}: のことですか？` : '語として探します。'}`
  },

  note: {
    label: (name: string, profile: boolean) => `${name} の${profile ? 'プロフィール' : '投稿'}`,
    details: '詳細',
    open: '開く',
    openTitle: 'Nostr クライアント（njump.me）で開く',
    imageAlt: '投稿の画像',
    imageWarning: '注意が必要な内容',
    imageReveal: 'タップして画像を表示',
    website: 'ウェブ',
    /** After a full link: its host, and what it is. */
    linkHost: (host: string, media?: 'image' | 'video' | null) =>
      `（${media === 'image' ? '画像・' : media === 'video' ? '動画・' : ''}${host}）`,
    replyTo: '返信先',
    quoted: '引用',
    contextDetails: 'この投稿の詳細',
    contextFailed: '読み込めませんでした',
    contextMissing: 'この検索の索引にはありません',
    summary: '概要',
    alt: '説明',
    imageDescription: '画像の説明'
  },

  detail: {
    titles: {
      0: 'プロフィール',
      1: '投稿の詳細',
      20: '画像投稿の詳細',
      42: 'チャンネルの投稿',
      1111: 'コメントの詳細',
      30023: '長文記事',
      other: 'イベントの詳細'
    },
    nip05: 'NIP-05（未検証）: ',
    author: (key: string) => `投稿者 ${key}`,
    byAuthor: 'この投稿者で絞る',
    byTag: (tag: string) => `#${tag} で絞る`,
    thread: 'スレッド全体を表示',
    threadReplies: 'このスレッドの返信を表示',
    copy: 'nevent をコピー',
    copied: 'コピーしました',
    copyFailed: 'コピーできませんでした',
    openClient: 'クライアントで開く',
    similar: '似た投稿（準備中）',
    similarTitle: '意味検索は公開後に使えます',
    raw: '生データ（イベント ID と JSON）',
    rawHidden: '閲覧注意の投稿です。本文を表示すると JSON も表示します。'
  },

  kinds: {
    1: '投稿',
    0: 'プロフィール',
    30023: '長文記事',
    20: '画像投稿',
    1111: 'コメント',
    42: 'チャンネル',
    31890: 'フィード'
  },

  form: {
    keywords: 'キーワード',
    people: '人',
    period: '期間',
    filters: '絞り込み',
    all: { label: 'すべての語', sub: 'AND', placeholder: '猫' },
    phrases: { label: 'フレーズ', sub: '並びどおり', placeholder: '今日は寒い' },
    anyOf: { label: 'いずれかの語', sub: 'OR', placeholder: '犬' },
    exclude: { label: '除外する語', sub: 'NOT', placeholder: 'spam' },
    from: { label: '投稿者', sub: 'npub・hex・NIP-05', placeholder: 'npub1… / name@example.com' },
    following: {
      label: 'フォロー中',
      sub: 'この人がフォローしている人の投稿',
      placeholder: 'npub1… / name@example.com'
    },
    to: { label: '宛先・言及', sub: 'npub・note・nevent', placeholder: 'npub1…' },
    reply: { label: '返信先', sub: 'note・nevent', placeholder: 'note1…' },
    tags: { label: 'ハッシュタグ', sub: '# は不要', placeholder: 'nostr' },
    site: { label: 'サイト', sub: 'リンク先のドメイン', placeholder: 'example.com' },
    url: { label: 'URL', sub: '途中まででも可', placeholder: 'example.com/blog/' },
    title: { label: 'タイトル', sub: '長文記事などの題', placeholder: '日記' },
    quote: { label: '引用元', sub: 'note・nevent・naddr', placeholder: 'nevent1…' },
    len: { label: '文字数', sub: 'URL も数える', placeholder: '>=280・<=20・100..500' },
    geo: { label: '場所', sub: 'geohash（~ の後に半径）', placeholder: 'xn76u・xn76u~5km' },
    geoHint: '場所は、投稿が自分で付けた位置（geohash）と、その細かさのまま比べます。位置のない投稿は出ません。',
    client: { label: 'クライアント', sub: '投稿に使ったアプリ', placeholder: 'amethyst' },
    since: '開始日',
    until: '終了日',
    dateZone: 'JST',
    datePlaceholder: 'YYYY-MM-DD・-7d・今週 など',
    calendar: (label: string) => `${label}をカレンダーで選ぶ`,
    presets: {
      today: '今日',
      yesterday: '昨日',
      thisWeek: '今週',
      lastWeek: '先週',
      days7: '7日前',
      days30: '30日前'
    },
    remove: (label: string) => `${label} を削除`,
    add: '＋ 追加',
    quotedHint: '引用（並びどおりの一致。大小・全角半角・かな・空白の数は区別しない）として検索されます。',
    stale: '式が変わったため、このフォームは反映できません。',
    reopen: '開き直す',
    opaque: (n: number) =>
      `フォームで表せない条件が ${n} 個あります。それらは式の同じ位置にそのまま残ります（検索欄で編集してください）。`,
    kinds: '種類',
    anyKind: 'どれか',
    has: '含む',
    hasAll: 'すべて',
    hasValues: {
      image: '画像',
      video: '動画',
      url: 'リンク',
      audio: '音声',
      cw: '閲覧注意',
      emoji: 'カスタム絵文字',
      hashtag: 'ハッシュタグ'
    },
    language: '言語',
    languageSub: '投稿の本文から判定',
    languageHint: '判定できなかった投稿（短い投稿・記号だけの投稿など）は、言語を指定すると出ません。',
    languages: {
      ja: '日本語',
      en: '英語',
      ko: '韓国語',
      zh: '中国語',
      es: 'スペイン語',
      pt: 'ポルトガル語',
      fr: 'フランス語',
      de: 'ドイツ語',
      ru: 'ロシア語'
    },
    any: '指定しない',
    bots: 'bot',
    botsSub: 'プロフィールで bot と名乗る投稿者',
    botsInclude: '含める',
    botsExclude: '除く（-is:bot）',
    botsOnly: 'bot だけ（is:bot）',
    reactions: '反応',
    likes: 'いいね',
    likesSub: 'した人の数',
    atLeast: (n: string) => `${n} 人以上`,
    fewerThan: (n: string) => `${n} 人未満`,
    perAuthor: '1 人あたりの件数',
    perAuthorMax: '上限',
    perAuthorSub: '1 ページごと',
    noLimit: '制限しない',
    perAuthorN: (n: string) => `1 人 ${n} 件まで`,
    preview: '生成される検索式 ・ 演算子',
    tooMany: '（多すぎます。条件を減らしてください）',
    empty: '（空）',
    cancel: 'キャンセル',
    apply: '式に反映'
  },

  chips: {
    list: '検索条件',
    edit: (label: string, text?: string) => (text === undefined ? `${label}を編集` : `${label} ${text} を編集`),
    remove: (what: string) => `${what} を条件から外す`,
    done: '決定',
    either: 'いずれか',
    not: (label: string) => `除外: ${label}`,
    expression: '式',
    labels: {
      word: '語',
      quote: 'フレーズ',
      near: '近接',
      proximity: '近接',
      prefix: '前方一致',
      tag_prefix: 'タグ前方一致',
      similar: '似た投稿',
      from: '投稿者',
      thread: 'スレッド',
      len: '文字数',
      pow: 'PoW',
      images: '画像の数',
      title: 'タイトル',
      quoting: '引用元',
      emoji: '絵文字',
      client: 'クライアント',
      via: 'ブリッジ元',
      label: 'ラベル',
      geo: '場所',
      url: 'URL',
      reactions: '反応',
      per_author: '1 人あたり',
      mention: '宛先',
      reply: '返信先',
      kind: 'kind',
      tag: 'タグ',
      since: '開始',
      until: '終了',
      has: '含む',
      site: 'サイト',
      mode: 'mode',
      live: 'リアルタイム',
      include: '含める',
      language: '言語',
      following: 'フォロー中',
      feed: 'フィード',
      in: 'リスト',
      me: '自分',
      nsfw: 'NSFW',
      sentiment: '無視',
      domain: '無視'
    },
    is: { reply: '返信', bot: 'bot', quote: '引用', bridged: 'ブリッジ' },
    reactions: { likes: 'いいね', reposts: 'リポスト', zaps: 'zap した人', replies: '返信した人' },
    /** A list of people: its name, and how many it names in public. */
    people: (title: string, people: number) => `${title}（${people} 人）`
  },

  /** The suggestions under the search box: what each key means, and what its values mean. */
  complete: {
    typed: '前に入力した値',
    dates: {
      today: 'JST の今日',
      yesterday: '',
      thisWeek: '月曜から',
      lastWeek: '',
      days7: 'N日前',
      hours24: '今から 24 時間前（-30m・-3h・-7d・-2w）',
      day: 'YYYY-MM-DD'
    },
    keys: {
      'from:': '投稿者（npub・hex・name@domain・domain）',
      'following:': 'この人がフォローしている人の投稿',
      'to:': '宛先（npub・note など）',
      'mention:': '宛先（to: と同じ）',
      'reply:': 'このスレッドへの返信（note・nevent・hex）',
      'thread:': 'スレッド全体（最初の投稿と返信すべて。note・nevent・hex）',
      'is:': '返信・引用・bot かどうか',
      'kind:': '種類',
      't:': 'ハッシュタグ',
      'feed:': '名前付きフィード（naddr）',
      'in:': '人のリストのメンバーの投稿（naddr）',
      'me:': '自分の npub（from:me・following:me などが指す人）',
      'since:': 'この日から（JST）',
      'until:': 'この日まで（JST）',
      'has:': '画像・動画・URL などを含む',
      'site:': '本文のリンクのドメイン',
      'url:': 'この URL（途中まででも可）を含む',
      'title:': 'タイトルの語',
      'quote:': 'この投稿を引用した投稿（note・nevent・naddr・hex）',
      'len:': '文字数（URL も数える）',
      'images:': '画像の数',
      'geo:': '場所（geohash。xn76u~5km で半径）',
      'client:': '投稿に使ったクライアント',
      'emoji:': 'カスタム絵文字の名前',
      'label:': '投稿者が付けたラベル（NIP-32）',
      'via:': '橋渡し元（activitypub・rss など）',
      'pow:': 'PoW（投稿者が示した目標ビット数）',
      'per_author:': '1 人の投稿は N 件まで（1〜10）',
      'likes:': 'いいねした人の数',
      'reposts:': 'リポストした人の数',
      'replies:': '返信した人の数',
      'zaps:': 'zap した人の数',
      'similar:': 'この投稿に似た投稿（note・nevent・hex。関連度順、新着なし）',
      'language:': '言語（ISO 639-1）',
      'sort:': '並び順',
      'mode:': '語の一致・意味の近さ',
      'include:': 'スパムも含める',
      'nsfw:': '閲覧注意の投稿'
    },
    values: {
      'is:': {
        reply: '返信（-is:reply で返信以外）',
        bot: 'bot と名乗る投稿者（-is:bot で bot 以外）',
        quote: '引用している投稿',
        bridged: 'ほかの網から橋渡しされた投稿'
      },
      'has:': {
        image: '画像',
        video: '動画',
        url: 'URL',
        audio: '音声',
        cw: '閲覧注意（-has:cw で除く）',
        emoji: 'カスタム絵文字',
        hashtag: 'ハッシュタグ'
      },
      'len:': { '>=280': '280 文字以上', '<=20': '20 文字以下', '100..500': '100〜500 文字' },
      'images:': { '>=2': '2 枚以上', '1': 'ちょうど 1 枚' },
      'pow:': { '>=20': '20 ビット以上' },
      'per_author:': { '1': '1 人 1 件', '2': '', '3': '' },
      'likes:': people,
      'reposts:': people,
      'replies:': people,
      'zaps:': people,
      'language:': { ja: '日本語', en: '英語', ko: '韓国語', zh: '中国語' },
      'sort:': { newest: '新しい順', relevance: '関連度順', top: '反応の多い順', hot: '最近反応の多い順' },
      'mode:': {
        keyword: '語の一致（既定）',
        hybrid: '語の一致の後に意味の近い投稿',
        semantic: '意味の近さ'
      },
      'include:': { spam: 'スパムの絞り込みを外す' },
      'nsfw:': { false: '隠す（準備中: まだ何も隠しません）', true: '含める（既定）' }
    }
  },

  counts: {
    label: '件数の推移',
    period: '期間',
    loading: '集計中…',
    total: (n: number, bucket: 'hour' | 'day') =>
      `合計 ${count.format(n)} 件（${bucket === 'hour' ? '1 時間ごと' : '1 日ごと（JST）'}）`,
    chart: '区間ごとの件数（矢印キーで区間を選ぶ）',
    picked: (bucket: string, n: number) => `${bucket}: ${n} 件`,
    fromTotal: (since: string, n: number) => `${since} から、合計 ${n} 件`,
    pickedLine: (bucket: string, n: number, hour: boolean) => `${bucket}${hour ? '台' : ''}: ${count.format(n)} 件`,
    narrow: { hour: 'この時間に絞る', day: 'この日に絞る' },
    pickHint: '棒を指すかグラフで矢印キーを押すと、その区間の件数が出ます。',
    byKind: '種類ごと',
    otherKinds: 'その他',
    followingUnknown: 'フォローの一覧を持っていない人がいるため、following: の分は数えていません。',
    note: '式の since:・until: も期間の中で効きます。索引に入った投稿だけを数えます。',
    table: '表で見る',
    tableLabel: '区間ごとの件数の表',
    bucketHead: '区間（JST）',
    countHead: '件数'
  },

  topics: {
    title: '最近の話題',
    none: 'この期間には目立つ話題がありません。',
    share: (n: number, sampled: number) => `期間の投稿 ${sampled} 件のうち ${n} 件`,
    note: (sampled: number) => `期間の投稿から無作為に ${sampled} 件。1 分ごとに更新されます。`
  },

  saved: {
    unavailable: 'このブラウザでは保存できません（ブラウザの保存領域が使えません）。保存は今のタブの間だけ有効です。',
    namePlaceholder: '名前（省略可）',
    nameLabel: '保存する名前',
    save: '今の式を保存',
    nothing: '保存する検索式がありません。',
    done: '保存しました。',
    too_big: 'ファイルが大きすぎます（256 KiB まで）。',
    not_json: 'JSON として読み込めませんでした。',
    imported: (n: number, dropped: number) =>
      `${n} 件を取り込みました${dropped ? `（${dropped} 件は無効のため除外）` : ''}。`,
    newName: '新しい名前',
    rename: '名前',
    remove: '削除',
    removeNamed: (name: string) => `${name} を削除`,
    empty: 'まだありません。',
    asFeed: '今の式をフィードとして公開…',
    export: 'JSON で書き出す',
    import: 'JSON を取り込む'
  },

  /** Named feeds (`/#feeds`): searches published as kind 31890 events. */
  feeds: {
    title: 'フィード',
    lead: 'フィードは、名前を付けて公開した検索です。開くと `feed:naddr1…` の検索になり、新着も届きます。',
    off: 'このサーバではフィードを使えません。',
    about: 'フィードの内容',
    untitled: '（名前なし）',
    by: '作者',
    query: '検索式',
    definition: '定義（このサーバでの読み方は検索時に決まります）',
    unchecked: 'フィードは利用者が公開したもので、Argus は内容を確かめていません。',
    usesMe: 'このフィードは見る人によって結果が変わります。開くときに自分の公開鍵（`me:`）を使います。',
    lists: 'このフィードが使う人のリスト',
    open: '開く',
    copyFeed: '`feed:` をコピー',
    copyLink: 'リンクをコピー',
    copied: 'コピーしました。',
    copyFailed: 'コピーできませんでした。',
    edit: '編集',
    remove: '削除',
    removeAsk: (title: string) => `フィード「${title}」の削除をリレーに依頼します。よろしいですか？`,
    removed: '削除を依頼しました。検索から消えるまで数秒かかります。',
    notEditable: 'ほかのアプリで作った形のため、この画面では編集できません。',
    list: 'フィードの一覧',
    connect: '拡張機能で自分のフィードを表示',
    connectNote: '公開と編集の署名はブラウザの拡張機能（NIP-07）が行います。この画面が秘密鍵を尋ねることはありません。',
    own: '自分のフィード',
    opened: 'この端末で開いたフィード',
    forget: '履歴を消す',
    followed: 'フォロー中の人のフィード',
    find: 'フィードを探す',
    findLabel: 'フィードの名前や説明の語',
    found: '見つかったフィード',
    none: 'ありません。',
    notFound: 'このフィードは見つかりません。削除されたか、まだ索引にありません。',
    failed: {
      limited: 'リクエストが多すぎます。少し待ってください。',
      refused: '読み込めませんでした。',
      unreachable: '接続できませんでした。'
    },
    create: '新しいフィード',
    editTitle: 'フィードを編集',
    name: '名前',
    description: '説明（省略可）',
    dates: '今週・昨日などの語は、保存すると今日から見た日付に固定されます。動く期間は `since:-7d` のように書きます。',
    public:
      'フィードは公開され、誰でも名前・説明・検索式・作者を見られます。削除しても、ほかの場所に写しが残ることがあります。',
    publish: '署名して公開',
    publishing: '公開しています…',
    cancel: 'キャンセル',
    needName: '名前を入力してください。',
    self: 'フィードは自分自身を使えません。',
    published: '公開しました。検索に出るまで数秒かかります。',
    ready: '公開しました。もう開けます。',
    late: '公開しましたが、まだ検索に出ません。しばらくしてから開いてください。',
    sign: {
      none: 'NIP-07 対応の拡張機能が見つかりません。',
      refused: '拡張機能が許可しませんでした。',
      changed: '拡張機能が内容の違う署名を返したため、公開しませんでした。'
    },
    otherKey: '拡張機能の鍵がこのフィードの作者と違います。',
    relayRefused: (reason: string) => `リレーが受け付けませんでした（${reason}）。`,
    noAnswer: 'リレーから応答がありません。公開されたかどうか分かりません。'
  },

  api: { back: '← 検索に戻る', contents: '目次', failed: '読み込めませんでした。ページを再読み込みしてください。' },

  /** Why live updates stopped or never started, and other notes on the running search. */
  notes: {
    unavailable_prefix:
      '前方一致（*）のリアルタイム検索が混み合っているため、新着は受け取れません。結果は表示済みです。前方一致なしで検索すると新着も受け取れます。',
    unavailable_limit:
      'リアルタイムの枠がいっぱいのため、新着は受け取れません。結果は表示済みです。しばらくしてから再度検索してください。',
    unavailable_behind:
      'サーバの索引が遅れているため、新着は受け取れません。結果は表示済みです。しばらくしてから再度検索してください。',
    limit: 'リアルタイムの枠がいっぱいです。しばらくしてから再度お試しください。',
    invalid: 'リアルタイムの指定を受け付けられませんでした（画面の不具合の可能性があります）。',
    unsupported: 'この条件ではリアルタイムを使えません。',
    mismatch: 'リアルタイムの応答が想定と一致しません（画面の不具合の可能性があります）。',
    unknown: 'リアルタイムが停止しました。',
    attempts: '再接続を繰り返したため停止しました。',
    timeout: 'サーバから応答がありません。',
    feed: 'フィードが削除されたか変わったため、新着は止まりました。検索し直してください。',
    list: 'リストが削除されたか変わったため、新着は止まりました。検索し直してください。',
    offset: 'ページの指定（offset:）があるため、新着は受け取れません。',
    tooLongForMore: '式が長いため、続きの結果は読み込めません。',
    formStale: '式が変わったため、詳細検索を開き直してください。'
  },

  /**
   * Failures: the server's fixed codes, and `page_*` for what only the page knows. What can be done
   * about each (retry) is in lib/messages.ts.
   */
  errors: {
    syntax: { title: '検索式に誤りがあります。' },
    invalid_value: { title: '検索式の値または上限（256文字・1,024バイト・演算子8個）に誤りがあります。' },
    positive_required: { title: '検索語、または肯定の条件が必要です。' },
    invalid_live_placement: {
      title: 'リアルタイムの指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。'
    },
    invalid_date: {
      title:
        '期間（since: / until:）は YYYY-MM-DD の日付（JST）、-7d・-3h のような今からの時間、2026-12-20T10:00+09:00 のような時刻、または今日・昨日・N日前・今週・先週で指定してください（newer_than: / older_than: は 2d・3w・1m・1y の形。3,650 日まで）。'
    },
    invalid_proximity: { title: '近さの指定（"A B"~N、AROUND n、BEFORE n）の N は 1〜10 です。' },
    invalid_around: {
      title:
        'AROUND・BEFORE・-AROUND は 2 つの語・"…" の引用・(A OR B) の間に置きます（例: 東京 AROUND 3 タワー、東京 BEFORE タワー）。',
      hint: '語の BEFORE・AROUND を探すときは "BEFORE" のように引用してください。'
    },
    invalid_prefix: {
      title:
        '前方一致（nost*）は英字・数字 3 文字以上、ハッシュタグの前方一致（t:nos*）は 3 文字以上で指定してください。'
    },
    too_many_prefixes: { title: '前方一致（語* と t:タグ*）はそれぞれ式に 1 つまでです。' },
    invalid_similar_placement: {
      title: 'similar: は式全体に 1 つだけです（否定の中や、OR の枝に単独では置けません）。'
    },
    similar_not_found: {
      title: 'similar: の投稿が見つからないか、本文がありません。',
      hint: '検索できる投稿（kind:1 など）の note / nevent / ID を指定してください。'
    },
    unsupported_similar: { title: 'similar: の検索は件数を数えられません。' },
    live_prefix_limit: {
      title: '前方一致のリアルタイム検索が混み合っています。',
      hint: '少し待つか、前方一致（*）なしで検索してください。'
    },
    aggregate_range: { title: '件数の期間が長すぎるか、空です（時間ごとは 14 日、日ごとは 400 日まで）。' },
    aggregate_busy: { title: '件数の集計が混み合っています。', hint: '少し待ってから再試行してください。' },
    invalid_offset_placement: {
      title: 'ページの指定（offset:）は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。'
    },
    offset_requires_websocket: { title: 'ページの指定（offset:）は関連度順の検索では使えません。' },
    invalid_live_value: { title: 'リアルタイムの値は true か false です。' },
    invalid_mode_placement: {
      title: 'mode の指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。'
    },
    invalid_sort_placement: {
      title: '並び順（sort:）の指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。'
    },
    invalid_include_placement: {
      title: 'include:spam の指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。'
    },
    invalid_nsfw_placement: {
      title: 'nsfw: の指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。'
    },
    following_too_large: {
      title:
        'フォローしている人が多すぎて（1 人の一覧は 20,000 人まで、フォロー中は 4 人分まで）、フォロー中での絞り込みができません。'
    },
    invalid_per_author_placement: {
      title: 'per_author: の指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。'
    },
    per_author_with_offset: { title: 'per_author: と offset: は一緒に使えません。' },
    unsupported_operator: {
      title: 'この演算子は、このサーバではまだ使えません。',
      hint: 'ほかの条件では今までどおり検索できます。'
    },
    feed_not_found: {
      title: 'フィードが見つかりません。',
      hint: '削除されたか、まだ索引にありません。公開した直後なら、数秒待ってから再試行してください。'
    },
    invalid_feed: { title: 'フィードの定義が壊れているか、何も選びません。' },
    unsupported_feed: { title: 'このフィードは、Argus で検索できない条件を使っています。' },
    feed_too_large: { title: 'フィードを含めた条件が多すぎます（条件 64 個、フィード 8 個、following: 8 個まで）。' },
    feed_too_deep: { title: 'フィードの入れ子が深すぎます（3 段まで）。' },
    feed_cycle: { title: 'このフィードは自分自身を使っています。' },
    list_not_found: {
      title: 'リストが見つかりません。',
      hint: '削除されたか、まだ索引にありません。公開した直後なら、数秒待ってから再試行してください。'
    },
    list_empty: {
      title: 'このリストには公開のメンバーがいません。',
      hint: '非公開のメンバーは暗号化されていて、Argus には読めません。'
    },
    list_too_large: { title: 'リストが多すぎるか、大きすぎます（1 回の検索で 8 個、合わせて 40,000 人まで）。' },
    me_required: {
      title: 'この検索は、見る人（me）によって結果が変わります。',
      hint: '検索欄に me: と自分の npub を足してください（例: me:npub1…）。'
    },
    invalid_me_placement: {
      title: 'me: の指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。'
    },
    invalid_step: {
      title: 'likes:・reposts:・zaps:・replies: は >=N か <N で、N は決まった数だけです。',
      hint: '使える数: 1、2、3、5、10、20、30、50、100、200、300、500、1000、2000、3000、5000、10000、20000。'
    },
    sort_needs_keywords: {
      title: 'sort:top と sort:hot は、意味検索・ハイブリッド・similar: と一緒に使えません。'
    },
    too_many_bot_filters: { title: 'is:bot は 1 回の検索で 4 つまでです。' },
    unsupported_has_zap: { title: 'has:zap はまだ使えません。' },
    unsupported_mode: { title: 'この検索モード（意味検索・ハイブリッド）はまだ使えません。' },
    invalid_mode: { title: '意味検索には検索語が必要です。プロフィール（kind:0）と投稿は一緒に探せません。' },
    semantic_busy: { title: '意味検索が混み合っています。', hint: '少し待ってから再試行してください。' },
    semantic_unavailable: {
      title: '意味検索は索引の準備ができるまで使えません。',
      hint: 'キーワード検索は使えます。'
    },
    invalid_request: { title: 'リクエストを処理できませんでした。' },
    invalid_cursor: { title: '続きを読み込めませんでした。最初から検索し直してください。' },
    cursor_expired: { title: '続きの有効期限（約120秒）が切れました。最初から検索し直してください。' },
    cursor_generation_unavailable: {
      title: '索引が更新され、続きを同じ状態で読めません。最初から検索し直してください。'
    },
    query_too_expensive: { title: '検索が重すぎます。条件を絞ってください。' },
    result_too_large: { title: '結果が大きすぎます。件数を減らしてください。' },
    live_requires_websocket: { title: 'リアルタイムの指定が通常の検索に混ざりました（画面の不具合です）。' },
    rate_limited: { title: 'リクエストが多すぎます。', hint: '少し待つと再試行できます。' },
    busy: { title: '混み合っています。', hint: '少し待ってから再試行してください。' },
    snapshot_unavailable: { title: '索引を読み込めませんでした。少し待ってから再試行してください。' },
    request_timeout: { title: '応答が間に合いませんでした。' },
    not_acceptable: { title: 'この画面を表示できません。' },
    page_unprocessable: { title: 'この検索は実行できません。' },
    page_unreachable: { title: '接続できませんでした。' },
    page_grammar: { title: 'サーバの検索文法の版がこの画面と合いません。' },
    page_unexpected: { title: '予期しないエラーが起きました。' },
    page_empty: { title: '検索語を入力してください。' },
    page_live_only: { title: '検索語を入力してください（リアルタイムの指定だけでは検索できません）。' },
    page_more_failed: { title: '続きを読み込めませんでした。' },
    page_refused: { title: '検索式を受け付けられませんでした。' },
    page_server_busy: { title: 'サーバが混み合っています。しばらくしてから再度お試しください。' },
    page_no_answer: { title: 'サーバに接続できないか、応答がありません。' },
    page_search_failed: { title: '検索できませんでした。' },
    page_search_unsupported: { title: '検索できませんでした。' },
    page_wait: { title: 'リクエストが多すぎます。', hint: '少し待ってから再試行してください。' },
    page_counts_failed: { title: '件数を読み込めませんでした。' },
    page_topics_failed: { title: '話題を読み込めませんでした。' }
  }
};

export type Dict = typeof ja;
export default ja;
