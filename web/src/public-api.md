# Argus 検索 API の使い方

Argus（`search.yabu.me`）は Nostr の投稿を日本語で全文検索するリレーです。だれでも、登録なしで、
次の 2 つの口から使えます。

- **WebSocket（NIP-50）**: `wss://search.yabu.me/` に、`search` を書いた REQ を送る。Nostr のクライアントや
  bot から使う標準の方法で、新しい順の検索はそのまま新着の購読になります。
- **HTTP**: `POST https://search.yabu.me/api/search` に JSON を送る。1 ページずつ結果を受け取る、
  スクリプト向けの方法です。

この文書は利用者向けの説明です。検索文の文法は版 10 です（[文法の版](#8-文法の版)）。

## 1. はじめに

いちばん短い使い方です。

```sh
# HTTP: 「猫」を含む投稿の新しい 20 件
curl -s https://search.yabu.me/api/search \
  -H 'Content-Type: application/json' \
  -d '{"q":"猫"}'
```

WebSocket（`wss://search.yabu.me/`）では、NIP-50 の REQ を送ります。

```json
["REQ", "s1", { "search": "猫 写真 since:2026-12-01", "kinds": [1], "limit": 50 }]
```

WebSocket では、この REQ に `EVENT`（0 件以上）、`EOSE` が返り、その後も一致した新着の投稿が
`EVENT` で届きます。要らなくなったら `["CLOSE", "s1"]` を送ってください。

## 2. WebSocket（NIP-50）

### 2.1 検索の REQ

フィルタの `search` に検索文を書きます。ほかのキー（`ids`・`authors`・`kinds`・`since`・`until`・
`#t` などのタグ・`limit`）は NIP-01 と同じく結果を絞ります。

```json
["REQ", "s1", { "search": "猫 OR 犬 -spam", "authors": ["<64 桁の hex 公開鍵>"], "limit": 20 }]
```

- REQ のすべてのフィルタに `search` が要ります。`search` の無いフィルタは検索ではない普通の REQ として扱われ、検索と混ぜると
  `CLOSED`（`unsupported: search and filters without search in one request`）で断られます。
- 1 つの REQ にフィルタは 8 個まで。複数のフィルタの結果は和集合です。
- `limit` は省略時 20。100 を超える値は 100 として扱います。
- 検索文に知らないキーの演算子のような語（`colour:red`、`-form:x`）があると、答えの前に `NOTICE` を一つ送ります
  （`warning: unknown_operator form: (did you mean from:?) is searched as words` など）。その語はそのまま語として
  探し、結果は変わりません（[§4.2](#42-演算子キー)）。

### 2.2 返り方: 新しい順は続く、それ以外は一度きり

| 検索                             | 返り方                                                                            |
| -------------------------------- | --------------------------------------------------------------------------------- |
| 新しい順（既定）                 | `EVENT`…、`EOSE`、その後も新着を `EVENT` で配る。`CLOSE` か接続の終わりまで続く   |
| `sort:relevance`（関連度順）     | `EVENT`…、`EOSE`、`CLOSED`（`live updates only in newest order without offset:`） |
| `sort:top`・`sort:hot`（反応順） | 同じく一度きり                                                                    |
| `offset:N`（N ≥ 1）              | 同じく一度きり                                                                    |
| `mode:semantic`・`mode:hybrid`   | `EVENT`…、`EOSE`、`CLOSED`（`live updates only in keyword mode`）                 |
| すべてのフィルタが過去で終わる   | `EVENT`…、`EOSE`、`CLOSED`（`live updates only without an until in the past`）    |
| `likes:` など（反応の数）        | `EVENT`…、`EOSE`、`CLOSED`（`live updates only without reaction counts`）         |
| `similar:`（似た投稿）           | `EVENT`…、`EOSE`、`CLOSED`（`live updates only without similar:`）                |

`live updates ` で始まる `CLOSED` は正常の終わりです。REQ を送り直さないでください。
`live updates unavailable: ` で始まる `CLOSED` は、新しい順でも新着を配れなかった理由です（購読の上限、
索引の遅れ、語の前方一致 `nost*` の購読の上限 `live updates unavailable: prefix limit`、`until:-1h` のように
動く範囲の種類の上限 `live updates unavailable: sliding range limit`）。結果は届いています。

購読の間、今からの時間（`since:-1h`・`until:-1h`）は時計と一緒に動きます。

- 投稿は、条件に初めて合ったときに 1 度届きます。`until:-1h` なら、書かれてから 1 時間後（遅れはふつう 10 秒以内）です。
  それまでに削除された投稿は届きません。`猫 OR until:-1h` では、猫の投稿はすぐに 1 度だけ届きます。
- 日付や時刻（`until:2027-01-01`、フィルタの `until`）は動きません。その時が過ぎて、もうどの投稿も新しく一致しえなく
  なると、10 秒ほど後に `CLOSED`（`live updates only without an until in the past`）で終わります。初めから一致しえないなら、
  結果のすぐ後に終わります。`until:-1h since:-30m` のようにいつも空の範囲も同じです。
- まだ一致しうる間は続きます。`猫 OR until:2020-01-01` は終わりません。`猫 until:-1h` にフィルタの `until` を付けると、
  その時に書かれた投稿が 1 時間たつまで続きます。

新着の購読は、接続の寿命（下の表）で接続が閉じられたら、つなぎ直して REQ を送り直してください。
送り直した最初の結果には、前に受け取った投稿がまた入ることがあるので、イベント ID で重複を除いてください。

### 2.3 ページ送り

- **新しい順**: 受け取った最も古い投稿の `created_at` を次の REQ の `until` に入れます（同じ時刻の投稿は
  イベント ID で重複を除く）。上限はありません。`per_author:` を付けたときは、除かれた投稿があるので件数が
  `limit` より少なくても続きがあります。新しい投稿が 1 件も無いページのときだけ `until` を 1 減らし、
  0 件になるまで続けます。
- **関連度順**: 検索文に `offset:N` を足して、先頭から N 件を飛ばしたページを求めます（N は 0〜999）。
  どのページも先頭から 1,000 件の中に収まるよう、`limit` は `1000 − N` に切り詰められます。

```json
["REQ", "p2", { "search": "猫 sort:relevance offset:50", "limit": 50 }]
```

### 2.4 件数（NIP-45 COUNT）

```json
["COUNT", "c1", { "search": "猫 since:2026-12-01" }]
```

答えは `["COUNT", "c1", {"count": 1234, "approximate": true}]` です。件数は目安で、実際の結果より多いことが
あります（期限切れや削除がまだ索引から消えていない投稿を含みうる）。`mode:semantic`・`mode:hybrid` は
数えません。`per_author:` は数に反映しません。`similar:` も数えません（`CLOSED` `unsupported: similar: is answered by a search, not a count`）。

### 2.5 主な CLOSED の理由

| 理由                                                                                                                  | 意味                                                                                                                                    |
| --------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `invalid: query syntax`                                                                                               | 検索文の構文の誤り                                                                                                                      |
| `invalid: positive query term required`                                                                               | 肯定の語・条件が無い（否定だけなど）                                                                                                    |
| `invalid: query term has no tokens`                                                                                   | 語が解析で空になった（記号だけなど）                                                                                                    |
| `invalid: query value or limit`                                                                                       | 値の誤り、または文法の上限（[§5](#5-上限)）を超えた                                                                                     |
| `invalid: since: and until: take a date as YYYY-MM-DD (JST)`                                                          | 日付の形の誤り                                                                                                                          |
| `invalid: NIP-05 could not be resolved`                                                                               | `from:` などの `name@domain` を解決できなかった                                                                                         |
| `rate-limited: retry later`                                                                                           | 要求が多すぎる。しばらく待つ                                                                                                            |
| `error: search busy`                                                                                                  | 混雑。少し待って送り直す                                                                                                                |
| `error: search unavailable`                                                                                           | 検索が一時的に使えない                                                                                                                  |
| `unsupported: search mode`                                                                                            | 意味検索（`mode:`）が使えない（COUNT か、今のサーバが意味検索を持たない）                                                               |
| `unsupported: the search index does not have this operator yet`                                                       | 版 7 の演算子を索引の更新が終わる前に、または反応の数を数えていないサーバで `likes:`・`sort:top` などを使った（[§4.2](#42-演算子キー)） |
| `unsupported: has:zap requires zap receipts`                                                                          | `has:zap` はまだ使えない                                                                                                                |
| `invalid: the post of similar: is not indexed or has no text`                                                         | `similar:` の投稿が索引に無いか、本文が空                                                                                               |
| `invalid: semantic search needs words, and searches either profiles (kind:0) or posts`                                | 意味検索に語が無い、またはプロフィールと投稿を混ぜた                                                                                    |
| `error: semantic search busy`                                                                                         | 意味検索が混雑。少し待って送り直す                                                                                                      |
| `error: semantic search unavailable until the index has vectors`                                                      | 意味検索の準備ができていない                                                                                                            |
| `error: subscription memory limit`                                                                                    | サーバの購読用の領域が足りない。少し待って送り直すか、同時の購読を減らす                                                                |
| `error: subscription output limit`                                                                                    | 購読の送信が追いつかない（受信が遅い、一致が多すぎる）。条件を絞って送り直す                                                            |
| `invalid: sort: once per query, not negated, not alone as an OR branch` など                                          | 修飾子（[§4.3](#43-修飾子)）の位置の誤り                                                                                                |
| `invalid: feed not found`                                                                                             | `feed:` のフィードが無い（削除された、または公開した直後でまだ索引に無い）                                                              |
| `invalid: the feed is broken or selects nothing`                                                                      | フィードの定義が壊れているか、肯定の条件が無い                                                                                          |
| `unsupported: the feed asks for something Argus cannot search for`                                                    | フィードが Argus の扱わない条件を使う（[§4.5](#45-フィードfeed-と-me)）                                                                 |
| `invalid: with its feeds the query has too many conditions (64), or the request too many feeds (8) or following: (8)` | フィードを展開した後の上限を超えた                                                                                                      |
| `invalid: feeds use feeds more than 3 deep`、`invalid: a feed uses itself`                                            | フィードの入れ子が深すぎる、または自分自身を使う                                                                                        |
| `invalid: the query or a feed in it uses me; add me:<npub>`                                                           | `from:me` などがあるのに `me:` が無い                                                                                                   |
| `invalid: list not found`                                                                                             | `in:`（またはフィードの中）のリストが無い、または Argus が持っていない（削除された、大きすぎる、公開した直後）                          |
| `invalid: the list names nobody in public`                                                                            | リストに公開のメンバーがいない（空か、暗号化された項目だけ）                                                                            |
| `invalid: too many lists (8) or people in them (40000) in one request`                                                | `in:` の上限を超えた                                                                                                                    |

## 3. HTTP の API

### 3.1 `POST /api/search`

本文は JSON（`Content-Type: application/json`、16 KiB まで）。検索語を URL に入れないため POST だけです。

```json
{ "q": "猫 写真", "limit": 50, "sort": "newest" }
```

| キー     | 内容                                                                                                         |
| -------- | ------------------------------------------------------------------------------------------------------------ |
| `q`      | 検索文（必須）                                                                                               |
| `limit`  | 1〜100、既定 20（範囲外は 400 `invalid_request`）                                                            |
| `sort`   | `"newest"`・`"relevance"`・`"top"`・`"hot"`。検索文の `sort:` と同じで、両方書いて違えば 400 `sort_conflict` |
| `cursor` | 続きのページ（下）                                                                                           |

NIP-01 のフィルタの形でも送れます（`search` が必須）。

```json
{ "filter": { "search": "猫 sort:relevance", "kinds": [1], "since": 1767193200, "limit": 50 } }
```

**応答**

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

- `event` は署名付きの元のイベントです。
- `score` は新しい順では `null`、関連度順と意味検索では整数（大きいほど一致が強い）。関連度順は一致の強さに
  新しさを掛けます（作成から 0 日で 1.5 倍、3 日で 1.25 倍、時間がたつほど 1 倍に近づく）。`similar:` は新しさを
  掛けません。WebSocket の `offset:` のページは REQ ごとに今の時刻で順位を決める（1 時間ごとに丸める）ので、
  時刻の境をまたぐと前後のページで投稿が重なったり抜けたりすることがあります。
- `matched` は、その投稿が一致した語・引用・近接・前方一致の、検索文の中の位置（UTF-8 のバイト数、終わりは
  含まない）の一覧です。語の一致があるときだけ付きます（強調表示に使えます。意味検索の後半の投稿には付かない）。
- `next_cursor` があれば、同じ本文に `"cursor": "<next_cursor>"` を足して続きを求めます。カーソルは
  最初のページから **120 秒**で失効します（409 `cursor_expired`。最初から検索し直す）。
- `warnings` は結果についての警告で、あるときだけ付きます（`ignored_feed_modifiers`: フィードの中の並び順などの指定を
  使わなかった。`following_unknown`: `following:` の人の
  フォローの一覧を Argus が持っていない。`unknown_operator`: 知らないキーの演算子のような語を語として探した。
  そのときは `unknown_operators`（[§3.2](#32-post-apiqueryparse)）も付く）。
- `per_author:N` のページは `limit` より少ないことがあります。`next_cursor` があれば続きがあります。
- HTTP では `offset:` と `live:` は使えません（422）。

### 3.2 `POST /api/query/parse`

検索文を解析するだけで、検索はしません。

```json
{ "q": "猫 from:npub1… since:2026-12-01" }
```

答えは `{"grammar_version": 10, "ast": {…}, "canonical": "…", "warnings": [], "unknown_operators": [], "synonyms": []}` です。
`canonical` は正規形の検索文です（別名や Gmail 風の書き方は正規のキーと書き方に直ります）。`warnings` には、
受け付けたが今は効かない項が入ります: `ignored_include`（`spam` 以外の `include:`）、`ignored_nsfw`（`nsfw:false`。
まだ何も隠さない）、`ignored_live`（`live:`）、`ignored_sentiment`（`sentiment:`）、`ignored_domain`（`domain:`）、
`unknown_operator`（知らないキーの演算子のような語。語として探す）。

`unknown_operators` はその語ごとの説明です。

```json
{ "q": "猫 -form:x colour:red" }
```

```json
"unknown_operators": [
  { "key": "form", "span": { "start": 5, "end": 10 }, "suggestion": "from" },
  { "key": "colour", "span": { "start": 12, "end": 19 } }
]
```

`key` は書いたままのキー、`span` はキーとコロンの位置（UTF-8 のバイト数、終わりは含まない）、`suggestion` は
近いキー（綴りの誤りや別名から）、`planned: true` はまだ使えない予定のキー（今はありません）です。

### 3.3 `POST /api/aggregate`（件数の推移）

検索に一致する投稿の数を、時間ごと・日ごと（JST）と種類ごとに返します。結果の投稿は返しません。

```json
{ "q": "猫", "bucket": "day", "since": 1764514800, "until": 1764687599 }
```

| キー     | 内容                                                                                     |
| -------- | ---------------------------------------------------------------------------------------- |
| `q`      | 検索文（必須）。語の一致（`mode:keyword`）だけ。式の `since:`・`until:` も期間の中で効く |
| `bucket` | `"hour"` か `"day"`（JST の 1 日）。省略時は期間が 3 日までなら時間、それより長ければ日  |
| `since`  | 期間の始め（UNIX 秒、含む）。省略時は `until` の 7 日前                                  |
| `until`  | 期間の終わり（UNIX 秒、含む）。省略時と未来は今                                          |

期間は、時間ごとなら 14 日、日ごとなら 400 日までです（超えるか空なら 400 `aggregate_range`）。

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

- `times` は期間のすべての区間を順に並べます（`[区間の始めの UNIX 秒, 件数]`。0 件の区間も入る。日ごとの区間の
  始めは JST の 0 時）。
- `kinds` は多い順に 20 種類まで。残りの合計が `other_kinds` です。
- 数えるのは検索と同じ投稿です（期限切れと kind 3 は除く）。
- `per_author:` は数に反映せず、警告 `ignored_per_author` を返します。
- 同時に数えられるのは全体で 2 つ、利用者のアドレスごとに 1 つです（503 `aggregate_busy`）。重すぎる集計は
  途中の数を返さず 422 `query_too_expensive`、意味検索は 422 `unsupported_mode`、`similar:` は 422
  `unsupported_similar` です。

### 3.4 エラー

エラーの本文は `{"code": "…", "message": "…", "span": {"start": 0, "end": 3}}` です（`span` は検索文の
誤りの位置で、UTF-8 のバイト数、終わりは含まない）。`code` で判断し、`message` は表示用ではありません。

| 状態 | 主な `code`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| ---- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 400  | `invalid_request`（本文の形の誤り、`limit` が範囲外）、`query_too_long`、`syntax`、`invalid_proximity`、`invalid_around`、`invalid_prefix`、`too_many_prefixes`、`topics_range`、`aggregate_range`、`invalid_value`、`invalid_step`（反応の数の段でない値）、`invalid_date`、`positive_required`、`empty_analysis`、`too_many_operators`、`too_deep`、`too_many_terms`、`*_placement`（修飾子の位置）、`per_author_with_offset`、`sort_conflict`、`invalid_cursor`、`search_required`、`filter_limit`、`following_too_large`、`too_many_bot_filters`（`is:bot` が 1 回の要求に 5 つ以上）、`me_required`（`me:` が要る）、`invalid_mode` |
| 404  | `not_found`（パスの誤り）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| 405  | `method_not_allowed`（GET などで送った）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| 408  | `request_timeout`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| 409  | `cursor_expired`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| 413  | `body_too_large`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| 415  | `Content-Type` が `application/json` でない                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| 422  | `live_requires_websocket`、`offset_requires_websocket`、`unsupported_mode`、`unsupported_operator`（サーバの準備ができるまで使えない演算子・並び）、`unsupported_similar`、`sort_needs_keywords`（`sort:top`・`sort:hot` を意味検索・`similar:` と使った）、`similar_not_found`、`list_not_found`、`list_empty`、`list_too_large`、`feed_not_found`、`invalid_feed`、`unsupported_feed`、`feed_too_large`、`feed_too_deep`、`feed_cycle`、`query_too_expensive`、`result_too_large`、`nip05_unresolved`                                                                                                                                  |
| 429  | `rate_limited`（`Retry-After` の秒数だけ待つ）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| 503  | `busy`、`aggregate_busy`、`search_unavailable`、`semantic_busy`、`semantic_unavailable`、`stats_loading`、`stats_unavailable`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |

429 と 503 は少し待ってから送り直してください。400・422 は送り直しても同じ結果です（`unsupported_operator` はサーバの準備ができれば使えます）。

### 3.5 ブラウザから使う

HTTP の API（`POST /api/search`・`/api/query/parse`・`/api/aggregate`・`/api/topics`、`GET /api/stats`）は CORS のヘッダーを返しません。ほかのオリジンの
Web ページからは呼べないので、ブラウザでは WebSocket（[§2](#2-websocketnip-50)）を使ってください。

### 3.6 `POST /api/topics`（最近の話題）

最近の投稿で目立つ語を返します。期間の投稿から無作為に 200 件を取り出し、索引全体と比べて多く出る語を選びます。
プロフィールで bot と名乗る投稿者（`is:bot`）の投稿は除きます。スパムの絞り込みはしません（検索と同じ）。

```json
{ "range": "24h", "size": 10 }
```

| キー    | 内容                                                       |
| ------- | ---------------------------------------------------------- |
| `range` | `1h`・`6h`・`24h`（既定）・`7d`。ほかは 400 `topics_range` |
| `size`  | 1〜20、既定 10（範囲外は 400 `topics_range`）              |

```json
{
  "range": "24h",
  "at": 1767193200,
  "sampled": 200,
  "topics": [{ "text": "ザップ", "count": 12, "background": 480 }]
}
```

- `sampled` は取り出した投稿の数（200 まで）、`count` はそのうちその語を含む数、`background` は索引全体で
  その語を含む投稿の数です。語は目立つ順で、取り出した投稿の 3 件以上に出る語だけです。
- 投稿は期間全体から取るので、期間ごとにその期間の話題になります（`7d` は週全体、`1h` は直近 1 時間）。
  無作為に取るので、件数の少ない語は 1 分ごとの更新で入れ替わることがあります。
- 答えは期間ごとに 1 分間同じです（`at` は求めた時刻）。数えるのは kind 1・42・1111 の投稿です。
- 同時に求められる数は `/api/aggregate` と共通です（503 `aggregate_busy`）。時間内に終わらなければ 422
  `query_too_expensive`、検索が使えないときは 503 `search_unavailable` です。

### 3.7 `GET /api/stats`（公開の統計）

[統計のページ](https://search.yabu.me/stats)と同じ数を返します。引数は無く、だれにも同じ答えです。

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

- `range` は `24h`・`7d`・`30d`・`1y` です。まだ数えていない期間は入りません。`at` は数えた時刻です。
- `times` は `[始まり, 件数]` で、最後の 1 本は途中です。`bucket` は `hour`・`day`・`week`（日本時間の日と、月曜からの週）です。
- 数えるのは、いま検索できる kind 1・20・42・1111・30023 の投稿です。消えた投稿は、次に数えたときに減ります。
- 言語・クライアント・ハッシュタグの名前は、bot でない 11 人以上が使ったものだけ、20 個までです。言語とクライアントの
  ほかの分は `other` に入り、ハッシュタグのほかの分は出ません。`none` は値の無い投稿の数です。不適切な名前は、運用者の判断で出さないことがあります。
- `hashtags` は bot の投稿を数えません。`24h` には `hashtags` がありません。
- `bots` はプロフィールで bot と名乗る投稿者の投稿の数です。
- 数え直すのは 5 分〜1 時間ごとです。`ETag` があるので、`If-None-Match` を付けると、変わっていなければ 304 が返ります。
- 数え終わる前は 503 `stats_loading`、数えられないときは 503 `stats_unavailable`、統計を出していないサーバでは 404 です。

## 4. 検索文の書き方

### 4.1 語とつなぎ方

| 書き方                                       | 意味                                                                                           |
| -------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `猫 犬`                                      | すべて含む（AND）                                                                              |
| `猫 OR 犬`                                   | どちらか（`OR` は大文字。小文字の `or` は語）                                                  |
| `-犬`                                        | 除外（直前に空白、`-` の直後に語）                                                             |
| `"今日は寒い"`                               | 語の並びどおり（フレーズ）                                                                     |
| `"東京 タワー"~3`                            | 近接: 引用の語が順を問わず、間にほかの語を合わせて 3 個まで（N は 1〜10。演算子 1 個と数える） |
| `(猫 OR 犬) 写真`                            | グループ                                                                                       |
| `東京 AROUND 3 (タワー OR 駅)`               | 近接: 両側が順を問わず、間にほかの語が 3 個まで。両側は語・引用か、それらの OR の組            |
| `東京 BEFORE タワー`・`東京 BEFORE 3 タワー` | 左が右より前に（`BEFORE n` は間が n 個まで）                                                   |
| `東京 -AROUND 3 タワー`                      | 東京を含み、その近く（3 語以内）にタワーが無い                                                 |
| `nost*`                                      | 前方一致: `nostr`・`nostrich` などで始まる語（英数字 3 字以上、式に 1 つまで）                 |

- 語は、本文のほかに、投稿のタイトル（`title`・`subject` タグ）、`summary`・`alt` タグ、画像の説明（`imeta` の `alt`）
  からも探します。
- 大文字・小文字、全角・半角、ひらがな・カタカナ、空白の種類と数は区別しません（`"Nostr"` は `ＮＯＳＴＲ` にも一致）。
- 語の単位で比べます。ラテン文字の語の一部（`"Rust"` と `Rustacean`）には一致しません。
- 引用の中で `"` と `\` は `\"`・`\\` と書きます。
- `12:30`、`Re:ゼロ`、URL、`:smile:` のように、知らないキーのコロンは語の一部です（英字 2〜20 字のキーには
  警告 `unknown_operator` が付きます。URL と `nostr:` は付きません）。
- 近接（`"A B"~N`・`AROUND`・`BEFORE`）の語の単位は、漢字・かななどは 1 文字、ほかの文字は 1 語です
  （`"東京 タワー"~3` は `東京の高いタワー` にも `タワーから東京` にも一致）。引用の中の空白で区切った部分は、
  それぞれが続いた並びとして一致します。N が範囲外なら 400 `invalid_proximity`、両側の形の誤りは
  400 `invalid_around`。
- 前方一致 `nost*` は英字・数字だけの 3 字以上（`ab*` は 400 `invalid_prefix`）。語の前方一致とタグの前方一致
  （`t:nos*`）はそれぞれ式に 1 つまで（400 `too_many_prefixes`）。漢字・かな・アクセント付きの文字を含む語の `*`
  （`東京*`）も 400 `invalid_prefix` です。記号を含む語の `*`（`a-b*`）は語の一部です。
- 大文字の `BEFORE` は近接の演算子です。語として探すには `"BEFORE"` と引用してください。
- `AROUND`・`BEFORE`・`-AROUND` の両側の記号は照合に使いません（`foo BEFORE bar!` は `bar` で比べる）。
- `t:` の前方一致の値は文字・数字だけです。`t:foo_bar*` は `*` まで含めたタグの完全一致になります。

**Gmail 風の書き方**も使えます。解析の時に右の形に直すので、チップや共有リンクは右の形になり、演算子の数も
右の形と同じに数えます。

| 書き方                           | 同じ意味                   | 注意                                                                                 |
| -------------------------------- | -------------------------- | ------------------------------------------------------------------------------------ |
| `ビール \| ワイン`               | `ビール OR ワイン`         | 前後に空白。語に付いた `\|`（`a\|b`）は語の一部                                      |
| `猫 AND 犬`                      | `猫 犬`                    | 大文字だけ。小文字の `and`・`or` は語                                                |
| `{猫 犬 鳥}`                     | `(猫 OR 犬 OR 鳥)`         | `-{猫 犬}` は否定。演算子は OR（項の数 − 1）と、ほかの項と並ぶか否定のときだけ括弧 1 |
| `東京 AROUND 3 タワー`           | `"東京 タワー"~3`          | 1 語ずつの 2 つのとき。OR の組などは上の表の近接のまま。N は 1〜10                   |
| `+猫`                            | `"猫"`                     | 語の形のまま探す                                                                     |
| `newer_than:2d`・`older_than:1y` | `since:-2d`・`until:-365d` | 単位は `d`・`w`・`m`（30 日）・`y`（365 日）                                         |

### 4.2 演算子（キー）

| キー                                      | 値                                                                                                                      | 意味                                                                                                                                                                                                                                                                                              |
| ----------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `from:`                                   | 64 桁 hex・`npub1…`・`name@domain`・`domain`（`_@domain` と同じ）                                                       | 投稿者                                                                                                                                                                                                                                                                                            |
| `following:`                              | `from:` と同じ                                                                                                          | その人がフォローしている人（Argus が持つ最新の kind 3）の投稿                                                                                                                                                                                                                                     |
| `in:`                                     | `naddr1…`（kind 30000・39089）・`a:<kind>:<pubkey>:<d>`                                                                 | リストのメンバーの投稿（[§4.6](#46-人のリストin)）                                                                                                                                                                                                                                                |
| `feed:`                                   | `naddr1…`（kind 31890）・`a:31890:<pubkey>:<d>`                                                                         | 名前付きフィードの検索（[§4.5](#45-フィードfeed-と-me)）                                                                                                                                                                                                                                          |
| `to:`・`mention:`                         | 公開鍵（hex・`npub`）、`name@domain`・`domain`、`note1…`・`nevent1…`、`e:<id>`・`a:<kind>:<pubkey>:<d>`・`i:<外部参照>` | 宛先・言及（`p`・`e` などのタグ）                                                                                                                                                                                                                                                                 |
| `reply:`                                  | イベント ID（hex・`note`・`nevent`）、`e:`・`a:`・`i:`                                                                  | そのスレッドへの返信（NIP-10 の root、NIP-22 のコメント）                                                                                                                                                                                                                                         |
| `thread:`                                 | イベント ID（hex・`note`・`nevent`・`e:<id>`）                                                                          | そのスレッドの最初の投稿と、それを root とするすべての投稿                                                                                                                                                                                                                                        |
| `is:`                                     | `reply`・`bot`・`quote`・`bridged`                                                                                      | 返信（NIP-10 の kind 1・42、NIP-22 の kind 1111。URL などへのコメントも返信）。`-is:reply` で返信以外。`bot` はプロフィール（kind 0）の最新版で `"bot": true`（NIP-24）と名乗る投稿者の投稿、`-is:bot` でそれ以外。`quote` はほかの投稿の引用、`bridged` はほかの網から橋渡しされた投稿（NIP-48） |
| `kind:`                                   | 10 進の数 1 つ                                                                                                          | 種類（`kind:1` 投稿、`kind:0` プロフィール、`kind:30023` 長文記事、`kind:20` 画像、`kind:1111` コメント、`kind:42` チャンネル）。複数は `(kind:1 OR kind:42)`                                                                                                                                     |
| `t:`                                      | 文字列、末尾に `*` で前方一致（3 字以上、式に 1 つまで）                                                                | ハッシュタグ（`t` タグの値か、本文に書いた `#タグ`。大文字・小文字、全角・半角は区別しない。NIP-01 の `#t` のフィルタはタグの完全一致のまま）                                                                                                                                                     |
| `since:`・`until:`                        | `YYYY-MM-DD`、時刻 `YYYY-MM-DDTHH:MM[:SS]` に `Z` か `±HH:MM`、今からの時間 `-30m`・`-3h`・`-7d`・`-2w`                 | 日付はその日（JST）から・その日まで（その日を含む）。時刻はその時刻から・まで（含む）。今からの時間は、HTTP では最初のページの時刻、新着の購読では時計と一緒に動く                                                                                                                                |
| `has:`                                    | `image`・`video`・`url`・`audio`・`cw`・`emoji`・`hashtag`                                                              | 画像・動画・URL・音声・閲覧注意の印（NIP-36）・カスタム絵文字・ハッシュタグを含む                                                                                                                                                                                                                 |
| `site:`                                   | ドメイン                                                                                                                | 本文のリンクのドメイン（サブドメインを含む）                                                                                                                                                                                                                                                      |
| `language:`・`lang:`                      | `ja`・`en` など小文字 2 字                                                                                              | 本文の言語（Argus が判定。kind 0 は言語なし）                                                                                                                                                                                                                                                     |
| `title:`                                  | 語か `"引用"`                                                                                                           | タイトル（`title`・`subject` タグ）にその語・並びがある                                                                                                                                                                                                                                           |
| `url:`                                    | `example.com`・`example.com/blog/`                                                                                      | その URL を含む。ホストだけならそのホストちょうど、パスまで書けばそこから始まる URL（スキームは不要）                                                                                                                                                                                             |
| `quote:`                                  | `note1…`・`nevent1…`・`naddr1…`・hex                                                                                    | その投稿・記事を引用した投稿                                                                                                                                                                                                                                                                      |
| `len:`                                    | 数か範囲（下）                                                                                                          | 本文の文字数。書いてあるまま数え、URL も含む                                                                                                                                                                                                                                                      |
| `images:`                                 | 数か範囲                                                                                                                | 画像の数                                                                                                                                                                                                                                                                                          |
| `geo:`                                    | geohash（12 文字まで）、`geohash~半径`                                                                                  | 投稿が付けた位置（下）                                                                                                                                                                                                                                                                            |
| `client:`                                 | 名前                                                                                                                    | 投稿に使ったクライアント（`client` タグ）                                                                                                                                                                                                                                                         |
| `emoji:`                                  | 名前                                                                                                                    | カスタム絵文字（NIP-30）                                                                                                                                                                                                                                                                          |
| `label:`                                  | `値`・`名前空間/値`                                                                                                     | 投稿者が自分の投稿に付けたラベル（NIP-32）                                                                                                                                                                                                                                                        |
| `via:`                                    | `activitypub`・`rss` など                                                                                               | 橋渡し元の仕組み（NIP-48）                                                                                                                                                                                                                                                                        |
| `likes:`・`reposts:`・`zaps:`・`replies:` | `>=N`・`<N`                                                                                                             | 反応した人の数（下）                                                                                                                                                                                                                                                                              |
| `pow:`                                    | 数か範囲                                                                                                                | PoW のビット数（NIP-13。投稿者が目標を示したものだけ）                                                                                                                                                                                                                                            |
| `similar:`                                | イベント ID（hex・`note`・`nevent`）                                                                                    | その投稿に似た投稿（その投稿を除く。関連度順、新着の購読なし、件数なし。置ける位置は修飾子と同じ）                                                                                                                                                                                                |

**bot**: `is:bot` の一覧は、各投稿者の最新のプロフィールで決まります（`"bot": true` の真偽値だけ。文字列の
`"true"` は数えません）。投稿は書き換えないので、プロフィールを変えると過去の投稿にも数秒のうちに効きます。新着の
購読もその時点の一覧で判定します（bot と名乗った直後の数秒の投稿は `-is:bot` を通ることがあります）。ページを
めくる間に一覧が変わると、次のページからはその投稿者が加わる・外れることがあります。`is:bot` は 1 回の要求に
4 つまで。サーバの起動直後、一覧を読み終えるまでの短い間（ふつうは数秒。読めないときは 1 分までの間をおいて試し直します）は `is:bot`・`-is:bot` を含む検索と最近の
話題が 503 `search_unavailable` になります。

**数と範囲**（`len:`・`images:`・`pow:`）: `280`（ちょうど）、`>=280`、`<=20`、`>5`、`<5`、`100..500`。

**同義語**: 引用しない語のうち、`寿司`（`鮨`・`sushi`）のように意味の同じ語が決まっているものは、その語も探します。書いた語
だけを探すには `"寿司"` と引用します。否定の語（`-寿司`）、近接、`title:` などのキーの値、意味検索では広げません。広げたときは、
HTTP の答えと `/api/query/parse` に `"synonyms": [{"span": {"start": 0, "end": 6}, "words": ["鮨", "sushi"]}]` が付きます
（`span` は書いた語の位置）。WebSocket には知らせる欄がないので、結果に別の語の投稿が入ることがあります。辞書は少しずつ変わります。

**反応の数**（`likes:`・`reposts:`・`zaps:`・`replies:`）: その投稿にいいね（kind 7。`-` を除く）・リポスト・zap・返信を
した人の数です。1 人は種類ごとに 1 と数え、投稿者自身は数えません。使えるのは `>=N` と `<N` だけで、N は
1、2、3、5、10、20、30、50、100、200、300、500、1000、2000、3000、5000、10000、20000 のどれかです（ほかは `invalid_step`）。
Argus が索引に置くのは超えた段だけなので、正確な数も、誰が反応したかも答えません。反応は数分遅れて入ります。
Argus が読んでいるリレーに届いた反応だけの数で、誰でも作れるので、目安として使ってください。サーバが反応を数えて
いない間（NIP-11 の `limitation.reaction_counts` が `false`）は、`sort:top`・`sort:hot` とともに 422 `unsupported_operator` です。

**場所**: `geo:` は、投稿が自分で付けた位置（`g` タグなどの geohash）だけを、**投稿に入っている細かさのまま**探します。
Argus は位置を丸めません。細かい位置を付けて公開した投稿は、細かい `geo:` でも見つかります。位置の無い投稿は
出ません。`geo:xn76u` はその升目の中、`geo:xn76u~5km` は升目の中心から半径 5 km（1 m〜500 km、`50m`・`1.5km`
の形）に触れる升目の投稿です。端では円の少し外の投稿も出ます。検索の升目より粗い位置だけの投稿は、半径つきの
検索には出ません。

**版 7 の演算子**（`title:`・`url:`・`quote:`・`len:`・`images:`・`geo:`・`client:`・`emoji:`・`label:`・`via:`・`pow:`、
`is:quote`・`is:bridged`、`has:audio`・`cw`・`emoji`・`hashtag`）は、検索の索引の更新が終わるまで 422
`unsupported_operator` です。0 件とは返しません。`client:`・`label:`・`via:`・`title:` は投稿に書かれた値のままで、
Argus が確かめたものではありません。

**別名**: 次のキーと値は右の正規形として読みます。キーは大文字・小文字を区別せず（`From:`）、キーの直後の
全角コロン（`from：`）も使えます。

| 書き方                                                 | 正規形                             |
| ------------------------------------------------------ | ---------------------------------- |
| `author:`・`by:`                                       | `from:`                            |
| `mentions:`                                            | `mention:`                         |
| `tag:`・`hashtag:`                                     | `t:`（値の先頭の `#` を一つ除く）  |
| `after:`・`before:`                                    | `since:`・`until:`（値の形は同じ） |
| `lang:`                                                | `language:`                        |
| `subject:`                                             | `title:`                           |
| `has:images`・`photo`・`photos`・`picture`・`pictures` | `has:image`                        |
| `has:videos`・`movie`・`movies`                        | `has:video`                        |
| `has:link`・`links`                                    | `has:url`                          |
| `is:replies`                                           | `is:reply`                         |
| `is:bots`                                              | `is:bot`                           |
| `sort:new`・`latest`・`recent`                         | `sort:newest`                      |
| `sort:relevant`・`score`                               | `sort:relevance`                   |

表に無いキー（`colour:red`、綴りの誤りの `form:x`）は今までどおり語として探し、警告 `unknown_operator` で
知らせます（HTTP の `warnings` と `unknown_operators`、WebSocket の `NOTICE`）。近いキーがあれば候補を添えます。

`from:`・`following:`・`to:`・`mention:` の `name@domain` は NIP-05 として解決します（1 フィルタに 2 個、
1 REQ に 4 個まで）。大文字は小文字にそろえ、ドメインだけなら `_@domain` です。`reply:` に NIP-05 は使えません。
時刻にはオフセットが要ります（`2026-12-20T10:00` は `invalid_date`）。今からの時間は 3,650 日まで。
`kind:3`（フォローの一覧）は結果に出ません。`kind:31890`（フィードの定義）は、検索文に `kind:31890` と書くか、フィルタの
`kinds`・`ids` で指定したときだけ出ます。

### 4.3 修飾子

式全体の扱いを決める指定です。式の直下か AND の項に置き、否定の中や OR の枝そのものには置けません
（`invalid_*_placement`）。それぞれ 1 つまでで、演算子の数に入りません。

| 修飾子                    | 意味                                                                                                                                            |
| ------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `sort:newest`             | 新しい順（既定）。同じ時刻はイベント ID の昇順                                                                                                  |
| `sort:relevance`          | 関連度順（同点は新しい順）                                                                                                                      |
| `sort:top`                | 反応の多い順（いいね・リポスト・zap・返信の段の対数の和）                                                                                       |
| `sort:hot`                | 反応の多さに新しさを足した順（最近話題の投稿）                                                                                                  |
| `mode:keyword`            | 語の一致（既定）                                                                                                                                |
| `mode:semantic`           | 意味の近さ。上位 100 件まで。肯定の語が要る                                                                                                     |
| `mode:hybrid`             | 語の一致の後に、語は一致しないが意味の近い投稿（上位 100 件）を続ける                                                                           |
| `offset:N`                | WebSocket の一度きりのページ（N は 0〜999）                                                                                                     |
| `include:spam`            | 既定のスパムの絞り込みを外す（NIP-50。今は絞り込みが無いので変化なし）                                                                          |
| `nsfw:false`              | 閲覧注意の投稿を隠す（NIP-50。今は点数が無いので警告 `ignored_nsfw` だけ）                                                                      |
| `per_author:N`            | 同じ投稿者の投稿は 1 ページに N 件まで（1〜10）。新着は購読ごとに 1 時間に N 件まで。`offset:` とは使えない                                     |
| `me:`                     | この検索での「自分」（hex・`npub`・`name@domain`）。`from:me`・`to:me`・`mention:me`・`following:me` が指す人（[§4.5](#45-フィードfeed-と-me)） |
| `live:true`・`live:false` | 廃止。受け付けて無視する（警告 `ignored_live`）                                                                                                 |

意味検索（`mode:semantic`・`mode:hybrid`）は、否定の語と `from:`・`since:` などの条件で絞り込み、肯定の
語と引用で順位を決めます。プロフィール（`kind:0` だけ）と投稿は一つの問いで混ぜられません（400
`invalid_mode`）。

### 4.4 例

| 検索文                          | 意味                                               |
| ------------------------------- | -------------------------------------------------- |
| `猫 写真 -犬`                   | 猫と写真を含み、犬を含まない                       |
| `"今日は寒い" since:2026-12-01` | 12 月 1 日（JST）以降の、その並びを含む投稿        |
| `t:nostr has:image`             | ハッシュタグ nostr で画像のある投稿                |
| `from:npub1… (猫 OR 犬)`        | その人の、猫か犬の投稿                             |
| `kind:0 エンジニア`             | プロフィールの検索                                 |
| `site:<ドメイン>`               | そのドメイン（とサブドメイン）へのリンクを含む投稿 |
| `温泉 sort:relevance`           | 関連度順                                           |
| `猫 likes:>=10 sort:hot`        | 10 人以上がいいねした猫の投稿を、最近話題の順で    |
| `猫 since:-3h`                  | この 3 時間の猫の投稿                              |
| `thread:note1…`                 | そのスレッド全体                                   |
| `ラーメン -is:reply`            | 返信を除いた、ラーメンの投稿                       |
| `ラーメン -is:bot`              | bot と名乗る投稿者を除いた、ラーメンの投稿         |
| `"東京 タワー"~3`               | 東京とタワーが近くにある投稿                       |
| `ラーメン BEFORE 美味しい`      | ラーメンの後に美味しいが出てくる投稿               |
| `nostr* t:zap*`                 | nostr で始まる語と、zap で始まるハッシュタグ       |
| `title:日記 len:>=1000`         | タイトルに日記がある、1,000 文字以上の投稿         |
| `geo:xn76u~5km has:image`       | その場所の近くで、位置を付けて投稿した画像         |
| `ラーメン per_author:1 -has:cw` | 1 人 1 件まで、閲覧注意を除いたラーメンの投稿      |
| `similar:note1…`                | その投稿に似た投稿                                 |
| `冬の朝の散歩 mode:hybrid`      | 語の一致の後に、意味の近い投稿                     |

### 4.5 フィード（`feed:` と `me:`）

フィードは、名前を付けて公開した検索です。中身は kind 31890 のイベント（NIP-FE の案（nips の PR 1554）の形）で、
`feed:` に `naddr1…` を書くと、その検索として答えます。

| 検索文                         | 意味                                             |
| ------------------------------ | ------------------------------------------------ |
| `feed:naddr1…`                 | そのフィード                                     |
| `feed:naddr1… -from:npub1…`    | フィードから 1 人を除く                          |
| `feed:naddr1… 猫`              | フィードの中で「猫」を探す                       |
| `feed:naddr1… OR feed:naddr1…` | どちらかのフィード                               |
| `feed:naddr1… me:npub1…`       | 見る人によって変わるフィードを、その人として見る |

- **新着**: 新しい順ならふつうの検索と同じく購読が続きます。定義は REQ の時点のものを使い、フィードの変更や削除は次の REQ から
  効きます（接続の寿命があるので、遅れは最大でおよそ 1 時間）。フィードが `sort:relevance` などを決めているときは一度きりです。
- **並び順などの指定**: 式の `feed:` が 1 つだけで、式の直下か AND の項にあるときは、フィードの中の `sort:`・`mode:`・`per_author:` などを既定の値として
  使います（検索文に書いた指定が優先）。それ以外では使わず、HTTP の答えに警告 `ignored_feed_modifiers` が付きます。
- **見つからないフィードは誤り**です（0 件ではありません）。`-feed:…` でも同じです。公開してから使えるようになるまで数秒かかります。
- **ページの途中でフィードが変わる**と、HTTP の次のページは 409 `cursor_expired` になります。
- **反応の数**を使うフィードは、サーバが数えていない間 422 `unsupported_operator` です。

**`me:`** は、`from:me`（自分の投稿）・`to:me`・`mention:me`（自分あて）・`following:me`（フォロー中の人の投稿）の「自分」を決めます。フィードの中でも検索文でも
使えます。ログインや本人の確認はなく、書いた公開鍵として探すだけです。`me:` の値は検索の間だけ使い、記録しません。`me:` を書いた検索文を人に渡すと、
あなたの公開鍵も伝わります（Argus の画面の共有リンクは `me:` を除きます）。

**フィードを作る**には、[フィードの画面](https://search.yabu.me/#feeds)を使うか、次の形のイベントに署名して公開します。

```json
{
  "kind": 31890,
  "content": "猫の写真だけ",
  "tags": [
    ["d", "k3v9x2m7qhtz"],
    ["title", "猫の写真"],
    ["description", "猫の写真だけ"],
    ["feed", "[\"intersection\",[\"search\",\"猫 has:image -is:bot\"],[\"relay\",\"wss://search.yabu.me/\"]]"],
    ["alt", "Feed: 猫の写真"]
  ]
}
```

`feed` タグの JSON のうち、Argus が読むのは次のものです: `search`（この文書の検索文。いくつかあればどれか）、`kind`、`author`、`tag`（`#t` と `#p`）、
`created_at`、`scope` の `self` と `follows`（`me:` が要る）、それらを組み合わせる `union`・`intersection`・`difference`、`intersection` の中の `global` とこのリレーを指す `relay`。
人のリストの `list` も読みます（[§4.6](#46-人のリストin)）。ほかの条件（`dvm`・`wot`・ほかのリレーなど）や `similar:` が一つでもあれば、一部だけで答えず、全体を 422 `unsupported_feed` にします。

フィードにする検索の例（公開済みのものではありません。作るときの見本です）:

| 名前                               | 検索文                                              |
| ---------------------------------- | --------------------------------------------------- |
| 猫の写真                           | `猫 has:image -is:bot`                              |
| 日本語の長文記事                   | `kind:30023 language:ja`                            |
| Nostr の開発の話                   | `(t:nostrdev OR NIP OR リレー) language:ja -is:bot` |
| 今週のラーメン、関連度順           | `ラーメン since:-7d sort:relevance`                 |
| フォロー中の人の写真               | `following:me has:image -has:cw`                    |
| フォロー中の人の投稿（返信を除く） | `following:me -is:reply`                            |
| 自分あて                           | `to:me -from:me`                                    |

フィードはだれでも公開でき、Argus は中身を確かめていません。消すには、作者が削除の依頼（kind 5）を公開します。

### 4.6 人のリスト（`in:`）

`in:` は、リスト（NIP-51）のメンバーが書いた投稿を探します。フォローセット（kind 30000）とスターターパック（kind 39089）が使えます。リストの `naddr1…` を書いてください。

| 検索文                     | 意味                             |
| -------------------------- | -------------------------------- |
| `in:naddr1…`               | リストのメンバーの投稿           |
| `猫 in:naddr1…`            | メンバーの、猫の投稿             |
| `猫 -in:naddr1…`           | メンバー以外の、猫の投稿         |
| `in:naddr1… OR in:naddr1…` | どちらかのリストのメンバーの投稿 |

- **公開のメンバーだけを数えます。** 作者が暗号化した項目は読みません。リストの作者は、名前が載っていなければメンバーに含みません。
- **見つからないリストと、公開のメンバーがいないリストは誤り**です（422 `list_not_found`・`list_empty`。0 件ではありません）。`-in:…` でも、フィードの中のリストでも同じです。
- **変更**: 新しい版のリストは、公開から数秒後の次の検索から使います。開いている購読は、次の REQ まで（長くて約 1 時間）始めた時のメンバーのままです。
- **フィード**でも使えます: `["list", {"addresses": ["30000:<pubkey>:<d>"]}]`。`mappings` は省くか、`p` を `author` に対応させてください。ほかの対応は 422 `unsupported_feed` です。
- **リストは検索結果に出ません。** `kind:30000` でも、kind・作者・ID を名指しした `search` 付きの REQ でも何も返しません。ある人がどのリストに載っているかを Argus に尋ねる方法はありません。
- `mode:semantic`・`mode:hybrid` では `in:` を AND の項として書いてください。語と OR でつなぐと、意味の検索は絞り込まれません。
- 興味セット（30015）、ミュートリスト（10000・30007、`mute` という名前の 30000）、リレーのリストは使えません。
- 検索文と検索へのリンクには、どのリストを使ったかが書かれています。Argus はそれをログに残しません。
- サーバがリストを無効にしている間（NIP-11 の `limitation` の `lists` が `false`）、`in:` は 422 `unsupported_operator` です。

## 5. 上限

| 対象           | 上限                                                                                                                                                                                                                                                  |
| -------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 検索文         | 256 文字・1,024 バイト（UTF-8）。`feed:`・`in:`・`me:` の値は数えない（全体で 1,024 文字まで）                                                                                                                                                        |
| 演算子         | 8 個（キー付きの項、`OR`・`\|`、否定、括弧の組、近接の関係（`AROUND`・`BEFORE`・`-AROUND`）、前方一致、`similar:` をそれぞれ 1 と数える。波括弧は上の Gmail 風の表のとおり。修飾子・引用・`AND` は数えない）                                          |
| 前方一致       | 語の前方一致とタグの前方一致はそれぞれ式に 1 つ。語の前方一致の新着の購読はサーバ全体で 16 まで（超えると結果だけ届き `live updates unavailable: prefix limit`）                                                                                      |
| 動く範囲       | 新着の購読の `until:-N` と `-since:-N` は、合わせてサーバ全体で 16 種類まで。`until:-1h` と `-since:-1h` は 2 種類と数える（超えると結果だけ届き `live updates unavailable: sliding range limit`）。`since:-N` に上限は無い                           |
| 式の深さ・項   | 深さ 8、項 32                                                                                                                                                                                                                                         |
| 1 回の件数     | `limit` 1〜100（既定 20）                                                                                                                                                                                                                             |
| 検索の深さ     | 関連度順・`offset:` は先頭から 1,000 件まで。意味検索は上位 100 件                                                                                                                                                                                    |
| REQ のフィルタ | 8 個まで                                                                                                                                                                                                                                              |
| `following:`   | 1 人の一覧は 20,000 人まで、1 回の要求に 4 人分まで、合わせて 40,000 人まで（超えると `following_too_large`）                                                                                                                                         |
| `in:`          | 1 回の要求に別々のリスト 8 個、合わせて 40,000 人まで（同じリストも使うたびに全員を数える。超えると `list_too_large`）。タグ 2,000 個、本文（`content`。非公開のメンバー）64 KiB、全体 256 KiB のどれかを超える版は取り込まず、その前の版を使い続ける |
| `feed:`        | 1 回の要求に別々のフィード 8 個、入れ子 3 段、フィードを使う検索の `following:` は 1 回の要求に合わせて 8 個、展開した後の条件 64 個（REQ はフィルタごと）、定義 8 KiB まで                                                                           |
| HTTP の本文    | 16 KiB（`authors` はおよそ 240 件まで。長い一覧は WebSocket で）                                                                                                                                                                                      |
| HTTP の期限    | 検索 5 秒。接続は要求ごとに閉じる                                                                                                                                                                                                                     |
| カーソル       | 120 秒                                                                                                                                                                                                                                                |

現在のサーバの上限（`max_limit`・`max_filters`・`max_subscriptions`・`max_message_length` など）は
NIP-11 で確かめられます。

```sh
curl -s -H 'Accept: application/nostr+json' https://search.yabu.me/
```

## 6. レートと接続

| 対象                                                                     | 上限                                                                              |
| ------------------------------------------------------------------------ | --------------------------------------------------------------------------------- |
| 要求（HTTP の API（検索・解析・件数）と WebSocket の REQ・COUNT の合計） | 利用者のアドレスごとに毎分 120、burst 30                                          |
| WebSocket のコマンド                                                     | 接続ごとに毎分 600、burst 64（超えると Close 1008）                               |
| 1 接続の新着の購読                                                       | NIP-11 の `max_subscriptions`（超えた REQ は一度きりで答える）                    |
| 利用者のアドレスごとの新着の購読                                         | 128（超えると `live updates unavailable: client subscription limit`。結果は届く） |
| サーバ全体の新着の購読                                                   | 4,096（超えると `live updates unavailable: subscription limit`）                  |
| WebSocket の寿命                                                         | 約 1 時間（Close 1001 の後につなぎ直す）                                          |
| 受信の無い接続                                                           | 300 秒で閉じる                                                                    |

超えたときは HTTP なら 429（`Retry-After`）、WebSocket なら `CLOSED`（`rate-limited: retry later`）です。
bot は、結果を受け取ったら `CLOSE` を送り、同じ検索を短い間隔で繰り返さず、新しい順の購読（新着が
届く）を使ってください。

## 7. 結果について

- 索引の対象は kind 1・0・20・42・1111・30023 と、フィードの定義（31890）です。人のリスト（3・30000・39089）は `following:` と `in:` のために読むだけで、検索結果には出ません。DM などの非公開の kind は検索に出ません。
- 削除の依頼（kind 5）と期限（NIP-40）は結果に反映します。
- 消去の要求（NIP-62、kind 62）には、サーバがこの機能を有効にしていれば従います。`relay` タグに `ALL_RELAYS`、この検索の
  URL、または取り込み元のリレーの URL がある要求を**取り込み元のリレーのどれかに送ると**、その公開鍵のそれまでのイベントを
  すべて検索から消し、以後も入れません。元には戻せません。
- 結果の `event` は署名付きの元のイベントなので、クライアントで署名を確かめられます。
- 新しい順の購読（live）は、索引に入った順に一致を配ります。`until:-1h` のように動く範囲に入ってくる投稿は、古い順に届きます。

## 8. 文法の版

`/api/query/parse` の `grammar_version` が文法の版です。今は **10** です。

| 版     | 変わったこと                                                                                                                                                                                                                                                                                                                                                                 |
| ------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 2 以前 | `since:`・`until:` に日本語の相対日付（今日・昨日・N日前・今週・先週）を受け付けた                                                                                                                                                                                                                                                                                           |
| 3      | 相対日付を外した（`YYYY-MM-DD` だけ）。修飾子を置ける位置を広げた                                                                                                                                                                                                                                                                                                            |
| 4      | `language:`（`lang:`）・`following:` を加え、`include:spam`・`nsfw:` を修飾子にした。修飾子を演算子の数に入れない                                                                                                                                                                                                                                                            |
| 5      | `is:reply`・`thread:`・近接 `"A B"~N`、`since:`・`until:` の時刻と今からの時間、`to:`・`mention:` の NIP-05、ドメインだけの NIP-05 を加えた。NIP-05 の大文字を受け付ける（以前は誤り）                                                                                                                                                                                       |
| 5 追補 | 別名、大文字・小文字を区別しないキーと全角コロン、Gmail 風の書き方、警告 `unknown_operator`（2026-12-20）。正規形は版 5 のままなので版は上げない。以前は語だった `author:x`・`From:x`・`a \| b`・`a AND b`・`{…}`・`+語` などの意味が変わる                                                                                                                                  |
| 6      | 近接の関係（`AROUND` の OR の組、`BEFORE`、`-AROUND`）、前方一致 `nost*`・`t:nos*`、`similar:` を加えた。演算子の上限を 5 個から 8 個にした。`t:` は大文字・小文字を区別しない。`"A B"~N` は順を問わない（以前は逆順を約 2 多く数えた）。以前は語だった `nost*`・`東京*`（400 `invalid_prefix`）・`BEFORE`・`similar:x` の意味が変わる（2026-12-20）                         |
| 6 追補 | `is:bot`（別名 `is:bots`）を加えた（2026-12-20）。以前は `invalid_value` だった値が有効になるだけなので版は上げない                                                                                                                                                                                                                                                          |
| 7      | `title:`・`url:`・`quote:`・`len:`・`images:`・`geo:`・`client:`・`emoji:`・`label:`・`via:`・`pow:`、`is:quote`・`is:bridged`、`has:audio`・`cw`・`emoji`・`hashtag`、修飾子 `per_author:` を加えた。`t:` は本文の `#タグ` にも一致し、全角・半角を区別しない。語はタイトル・概要・画像の説明からも探す。以前は語だった `title:x`・`url:x` などの意味が変わる（2026-12-22） |
| 8      | 反応の数 `likes:`・`reposts:`・`zaps:`・`replies:` と `sort:top`・`sort:hot` を加えた。以前は語だった `replies:hello` などは 400 `invalid_step` になる（2026-12-22）                                                                                                                                                                                                         |
| 8 追補 | 同義語（[§4.2](#42-演算子キー)）を加えた（2026-12-22）。文法は変わらないので版は上げない。`寿司` のような語の結果が増える                                                                                                                                                                                                                                                    |
| 9      | 名前付きフィード `feed:` と、`me:`・`from:me`・`to:me`・`mention:me`・`following:me` を加えた。256 文字の上限に `feed:` と `me:` の値を数えない。以前は語だった `feed:x`・`me:x` は 400 `invalid_value` になる（2026-12-24）                                                                                                                                                 |
| 10     | 人のリスト `in:` と、フィードの `list` を加えた。256 文字の上限に `in:` の値を数えない。以前は語だった `in:x` は 400 `invalid_value` になる（2026-12-24）                                                                                                                                                                                                                    |

版が上がっても、前の版で有効だった式の意味はできるだけ保ちます。変わる場合はこの表に書きます。

## 9. 決まり

- 公開の投稿だけを検索します。結果の再配布は投稿者の意図と各国の法に従ってください。
- 大量の取得や、ほかの利用者の検索を妨げる使い方はしないでください。上限を超える要求は断られます。
