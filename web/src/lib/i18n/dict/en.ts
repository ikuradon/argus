// English texts, written for Nostr readers (NIP terms, not word for word from the Japanese).
// Dates in Argus are days in Japan (JST, UTC+9): every text about a date says so.

import type { Dict } from './ja';

const count = new Intl.NumberFormat('en-US');
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const month = (m: number) => MONTHS[m - 1] ?? String(m);
/** `1 post`, `1,234 posts`. */
const posts = (n: number) => `${count.format(n)} ${n === 1 ? 'post' : 'posts'}`;
const two = (n: number) => String(n).padStart(2, '0');

const people = { '>=1': 'at least 1 person', '>=10': '10 or more people', '>=100': '100 or more people' };
/** The placement rule every query-wide setting shares. */
const once = (what: string) =>
  `${what} can appear only once in a query. It can’t be negated or be a whole OR branch by itself.`;

const en: Dict = {
  meta: {
    title: 'Argus — Nostr search',
    description:
      'Full-text search for Nostr posts, with strong Japanese support. Combine words, phrases, authors, dates and hashtags.'
  },
  apiDoc: '.en',
  dateWords: false,

  number: (n) => count.format(n),
  date: {
    monthDay: (m, day) => `${month(m)} ${day} (JST)`,
    full: (year, m, day) => `${month(m)} ${day}, ${year} (JST)`,
    bucketDay: (year, m, day) => `${month(m)} ${day}, ${year}`,
    bucketHour: (m, day, hour) => `${month(m)} ${day}, ${two(hour)}:00`,
    now: 'just now',
    minutesAgo: (n) => `${n} min ago`,
    hoursAgo: (n) => `${n} hr ago`,
    daysAgo: (n) => (n === 1 ? '1 day ago' : `${n} days ago`)
  },

  common: {
    close: 'Close',
    search: 'Search',
    searching: 'Searching…',
    loading: 'Loading…',
    retry: 'Try again',
    restart: 'Start the search over',
    language: 'Display language',
    helpAndSettings: 'Help and settings',
    advanced: 'Advanced search',
    savedSearches: 'Saved searches',
    order: 'Sort order',
    newest: 'Newest',
    relevance: 'Relevance',
    top: 'Most reactions',
    hot: 'Trending',
    contentWarning: 'Content warning',
    reveal: (withImages) => (withImages ? 'Show text and images' : 'Show text'),
    image: 'Image',
    video: 'Video',
    unverified: '(not verified)',
    ranges: { '1h': '1 hour', '6h': '6 hours', '24h': '24 hours', '7d': '7 days', '30d': '30 days', '1y': '1 year' }
  },

  app: {
    skip: 'Skip to content',
    h1: 'Argus search',
    boxLabel: 'Search query',
    placeholder: 'Search Nostr (e.g. cat -dog since:-7d)',
    suggestions: 'Operator suggestions',
    share: 'Share link',
    live: 'Live updates',
    liveState: {
      idle: 'Off',
      connecting: 'Connecting…',
      syncing: 'Subscribing…',
      live: 'Live',
      backoff: 'Waiting to reconnect',
      paused: 'Paused (too many requests)',
      stopped: 'Off',
      failed: 'Stopped (error)'
    },
    liveOff: 'This server doesn’t offer live updates.',
    liveNotRelevance: 'Live updates need the newest-first order.',
    reconnect: 'Reconnect',
    errorNear: (text) => ` (near “${text}”)`,
    fixOperator: 'Change to `{key}:`',
    synonyms: (word, others) => `“${word}” also finds ${others.join(', ')}.`,
    onlyThisWord: 'Search only this word',
    ignored: 'Some terms are ignored (the gray chips).',
    limitsUnknown: 'Couldn’t read the server’s limits. Using safe defaults, without live updates.',
    countShown: (n, more) => `Showing ${posts(n)}${more ? ' (more available)' : ''}`,
    countSearching: 'Searching',
    pauseStarted: (s) => `The server asked for a pause. Requests resume in about ${s} seconds.`,
    pauseSoon: 'Requests resume in less than 10 seconds.',
    pauseDone: 'Requests can be sent again.',
    paused: 'The server asked for a pause in requests.',
    secondsLeft: (s) => `${s} s left`,
    retrying: (s, attempt) => `The server is busy. Retrying in ${s} s (${attempt}/2).`,
    technical: 'Technical details',
    results: (n) => posts(n),
    total: (n, approximate) => ` of ${approximate ? 'about ' : ''}${count.format(n)}`,
    more: 'More available',
    countGraph: 'Post counts',
    csvAll: 'Load the rest and export CSV',
    advancedFailed: 'Couldn’t load the advanced search. Please reload the page.',
    savedDropped: (n) => `Skipped ${n} damaged saved ${n === 1 ? 'search' : 'searches'}.`,
    saveFailed: 'Couldn’t save. This change lasts only until you close the tab.',
    savedInBox: 'The saved search is in the search box. Press Search to run it.',
    v1Quoted: 'The query is in the search box, with “live:true” quoted so that it’s searched as text.',
    v1Kept: 'The query is in the search box. live: is ignored; the switch decides whether new posts arrive.',
    badLink: 'Couldn’t read the query in this link.',
    shareCopied: 'Link copied. Link previews will show the query.',
    shareInBar: 'The URL in the address bar is the link to share.',
    exportStopped: 'The search changed, so the export was stopped.',
    exported: (n) => `Exported ${posts(n)}.`,
    exportPartial: (n) => ` Not all results could be loaded; the first ${count.format(n)} are included.`,
    exportTruncated: (n) => ` Only the first ${count.format(n)} fit the size limit.`,
    addMe: 'Fill in my public key from my extension',
    noMe: 'Couldn’t read your public key. Check your NIP-07 extension, or type me:npub1… in the search box.',
    aboutFeed: 'What this feed is and who made it',
    tooManyToNarrow: 'Too many conditions to add this period (a query can have up to 8 operators).',
    cleared: 'All saved data was deleted.',
    langFailed: 'Couldn’t switch the language. Please reload the page.'
  },

  intro: {
    title: ['Search ', 'Nostr', ' posts'],
    lead: 'Full-text search with strong Japanese support. Combine words, phrases, authors, dates and hashtags.',
    examples: ['bitcoin lightning', '"good morning" since:-7d', 't:nostr has:image', 'cat OR dog -spam'],
    cheats: [
      ['cat dog', 'Both words'],
      ['cat OR dog', 'Either word'],
      ['-spam', 'Leave out'],
      ['"good morning"', 'Exact phrase'],
      ['from:npub1…', 'Author'],
      ['since:-7d', 'Last 7 days, or a date in JST'],
      ['t:nostr', 'Hashtag'],
      ['sort:relevance', 'Best matches first']
    ],
    api: 'API guide (NIP-50, HTTP)',
    feeds: 'Feeds',
    stats: 'Statistics'
  },

  help: {
    operators: 'Operators',
    basics:
      '`cat dog` both words · `cat OR dog` either word · `-dog` leave out · `"good morning"` words in this order (letter case, full or half width, kana type and spacing don’t matter) · `(…)` group',
    keys: '`from:` author · `to:` mentions · `reply:` replies in a thread · `kind:` · `t:` hashtag · `since:` `until:` a day as YYYY-MM-DD, counted in Japan time (JST, UTC+9), or a time before now such as `-7d` or `-3h` · `has:image|video|url` · `site:` domain of a link · `-is:bot` leaves out authors whose profile says they’re a bot (`is:bot` finds only them) · `sort:relevance` best matches first',
    more: '`title:` title · `url:` a link, or how it starts · `quote:` posts quoting this one · `len:>=280` length in characters, URLs included · `images:>=2` number of images · `-has:cw` leaves out content warnings · `geo:xn76u~5km` a geohash and radius, compared at the precision the post itself gives · `client:` · `per_author:2` at most 2 posts per author',
    reactions:
      '`likes:>=10` people who liked it · `reposts:` · `zaps:` · `replies:` (use `>=N` or `<N`, where N is 1, 2, 3, 5, 10, 20, 30, 50, 100…) · `sort:top` most reactions first · `sort:hot` recent posts with many reactions first. These are Argus’s own estimates. You can’t search for who reacted, and it’s never shown.',
    feeds:
      '`feed:naddr1…` a named feed, which is a search someone published (combine it: `feed:naddr1… -from:npub1…`, `feed:… OR feed:…`) · `me:npub1…` who you are in this search: `from:me`, `to:me` and `following:me` mean this person. It’s left out of share links and the address bar.',
    lists:
      '`in:naddr1…` posts by members of a list of people (a follow set or a starter pack); `-in:` leaves them out. You can also paste just the list’s naddr. Private members aren’t included.',
    where: 'Words are also searched in titles, summaries and image descriptions.',
    synonyms:
      'Some words have known synonyms: `寿司` also finds 鮨 and sushi. They’re listed under the search box. Put the word in quotes, as in `"寿司"`, to search only for what you wrote.',
    keyboard: 'Keyboard',
    keyboardList:
      '[[/]] search box · [[j]] [[k]] next and previous result · [[Enter]] details · [[o]] open in a client · [[l]] live updates · [[?]] all shortcuts · [[Esc]] close',
    completion:
      'The search box completes operators (`si` → `since:`) and their values. Choose with [[↑]] [[↓]], accept with [[Enter]] or [[Tab]].',
    settings: 'Settings',
    limit: 'Results per page',
    bom: 'Add a BOM to CSV files',
    hiddenPause: 'Pause live updates while the tab is hidden',
    shortcuts: 'Single-key shortcuts',
    names: 'Show author names (reads kind 0 from this server)',
    context: 'Show the post being replied to or quoted (reads it from this server)',
    images:
      'Show images and avatars (they load directly from the image hosts authors chose, so those hosts see your IP address)',
    privacy:
      'Each search puts its query after the # in the URL, and opening that URL runs the search. That part is never sent to the server, but it stays in your browser history and in anything you copy or show on screen. The share button copies a different link (`/?q=…`) so that link previews can show the query; opening it sends the query to the server, and the page then changes it to the # form. What you type is also sent to the server to be parsed, in a POST body rather than in the URL.',
    clearAll: 'Delete all saved data',
    semanticNote: 'Semantic search (the slider, modes, similar posts and profile search) is coming later.',
    semantic: 'Semantic search (coming later)',
    semanticRange: 'Keywords ⇄ meaning',
    api: 'API guide',
    licenses: 'Licenses'
  },

  v1: {
    title: 'Search saved in an old format',
    text: 'In the old version, `live:true` was an ordinary word. Now it’s a retired setting that is ignored (the switch decides whether new posts arrive). What would you like to do?',
    asWord: 'Search for it as text (adds quotes)',
    asIs: 'Use it as it is (live: is ignored)',
    cancel: 'Cancel'
  },

  keys: {
    title: 'Keyboard shortcuts',
    box: 'Go to the search box',
    next: 'Next result',
    previous: 'Previous result',
    open: 'Open the selected result (in the search box: search)',
    client: 'Open the selected result in a client',
    live: 'Turn live updates on or off',
    suggestions: 'Choose a suggestion in the search box (Enter or Tab accepts it)',
    escape: 'Close suggestions or a dialog, leave the search box',
    list: 'Show this list',
    note: 'You can turn off single-key shortcuts in Help and settings.',
    openHelp: 'Open Help and settings'
  },

  results: {
    fresh: (n) => (n === 1 ? '1 new post' : `${count.format(n)} new posts`),
    gap: (truncated) =>
      `Some posts may be missing${truncated ? ' (too many arrived at once, so the oldest were dropped)' : ''}. `,
    again: 'Search again',
    none: 'No posts found',
    spelling: '`{written}` was searched as a word, not as an operator. ',
    searchFixed: 'Search `{fixed}`',
    lowerOr: 'To match either word, write `OR` in capitals. A lowercase “or” is searched as a word.',
    drop: 'Search again without one condition:',
    dropOne: 'Remove `{term}`',
    otherOrder: { newest: 'Search again, newest first', relevance: 'Search again, best matches first' },
    tips: 'You can also use fewer words, add alternatives with `OR`, widen the dates or try another spelling (for Japanese: hiragana, katakana or kanji).',
    tipsShort: 'Try fewer conditions, alternatives with OR, or a wider date range.',
    list: 'Search results',
    more: 'Show more',
    fullNewest: 'The list holds up to 1,000 posts. Narrow the search to reach older ones.',
    fullRelevance: 'Relevance order shows the top 1,000 posts. Narrow the search to see others.',
    end: 'No more results.',
    unknownOperator: (key, planned, suggestion) =>
      `${key}: ${planned ? 'isn’t available yet.' : 'isn’t an operator.'} ${suggestion ? `Did you mean ${suggestion}:?` : 'It’s searched as a word.'}`
  },

  note: {
    label: (name, profile) => `${profile ? 'Profile of' : 'Post by'} ${name}`,
    details: 'Details',
    open: 'Open',
    openTitle: 'Open in a Nostr client (njump.me)',
    imageAlt: 'Image in the post',
    imageWarning: 'Sensitive content',
    imageReveal: 'Tap to show the images',
    website: 'Website',
    linkHost: (host, media) => `(${media === 'image' ? 'image, ' : media === 'video' ? 'video, ' : ''}${host})`,
    replyTo: 'Reply to',
    quoted: 'Quoting',
    contextDetails: 'Details of this post',
    contextFailed: 'Couldn’t load this post',
    contextMissing: 'Not in the Argus index',
    summary: 'Summary',
    alt: 'Description',
    imageDescription: 'Image description'
  },

  detail: {
    titles: {
      0: 'Profile',
      1: 'Post details',
      20: 'Picture post details',
      42: 'Channel message',
      1111: 'Comment details',
      30023: 'Article',
      other: 'Event details'
    },
    nip05: 'NIP-05 (not verified): ',
    author: (key) => `Author ${key}`,
    byAuthor: 'Only this author',
    byTag: (tag) => `Only #${tag}`,
    thread: 'Show the whole thread',
    threadReplies: 'Show replies in this thread',
    copy: 'Copy nevent',
    copied: 'Copied',
    copyFailed: 'Couldn’t copy',
    openClient: 'Open in a client',
    similar: 'Similar posts (coming later)',
    similarTitle: 'Semantic search is coming later',
    raw: 'Raw data (event ID and JSON)',
    rawHidden: 'This post has a content warning. Show its text to see the JSON too.'
  },

  kinds: { 1: 'Post', 0: 'Profile', 30023: 'Article', 20: 'Picture', 1111: 'Comment', 42: 'Channel', 31890: 'Feed' },

  form: {
    keywords: 'Words',
    people: 'People',
    period: 'Dates (Japan time)',
    filters: 'Filters',
    all: { label: 'All of these', sub: 'AND', placeholder: 'cat' },
    phrases: { label: 'Exact phrase', sub: 'in this order', placeholder: 'good morning' },
    anyOf: { label: 'Any of these', sub: 'OR', placeholder: 'dog' },
    exclude: { label: 'None of these', sub: 'NOT', placeholder: 'spam' },
    from: { label: 'Author', sub: 'npub, hex or NIP-05', placeholder: 'npub1… / name@example.com' },
    following: {
      label: 'Followed by',
      sub: 'posts by people this person follows',
      placeholder: 'npub1… / name@example.com'
    },
    to: { label: 'Mentions', sub: 'npub, note or nevent', placeholder: 'npub1…' },
    reply: { label: 'Replies to', sub: 'note or nevent', placeholder: 'note1…' },
    tags: { label: 'Hashtag', sub: 'without #', placeholder: 'nostr' },
    site: { label: 'Site', sub: 'domain of a link', placeholder: 'example.com' },
    url: { label: 'URL', sub: 'or how it starts', placeholder: 'example.com/blog/' },
    title: { label: 'Title', sub: 'of articles and such', placeholder: 'diary' },
    quote: { label: 'Quotes', sub: 'note, nevent or naddr', placeholder: 'nevent1…' },
    len: { label: 'Length', sub: 'characters, with URLs', placeholder: '>=280, <=20 or 100..500' },
    geo: { label: 'Place', sub: 'geohash, ~ and a radius', placeholder: 'xn76u or xn76u~5km' },
    geoHint:
      'Places are compared with the location (geohash) a post gives itself, at the precision it gives. Posts without a location aren’t found.',
    client: { label: 'Client', sub: 'app used to post', placeholder: 'amethyst' },
    since: 'From',
    until: 'To',
    dateZone: 'day in JST (UTC+9)',
    datePlaceholder: 'YYYY-MM-DD or -7d',
    calendar: (label) => `${label}: pick a day in JST`,
    presets: {
      today: 'Today',
      yesterday: 'Yesterday',
      thisWeek: 'This week',
      lastWeek: 'Last week',
      days7: '7 days ago',
      days30: '30 days ago'
    },
    remove: (label) => `Remove ${label}`,
    add: '+ Add',
    quotedHint:
      'Searched as a quoted phrase, in this order. Letter case, full or half width, kana type and spacing don’t matter.',
    stale: 'The query has changed, so this form can’t be applied.',
    reopen: 'Open it again',
    opaque: (n) =>
      `${n === 1 ? '1 condition doesn’t' : `${n} conditions don’t`} fit this form. ${n === 1 ? 'It stays' : 'They stay'} in the query as written; edit ${n === 1 ? 'it' : 'them'} in the search box.`,
    kinds: 'Type',
    anyKind: 'any of these',
    has: 'Contains',
    hasAll: 'all of these',
    hasValues: {
      image: 'Image',
      video: 'Video',
      url: 'Link',
      audio: 'Audio',
      cw: 'Content warning',
      emoji: 'Custom emoji',
      hashtag: 'Hashtag'
    },
    language: 'Language',
    languageSub: 'detected from the text',
    languageHint: 'Posts whose language couldn’t be detected (very short or only symbols) aren’t found.',
    languages: {
      ja: 'Japanese',
      en: 'English',
      ko: 'Korean',
      zh: 'Chinese',
      es: 'Spanish',
      pt: 'Portuguese',
      fr: 'French',
      de: 'German',
      ru: 'Russian'
    },
    any: 'Any',
    bots: 'Bots',
    botsSub: 'authors whose profile says bot',
    botsInclude: 'Include',
    botsExclude: 'Leave out (-is:bot)',
    botsOnly: 'Only bots (is:bot)',
    reactions: 'Reactions',
    likes: 'Likes',
    likesSub: 'number of people',
    atLeast: (n) => (n === '1' ? 'At least 1 person' : `${n} or more people`),
    fewerThan: (n) => `Fewer than ${n}`,
    perAuthor: 'Posts per author',
    perAuthorMax: 'At most',
    perAuthorSub: 'on each page',
    noLimit: 'No limit',
    perAuthorN: (n) => `${n} per author`,
    preview: 'Query · operators',
    tooMany: ' (too many: remove some conditions)',
    empty: '(empty)',
    cancel: 'Cancel',
    apply: 'Put in search box'
  },

  chips: {
    list: 'Search conditions',
    edit: (label, text) => (text === undefined ? `Edit ${label}` : `Edit ${label} ${text}`),
    remove: (what) => `Remove ${what}`,
    done: 'OK',
    either: 'Any of',
    not: (label) => `Not: ${label}`,
    expression: 'Query',
    labels: {
      word: 'Word',
      quote: 'Phrase',
      near: 'Near',
      proximity: 'Near',
      prefix: 'Starts with',
      tag_prefix: 'Hashtag starts with',
      similar: 'Similar to',
      from: 'Author',
      thread: 'Thread',
      len: 'Length',
      pow: 'PoW',
      images: 'Images',
      title: 'Title',
      quoting: 'Quotes',
      emoji: 'Emoji',
      client: 'Client',
      via: 'Bridged from',
      label: 'Label',
      geo: 'Place',
      url: 'URL',
      reactions: 'Reactions',
      per_author: 'Per author',
      mention: 'Mentions',
      reply: 'Replies to',
      kind: 'kind',
      tag: 'Hashtag',
      since: 'From (JST)',
      until: 'To (JST)',
      has: 'Contains',
      site: 'Site',
      mode: 'mode',
      live: 'Live',
      include: 'Include',
      language: 'Language',
      following: 'Followed by',
      feed: 'Feed',
      in: 'List',
      me: 'You',
      nsfw: 'NSFW',
      sentiment: 'Ignored',
      domain: 'Ignored'
    },
    is: { reply: 'Reply', bot: 'Bot', quote: 'Quote', bridged: 'Bridged' },
    reactions: { likes: 'Likes', reposts: 'Reposts', zaps: 'Zappers', replies: 'Repliers' },
    people: (title, people) => `${title} (${people === 1 ? '1 person' : `${count.format(people)} people`})`
  },

  complete: {
    typed: 'used before',
    dates: {
      today: 'today (JST)',
      yesterday: 'yesterday (JST)',
      thisWeek: 'this week, from Monday (JST)',
      lastWeek: 'last week (JST)',
      days7: '7 days ago (JST)',
      hours24: '24 hours before now (also -30m, -3h, -7d, -2w)',
      day: 'YYYY-MM-DD (JST)'
    },
    keys: {
      'from:': 'author (npub, hex, name@domain or domain)',
      'following:': 'posts by people this person follows',
      'to:': 'mentions of an npub, note and so on',
      'mention:': 'same as to:',
      'reply:': 'replies in this thread (note, nevent or hex)',
      'thread:': 'a whole thread, first post included (note, nevent or hex)',
      'is:': 'reply, quote, bot or bridged',
      'kind:': 'event kind',
      't:': 'hashtag',
      'feed:': 'a named feed (naddr)',
      'in:': 'posts by members of a list of people (naddr)',
      'me:': 'your npub: who from:me, following:me and so on mean',
      'since:': 'from this day (JST) or time',
      'until:': 'up to this day (JST) or time',
      'has:': 'contains an image, video, URL…',
      'site:': 'domain of a link in the post',
      'url:': 'contains this URL (or one starting with it)',
      'title:': 'word in the title',
      'quote:': 'posts quoting this one (note, nevent, naddr or hex)',
      'len:': 'length in characters, URLs included',
      'images:': 'number of images',
      'geo:': 'place (geohash; xn76u~5km adds a radius)',
      'client:': 'client used to post',
      'emoji:': 'name of a custom emoji',
      'label:': 'label the author gave the post (NIP-32)',
      'via:': 'bridged from (activitypub, rss…)',
      'pow:': 'proof of work (target bits the author committed to)',
      'per_author:': 'at most N posts per author (1–10)',
      'likes:': 'people who liked it',
      'reposts:': 'people who reposted it',
      'replies:': 'people who replied',
      'zaps:': 'people who zapped it',
      'similar:': 'posts like this one (note, nevent or hex; by relevance, no live updates)',
      'language:': 'language (ISO 639-1)',
      'sort:': 'sort order',
      'mode:': 'match words or meaning',
      'include:': 'include spam too',
      'nsfw:': 'posts with a content warning'
    },
    values: {
      'is:': {
        reply: 'replies (-is:reply leaves them out)',
        bot: 'authors who say they’re a bot (-is:bot leaves them out)',
        quote: 'posts that quote another',
        bridged: 'posts bridged from another network'
      },
      'has:': {
        image: 'image',
        video: 'video',
        url: 'URL',
        audio: 'audio',
        cw: 'content warning (-has:cw leaves them out)',
        emoji: 'custom emoji',
        hashtag: 'hashtag'
      },
      'len:': {
        '>=280': '280 characters or more',
        '<=20': '20 characters or fewer',
        '100..500': '100 to 500 characters'
      },
      'images:': { '>=2': '2 or more', '1': 'exactly 1' },
      'pow:': { '>=20': '20 bits or more' },
      'per_author:': { '1': '1 post per author', '2': '', '3': '' },
      'likes:': people,
      'reposts:': people,
      'replies:': people,
      'zaps:': people,
      'language:': { ja: 'Japanese', en: 'English', ko: 'Korean', zh: 'Chinese' },
      'sort:': {
        newest: 'newest first',
        relevance: 'best matches first',
        top: 'most reactions first',
        hot: 'recent posts with many reactions first'
      },
      'mode:': {
        keyword: 'match words (default)',
        hybrid: 'word matches, then posts close in meaning',
        semantic: 'closest in meaning'
      },
      'include:': { spam: 'turn off the spam filter' },
      'nsfw:': { false: 'hide (not active yet: nothing is hidden)', true: 'include (default)' }
    }
  },

  counts: {
    label: 'Post counts over time',
    period: 'Period',
    loading: 'Counting…',
    total: (n, bucket) => `${posts(n)} in total (per ${bucket}, JST)`,
    chart: 'Posts per interval (choose one with the arrow keys)',
    picked: (bucket, n) => `${bucket}: ${posts(n)}`,
    fromTotal: (since, n) => `From ${since}, ${posts(n)} in total`,
    pickedLine: (bucket, n) => `${bucket} (JST): ${posts(n)}`,
    narrow: { hour: 'Only this hour', day: 'Only this day' },
    pickHint: 'Point at a bar, or focus the chart and use the arrow keys, to see its count.',
    byKind: 'By type',
    otherKinds: 'Other',
    followingUnknown: 'Argus doesn’t have everyone’s follow list, so posts for some following: terms aren’t counted.',
    note: 'since: and until: in the query still apply within the period. Only posts in the index are counted.',
    table: 'Show as a table',
    tableLabel: 'Table of posts per interval',
    bucketHead: 'Interval (JST)',
    countHead: 'Posts'
  },

  topics: {
    title: 'Trending now',
    none: 'Nothing stands out in this period.',
    share: (n, sampled) => `In ${count.format(n)} of ${posts(sampled)} sampled`,
    note: (sampled) => `From a random sample of ${posts(sampled)} in this period. Updated every minute.`
  },

  saved: {
    unavailable:
      'This browser doesn’t allow saving (its storage is unavailable). Saved searches last only until you close the tab.',
    namePlaceholder: 'Name (optional)',
    nameLabel: 'Name for the saved search',
    save: 'Save this query',
    nothing: 'There’s no query to save.',
    done: 'Saved.',
    too_big: 'The file is too large (up to 256 KiB).',
    not_json: 'Couldn’t read the file as JSON.',
    imported: (n, dropped) =>
      `Imported ${n} ${n === 1 ? 'search' : 'searches'}${dropped ? ` (${dropped} invalid, skipped)` : ''}.`,
    newName: 'New name',
    rename: 'Rename',
    remove: 'Delete',
    removeNamed: (name) => `Delete ${name}`,
    empty: 'Nothing saved yet.',
    asFeed: 'Publish this query as a feed…',
    export: 'Export as JSON',
    import: 'Import JSON'
  },

  feeds: {
    title: 'Feeds',
    lead: 'A feed is a search published under a name. Opening it searches for `feed:naddr1…`, and new posts keep coming in.',
    off: 'This server doesn’t support feeds.',
    about: 'About this feed',
    untitled: '(no name)',
    by: 'By',
    query: 'Query',
    definition: 'Definition (this server decides how to read it when you search)',
    unchecked: 'Anyone can publish a feed. Argus hasn’t checked this one.',
    usesMe: 'This feed gives each reader different results. Opening it uses your public key (`me:`).',
    lists: 'Lists of people this feed uses',
    open: 'Open',
    copyFeed: 'Copy `feed:`',
    copyLink: 'Copy link',
    copied: 'Copied.',
    copyFailed: 'Couldn’t copy.',
    edit: 'Edit',
    remove: 'Delete',
    removeAsk: (title: string) => `Ask the relay to delete the feed “${title}”?`,
    removed: 'Deletion requested. The feed leaves search in a few seconds.',
    notEditable: 'Another app made this feed in a form that can’t be edited here.',
    list: 'All feeds',
    connect: 'Show my feeds with my extension',
    connectNote:
      'Your browser extension (NIP-07) signs what you publish and edit. This page never asks for a private key.',
    own: 'Your feeds',
    opened: 'Feeds opened on this device',
    forget: 'Clear this list',
    followed: 'Feeds by people you follow',
    find: 'Find feeds',
    findLabel: 'Words in a feed’s name or description',
    found: 'Feeds found',
    none: 'None.',
    notFound: 'This feed wasn’t found. It was deleted, or it isn’t indexed yet.',
    failed: {
      limited: 'Too many requests. Please wait a moment.',
      refused: 'Couldn’t load.',
      unreachable: 'Couldn’t connect.'
    },
    create: 'New feed',
    editTitle: 'Edit feed',
    name: 'Name',
    description: 'Description (optional)',
    dates: 'Words for dates are saved as the days they mean today. For a period that moves, write `since:-7d`.',
    public:
      'Feeds are public: anyone can see the name, description, query and author. Copies may remain elsewhere after you delete one.',
    publish: 'Sign and publish',
    publishing: 'Publishing…',
    cancel: 'Cancel',
    needName: 'Enter a name.',
    self: 'A feed can’t use itself.',
    published: 'Published. It takes a few seconds to reach search.',
    ready: 'Published and ready to open.',
    late: 'Published, but it hasn’t reached search yet. Try opening it later.',
    sign: {
      none: 'No NIP-07 extension was found.',
      refused: 'The extension didn’t allow it.',
      changed: 'The extension signed something different, so nothing was published.'
    },
    otherKey: 'Your extension’s key isn’t the author of this feed.',
    relayRefused: (reason: string) => `The relay refused it (${reason}).`,
    noAnswer: 'The relay didn’t answer. The event may or may not have been published.'
  },

  api: { back: '← Back to search', contents: 'Contents', failed: 'Couldn’t load the guide. Please reload the page.' },

  notes: {
    unavailable_prefix:
      'Live updates for prefix searches (*) are at capacity, so new posts won’t arrive. The results are complete. Search without the prefix to get live updates.',
    unavailable_limit:
      'Live updates are at capacity, so new posts won’t arrive. The results are complete. Search again later to get live updates.',
    unavailable_behind:
      'The server’s index is behind, so new posts won’t arrive. The results so far are shown. Search again later to get live updates.',
    limit: 'Live updates are at capacity. Please try again later.',
    invalid: 'The live updates request was refused (this may be a bug in the page).',
    unsupported: 'Live updates aren’t available for this search.',
    mismatch: 'The live updates reply wasn’t what the page expected (this may be a bug in the page).',
    unknown: 'Live updates stopped.',
    attempts: 'Stopped after several failed attempts to reconnect.',
    timeout: 'The server isn’t responding.',
    feed: 'The feed was deleted or changed, so live updates stopped. Please search again.',
    list: 'The list was deleted or changed, so live updates stopped. Please search again.',
    offset: 'New posts won’t arrive because the query has offset:.',
    tooLongForMore: 'The query is too long to load more results.',
    formStale: 'The query has changed. Please open the advanced search again.'
  },

  errors: {
    syntax: { title: 'There’s a mistake in the query.' },
    invalid_value: {
      title:
        'A value in the query isn’t valid, or the query is over a limit (256 characters, 1,024 bytes, 8 operators).'
    },
    positive_required: { title: 'The query needs at least one word or condition that isn’t negated.' },
    invalid_live_placement: { title: once('live:') },
    invalid_date: {
      title:
        'since: and until: take a day as YYYY-MM-DD in Japan time (JST, UTC+9), a time before now such as -7d or -3h, or an exact time such as 2026-12-20T10:00+09:00. newer_than: and older_than: take 2d, 3w, 1m or 1y. The limit is 3,650 days.'
    },
    invalid_proximity: { title: 'The distance N in "A B"~N, AROUND N and BEFORE N must be from 1 to 10.' },
    invalid_around: {
      title:
        'AROUND, BEFORE and -AROUND go between two words, "quoted phrases" or (A OR B) groups, as in coffee AROUND 3 shop or coffee BEFORE shop.',
      hint: 'To search for the words BEFORE or AROUND themselves, quote them: "BEFORE".'
    },
    invalid_prefix: {
      title:
        'A prefix search (nost*) needs at least 3 letters or digits (a–z, 0–9). A hashtag prefix (t:nos*) needs at least 3 characters.'
    },
    too_many_prefixes: { title: 'A query can have one word prefix (word*) and one hashtag prefix (t:tag*).' },
    invalid_similar_placement: { title: once('similar:') },
    similar_not_found: {
      title: 'The post in similar: wasn’t found, or it has no text.',
      hint: 'Use the note, nevent or ID of a searchable post (such as kind:1).'
    },
    unsupported_similar: { title: 'Searches with similar: can’t be counted.' },
    live_prefix_limit: {
      title: 'Live updates for prefix searches are at capacity.',
      hint: 'Wait a moment, or search without the prefix (*).'
    },
    aggregate_range: { title: 'The period is empty or too long (up to 14 days per hour, 400 days per day).' },
    aggregate_busy: { title: 'Too many counts are running right now.', hint: 'Wait a moment and try again.' },
    invalid_offset_placement: { title: once('offset:') },
    offset_requires_websocket: { title: 'offset: can’t be used when sorting by relevance.' },
    invalid_live_value: { title: 'live: takes true or false.' },
    invalid_mode_placement: { title: once('mode:') },
    invalid_sort_placement: { title: once('sort:') },
    invalid_include_placement: { title: once('include:spam') },
    invalid_nsfw_placement: { title: once('nsfw:') },
    following_too_large: {
      title: 'following: covers too many people (up to 20,000 in one follow list, and up to 4 lists per search).'
    },
    invalid_per_author_placement: { title: once('per_author:') },
    per_author_with_offset: { title: 'per_author: and offset: can’t be used together.' },
    unsupported_operator: {
      title: 'This server doesn’t support that operator yet.',
      hint: 'Other conditions work as usual.'
    },
    feed_not_found: {
      title: 'The feed wasn’t found.',
      hint: 'It was deleted, or it isn’t indexed yet. If you just published it, wait a few seconds and retry.'
    },
    invalid_feed: { title: 'The feed’s definition is broken, or it selects nothing.' },
    unsupported_feed: { title: 'This feed uses conditions Argus can’t search for.' },
    feed_too_large: {
      title: 'Too many conditions once feeds are included (64 conditions, 8 feeds and 8 following: at most).'
    },
    feed_too_deep: { title: 'Feeds are nested too deep (3 levels at most).' },
    feed_cycle: { title: 'This feed uses itself.' },
    list_not_found: {
      title: 'The list wasn’t found.',
      hint: 'It was deleted, or it isn’t indexed yet. If you just published it, wait a few seconds and retry.'
    },
    list_empty: {
      title: 'This list has no public members.',
      hint: 'Private members are encrypted, so Argus can’t read them.'
    },
    list_too_large: { title: 'Too many lists, or too many people in them (8 lists and 40,000 people per search).' },
    me_required: {
      title: 'This search depends on who is looking (me).',
      hint: 'Add me: and your npub to the search box, for example me:npub1….'
    },
    invalid_me_placement: { title: once('me:') },
    invalid_step: {
      title: 'likes:, reposts:, zaps: and replies: take >=N or <N, and only certain values of N.',
      hint: 'N can be 1, 2, 3, 5, 10, 20, 30, 50, 100, 200, 300, 500, 1000, 2000, 3000, 5000, 10000 or 20000.'
    },
    sort_needs_keywords: {
      title: 'sort:top and sort:hot can’t be combined with semantic or hybrid search, or with similar:.'
    },
    too_many_bot_filters: { title: 'A search can use is:bot up to 4 times.' },
    unsupported_has_zap: { title: 'has:zap isn’t available yet.' },
    unsupported_mode: { title: 'Semantic and hybrid search aren’t available yet.' },
    invalid_mode: {
      title: 'Semantic search needs words to search for, and can’t mix profiles (kind:0) with posts.'
    },
    semantic_busy: { title: 'Semantic search is busy.', hint: 'Wait a moment and try again.' },
    semantic_unavailable: {
      title: 'Semantic search isn’t available until its index is ready.',
      hint: 'Keyword search works.'
    },
    invalid_request: { title: 'The server couldn’t process the request.' },
    invalid_cursor: { title: 'Couldn’t load more results. Please start the search over.' },
    cursor_expired: { title: 'The results expired (after about 120 seconds). Please start the search over.' },
    cursor_generation_unavailable: {
      title: 'The index was updated, so these results can’t continue. Please start the search over.'
    },
    query_too_expensive: { title: 'This search is too heavy. Please narrow it down.' },
    result_too_large: { title: 'The result is too large. Please ask for fewer results.' },
    live_requires_websocket: { title: 'A live setting got into an ordinary search (this is a bug in the page).' },
    rate_limited: { title: 'Too many requests.', hint: 'You can try again in a moment.' },
    busy: { title: 'The server is busy.', hint: 'Wait a moment and try again.' },
    snapshot_unavailable: { title: 'The index couldn’t be read. Wait a moment and try again.' },
    request_timeout: { title: 'The server took too long to answer.' },
    not_acceptable: { title: 'This page can’t be displayed.' },
    page_unprocessable: { title: 'This search can’t be run.' },
    page_unreachable: { title: 'Couldn’t connect.' },
    page_grammar: { title: 'The server uses a different query grammar version from this page.' },
    page_unexpected: { title: 'Something went wrong.' },
    page_empty: { title: 'Enter something to search for.' },
    page_live_only: { title: 'Enter something to search for (live: alone isn’t a search).' },
    page_more_failed: { title: 'Couldn’t load more results.' },
    page_refused: { title: 'The server refused the query.' },
    page_server_busy: { title: 'The server is busy. Please try again later.' },
    page_no_answer: { title: 'Couldn’t reach the server, or it isn’t responding.' },
    page_search_failed: { title: 'The search failed.' },
    page_search_unsupported: { title: 'The server can’t run this search.' },
    page_wait: { title: 'Too many requests.', hint: 'Wait a moment and try again.' },
    page_counts_failed: { title: 'Couldn’t load the counts.' },
    page_topics_failed: { title: 'Couldn’t load the topics.' }
  }
};

export default en;
