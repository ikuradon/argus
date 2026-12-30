# Using the Argus search API

Argus (`search.yabu.me`) is a relay for full-text search of Nostr posts, with strong support for Japanese. Anyone can use it without signing up, in two ways.

- **WebSocket (NIP-50)**: send a REQ with a `search` field to `wss://search.yabu.me/`. This is the standard way for Nostr clients and bots. A newest-first search stays open as a subscription to new posts.
- **HTTP**: send JSON to `POST https://search.yabu.me/api/search`. Results come one page at a time, which suits scripts.

This document is for people using the service. It describes version 10 of the query grammar ([grammar versions](#8-grammar-versions)). Days are counted in Japan time (JST, UTC+9) throughout.

## 1. Getting started

The shortest example:

```sh
# HTTP: the 20 newest posts containing "cat"
curl -s https://search.yabu.me/api/search \
  -H 'Content-Type: application/json' \
  -d '{"q":"cat"}'
```

Over WebSocket (`wss://search.yabu.me/`), send a NIP-50 REQ.

```json
["REQ", "s1", { "search": "cat photo since:2026-12-01", "kinds": [1], "limit": 50 }]
```

The answer is zero or more `EVENT` messages, then `EOSE`. After that, new posts that match keep arriving as `EVENT`. Send `["CLOSE", "s1"]` when you no longer need them.

## 2. WebSocket (NIP-50)

### 2.1 The search REQ

Put the query in the filter's `search`. The other keys (`ids`, `authors`, `kinds`, `since`, `until`, tags such as `#t`, and `limit`) narrow the results as in NIP-01.

```json
["REQ", "s1", { "search": "cat OR dog -spam", "authors": ["<64-digit hex public key>"], "limit": 20 }]
```

- Every filter of the REQ needs `search`. Filters without `search` are treated as an ordinary REQ, not a search. Mixing the two is refused with `CLOSED` (`unsupported: search and filters without search in one request`).
- A REQ can have up to 8 filters. With several filters, the result is their union.
- `limit` defaults to 20. Values over 100 are treated as 100.
- If the query has a word that looks like an operator with an unknown key (`colour:red`, `-form:x`), one `NOTICE` comes before the answer, such as `warning: unknown_operator form: (did you mean from:?) is searched as words`. The word is searched as written, and the results don't change ([§4.2](#42-operators-keys)).

### 2.2 What comes back: newest first stays open, the rest is one-shot

| Search                                 | What comes back                                                                  |
| -------------------------------------- | -------------------------------------------------------------------------------- |
| Newest first (default)                 | `EVENT`…, `EOSE`, then new posts as `EVENT` until `CLOSE` or the connection ends |
| `sort:relevance`                       | `EVENT`…, `EOSE`, `CLOSED` (`live updates only in newest order without offset:`) |
| `sort:top`, `sort:hot` (by reactions)  | One-shot, as above                                                               |
| `offset:N` (N ≥ 1)                     | One-shot, as above                                                               |
| `mode:semantic`, `mode:hybrid`         | `EVENT`…, `EOSE`, `CLOSED` (`live updates only in keyword mode`)                 |
| Every filter ends in the past          | `EVENT`…, `EOSE`, `CLOSED` (`live updates only without an until in the past`)    |
| `likes:` and the other reaction counts | `EVENT`…, `EOSE`, `CLOSED` (`live updates only without reaction counts`)         |
| `similar:`                             | `EVENT`…, `EOSE`, `CLOSED` (`live updates only without similar:`)                |

A `CLOSED` that starts with `live updates ` is a normal end. Don't send the REQ again. A `CLOSED` that starts with `live updates unavailable: ` says why new posts can't be delivered even though the order is newest first: a subscription limit, an index that is behind, the limit on subscriptions with a word prefix such as `nost*` (`live updates unavailable: prefix limit`), or the limit on different moving ranges such as `until:-1h` (`live updates unavailable: sliding range limit`). The results have already arrived.

While a subscription is open, times before now (`since:-1h`, `until:-1h`) move with the clock:

- A post arrives once, when it first matches. With `until:-1h` that is one hour after it was written, normally within 10 seconds. A post deleted before then doesn't arrive. With `cat OR until:-1h`, a post about cats arrives right away, and only once.
- Dates and times (`until:2027-01-01`, or `until` in the filter) don't move. When that moment has passed and no post can start to match any more, the subscription ends about 10 seconds later with `CLOSED` (`live updates only without an until in the past`). If nothing can match from the start, it ends right after the results. So does a range that is always empty, such as `until:-1h since:-30m`.
- As long as a post can still start to match, the subscription stays open. `cat OR until:2020-01-01` doesn't end. `cat until:-1h` with an `until` in the filter goes on until a post written at that moment is one hour old.

When a connection reaches its lifetime (see the table in §6) and closes, connect again and send the REQ again. The first results may include posts you already have, so drop duplicates by event ID.

### 2.3 Paging

- **Newest first**: put the `created_at` of the oldest post you received into `until` of the next REQ, and drop duplicates by event ID (posts can share a second). There is no depth limit. With `per_author:`, some posts are left out, so there can be more results even when a page has fewer than `limit`. Only when a page has no post you haven't seen, lower `until` by 1. Continue until a page is empty.
- **By relevance**: add `offset:N` to the query to skip the first N results (N is 0–999). Every page must stay within the first 1,000 results, so `limit` is cut to `1000 − N`.

```json
["REQ", "p2", { "search": "cat sort:relevance offset:50", "limit": 50 }]
```

### 2.4 Counting (NIP-45 COUNT)

```json
["COUNT", "c1", { "search": "cat since:2026-12-01" }]
```

The answer is `["COUNT", "c1", {"count": 1234, "approximate": true}]`. The count is an estimate and can be higher than the real number of results, because it may include expired or deleted posts that haven't left the index yet. `mode:semantic` and `mode:hybrid` aren't counted. `per_author:` doesn't affect the count. `similar:` isn't counted either (`CLOSED` `unsupported: similar: is answered by a search, not a count`).

### 2.5 Main CLOSED reasons

| Reason                                                                                                                | Meaning                                                                                                                                                                    |
| --------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `invalid: query syntax`                                                                                               | The query has a syntax error                                                                                                                                               |
| `invalid: positive query term required`                                                                               | There is no word or condition that isn't negated                                                                                                                           |
| `invalid: query term has no tokens`                                                                                   | A word came out empty after analysis (only symbols, for example)                                                                                                           |
| `invalid: query value or limit`                                                                                       | A value is wrong, or the query is over a grammar limit ([§5](#5-limits))                                                                                                   |
| `invalid: since: and until: take a date as YYYY-MM-DD (JST)`                                                          | The date has the wrong form                                                                                                                                                |
| `invalid: NIP-05 could not be resolved`                                                                               | A `name@domain` in `from:` or a similar key couldn't be resolved                                                                                                           |
| `rate-limited: retry later`                                                                                           | Too many requests. Wait a while                                                                                                                                            |
| `error: search busy`                                                                                                  | The server is busy. Wait a moment and send it again                                                                                                                        |
| `error: search unavailable`                                                                                           | Search is temporarily unavailable                                                                                                                                          |
| `unsupported: search mode`                                                                                            | Semantic search (`mode:`) can't be used here (in a COUNT, or because the server doesn't have it at the moment)                                                             |
| `unsupported: the search index does not have this operator yet`                                                       | A version 7 operator was used before the index update finished, or `likes:`, `sort:top` and the like on a server that doesn't count reactions ([§4.2](#42-operators-keys)) |
| `unsupported: has:zap requires zap receipts`                                                                          | `has:zap` isn't available yet                                                                                                                                              |
| `invalid: the post of similar: is not indexed or has no text`                                                         | The post in `similar:` isn't in the index, or has no text                                                                                                                  |
| `invalid: semantic search needs words, and searches either profiles (kind:0) or posts`                                | A semantic search has no words, or mixes profiles with posts                                                                                                               |
| `error: semantic search busy`                                                                                         | Semantic search is busy. Wait a moment and send it again                                                                                                                   |
| `error: semantic search unavailable until the index has vectors`                                                      | Semantic search isn't ready                                                                                                                                                |
| `error: subscription memory limit`                                                                                    | The server has no room for more subscriptions. Send it again later, or keep fewer open                                                                                     |
| `error: subscription output limit`                                                                                    | The subscription can't keep up (you read too slowly, or too much matches). Narrow the query and send it again                                                              |
| `invalid: sort: once per query, not negated, not alone as an OR branch` and similar                                   | A modifier ([§4.3](#43-modifiers)) is in the wrong place                                                                                                                   |
| `invalid: feed not found`                                                                                             | The feed in `feed:` doesn't exist (deleted, or just published and not indexed yet)                                                                                         |
| `invalid: the feed is broken or selects nothing`                                                                      | The feed's definition is broken, or has no condition that isn't negated                                                                                                    |
| `unsupported: the feed asks for something Argus cannot search for`                                                    | The feed uses conditions Argus doesn't handle ([§4.5](#45-feeds-feed-and-me))                                                                                              |
| `invalid: with its feeds the query has too many conditions (64), or the request too many feeds (8) or following: (8)` | Over a limit once the feeds are expanded                                                                                                                                   |
| `invalid: feeds use feeds more than 3 deep`, `invalid: a feed uses itself`                                            | Feeds are nested too deep, or a feed uses itself                                                                                                                           |
| `invalid: the query or a feed in it uses me; add me:<npub>`                                                           | There is a `from:me` or similar, but no `me:`                                                                                                                              |
| `invalid: list not found`                                                                                             | The list in `in:` (or in a feed) doesn't exist, or Argus doesn't have it (deleted, too large, or just published)                                                           |
| `invalid: the list names nobody in public`                                                                            | The list has no public members, only encrypted ones or none                                                                                                                |
| `invalid: too many lists (8) or people in them (40000) in one request`                                                | Over the limits of `in:`                                                                                                                                                   |

## 3. The HTTP API

### 3.1 `POST /api/search`

The body is JSON (`Content-Type: application/json`, up to 16 KiB). Only POST is accepted, so that queries stay out of URLs.

```json
{ "q": "cat photo", "limit": 50, "sort": "newest" }
```

| Key      | Content                                                                                                                            |
| -------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| `q`      | The query (required)                                                                                                               |
| `limit`  | 1–100, default 20 (400 `invalid_request` outside the range)                                                                        |
| `sort`   | `"newest"`, `"relevance"`, `"top"` or `"hot"`. The same as `sort:` in the query; if both are given and differ, 400 `sort_conflict` |
| `cursor` | The next page (below)                                                                                                              |

You can also send a NIP-01 filter (`search` is required).

```json
{ "filter": { "search": "cat sort:relevance", "kinds": [1], "since": 1767193200, "limit": 50 } }
```

**Response**

```json
{
  "hits": [
    {
      "event": {
        "id": "…",
        "pubkey": "…",
        "created_at": 1767193200,
        "kind": 1,
        "tags": [],
        "content": "…",
        "sig": "…"
      },
      "score": null
    }
  ],
  "next_cursor": "…",
  "generation": { "store_id": "…", "batch": 123 }
}
```

- `event` is the original signed event.
- `score` is `null` when sorting by newest, and an integer for relevance and semantic search (higher is a better match). Relevance multiplies the match by freshness: ×1.5 at creation, ×1.25 after 3 days, approaching ×1 over time. `similar:` doesn't use freshness. WebSocket pages with `offset:` rank by the current time of each REQ, rounded to the hour, so if a new hour starts between pages, posts can repeat or be missed.
- `matched` lists where in the query the words, phrases, proximity terms and prefixes that matched this post are (UTF-8 byte offsets, end not included). It's present only when words matched, and is useful for highlighting. The later posts of a semantic search don't have it.
- If there is a `next_cursor`, send the same body with `"cursor": "<next_cursor>"` added to get the next page. A cursor expires **120 seconds** after the first page (409 `cursor_expired`; start the search over).
- `warnings` is present only when there is something to say about the results. `ignored_feed_modifiers`: the order or another modifier inside a feed wasn't used. `following_unknown`: Argus doesn't have the follow list of someone in `following:`. `unknown_operator`: a word that looks like an operator with an unknown key was searched as a word; `unknown_operators` ([§3.2](#32-post-apiqueryparse)) is then present too.
- A page with `per_author:N` can have fewer posts than `limit`. If there is a `next_cursor`, there is more.
- `offset:` and `live:` can't be used over HTTP (422).

### 3.2 `POST /api/query/parse`

Parses a query without searching.

```json
{ "q": "cat from:npub1… since:2026-12-01" }
```

The answer is `{"grammar_version": 10, "ast": {…}, "canonical": "…", "warnings": [], "unknown_operators": [], "synonyms": []}`. `canonical` is the query in its canonical form: aliases and Gmail-style forms become the standard keys and forms. `warnings` names terms that were accepted but have no effect now: `ignored_include` (an `include:` other than `spam`), `ignored_nsfw` (`nsfw:false`, which hides nothing yet), `ignored_live` (`live:`), `ignored_sentiment` (`sentiment:`), `ignored_domain` (`domain:`), and `unknown_operator` (a word that looks like an operator with an unknown key, searched as a word).

`unknown_operators` describes each of those words.

```json
{ "q": "cat -form:x colour:red" }
```

```json
"unknown_operators": [
  { "key": "form", "span": { "start": 5, "end": 10 }, "suggestion": "from" },
  { "key": "colour", "span": { "start": 12, "end": 19 } }
]
```

`key` is the key as written. `span` is the position of the key and its colon (UTF-8 byte offsets, end not included). `suggestion` is a similar key, found from typos and aliases. `planned: true` marks a key that is planned but not available (there are none now).

### 3.3 `POST /api/aggregate` (counts over time)

Returns how many posts match a search, per hour or per day (JST), and per kind. It doesn't return the posts.

```json
{ "q": "cat", "bucket": "day", "since": 1764514800, "until": 1764687599 }
```

| Key      | Content                                                                                                                     |
| -------- | --------------------------------------------------------------------------------------------------------------------------- |
| `q`      | The query (required). Word matching (`mode:keyword`) only. `since:` and `until:` in the query still apply within the period |
| `bucket` | `"hour"` or `"day"` (a day in JST). By default, hours for periods up to 3 days, days for longer ones                        |
| `since`  | Start of the period (UNIX seconds, included). By default, 7 days before `until`                                             |
| `until`  | End of the period (UNIX seconds, included). Now, if left out or in the future                                               |

The period can be up to 14 days by the hour, or 400 days by the day. If it's longer or empty, 400 `aggregate_range`.

```json
{
  "grammar_version": 10,
  "bucket": "day",
  "since": 1764514800,
  "until": 1764687599,
  "times": [
    [1764514800, 120],
    [1764601200, 98]
  ],
  "kinds": [
    [1, 210],
    [42, 8]
  ],
  "other_kinds": 0,
  "warnings": [],
  "unknown_operators": [],
  "synonyms": []
}
```

- `times` lists every interval of the period in order, as `[start in UNIX seconds, count]`. Intervals with 0 posts are included. A day starts at 0:00 JST.
- `kinds` has up to 20 kinds, most posts first. The rest are added up in `other_kinds`.
- The posts counted are the ones a search finds (expired posts and kind 3 are left out).
- `per_author:` doesn't affect the counts and gives the warning `ignored_per_author`.
- At most 2 counts run at the same time in total, and 1 per client address (503 `aggregate_busy`). A count that is too heavy returns 422 `query_too_expensive` rather than a partial number. Semantic search returns 422 `unsupported_mode`, and `similar:` 422 `unsupported_similar`.

### 3.4 Errors

The body of an error is `{"code": "…", "message": "…", "span": {"start": 0, "end": 3}}`. `span` is the position of the mistake in the query (UTF-8 byte offsets, end not included). Decide by `code`; `message` isn't meant for display.

| Status | Main `code` values                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| ------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 400    | `invalid_request` (wrong body, or `limit` out of range), `query_too_long`, `syntax`, `invalid_proximity`, `invalid_around`, `invalid_prefix`, `too_many_prefixes`, `topics_range`, `aggregate_range`, `invalid_value`, `invalid_step` (not one of the allowed reaction counts), `invalid_date`, `positive_required`, `empty_analysis`, `too_many_operators`, `too_deep`, `too_many_terms`, `*_placement` (where a modifier is), `per_author_with_offset`, `sort_conflict`, `invalid_cursor`, `search_required`, `filter_limit`, `following_too_large`, `too_many_bot_filters` (5 or more `is:bot` in one request), `me_required` (`me:` is missing), `invalid_mode` |
| 404    | `not_found` (wrong path)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| 405    | `method_not_allowed` (sent with GET, for example)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| 408    | `request_timeout`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| 409    | `cursor_expired`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| 413    | `body_too_large`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| 415    | `Content-Type` isn't `application/json`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| 422    | `live_requires_websocket`, `offset_requires_websocket`, `unsupported_mode`, `unsupported_operator` (an operator or order the server isn't ready for), `unsupported_similar`, `sort_needs_keywords` (`sort:top` or `sort:hot` with semantic search or `similar:`), `similar_not_found`, `list_not_found`, `list_empty`, `list_too_large`, `feed_not_found`, `invalid_feed`, `unsupported_feed`, `feed_too_large`, `feed_too_deep`, `feed_cycle`, `query_too_expensive`, `result_too_large`, `nip05_unresolved`                                                                                                                                                       |
| 429    | `rate_limited` (wait for the number of seconds in `Retry-After`)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| 503    | `busy`, `aggregate_busy`, `search_unavailable`, `semantic_busy`, `semantic_unavailable`, `stats_loading`, `stats_unavailable`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |

After 429 or 503, wait a little and send the request again. After 400 or 422, sending it again gives the same answer (`unsupported_operator` starts working once the server is ready).

### 3.5 From a browser

The HTTP API (`POST /api/search`, `/api/query/parse`, `/api/aggregate`, `/api/topics`, and `GET /api/stats`) sends no CORS headers, so web pages on other origins can't call it. In a browser, use WebSocket ([§2](#2-websocket-nip-50)).

### 3.6 `POST /api/topics` (recent topics)

Returns words that stand out in recent posts. It takes a random sample of 200 posts from the period and picks words that are more frequent there than in the whole index. Posts by authors whose profile says they're a bot (`is:bot`) are left out. Spam isn't filtered, as in search.

```json
{ "range": "24h", "size": 10 }
```

| Key     | Content                                                                  |
| ------- | ------------------------------------------------------------------------ |
| `range` | `1h`, `6h`, `24h` (default) or `7d`. Anything else is 400 `topics_range` |
| `size`  | 1–20, default 10 (400 `topics_range` outside the range)                  |

```json
{
  "range": "24h",
  "at": 1767193200,
  "sampled": 200,
  "topics": [{ "text": "ザップ", "count": 12, "background": 480 }]
}
```

- `sampled` is the number of posts taken (up to 200), `count` is how many of them have the word, and `background` is how many posts in the whole index have it. Words are ordered by how much they stand out, and only words in at least 3 of the sampled posts are listed.
- The sample covers the whole period, so each period shows its own topics (`7d` the whole week, `1h` the last hour). Because it's random, less frequent words can change with each update, once a minute.
- The answer for a period stays the same for one minute (`at` is when it was made). Kinds 1, 42 and 1111 are counted.
- The limit on simultaneous requests is shared with `/api/aggregate` (503 `aggregate_busy`). If it doesn't finish in time, 422 `query_too_expensive`; if search is unavailable, 503 `search_unavailable`.

### 3.7 `GET /api/stats` (public statistics)

Returns the numbers of the [statistics page](https://search.yabu.me/stats). It takes no parameters, and everyone gets the same answer.

```json
{
  "periods": [
    {
      "range": "7d",
      "at": 1798350000,
      "bucket": "hour",
      "total": 42000,
      "times": [[1797742800, 250]],
      "kinds": [[1, 40000]],
      "languages": { "top": [["ja", 30000]], "other": 300, "none": 5000 },
      "clients": { "top": [["example", 9000]], "other": 20000, "none": 13000 },
      "hashtags": [["nostr", 120]],
      "media": { "image": 7000, "video": 400, "none": 35000 },
      "bots": 2000
    }
  ]
}
```

- `range` is `24h`, `7d`, `30d` or `1y`. A period that hasn't been counted yet is left out. `at` is when it was counted.
- `times` holds `[start, count]`, and the last one isn't over yet. `bucket` is `hour`, `day` or `week` (days in Japan time, weeks from Monday).
- Posts of kinds 1, 20, 42, 1111 and 30023 that can be searched now are counted. A deleted post leaves the numbers at the next count.
- Languages, clients and hashtags are named only if 11 or more people who aren't bots used them, 20 at most. For languages and clients, the rest is in `other`, and `none` is the number of posts without a value. Other hashtags are left out. The operator can leave out inappropriate names.
- `hashtags` doesn't count posts by bots. `24h` has no `hashtags`.
- `bots` is the number of posts by authors whose profile says they're a bot.
- The numbers are counted again every 5 minutes to 1 hour. There is an `ETag`: with `If-None-Match`, you get 304 if nothing has changed.
- Before the first count, 503 `stats_loading`; if counting fails, 503 `stats_unavailable`; on a server without statistics, 404.

## 4. Writing queries

### 4.1 Words and how to combine them

| Written                                      | Meaning                                                                                                                   |
| -------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `cat dog`                                    | Both (AND)                                                                                                                |
| `cat OR dog`                                 | Either (`OR` in capitals; a lowercase `or` is a word)                                                                     |
| `-dog`                                       | Leave out (a space before `-`, the word right after it)                                                                   |
| `"good morning"`                             | The words in this order (a phrase)                                                                                        |
| `"coffee shop"~3`                            | Proximity: the words in any order, with up to 3 other words between them in total (N is 1–10; counts as one operator)     |
| `(cat OR dog) photo`                         | Group                                                                                                                     |
| `coffee AROUND 3 (shop OR bar)`              | Proximity: both sides in any order, with up to 3 other words between. A side is a word, a phrase, or an OR group of those |
| `coffee BEFORE shop`, `coffee BEFORE 3 shop` | The left side comes before the right (`BEFORE n`: up to n words between)                                                  |
| `coffee -AROUND 3 shop`                      | Has coffee, without shop near it (within 3 words)                                                                         |
| `nost*`                                      | Prefix: words starting with it, such as `nostr` and `nostrich` (3 or more letters or digits, once per query)              |

- Words are searched in the text and also in the title (`title` and `subject` tags), the `summary` and `alt` tags, and image descriptions (`alt` in `imeta`).
- Letter case, full and half width, hiragana and katakana, and the kind and amount of whitespace make no difference (`"Nostr"` also matches `ＮＯＳＴＲ`).
- Matching is by whole words. Part of a word in Latin script doesn't match (`"Rust"` doesn't find `Rustacean`).
- Inside quotes, write `"` and `\` as `\"` and `\\`.
- A colon after an unknown key is part of the word, as in `12:30`, `Re:Zero`, URLs and `:smile:`. Keys of 2–20 letters give the warning `unknown_operator` (URLs and `nostr:` don't).
- For proximity (`"A B"~N`, `AROUND`, `BEFORE`), one kanji or kana character counts as one word, and in other scripts a word is a word. `"東京 タワー"~3` matches both `東京の高いタワー` and `タワーから東京`. Each part separated by a space inside the quotes must match as a continuous sequence. If N is out of range, 400 `invalid_proximity`; if a side has the wrong form, 400 `invalid_around`.
- A prefix like `nost*` takes 3 or more letters or digits only (`ab*` is 400 `invalid_prefix`). A query can have one word prefix and one hashtag prefix (`t:nos*`) (400 `too_many_prefixes`). A `*` after a word with kanji, kana or accented letters (`東京*`) is also 400 `invalid_prefix`. A `*` after a word with symbols (`a-b*`) is part of the word.
- `BEFORE` in capitals is an operator. To search for the word, quote it: `"BEFORE"`.
- Symbols on either side of `AROUND`, `BEFORE` and `-AROUND` aren't compared (`foo BEFORE bar!` compares `bar`).
- A prefix in `t:` can only have letters and digits. `t:foo_bar*` is an exact match of the hashtag including the `*`.

**Gmail-style forms** work too. They're changed to the form on the right when the query is parsed, so chips and shared links show that form, and operators are counted the same way.

| Written                          | Same as                    | Note                                                                                                                                |
| -------------------------------- | -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| `beer \| wine`                   | `beer OR wine`             | With spaces around it. A `\|` attached to a word (`a\|b`) is part of the word                                                       |
| `cat AND dog`                    | `cat dog`                  | Capitals only. Lowercase `and` and `or` are words                                                                                   |
| `{cat dog bird}`                 | `(cat OR dog OR bird)`     | `-{cat dog}` negates it. Operators: OR (terms − 1), plus 1 for the parentheses only when it stands beside other terms or is negated |
| `coffee AROUND 3 shop`           | `"coffee shop"~3`          | For two single words. OR groups and the like stay as in the table above. N is 1–10                                                  |
| `+cat`                           | `"cat"`                    | Searches for the word exactly as written                                                                                            |
| `newer_than:2d`, `older_than:1y` | `since:-2d`, `until:-365d` | Units: `d`, `w`, `m` (30 days), `y` (365 days)                                                                                      |

### 4.2 Operators (keys)

| Key                                       | Value                                                                                                                                    | Meaning                                                                                                                                                                                                                                                                                                                                                |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `from:`                                   | 64-digit hex, `npub1…`, `name@domain`, or `domain` (the same as `_@domain`)                                                              | Author                                                                                                                                                                                                                                                                                                                                                 |
| `following:`                              | As for `from:`                                                                                                                           | Posts by the people that person follows (from the newest kind 3 Argus has)                                                                                                                                                                                                                                                                             |
| `in:`                                     | `naddr1…` (kind 30000 or 39089), `a:<kind>:<pubkey>:<d>`                                                                                 | Posts by the members of a list ([§4.6](#46-lists-of-people-in))                                                                                                                                                                                                                                                                                        |
| `feed:`                                   | `naddr1…` (kind 31890), `a:31890:<pubkey>:<d>`                                                                                           | The search of a named feed ([§4.5](#45-feeds-feed-and-me))                                                                                                                                                                                                                                                                                             |
| `to:`, `mention:`                         | A public key (hex or `npub`), `name@domain`, `domain`, `note1…`, `nevent1…`, `e:<id>`, `a:<kind>:<pubkey>:<d>`, `i:<external reference>` | Mentions (the `p`, `e` and similar tags)                                                                                                                                                                                                                                                                                                               |
| `reply:`                                  | An event ID (hex, `note` or `nevent`), `e:`, `a:`, `i:`                                                                                  | Replies in that thread (NIP-10 root, NIP-22 comments)                                                                                                                                                                                                                                                                                                  |
| `thread:`                                 | An event ID (hex, `note`, `nevent` or `e:<id>`)                                                                                          | The first post of the thread and every post that has it as root                                                                                                                                                                                                                                                                                        |
| `is:`                                     | `reply`, `bot`, `quote`, `bridged`                                                                                                       | `reply`: replies (NIP-10 for kinds 1 and 42, NIP-22 for kind 1111; comments on URLs and the like count too). `-is:reply` leaves them out. `bot`: posts by authors whose newest profile (kind 0) says `"bot": true` (NIP-24); `-is:bot` leaves them out. `quote`: posts that quote another post. `bridged`: posts bridged from another network (NIP-48) |
| `kind:`                                   | One decimal number                                                                                                                       | Event kind (`kind:1` posts, `kind:0` profiles, `kind:30023` long-form articles, `kind:20` pictures, `kind:1111` comments, `kind:42` channels). For several: `(kind:1 OR kind:42)`                                                                                                                                                                      |
| `t:`                                      | A text; with `*` at the end, a prefix (3 or more characters, once per query)                                                             | Hashtag (a `t` tag, or `#tag` written in the text). Letter case and full or half width make no difference. A NIP-01 `#t` filter is still an exact match of the tag                                                                                                                                                                                     |
| `since:`, `until:`                        | `YYYY-MM-DD`; a time `YYYY-MM-DDTHH:MM[:SS]` with `Z` or `±HH:MM`; a time before now `-30m`, `-3h`, `-7d`, `-2w`                         | A date means from, or up to and including, that day in JST. A time means from or up to that moment, included. Times before now are counted from the first page over HTTP, and move with the clock in a subscription                                                                                                                                    |
| `has:`                                    | `image`, `video`, `url`, `audio`, `cw`, `emoji`, `hashtag`                                                                               | Contains an image, video, URL, audio, a content warning (NIP-36), a custom emoji or a hashtag                                                                                                                                                                                                                                                          |
| `site:`                                   | A domain                                                                                                                                 | Domain of a link in the text (subdomains included)                                                                                                                                                                                                                                                                                                     |
| `language:`, `lang:`                      | Two lowercase letters such as `ja` or `en`                                                                                               | Language of the text (detected by Argus; kind 0 has none)                                                                                                                                                                                                                                                                                              |
| `title:`                                  | A word or a `"phrase"`                                                                                                                   | The title (`title` or `subject` tag) has that word or phrase                                                                                                                                                                                                                                                                                           |
| `url:`                                    | `example.com`, `example.com/blog/`                                                                                                       | Contains that URL. A host alone matches exactly that host; with a path, URLs that start with it (no scheme needed)                                                                                                                                                                                                                                     |
| `quote:`                                  | `note1…`, `nevent1…`, `naddr1…` or hex                                                                                                   | Posts that quote that post or article                                                                                                                                                                                                                                                                                                                  |
| `len:`                                    | A number or range (below)                                                                                                                | Length of the text in characters, as written, URLs included                                                                                                                                                                                                                                                                                            |
| `images:`                                 | A number or range                                                                                                                        | Number of images                                                                                                                                                                                                                                                                                                                                       |
| `geo:`                                    | A geohash (up to 12 characters), or `geohash~radius`                                                                                     | The location a post gives itself (below)                                                                                                                                                                                                                                                                                                               |
| `client:`                                 | A name                                                                                                                                   | Client used to post (the `client` tag)                                                                                                                                                                                                                                                                                                                 |
| `emoji:`                                  | A name                                                                                                                                   | Custom emoji (NIP-30)                                                                                                                                                                                                                                                                                                                                  |
| `label:`                                  | `value` or `namespace/value`                                                                                                             | A label the author gave their own post (NIP-32)                                                                                                                                                                                                                                                                                                        |
| `via:`                                    | `activitypub`, `rss` and so on                                                                                                           | The protocol a post was bridged from (NIP-48)                                                                                                                                                                                                                                                                                                          |
| `likes:`, `reposts:`, `zaps:`, `replies:` | `>=N` or `<N`                                                                                                                            | Number of people who reacted (below)                                                                                                                                                                                                                                                                                                                   |
| `pow:`                                    | A number or range                                                                                                                        | Proof of work in bits (NIP-13; only posts whose author committed to a target)                                                                                                                                                                                                                                                                          |
| `similar:`                                | An event ID (hex, `note` or `nevent`)                                                                                                    | Posts like that one, itself left out (by relevance, no live updates, no count; it can stand only where a modifier can)                                                                                                                                                                                                                                 |

**Bots**: who counts as `is:bot` depends on each author's newest profile (only the boolean `"bot": true`; the string `"true"` doesn't count). Posts aren't rewritten, so a changed profile also affects older posts within seconds. Subscriptions use the list of the moment too, so posts made in the first seconds after an author says bot can pass `-is:bot`. If the list changes while you page through results, that author's posts can start or stop appearing from the next page. One request can use `is:bot` up to 4 times. Right after the server starts, until it has read the list (usually a few seconds; if reading fails, it retries at intervals of up to a minute), searches with `is:bot` or `-is:bot` and the recent topics return 503 `search_unavailable`.

**Numbers and ranges** (`len:`, `images:`, `pow:`): `280` (exactly), `>=280`, `<=20`, `>5`, `<5`, `100..500`.

**Synonyms**: some unquoted words have known synonyms, and those are searched too: `寿司` also finds `鮨` and `sushi`. To search only for the word you wrote, quote it: `"寿司"`. Negated words (`-寿司`), proximity, the values of keys such as `title:`, and semantic search aren't widened. When a word was widened, the HTTP answer and `/api/query/parse` have `"synonyms": [{"span": {"start": 0, "end": 6}, "words": ["鮨", "sushi"]}]` (`span` is the position of the word you wrote). WebSocket has no place to say so, so its results may include posts with the other words. The list of synonyms changes over time.

**Reaction counts** (`likes:`, `reposts:`, `zaps:`, `replies:`): how many people liked (kind 7, except `-`), reposted, zapped or replied to the post. Each person counts once per type, and the author isn't counted. Only `>=N` and `<N` work, and N must be 1, 2, 3, 5, 10, 20, 30, 50, 100, 200, 300, 500, 1000, 2000, 3000, 5000, 10000 or 20000 (anything else is `invalid_step`). The index only holds which of these steps a post has passed, so Argus never tells the exact number or who reacted. Reactions arrive with a few minutes' delay. Only reactions that reach the relays Argus reads are counted, and anyone can create reactions, so treat the numbers as a rough guide. While the server isn't counting reactions (`limitation.reaction_counts` in NIP-11 is `false`), these keys and `sort:top` and `sort:hot` return 422 `unsupported_operator`.

**Places**: `geo:` only looks at the location a post gives itself (a geohash in a `g` tag and the like), **at the precision in the post**. Argus doesn't round it: a post published with a precise location can be found with a precise `geo:`. Posts without a location aren't found. `geo:xn76u` finds posts inside that cell. `geo:xn76u~5km` finds posts whose cell touches a circle of 5 km around the center of the cell (1 m to 500 km, written like `50m` or `1.5km`), so posts slightly outside the circle can appear at the edge. A search with a radius doesn't find posts whose location is coarser than the cell you search.

**Version 7 operators** (`title:`, `url:`, `quote:`, `len:`, `images:`, `geo:`, `client:`, `emoji:`, `label:`, `via:`, `pow:`; `is:quote` and `is:bridged`; `has:audio`, `cw`, `emoji` and `hashtag`) return 422 `unsupported_operator` until the search index has been updated. They never pretend to find 0 posts. `client:`, `label:`, `via:` and `title:` are what the post says; Argus hasn't verified them.

**Aliases**: these keys and values are read as the canonical form on the right. Letter case in keys makes no difference (`From:`), and a full-width colon right after the key (`from：`) works too.

| Written                                                | Canonical form                                      |
| ------------------------------------------------------ | --------------------------------------------------- |
| `author:`, `by:`                                       | `from:`                                             |
| `mentions:`                                            | `mention:`                                          |
| `tag:`, `hashtag:`                                     | `t:` (one `#` at the start of the value is dropped) |
| `after:`, `before:`                                    | `since:`, `until:` (values have the same form)      |
| `lang:`                                                | `language:`                                         |
| `subject:`                                             | `title:`                                            |
| `has:images`, `photo`, `photos`, `picture`, `pictures` | `has:image`                                         |
| `has:videos`, `movie`, `movies`                        | `has:video`                                         |
| `has:link`, `links`                                    | `has:url`                                           |
| `is:replies`                                           | `is:reply`                                          |
| `is:bots`                                              | `is:bot`                                            |
| `sort:new`, `latest`, `recent`                         | `sort:newest`                                       |
| `sort:relevant`, `score`                               | `sort:relevance`                                    |

A key that isn't in the table (`colour:red`, or the typo `form:x`) is searched as a word, and the warning `unknown_operator` says so (`warnings` and `unknown_operators` over HTTP, a `NOTICE` over WebSocket). If there is a similar key, it's suggested.

A `name@domain` in `from:`, `following:`, `to:` and `mention:` is resolved with NIP-05 (up to 2 in a filter and 4 in a REQ). Capitals are lowered, and a domain alone means `_@domain`. `reply:` doesn't take NIP-05. A time needs an offset (`2026-12-20T10:00` is `invalid_date`). Times before now go back up to 3,650 days. `kind:3` (follow lists) never appears in results. `kind:31890` (feed definitions) appears only when the query has `kind:31890` or the filter names it in `kinds` or by `ids`.

### 4.3 Modifiers

Modifiers set how the whole query is handled. Put them at the top level or in an AND. They can't be negated or be a whole OR branch (`invalid_*_placement`). Each can appear once, and they don't count as operators.

| Modifier                  | Meaning                                                                                                                                                        |
| ------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `sort:newest`             | Newest first (default). Posts of the same second are in ascending order of event ID                                                                            |
| `sort:relevance`          | Best matches first (ties: newest first)                                                                                                                        |
| `sort:top`                | Most reactions first (the sum of the logarithms of the steps for likes, reposts, zaps and replies)                                                             |
| `sort:hot`                | Reactions combined with freshness (posts people are talking about now)                                                                                         |
| `mode:keyword`            | Match words (default)                                                                                                                                          |
| `mode:semantic`           | Closest in meaning. Up to 100 results. Needs a word that isn't negated                                                                                         |
| `mode:hybrid`             | Word matches first, then posts that don't match the words but are close in meaning (up to 100)                                                                 |
| `offset:N`                | One-shot page over WebSocket (N is 0–999)                                                                                                                      |
| `include:spam`            | Turns off the default spam filter (NIP-50; there is no filter now, so nothing changes)                                                                         |
| `nsfw:false`              | Hides posts with a content warning (NIP-50; there are no scores yet, so it only gives the warning `ignored_nsfw`)                                              |
| `per_author:N`            | At most N posts by the same author on a page (1–10). For live updates, at most N per hour in each subscription. Can't be used with `offset:`                   |
| `me:`                     | Who “me” is in this search (hex, `npub` or `name@domain`): the person `from:me`, `to:me`, `mention:me` and `following:me` mean ([§4.5](#45-feeds-feed-and-me)) |
| `live:true`, `live:false` | Retired. Accepted and ignored (warning `ignored_live`)                                                                                                         |

Semantic search (`mode:semantic`, `mode:hybrid`) filters by negated words and by conditions such as `from:` and `since:`, and ranks by the words and phrases that aren't negated. One query can't mix profiles (only `kind:0`) with posts (400 `invalid_mode`).

### 4.4 Examples

| Query                                     | Meaning                                                            |
| ----------------------------------------- | ------------------------------------------------------------------ |
| `cat photo -dog`                          | Has cat and photo, but not dog                                     |
| `"good morning" since:2026-12-01`         | Posts with that phrase from December 1 (JST) on                    |
| `t:nostr has:image`                       | Posts with an image and the hashtag nostr                          |
| `from:npub1… (cat OR dog)`                | That person's posts about cats or dogs                             |
| `kind:0 engineer`                         | Search profiles                                                    |
| `site:<domain>`                           | Posts linking to that domain or its subdomains                     |
| `lightning sort:relevance`                | Best matches first                                                 |
| `cat likes:>=10 sort:hot`                 | Cat posts liked by 10 or more people, currently popular ones first |
| `cat since:-3h`                           | Cat posts from the last 3 hours                                    |
| `thread:note1…`                           | That whole thread                                                  |
| `ramen -is:reply`                         | Posts about ramen, without replies                                 |
| `ramen -is:bot`                           | Posts about ramen, without authors who say they're a bot           |
| `"coffee shop"~3`                         | Posts with coffee and shop near each other                         |
| `coffee BEFORE morning`                   | Posts where morning comes after coffee                             |
| `nostr* t:zap*`                           | A word starting with nostr and a hashtag starting with zap         |
| `title:diary len:>=1000`                  | Posts of 1,000 characters or more with diary in the title          |
| `geo:xn76u~5km has:image`                 | Images posted with a location near that place                      |
| `ramen per_author:1 -has:cw`              | Posts about ramen, one per author, without content warnings        |
| `similar:note1…`                          | Posts like that one                                                |
| `walking on a winter morning mode:hybrid` | Word matches, then posts close in meaning                          |

### 4.5 Feeds (`feed:` and `me:`)

A feed is a search published under a name. It is a kind 31890 event in the form of the NIP-FE draft (nips PR 1554). Write its `naddr1…` after `feed:` to run that search.

| Query                          | Meaning                                           |
| ------------------------------ | ------------------------------------------------- |
| `feed:naddr1…`                 | That feed                                         |
| `feed:naddr1… -from:npub1…`    | The feed without one person                       |
| `feed:naddr1… cat`             | Search for cat within the feed                    |
| `feed:naddr1… OR feed:naddr1…` | Either feed                                       |
| `feed:naddr1… me:npub1…`       | A feed that depends on the reader, as that person |

- **Live updates**: in newest-first order the subscription stays open, as with any search. It uses the definition as it was at the time of the REQ. A change to the feed or its deletion takes effect with the next REQ (connections have a lifetime, so at most about an hour later). When the feed asks for `sort:relevance` or the like, the answer is one-shot.
- **Order and other modifiers**: when the query has exactly one `feed:`, at the top level or in an AND, the feed's own `sort:`, `mode:`, `per_author:` and so on are used as defaults. What the query says wins. Otherwise they aren't used, and the HTTP answer has the warning `ignored_feed_modifiers`.
- **A feed that isn't found is an error**, not 0 results. The same goes for `-feed:…`. A new feed works a few seconds after it's published.
- **If a feed changes while you page through results**, the next HTTP page returns 409 `cursor_expired`.
- Feeds that use **reaction counts** return 422 `unsupported_operator` while the server isn't counting them.

**`me:`** sets who “me” is in `from:me` (your posts), `to:me` and `mention:me` (posts that mention you) and `following:me` (posts by people you follow). It works in feeds and in ordinary queries. There is no login and no check of who you are: Argus simply searches as the public key you wrote. The value is used only while answering and isn't logged. If you give someone a query with `me:` in it, you give them your public key too (the share links on the Argus page leave it out).

**To make a feed**, use [the feeds page](https://search.yabu.me/#feeds), or sign and publish an event like this:

```json
{
  "kind": 31890,
  "content": "Only cat photos",
  "tags": [
    ["d", "k3v9x2m7qhtz"],
    ["title", "Cat photos"],
    ["description", "Only cat photos"],
    ["feed", "[\"intersection\",[\"search\",\"cat has:image -is:bot\"],[\"relay\",\"wss://search.yabu.me/\"]]"],
    ["alt", "Feed: Cat photos"]
  ]
}
```

In the JSON of the `feed` tag, Argus reads `search` (a query as described here; with several, any of them), `kind`, `author`, `tag` (`#t` and `#p`), `created_at`, `scope` with `self` and `follows` (these need `me:`), the combinations `union`, `intersection` and `difference`, and, inside an `intersection`, `global` and a `relay` that names this relay. It also reads `list` for lists of people ([§4.6](#46-lists-of-people-in)). If there is anything else (`dvm`, `wot`, another relay and so on) or a `similar:`, Argus doesn't answer in part: the whole feed is 422 `unsupported_feed`.

Searches that make good feeds (none of these is published; they are models for your own):

| Name                                | Query                                              |
| ----------------------------------- | -------------------------------------------------- |
| Cat photos                          | `cat has:image -is:bot`                            |
| Long-form articles in English       | `kind:30023 language:en`                           |
| Nostr development                   | `(t:nostrdev OR NIP OR relay) language:en -is:bot` |
| Ramen this week, best matches first | `ramen since:-7d sort:relevance`                   |
| Photos by people I follow           | `following:me has:image -has:cw`                   |
| People I follow, without replies    | `following:me -is:reply`                           |
| Mentions of me                      | `to:me -from:me`                                   |

Anyone can publish a feed, and Argus doesn't check them. To remove a feed, its author publishes a deletion request (kind 5).

### 4.6 Lists of people (`in:`)

`in:` finds posts by the members of a list (NIP-51): a follow set (kind 30000) or a starter pack (kind 39089). Write the list's `naddr1…` after it.

| Query                      | Meaning                            |
| -------------------------- | ---------------------------------- |
| `in:naddr1…`               | Posts by members of the list       |
| `cat in:naddr1…`           | Posts about cats by members        |
| `cat -in:naddr1…`          | Posts about cats by everybody else |
| `in:naddr1… OR in:naddr1…` | Members of either list             |

- **Only public members count.** Entries that the owner encrypted are never read, and the owner isn't a member unless the list names them.
- **A list that isn't found, or names nobody in public, is an error** (422 `list_not_found`, `list_empty`), not 0 results. The same goes for `-in:…` and for a list inside a feed.
- **Changes**: a new version of a list counts from the next search, a few seconds after it's published. An open subscription keeps the members it started with until the next REQ (at most about an hour).
- **Feeds** can use lists: `["list", {"addresses": ["30000:<pubkey>:<d>"]}]`. `mappings` may be left out or map `p` to `author`; anything else is 422 `unsupported_feed`.
- **Lists are never results.** `kind:30000`, or a REQ with `search` that names the kind, the author or the ID, returns nothing, and there is no way to ask Argus which lists somebody is in.
- With `mode:semantic` or `mode:hybrid`, write `in:` as an AND term. Joined to a word with OR it doesn't narrow the search by meaning.
- Interest sets (30015), mute lists (10000, 30007, and 30000 named `mute`) and relay lists can't be used.
- The query says which list you use, and so does a link to the search. Argus doesn't log it.
- While the server has lists turned off (`lists` under `limitation` in NIP-11 is `false`), `in:` returns 422 `unsupported_operator`.

## 5. Limits

| What                | Limit                                                                                                                                                                                                                                                                                                                      |
| ------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Query               | 256 characters and 1,024 bytes (UTF-8). The values of `feed:`, `in:` and `me:` don't count (1,024 characters in all)                                                                                                                                                                                                       |
| Operators           | 8. Each of these counts as one: a term with a key, `OR` or `\|`, a negation, a pair of parentheses, a proximity relation (`AROUND`, `BEFORE`, `-AROUND`), a prefix, `similar:`. For braces, see the Gmail-style table above. Modifiers, quotes and `AND` don't count                                                       |
| Prefixes            | One word prefix and one hashtag prefix per query. Subscriptions with a word prefix: 16 on the whole server (over that, only the results arrive, with `live updates unavailable: prefix limit`)                                                                                                                             |
| Moving ranges       | In subscriptions, `until:-N` and `-since:-N` can have 16 different ranges in all on the whole server; `until:-1h` and `-since:-1h` count as two (over that, only the results arrive, with `live updates unavailable: sliding range limit`). `since:-N` has no limit                                                        |
| Depth and terms     | Depth 8, 32 terms                                                                                                                                                                                                                                                                                                          |
| Results per request | `limit` 1–100 (default 20)                                                                                                                                                                                                                                                                                                 |
| Search depth        | The first 1,000 results by relevance or with `offset:`. The top 100 for semantic search                                                                                                                                                                                                                                    |
| Filters in a REQ    | 8                                                                                                                                                                                                                                                                                                                          |
| `following:`        | Up to 20,000 people in one list, 4 lists in a request, and 40,000 people in total (over that, `following_too_large`)                                                                                                                                                                                                       |
| `in:`               | 8 different lists in a request, and 40,000 people in total, where each use of a list counts all of it (over that, `list_too_large`). A version of a list with more than 2,000 tags, more than 64 KiB of `content` (the private members) or more than 256 KiB in all isn't taken in, and the version before it stays in use |
| `feed:`             | 8 different feeds in a request, 3 levels of nesting, 8 `following:` in the queries with feeds of a request, 64 conditions once expanded (per filter in a REQ), 8 KiB per definition                                                                                                                                        |
| HTTP body           | 16 KiB (about 240 `authors`; use WebSocket for longer lists)                                                                                                                                                                                                                                                               |
| HTTP time limit     | 5 seconds for a search. The connection closes after each request                                                                                                                                                                                                                                                           |
| Cursor              | 120 seconds                                                                                                                                                                                                                                                                                                                |

You can read the server's current limits (`max_limit`, `max_filters`, `max_subscriptions`, `max_message_length` and so on) with NIP-11.

```sh
curl -s -H 'Accept: application/nostr+json' https://search.yabu.me/
```

## 6. Rate limits and connections

| What                                                                                 | Limit                                                                                            |
| ------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------ |
| Requests (the HTTP API (search, parse, counts) and WebSocket REQ and COUNT together) | 120 per minute for each client address, burst 30                                                 |
| WebSocket commands                                                                   | 600 per minute for each connection, burst 64 (over that, Close 1008)                             |
| Subscriptions to new posts on a connection                                           | `max_subscriptions` in NIP-11 (a REQ over that is answered once)                                 |
| Subscriptions to new posts for each client address                                   | 128 (over that, `live updates unavailable: client subscription limit`; the results still arrive) |
| Subscriptions to new posts on the whole server                                       | 4,096 (over that, `live updates unavailable: subscription limit`)                                |
| Lifetime of a WebSocket                                                              | About 1 hour (connect again after Close 1001)                                                    |
| Connections that send nothing                                                        | Closed after 300 seconds                                                                         |

Over the limit, HTTP answers 429 (with `Retry-After`) and WebSocket `CLOSED` (`rate-limited: retry later`). If you run a bot, send `CLOSE` once you have the results, don't repeat the same search at short intervals, and use a newest-first subscription, which delivers new posts by itself.

## 7. About the results

- Kinds 1, 0, 20, 42, 1111 and 30023 are indexed, and feed definitions (31890). Lists of people (3, 30000 and 39089) are read for `following:` and `in:` but never appear in results. DMs and other private kinds never appear in search.
- Deletion requests (kind 5) and expiration (NIP-40) are applied to the results.
- Requests to vanish (NIP-62, kind 62) are honored if the server has this turned on. When a request whose `relay` tag has `ALL_RELAYS`, the URL of this search, or the URL of a relay Argus reads from **is sent to any of the relays Argus reads from**, all earlier events of that public key are removed from search and not accepted again. This can't be undone.
- `event` in the results is the original signed event, so your client can verify the signature.
- A newest-first subscription (live) delivers matches in the order they enter the index. Posts that come into a moving range such as `until:-1h` arrive oldest first.

## 8. Grammar versions

`grammar_version` in `/api/query/parse` is the version of the grammar. It is now **10**.

| Version       | What changed                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 2 and earlier | `since:` and `until:` accepted relative dates in Japanese (今日, 昨日, N日前, 今週, 先週)                                                                                                                                                                                                                                                                                                                                                         |
| 3             | Relative dates were removed (only `YYYY-MM-DD`). Modifiers can stand in more places                                                                                                                                                                                                                                                                                                                                                               |
| 4             | Added `language:` (`lang:`) and `following:`. `include:spam` and `nsfw:` became modifiers. Modifiers no longer count as operators                                                                                                                                                                                                                                                                                                                 |
| 5             | Added `is:reply`, `thread:`, proximity `"A B"~N`, times and times before now in `since:` and `until:`, NIP-05 in `to:` and `mention:`, and NIP-05 with a domain alone. Capitals in NIP-05 are accepted (an error before)                                                                                                                                                                                                                          |
| 5, addendum   | Aliases, keys in any letter case and with a full-width colon, Gmail-style forms, and the warning `unknown_operator` (2026-12-20). The canonical form is still version 5, so the version didn't change. `author:x`, `From:x`, `a \| b`, `a AND b`, `{…}`, `+word` and similar, which were words before, have a new meaning                                                                                                                         |
| 6             | Added proximity relations (OR groups in `AROUND`, `BEFORE`, `-AROUND`), the prefixes `nost*` and `t:nos*`, and `similar:`. The operator limit went from 5 to 8. `t:` ignores letter case. `"A B"~N` ignores order (the reverse order used to count about 2 more). `nost*`, `東京*` (400 `invalid_prefix`), `BEFORE` and `similar:x`, which were words before, have a new meaning (2026-12-20)                                                     |
| 6, addendum   | Added `is:bot` (alias `is:bots`) (2026-12-20). It only makes a value valid that was `invalid_value` before, so the version didn't change                                                                                                                                                                                                                                                                                                          |
| 7             | Added `title:`, `url:`, `quote:`, `len:`, `images:`, `geo:`, `client:`, `emoji:`, `label:`, `via:`, `pow:`, `is:quote`, `is:bridged`, `has:audio`, `cw`, `emoji`, `hashtag`, and the modifier `per_author:`. `t:` also matches a `#tag` in the text and ignores full or half width. Words are also searched in titles, summaries and image descriptions. `title:x`, `url:x` and similar, which were words before, have a new meaning (2026-12-22) |
| 8             | Added the reaction counts `likes:`, `reposts:`, `zaps:` and `replies:`, and `sort:top` and `sort:hot`. `replies:hello` and similar, which were words before, are now 400 `invalid_step` (2026-12-22)                                                                                                                                                                                                                                              |
| 8, addendum   | Added synonyms ([§4.2](#42-operators-keys)) (2026-12-22). The grammar is the same, so the version didn't change. Words like `寿司` find more results                                                                                                                                                                                                                                                                                              |
| 9             | Added named feeds with `feed:`, and `me:`, `from:me`, `to:me`, `mention:me` and `following:me`. The values of `feed:` and `me:` don't count toward the 256 characters. `feed:x` and `me:x`, which were words before, are now 400 `invalid_value` (2026-12-24)                                                                                                                                                                                     |
| 10            | Added lists of people with `in:`, and `list` in feeds. The value of `in:` doesn't count toward the 256 characters. `in:x`, which was a word before, is now 400 `invalid_value` (2026-12-24)                                                                                                                                                                                                                                                       |

When the version goes up, queries that were valid before keep their meaning as far as possible. Any change is listed in this table.

## 9. Rules

- Only public posts are searched. When you redistribute results, respect the author's intent and the law where you are.
- Don't collect posts in bulk or use the service in a way that gets in the way of others. Requests over the limits are refused.
