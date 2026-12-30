# Argus の API（HTTP・WebSocket・入口）

serve が外に出す口の契約。検索文の書き方は [検索文法](query-grammar.md)、設定のキーは
[設定の一覧](configuration.md#2-argustoml-serve)、仕組みは [構成](architecture.md#4-serve-検索と配信)。

serve は OpenSearch だけで検索する。

## 1. 口の一覧

| 待ち受け | 経路 | 内容 |
| --- | --- | --- |
| HTTP（`[serve] listen`） | `GET /` | WebUI（[§6](#6-webui-の配信)）。`Accept: application/nostr+json` なら NIP-11 |
| | `POST /api/search` | 検索（[§3.1](#31-post-apisearch)） |
| | `POST /api/query/parse` | 検索文の解析だけ（[§3.2](#32-post-apiqueryparse)） |
| | `POST /api/aggregate` | 一致した投稿の件数の推移と種類ごとの件数（[§3.5](#35-post-apiaggregate)） |
| | `POST /api/topics` | 最近の投稿で目立つ語（[§3.6](#36-post-apitopics)。アドオン D） |
| | `GET /api/stats` | 公開の統計（[§3.9](#39-get-apistats)）。`ARGUS_STATS=on` のときだけ |
| | `GET /stats` | 公開の統計のページ（[§6](#6-webui-の配信)）。`ARGUS_STATS=on` のときだけ |
| | `GET /assets/…` など | WebUI の静的なファイル |
| WebSocket（`[serve] ws_listen`） | NIP-01 の文 | NIP-50 の検索 REQ、NIP-45 の COUNT（[§4](#4-websocket-nip-50-と-nip-45)）、それ以外は入口（[§5](#5-入口)） |
| 指標（`[serve] metrics_listen`） | `GET /metrics` | Prometheus 形式。監視用のネットワークだけ |

公開の HTTPS と WSS は同じ URL で、前段のリバースプロキシが Upgrade の有無で待ち受けを選ぶ。
HTTP の待ち受けへの Upgrade は 400 `http_listener`、WebSocket の待ち受けへの通常の HTTP は
426 `websocket_required`（`Upgrade: websocket` 付き）。

## 2. 共通の決まり

### 2.1 利用者の識別とレート

- 利用者のアドレスは TCP の相手。`[serve] trusted_proxies` の相手からは `X-Forwarded-For` を
  右から信頼済みの hop を除いて読む。信頼済みの相手から XFF が無い・不正・信頼済みの hop だけなら
  400 `forwarded_client_required`。
- 検索の要求は利用者のアドレスごとに `requests_per_minute`（既定 120）・`request_burst`（既定 30）。
  HTTP の検索と WebSocket の REQ で共有する。超えると 429（`Retry-After` 付き）。
- HTTP と WebSocket は別々の接続の枠を持つ（全体とアドレスごと。設定は
  [設定 §2.3](configuration.md#23-接続と要求の上限)）。WebSocket の枠が満ちたら 503 `busy`。

### 2.2 HTTP の要求と応答

- 本文は UTF-8 の JSON。`Content-Type` は単一の `application/json`（charset を付けるなら `utf-8` を
  1 回だけ）。違えば 415。本文は 16 KiB まで（超えると 413 `body_too_large`）、応答は 16 MiB まで。
- 期限: ヘッダー 5 秒、本文 5 秒、検索 5 秒、応答の送信 5 秒、接続全体 20 秒。HTTP は要求ごとに
  接続を閉じる。
- API の検索語は URL やアクセスログに入れない（POST の本文で送る）。応答とエラーは
  `Cache-Control: no-store`。例外は WebUI の共有用リンクと登録した検索エンジン（[§6](#6-webui-の配信)）:
  式が `GET /?q=` の URL に入る。serve は URL を記録せず、前段の静的配信の経路はアクセスログと
  トレースを付けない（この経路のアクセスログを有効にしない）。
- エラーは `{code,message,span?}`。`span` は `{start,end}`（検索文の UTF-8 のバイト位置、終わりは
  含まない）。

| 状態 | 主な `code` |
| --- | --- |
| 400 | 構文の誤り、`invalid_cursor`、`sort_conflict`、`invalid_step`（反応の数の段でない値）、`invalid_date`（`since:`・`until:` が `YYYY-MM-DD` でない）、`empty_analysis`、`search_required`、`filter_limit`、`following_too_large`（`following:` の一覧が 20,000 人を超える、1 ページで 5 人以上の `following:`、一覧が合わせて 40,000 人を超える）、`too_many_bot_filters`（1 ページ・1 つの REQ・COUNT で `is:bot` が 5 つ以上）、`invalid_mode`（[§3.4](#34-意味検索)）、`me_required`・`invalid_me_placement`（[§3.7](#37-フィードfeed)） |
| 408 | ヘッダーか本文の期限切れ |
| 409 | `cursor_expired` |
| 413 | `body_too_large` |
| 415 | メディア型か charset の誤り |
| 422 | 未対応（`live_requires_websocket`、`offset_requires_websocket`、`unsupported_mode`、`sort_needs_keywords` など）、`unsupported_operator`（文法 7 の演算子を、索引の mapping が 7 より前の間に使った、または反応の数の演算子・並びを、サーバが数えていない間に使った。0 件とは答えない）、費用の超過、解決できない NIP-05、リストの誤り（`list_not_found`・`list_empty`・`list_too_large`）、フィードの誤り（`feed_not_found`・`invalid_feed`・`unsupported_feed`・`feed_too_large`・`feed_too_deep`・`feed_cycle`。[§3.7](#37-フィードfeed)）、1 件だけで応答の上限を超える |
| 429 | レートの超過（`Retry-After`） |
| 503 | 混雑、`search_unavailable`（OpenSearch に届かない・時間切れ・部分結果、mirror の状態が無い、索引の mapping が 4 より古い）、`semantic_busy`・`semantic_unavailable`（[§3.4](#34-意味検索)） |

## 3. HTTP の検索 API

### 3.1 `POST /api/search`

本文は次のどちらかの形。応答はどちらも `{hits:[{event,score,matched?}],next_cursor,generation,warnings?}`。`matched` は、その投稿が一致した文字の葉（語・引用・近接・前方一致）の検索文の中の位置 `[{start,end}]`（UTF-8 のバイト、終わりは含まない）で、一つ以上あるときだけ付く（OpenSearch の named query の `matched_queries`。強調表示用。文字の葉ごとに `bool` で包んで `_name` を `s<start>-<end>` にする。highlighter は使わない。WebUI は REQ で検索するので、この欄ではなく同じ AST の肯定の葉から印を付ける）。`sort:relevance` の点数は一致の強さに新しさの係数（`(2 + 2^(-経過/3 日)) / 2` に比例。作成時刻の `exp` の減衰、基準は 1 時間ごとに丸めた今。古い投稿に比べて 0 日で 1.5 倍、3 日で 1.25 倍、1 か月で約 1 倍。100 万件の合成データで、よく出る語の上位 20 件のうち新しさなしの上位と同じものが 2 倍では 3 件前後、1.5 倍では 6 件）を掛けたもの（OpenSearch の `function_score`。HTTP のページの間はカーソルが評価の時刻と PIT を保つので順位は動かない。NIP-50 の `offset:` のページは REQ ごとの時刻で決めるので、時刻の境をまたぐと重なりや抜けがありうる）。`similar:` には掛けない（`more_like_this` は索引の多くに一致し、`function_score` は一致したすべてを点数付けするので 100 万件で約 6 倍遅い）。ふつうの `sort:relevance` は 100 万件の合成データで p50 21 ms（新しさなし 31 ms）。`matched` は否定の下の葉を含まない。`warnings` は結果についての警告の配列で、あるときだけ付く（`following_unknown`: `following:` の公開鍵のフォローの一覧が索引に無いか有効期限が切れていて、その条件は何にも一致しない。`unknown_operator`: 知らないキーの演算子のように見える語があり、語として探した。そのときは `unknown_operators` も付く。[§3.2](#32-post-apiqueryparse)）。

- **`{q, limit?, cursor?, sort?}`**: `q` が検索文。`limit` は既定 20、1〜100。`sort` は
  `"newest"`・`"relevance"`・`"top"`・`"hot"`（検索文の `sort:` と同じ。両方あって違えば 400 `sort_conflict`）。
- **`{filter, cursor?}`**: `filter` は NIP-01 のフィルタ 1 個（REQ に書くのと同じ JSON）。
  `search` が検索文（必須。無ければ 400 `search_required`）、`limit` がページの件数（既定 20、
  1〜100）。`ids`・`authors`・`kinds`・`since`・`until`・`#x` は REQ と同じく結果を絞る（一覧の上限も
  REQ と同じで、超えると 400 `filter_limit`。本文が 16 KiB までなので `authors` はおよそ 240 件で
  413 になる。長い一覧は WebSocket の REQ で送る）。知らないキーは無視する。順序は検索文の
  `sort:` で決める。
  例: `{"filter":{"search":"猫 sort:relevance","kinds":[1],"since":1767193200,"limit":50}}`

検索文の `live:` は 422 `live_requires_websocket`（`live:` は廃止した指定だが、HTTP の応答は
変えない）、`offset:` は 422 `offset_requires_websocket`（HTTP は `next_cursor` でページを送る）。

**結果。**

- `event` は署名付きの元のイベント（索引の `_source.event`）。`generation` は検索した時点の mirror の状態の位置 `{store_id,batch}`（`batch` は mirror が写し終えた ingest の確定の番号）。
- 順序: 既定は新しい順（`created_at` の降順、同じ時刻は ID の昇順）で、`score` は `null`。
  `sort:relevance` はスコア順（同点は新しい順・ID の昇順）で、`score` は OpenSearch のスコアの
  100 万倍を丸めた整数。`sort:top`・`sort:hot` は[反応の数](query-grammar.md#反応の数)による順で、`score` は
  その値の 100 万倍（反応の数そのものは返さない）。ページの送り方は `sort:relevance` と同じ（PIT、1,000 件まで）。
  意味検索・`similar:` とは一緒に使えない（422 `sort_needs_keywords`）。
- 検索の範囲は、mirror が OpenSearch に写し終えた位置 P（`argus-mirror-state` の `max_seq`）まで。
  続きのページは最初のページの P を使う。mirror の状態が無いときは 503 `search_unavailable`。
- 各ヒットは期限（NIP-40）、kind、wire の条件を確かめてから返す。削除は mirror が索引から消した時点で
  検索から消える（serve はストアに問い合わせない）。落ちたヒットはそのまま消費し、同じ問いの続きを
  最大 3 ページまで取り直して、そこまでの結果を返す（落ちたヒットが多くてもエラーにしない）。

**`per_author:N`。** 1 ページの中で同じ投稿者の投稿を N 件までにする。残りを埋めるため `limit` の 4 倍を読み、
足りなければ最大 3 ページ読み足して打ち切るので、ページは `limit` より短いことがある（`next_cursor` があれば続く）。次のページでは
数え直す。REQ では最初の結果のフィルタごとに同じ数え方、live では購読ごとに同じ投稿者へ 1 時間に N 件まで
（最初の結果は数えない）。COUNT は反映しない。

**同義語。** 引用しない語が[同義語](query-grammar.md#同義語)の辞書にあれば、同じ組の語も探し、答えに
`synonyms: [{span:{start,end}, words:[…]}]` を付ける（無ければ項目ごと省く）。加えた語に一致したヒットの `matched` は、
書いた語の位置を指す。COUNT・REQ・新着・`/api/aggregate` も同じように広げる（WebSocket には知らせる欄が無い）。

**カーソル。** 続きのページは `next_cursor` を `cursor` に入れて同じ本文で求める。

- カーソルは中身の見えない文字列（base64url で 2,048 バイトまで）で、検索の条件と順序、最初の
  評価時刻、解決した NIP-05 の鍵、最初の検索の範囲、最後に消費したヒットを認証付きで封じる。
  別の条件や別の形の本文で使うと 400 `invalid_cursor`。
- 最初のページから 120 秒で失効する（延長しない）。失効、または serve の再起動（鍵は起動ごとに作る）の
  後は 409 `cursor_expired`（R2 より前の版 2 以前のカーソルも、再起動をまたぐので 409）。
- スコア順は OpenSearch の PIT（120 秒）で全ページを同じ時点に固定する。serve が同時に開く PIT は
  512 まで。超えると最も古いカーソルの PIT を閉じ（そのカーソルは 409 `cursor_expired`）、すべてが
  処理中で閉じられないときだけ新しいスコア順の検索を 503 `search_unavailable` にする。PIT を開けない
  ときも 503。

**kind 3 は返さない。** フォローの一覧（kind 3）は `following:` のためだけに索引に置き、検索・COUNT・live の
結果には出さない。`kind:3` やフィルタの `kinds:[3]` は何にも一致しない。

**kind 31890 は求めたときだけ返す。** フィードの定義は、利用者の書いた検索文に否定でない `kind:31890` があるか、フィルタの `kinds`・
`ids` で名指ししたときだけ、検索・COUNT・件数の推移・live に入る。フィードの定義の中の `kind:31890` は数えない。

**失敗。** OpenSearch に届かない、時間切れ、5xx、部分結果（シャードの失敗など）、ヒットの確認中に
要求の期限や予算が尽きた場合は 503 `search_unavailable`。語が二つの解析のどちらでも空になる語・
引用は 400 `empty_analysis`。

### 3.2 `POST /api/query/parse`

`{q}` → `{grammar_version,ast,canonical,warnings,unknown_operators,synonyms}`（`grammar_version` は 10）。
`unknown_operators` は知らないキーの演算子のように見える語（`colour:red`、`-form:x`）の配列で、それぞれ
`{key, span, suggestion?, planned?}`（`key` は書いたままのキー、`span` はキーとコロンの UTF-8 バイト範囲、
`suggestion` は近いキーの正規形、`planned` は予定のキーの印。今は予定のキーが無いので付かない）。一つでもあれば
`warnings` に `unknown_operator` が入る。その語は語として探す（[検索文法](query-grammar.md#知らないキーの警告)）。解析だけで、
NIP-05 の通信も索引への問い合わせもしない。`synonyms` は[同義語](query-grammar.md#同義語)も探す語の配列
`{span, words}`（無ければ空。`ast` と `canonical` は書いたまま）。`live:`・`offset:` も受け付ける（`live:` には警告
`ignored_live` を返す）。AST の形と例は
[検索文法](query-grammar.md) と [共有ベクトル](../tests/query-vectors.json)。WebUI は検索文の解析を
これに任せる。

### 3.3 予約したパス

`/api/similar`・`/api/profiles` は意味検索のための予約で、今は 404。

### 3.4 意味検索

検索文の `mode:semantic` は意味の近さで、`mode:hybrid` は語の一致の後に意味の近い投稿を続けて返す
（`mode:keyword` が既定）。設定 `[serve.semantic] enabled` が偽なら 422 `unsupported_mode`。

- **問いの文。** 検索文の肯定の語と引用を空白でつないだもの（ruri-v3 の `検索クエリ: ` を前に付けて
  埋め込む）。否定の語、キー付きの条件（`from:`・`since:`・`has:` など）、修飾子、wire の条件は結果を
  絞るだけで順位には効かない。肯定の語が無ければ 400 `invalid_mode`。肯定の語と別の条件を OR で並べた枝
  （`猫 OR has:video`）は、その OR 全体を絞り込みに使わない（語は順位に効くだけなので、「語または動画」を
  「動画だけ」に狭めない）。否定の語は語の検索と同じく、どちらの解析でも空なら 400 `empty_analysis`。
- **対象。** 既定は投稿（kind 1・30023 など投稿の kind）。`kind:0`（検索文かフィルタの `kinds`）だけなら
  プロフィールを探す。プロフィールと投稿を一つの問いで混ぜると 400 `invalid_mode`。serve の埋め込みと
  同じ版（`emb_v`）のベクトルを持つ文書だけが対象で、まだ埋め込まれていない文書は意味検索に出ない
  （語の検索には出る）。
- **件数と順序。** 近さの上位 100 件（k = 100、Lucene の 8x 圧縮を oversample 3 で再採点）までで、
  `score` は OpenSearch のスコアの 100 万倍を丸めた整数（近い順、同点は新しい順・ID の昇順）。
  `sort:newest` を書けばその 100 件を新しい順に並べる（`score` は付く）。`mode:semantic` の HTTP は
  1 ページだけで `next_cursor` は無い。`limit` の既定は 20 なので、100 件すべては `"limit":100` で求める
  （HTTP は `offset:` を受け付けない。REQ は `offset:` で 100 件の中を進める）。
- **hybrid。** 語の検索（`sort:` に従う）をカーソルで送り、語の結果が尽きたページから、語の検索に
  一致しない意味の近い投稿（上位 100 件）を同じページの残りと続きのページで返す。語の結果の
  `score` は語の検索の規則、意味の結果は近さのスコア。
- **失敗。** 索引にまだベクトルの欄が無い（mapping 6 より前、再構築の途中）は 503
  `semantic_unavailable`。問いの埋め込みの枠（`embed_permits`）を 500 ms 待っても空かなければ 503
  `semantic_busy`。同じ問いの文の埋め込みは serve の中に覚える（`cache_entries` 件）。

### 3.5 `POST /api/aggregate`

本文 `{q, bucket?, since?, until?}`（知らないキーは 400）。`bucket` は `hour` か `day`（JST の暦日。キーは JST の
0 時の UNIX 秒）、省略時は期間が 3 日までなら `hour`、それより長ければ `day`。`until` は省略時と未来が今、`since`
は省略時 `until - 7 日 + 1`。期間は `hour` で 14 日、`day` で 400 日まで（区間は 337・401 個まで）。超えるか空
・負の期間は 400 `aggregate_range`。

答えは `{grammar_version, bucket, since, until, times: [[区間の始め, 件数]…], kinds: [[kind, 件数]…],
other_kinds, warnings, unknown_operators}`。`times` は期間のすべての区間を順に（0 件も）、`kinds` は多い順に 20 種類まで、
残りは `other_kinds` に足す。式の `since:`・`until:` は期間の中で効く。公開位置までで、期限切れと kind 3 は
数えない（検索と同じ）。`per_author:` は数に反映せず、警告 `ignored_per_author` を返す。

上限: 同時に 2 つ、利用者のアドレスごとに 1 つ（超えると 503 `aggregate_busy`）。OpenSearch の timeout 2 秒と
serve の期限（超えると 422 `query_too_expensive`。途中の件数は返さない）。語の一致だけ（`mode:semantic`・
`mode:hybrid` は 422 `unsupported_mode`、`similar:` は 422 `unsupported_similar`）。WebUI の件数グラフは、開いている間だけ（開いたとき、期間か実行した検索が変わったとき）呼ぶ。要求ごとにアドレスのレート（§2.1）を 1 つ使う。

### 3.6 `POST /api/topics`

アドオン D。本文 `{range?, size?}`（知らないキーは 400）。`range` は `1h`・`6h`・`24h`（既定）・`7d`、`size` は
1〜20（既定 10）。ほかは 400 `topics_range`。期間の公開位置までの kind 1・42・1111（期限切れを除く）から、
`sampler`（シャードごとに期間全体から無作為に 200 件。点数を `seq` の `random_score` にし、種は 60 秒ごとに変わる（serve が答えを覚える長さ）。新しい順に取るとどの期間も同じ投稿になり、点数が一定だと文書番号の小さい古いセグメントの投稿になる）の上で `significant_text`（`content` の語、照合は
`_source` の `event.content` を解析し直す。`filter_duplicate_text`、`min_doc_count` 3。シャードごとの `shard_min_doc_count` も 3 にして、1 件の投稿だけの語で候補が埋まらないようにする。シャード 1 つの索引で正確。シャードが増えると 2 件ずつのような語を落とし、`sampled` も 200 を超えうる）で目立つ語を選ぶ。
URL の断片、1 字のかな・記号、3 字以下のひらがなだけの語は除く。

期間ごとにその期間の投稿の語になる（7d は週の投稿全体から取り、直近の投稿には偏らない）。キャッシュなしの
時間は、期間が長いほど、取り出す件数が多いほど延びる（散らばった投稿の `_source` を読むため）。200 件取り出して語が 1 つも残らないときは警告のログ
（`phase = "topics_empty"`）を出す。

bot の一覧（`is:bot`）の投稿者の投稿は取り出さない（`must_not` に `pubkey` の `terms`。背景は索引全体のまま）。
決まった文面を繰り返す bot は、投稿の数は少なくても、一部の語の投稿の多くを占めるため。除いても時間はほとんど変わらない。
一覧を読み終える前は 503 `search_unavailable`。

答えは `{range, at, sampled, topics: [{text, count, background}]}`（`sampled` は取り出した件数、`count` はそのうち
語を含む件数、`background` は索引全体の件数）。期間ごとの答えを serve が 60 秒覚えて使い回す（`at` は求めた時刻）。

上限: `/api/aggregate` と同じ同時の枠（全体 2、アドレスごと 1。超えると 503 `aggregate_busy`）、OpenSearch の timeout
2 秒と serve の期限（超えると 422 `query_too_expensive`）、要求ごとにアドレスのレート（§2.1）を 1 つ。覚えた答えがあれば枠を取らずに返す。スパムの絞り込みはしない。WebUI は最初の画面の「最近の話題」を開いたときだけ呼ぶ。

### 3.7 フィード（`feed:`）

`feed:<naddr>` は kind 31890 のイベント（NIP-FE の案、未採用）の定義を式の木に置き換える。HTTP の検索、件数の推移、COUNT、REQ、live は
同じ一つの段（`argus-serve` の `feeds.rs`）を通る。読む形と上限は[文法](query-grammar.md#フィードと-me)、利用者向けの説明は
[使い方](public-api.md#45-フィードfeed-と-me)。

- 定義は要求のたびに索引（`argus-events`）から読む。アドレスごとに 1 回の検索で、入れ子は段ごとにまとめて読む。写しは持たないので、置き換え・
  kind 5・NIP-40・NIP-62・拒否リストは次の要求から効く。ほかのリレーにも、`naddr` のリレーの手がかりにも問い合わせない。
- `/api/query/parse` は索引を読まず、`feed:` を一つの条件として返す。
- 見つからないフィードは 422 `feed_not_found`（0 件とは答えない）。扱わない条件が一つでもあれば全体を 422 `unsupported_feed` にする。
- HTTP のカーソルは読んだ定義のイベント ID に結び付く。ページの間に変わると 409 `cursor_expired`。
- `[serve] feeds` が `false` の間は 422 `unsupported_operator`。
- 検索のログには今までどおり演算子の名前と数だけを書く（`feed`・`me`）。フィードのアドレス、定義、`me:` の値はログにも指標にも出さない。
- 指標は `argus_serve_feeds_total{result}`。`result` は読んだ定義ごとに `ok` か上の `code`。

### 3.8 人のリスト（`in:`）

`in:<naddr>` は kind 30000 か 39089 の公開のメンバー（`p` タグ）を著者の集合にする。`following:` と同じ段（`argus-serve` の `following.rs`）で、
フィードを展開した後に解決する。HTTP の検索、件数の推移、COUNT、REQ、live は同じ集合を使う。意味と上限は[文法](query-grammar.md#人のリスト)。

- リストは要求のたびに索引から読む（番地ごとに 1 回の検索）。集合だけをイベント ID で覚え、覚えているリストは最新の ID だけを読む。後のページは、その時のリストをもう一度読む。
- リストのイベントは `kinds`・`ids`・`#p`・`#d`・`kind:` で名指ししても**検索の結果に出ない**（フォローの一覧と同じ）。索引で探せるのは作者、kind、時刻、`d` だけで、
  名前とメンバーは文書に付けた元のイベント（`_source.event`）にしか無い。「この人を載せているリスト」を尋ねる方法を作らないため。`search` の無い REQ は今までどおり後ろのリレーに渡る。
- 検索のログには `in` の数だけを書く。番地、名前、メンバーはログにも指標にも誤りの文にも出さない。
- 指標は `argus_serve_lists_total{result}`（`hit`・`miss`・`not_found`・`empty`・`too_large`）。

### 3.9 `GET /api/stats`

公開の統計。決まった 4 つの期間の件数を serve が時計で数えて（`stats.rs`）メモリに持ち、誰にも同じ答えを返す。
引数は無く、`?` 以降は読まない。要求が OpenSearch の検索を起こすことは無く、`/api/aggregate` の枠も使わない。
`ARGUS_STATS`（[設定 §4.7](configuration.md#47-公開の統計)）が `on` でなければ 404 `not_found`。GET 以外は 405。

```json
{"periods": [{"range": "7d", "at": 1798350000, "bucket": "hour", "total": 42000,
  "times": [[1797742800, 250]], "kinds": [[1, 40000]],
  "languages": {"top": [["ja", 30000]], "other": 300, "none": 5000},
  "clients": {"top": [["example", 9000]], "other": 20000, "none": 13000},
  "hashtags": [["nostr", 120]],
  "media": {"image": 7000, "video": 400, "none": 35000}, "bots": 2000}]}
```

- **期間。** `range` は `24h`・`7d`・`30d`・`1y` の順。数がまだ無いか、続けて数えられなかった期間は入らない。
- **数える投稿。** kind 1・20・42・1111・30023 で、期限切れを除き、いま索引にあるもの。削除・消去要求・期限切れは次に数えたときに
  減る。`at` は数えた時刻。
- **`times`。** `[棒の始め, 件数]` を順に、0 件も。`bucket` は `hour`（24h は 25 本、7d は 169 本）、`day`（JST の日、31 本）、
  `week`（JST の月曜から、53 本）。最初の棒は欠けず、最後の棒だけが途中。
- **`languages`・`clients`。** `top` は多い順に 20 行まで、`other` はそれ以外の合計、`none` は値の無い投稿。
- **`hashtags`。** 多い順に 20 行まで（少ないことも、空のこともある）。bot の投稿は数えない。残りの合計は無い。
  **`24h` にはこのキーが無い**（1 日では名前を出せるタグがほとんど無いため）。
- **`media`。** 画像と動画の両方がある投稿は両方に数える。**`bots`** は `is:bot` の投稿者の投稿。
- **名前を出す条件。** 言語・クライアント・ハッシュタグは、その期間に bot でない投稿者が 11 人以上使ったものだけを出す。満たさない
  言語とクライアントは `other` に入り、ハッシュタグは出ない。人数は OpenSearch の `cardinality`（近似）で数え、比べた後に捨てる。
  答え・ログ・指標のどれにも出さない。鍵や ID を含む名前（NIP-19、16 桁以上の 16 進）、`#` で
  始まる名前（値に `#` まで書いたタグ。`#` の無いタグとは別に数えられる）、制御文字（改行など）を含む名前、`ARGUS_STATS_HIDDEN` の語も出さない。
- **数える間隔。** 24h は 5 分、7d は 15 分、30d と 1y は 1 時間ごとに、1 つずつ。OpenSearch の `timeout` 10 秒、専用の接続の期限 15 秒。
  時間切れや一部だけの答えは失敗として捨て、前の数を残す。3 回続けて失敗した期間は答えから外し、1 分後から間を延ばして試し直す。
- **キャッシュ。** `ETag` と `Cache-Control: public, max-age=60`。`If-None-Match` が合えば 304。
- **エラー。** 最初に数え終わる前（bot の一覧を読む前も）は 503 `stats_loading`、出せる期間が 1 つも無ければ 503
  `stats_unavailable`。要求ごとにアドレスのレート（§2.1）を 1 つ使う。

## 4. WebSocket: NIP-50 と NIP-45

### 4.1 検索の REQ（NIP-50）

すべてのフィルタに `search` がある REQ を Argus が答える。`search` の無いフィルタの REQ は、入口が
有効なら背後のリレーへ送り（[§5](#5-入口)）、無効なら `CLOSED` で断る。両方を一つの REQ に混ぜると
`CLOSED`（`unsupported: search and filters without search in one request`）。

NIP-50 には警告の欄が無いので、検索文に知らないキーの演算子のように見える語があると、REQ・COUNT の答えの前に
`NOTICE` を一つ送る（`warning: unknown_operator colour:, form: (did you mean from:?) are searched as words`。
キーは 4 つまで）。検索はその語で行い、答えは変わらない。

**新しい順は live。** 新しい順（既定の `sort:newest`）の REQ は、最初の結果の `EVENT`（0 件以上）と
`EOSE` の後も続き、新しく一致したイベントを配る（[§4.2](#42-live)）。クライアントの `CLOSE`、接続の
終了、寿命（`ws_max_lifetime`）まで続くので、EOSE の後に要らなければ `CLOSE` を送る。

**関連度順とページは一度きり。** どれか一つのフィルタが `sort:relevance` か `offset:N`（N ≥ 1）なら、
その REQ は `EVENT`（0 件以上）、`EOSE`、`CLOSED`（`live updates only in newest order without offset:`）
の順に返して終わる。`offset:0` は `offset:` が無いのと同じで live。

**反応の数も一度きり。** `sort:top`・`sort:hot` は関連度順と同じ理由の `CLOSED` で終わる。`likes:`・`reposts:`・
`zaps:`・`replies:` を含むフィルタが一つでもあれば、新しい順でも `CLOSED`（`live updates only without reaction counts`）
で終わる（反応は投稿の後に付くので、新着の投稿は一致しない）。

**意味検索は一度きり。** どれか一つのフィルタが `mode:semantic` か `mode:hybrid` なら、その REQ は
`EVENT`、`EOSE`、`CLOSED`（`live updates only in keyword mode`）で終わる（[§3.4](#34-意味検索)）。
`offset:N` は意味検索では上位 100 件の中を N 件飛ばし、hybrid では語の結果の後を数える。

**`similar:` も一度きり。** どれか一つのフィルタに `similar:` があれば、その REQ は `EVENT`、`EOSE`、
`CLOSED`（`live updates only without similar:`）で終わる。順位は既定で関連度順（`sort:` を書けばそれ）。
投稿が索引に無いか本文が空なら `CLOSED`（`invalid: the post of similar: is not indexed or has no text`）。

**索引がまだ持たない演算子。** 索引の mapping が 7 より前の間、文法 7 の演算子を含む REQ・COUNT は `CLOSED`
（`unsupported: the search index does not have this operator yet`）で断る。サーバが反応を数えていない間の `likes:`・`reposts:`・
`zaps:`・`replies:` と `sort:top`・`sort:hot` も同じ。

**終わった範囲も一度きり。** もう新しい投稿が一致しえない REQ も `EOSE` の後に `CLOSED`（`live updates only without an until in the past`）
で終える。どのフィルタも、`until`（wire の値か検索文の `until:`）が過去でもう何にも一致しえないとき（`until` で遡る
古いページなど）と、範囲がいつも空のとき（`until:-1h since:-30m`）。過去の `until` があっても、まだ一致しうるもの
（`猫 OR until:2020-01-01`、`until:-1h` と 1 分前の wire の `until`）は続く。後から索引に入った古い日付の投稿は、この REQ には
配らない。終わりの無いフィルタが一つでもあれば live。未来の `until` は、その時が過ぎてから同じ `CLOSED` で終わる
（[§4.2](#42-live) の「時刻の範囲」）。

`live updates ` で始まる `CLOSED` は正常の完了で、REQ を送り直さない（nostr-tools では `oneose` の
直後の `onclose`、rx-nostr では EOSE の後の `CLOSED`）。`live updates unavailable: ` で始まるものは、
新しい順でも続けられなかった理由を示す（[§4.4](#44-購読と接続の上限)、mirror の遅れ）。`error:`・
`invalid:` で始まる `CLOSED` は理由に応じた失敗。

**`live:` は廃止（2026-12-17）。** 以前は `live:true` を書いた REQ だけが続いた。古いリンクや
クライアントのために文法は `live:true`・`live:false` を受け付け、REQ では無視する（400 にしない）。
以前の `invalid: inconsistent live setting` と
`invalid: offset: is a page of the first results, not with live:true` は返さない。

**ページ（`offset:N`）。** 先頭から N 件（0〜999）を飛ばしたページを返す。REQ の `limit` は
`1000 − N` に切り詰め、どのページも先頭から 1,000 件の中に収まる。ページごとに別の時点の検索なので、
重複はイベント ID で除く。新しい順の続きは REQ の `until` で取る（上限なし）。

**順序。** HTTP と同じ（既定は新しい順、`sort:relevance` でスコア順、`sort:top`・`sort:hot` で反応の数による順）。

### 4.2 live

新しい順の REQ は EOSE の後も続き、新しく公開された一致するイベントを配る。

- mirror の位置 P が進むたびに、前の位置から P までの文書を `origin_seq` の順に索引から読んで照合し、
  EOSE の後に順に配る。最初の検索と live の境目は P で、欠けも重なりもない。ただし最初の検索の後に
  削除されて同じイベントがまた入った場合は二度配ることがあり、索引から読んだ後に消された投稿は
  そのまま配る。
- **時刻の範囲。** 今からの時間（`since:-1h`・`until:-1h`）は時計と一緒に動く。投稿は、REQ の後で条件に**初めて合ったとき**に 1 度だけ配る。
  - `since:-1h`: 遅れて索引に入った投稿も、配る時点で 1 時間以内に書かれたものだけを配る。
  - `until:-1h`: 投稿が 1 時間前のものになったときに配る（境目の秒を含む。`-since:-1h` はその 1 秒後）。古い順に届き、
    遅れはふつう 10 秒以内（5 秒ごとに見る）。その前に削除・Vanish・拒否・期限切れになった投稿は届かない。
  - OR・否定・複数のフィルタ・`feed:` の定義の中の範囲も同じ規則で、全体を一つの条件として見る。`猫 OR until:-1h` では、猫の投稿は
    索引に入ったときに届き、1 時間後にもう一度は届かない。範囲を外れてまた入る投稿（`since:-10m OR until:-1h`）も、
    また届くことはない（外れている間に索引に入った投稿も届かない）。
  - 日付・時刻と wire の `since`・`until` は動かない。もう何も一致しえなくなったら、送り終えてから
    `CLOSED`（`live updates only without an until in the past`）で終える。最後の投稿が索引に入るのを待つので、
    その時刻の 10 秒ほど後になる。索引が遅れている間は閉じない。`until:-1h` と wire の `until: T` なら、T までの投稿が
    1 時間前のものになる T の 1 時間後。
  - 仕組み: 購読ごとに「どの時刻まで配ったか」を持ち、その間に境目を越えた投稿を、全購読まとめて 1 回の範囲検索（`created_at`）で
    索引から読む。待っている投稿はメモリに置かないので、serve を起動し直しても失うものは無い。
    OpenSearch が答えない間は時刻が進まず、戻ってから追い付く（`live_park_max` を超えれば下の「照合が続けて失敗したら」と同じ）。
- `is:bot` は照合する時点の bot の一覧で決める（購読の後にプロフィールで bot と名乗った・やめた投稿者は、その後の
  投稿から変わる）。serve は一覧を 5 秒ごとに公開されたプロフィール（kind 0）から更新し、1 時間ごとに読み直す
  （そのときは本文に `bot` を含むプロフィールだけを読む。プロフィールのごく一部）。読み直しに失敗すると 5 秒から
  間を倍にして試し直し（最初に読み終えるまでは 1 分まで、その後は 5 分まで）、その間も新しいプロフィールで一覧を更新する。一覧の人数は
  `argus_serve_bot_authors`（読み終える前は -1）。5 万人を超えるとログ `bots_large`（OpenSearch の `terms` の上限は
  既定で 65,536）。
- 索引が遅れていれば、新しい順の REQ も一度きりとして答え、EOSE の後に `CLOSED`
  （`live updates unavailable: search index behind`）で終える: ストアの位置（`_doc/source` の
  `source_max_seq`、同じストアのもの）が P より先で、状態の更新が `mirror_lag_limit_seconds`（既定 60）
  より古いか、差が `mirror_lag_limit_seq`（既定 10000）を超えるとき。
- mirror の状態の `store_id` が変わったら（ストアの作り直し）、live の購読をすべて閉じる。
  `argus_serve_mirror_behind` がこの状態を 1 で示す。
- `following:` の一覧は REQ の時点のものを購読の終わりまで使う。一覧の置き換え・期限切れ・削除は
  次の REQ から効き、接続の寿命（`ws_max_lifetime` の 90〜100%）で REQ は必ず送り直されるので、
  遅れは最大でおよそ 1 時間。一覧が無い公開鍵の警告 `following_unknown` は REQ・COUNT には無い
  （HTTP の検索だけ）。
- `feed:` の定義、`in:` のメンバー、`me:` も REQ の時点のものを使い続ける。フィードやリストの置き換え・削除・期限切れは次の REQ から効く（同じくおよそ
  1 時間まで）。フィードの語は、直に書いた語と同じく、購読の間だけ percolator に登録される。
- 語と引用の照合は OpenSearch の percolator（`argus-live`）で行う。葉は一度ずつ登録して共有し、
  登録の `refresh` を待ってから EOSE を返す。否定・OR・属性・期限・wire の条件は serve が評価する。
- 照合が続けて失敗したら、その購読を最後に確定した位置で待たせ、P か mirror の位置が変わったら同じ位置から照合し直す
  （欠けない）。`live_park_max`（既定 600 秒）を超えたら、その WebSocket を Close 1001
  （`live delivery interrupted; please reconnect`）で閉じる。同じ接続の健全な購読も送り直しになる。
  空白に入った投稿は、送り直した REQ の最初の結果や通常の検索で補う。
- OpenSearch が文書から照合の問い合わせを作れずに拒んだ文書は、1 件ずつ照合し直し、それでも
  拒まれたら語と引用のどれにも一致しないものとして扱う（`argus_serve_os_rejected_documents_total`）。

### 4.3 COUNT（NIP-45）

`["COUNT", <id>, <filter>...]` の各フィルタに `search` が要る（無ければ入口へ送るか、入口が無ければ
`CLOSED`（`unsupported: COUNT needs search`））。応答は `["COUNT", <id>, {"count": N, "approximate": true}]`。

- `mode:semantic`・`mode:hybrid` のフィルタは数えない（`CLOSED`（`unsupported: search mode`））。
- `similar:` のフィルタも数えない（`CLOSED`（`unsupported: similar: is answered by a search, not a count`））。
- 件数は上限の目安で、実際の結果より多いことがある（期限切れ・削除済みでまだ索引から消えていない
  投稿を含みうる）。複数のフィルタは和集合。`limit` と `offset:` は件数に影響しない。
- 受け付け・レート・最初の処理の枠は一度きりの検索と共有し、誤りや混雑は検索と同じ理由の `CLOSED`。

### 4.4 購読と接続の上限

| 上限 | 超えたとき |
| --- | --- |
| live の購読の全体（`max_total_subscriptions`） | 一度きりで答え、EOSE の後に `CLOSED`（`live updates unavailable: subscription limit`） |
| アドレスごと（`max_subscriptions_per_ip`） | 同じく `live updates unavailable: client subscription limit` |
| 1 接続（`max_subscriptions`） | 同じく `live updates unavailable: connection subscription limit` |
| 語の前方一致（`nost*`）の live の購読の全体（16） | 同じく `live updates unavailable: prefix limit`（パーコレータで語を取り出せない葉は新しい投稿ごとに必ず評価するため。数は `argus_serve_live_prefix_refused_total`） |
| 時計で動く範囲の境目（`until:-1h` の 1 時間など、`until:-N` と `-since:-N` の異なる N。同じ N でも二つの形は別に数える）のサーバ全体の種類（16） | 同じく `live updates unavailable: sliding range limit`（境目ごとに読む投稿が増えるため。同じ形で同じ N の購読は何件でも 1 種類。`since:-N` は数えない。数は `argus_serve_rate_limited_total` の `sliding_range_limit`） |
| 購読が使うメモリ（全体 64 MiB、アドレスごと `subscription_memory_per_ip`、購読ごと 4 MiB） | `CLOSED`（`error: subscription memory limit`）で断る |
| 購読ごとの出力 | `CLOSED`（`error: subscription output limit`） |

live の件数が満杯でも検索は断らない。その REQ は結果を返してから理由付きの `CLOSED` で終わる
（WebUI は結果を残して「新着は受け取れません」と表示する）。数は `argus_serve_rate_limited_total` の
`subscription_limit_*` に入り、容量の警報はこれを読む。一度きりの検索は live の件数を使わない
（最初の処理の保持数とメモリの上限は両方に効く）。NIP-50 のクライアントや bot は CLOSE を送らない
ことが多いので、live の購読は接続の終了か寿命まで残る。

- **入力のレート**: 接続ごとに毎分 600 コマンド、burst 64。利用者のアドレスごとにもコマンドの数と
  バイト数を数える。超えると理由の無い Close 1008。
- **待ち**: 受け付けた REQ は最初の処理を始めるまで最大 10 秒待てる。混雑で期限に達したら Close
  1001 で閉じ、クライアントが送り直せるようにする。
- **アイドル**: 受信が 300 秒無ければ Close 1001。live の購読を持つ接続には 120 秒で Ping を送る。
- **寿命**: `ws_max_lifetime`（既定 3,600 秒、接続ごとに 90〜100% に分散）で Close 1001
  （`connection lifetime reached`）。購読ごとの `CLOSED` は送らない。nostr-tools の SimplePool
  （再接続あり）と rx-nostr は再接続して live の REQ を送り直す。`since` の無い REQ では届いた投稿が
  また届くことがあるので、クライアントはイベント ID で重複を除く。
- **serve の停止**: すべての WebSocket を Close 1001（`server shutting down`）で閉じる。扱いは寿命と
  同じ。

## 5. 入口

`[serve] upstream_url`（`ARGUS_UPSTREAM_URL`）に `ws://` の URL を設定すると、Argus の WebSocket は
検索以外の文を背後のリレーへ中継する入口になる。設定しなければ読み取り専用（`search` の無い REQ は
`CLOSED`、EVENT は `OK` false の `blocked: read-only`）。URL に資格情報と `#` は書けず、不正なら
serve は起動しない。

- **振り分け**: REQ と COUNT は、すべてのフィルタに `search` があれば Argus が答え、どのフィルタにも
  無ければ背後へ送る。混ぜると `CLOSED`。EVENT、AUTH（NIP-42）、`NEG-*`（NIP-77）、その他の文は
  背後へ送る。CLOSE はその ID を持つ側（両方なら両方）で効く。
- **接続**: クライアントの接続 1 本ごとに背後への接続を 1 本、背後へ送る最初の文が来たときに開く
  （検索だけのクライアントは背後につながない）。複数のクライアントで共有しない。
- **送り元のアドレス**: `X-Forwarded-For` にクライアントのアドレス（`trusted_proxies` で決めたもの）
  だけを入れる。背後のリレーはこの見出しを信じる設定にする（strfry なら `realIpHeader`）。見出しを
  付けたまま背後のリレーに届く経路は、見出しを自分で書き直す入口（Argus や前段のプロキシ）だけに
  する。背後のリレーが TCP の送り元で特権を与える範囲（strfry の特権読み取りの送り元など）に Argus の
  アドレスを入れない。
- **中身**: 中継する文は文字列のまま渡し、索引にも保存にも入れず、内容をログに出さない。読むのは
  文の種類、購読 ID、各フィルタの `search` の有無、EVENT・AUTH の `id` だけ。
- **購読 ID**: Argus と背後で一つの空間。背後へ送る REQ・COUNT の ID は Argus が振り直し、背後
  からの文はクライアントの ID に戻す。同じ ID の新しい REQ・CLOSE・検索の REQ が来ると、背後の購読は
  その場で終わる（背後へ `CLOSE` を送るか、まだ書いていない REQ なら捨てる）。遅れて届いた古い購読の
  文は捨てる。背後の購読は 1 接続 `upstream_max_subscriptions`（既定 64）まで、答えを待つ COUNT と
  開いた NEG もそれぞれ同じ数まで（超えると `CLOSED` `error: too many subscriptions`、NEG は
  `NEG-ERR`）。COUNT は答えか 30 秒で数から外れる。
- **NIP-42**: 背後の `AUTH` はそのまま届き、クライアントの `AUTH` も背後へ送る。認証は背後の接続に
  結び付く。AUTH イベントの `relay` タグはクライアントが接続した URL（入口）になるので、背後の
  リレーがその URL を受け付ける必要がある。
- **背後が止まっているとき**: 接続（5 秒まで）に失敗すると、およそ 10 秒は試さず、文は待ち行列で
  待つ。最初の文から 30 秒つながらなければ `error: relay unavailable` で答える（REQ・COUNT は
  `CLOSED`、EVENT・AUTH は `OK` false、NEG は `NEG-ERR`）。検索は影響を受けない。
- **背後の接続が切れたとき**: 背後の購読・認証・答えを待つ EVENT は失われるので、1〜3 秒おいて
  クライアントの接続を Close 1012（`relay connection lost`）で閉じる。クライアントはつなぎ直して
  購読し直す。
- **混雑**: 背後への接続は全体 `upstream_max_connections`（既定 64）、アドレス（IPv6 は /64）ごと
  `upstream_max_connections_per_ip`（既定 8）、同時に始める接続は 16 まで。空きが無ければ
  `error: relay busy`。背後へ書く待ちは 1 接続 256 件・`max_message_length` の 4 倍（512 KiB 以上）
  まで。背後からの 1 メッセージは `upstream_max_message_length`（既定 1,376,256 バイト）まで、読み
  始めたら 5 秒以内。超える文が来たら背後の接続を切り、待っていた購読・`OK`・NEG に
  `error: relay message too large` で答える（クライアントの接続は閉じない）。背後からの文を遅く読む
  クライアントは、30 秒空かなければ切る。背後の 1 接続は既定の値で最悪およそ 10 MiB を使いうる。
  設定の合計が 1 GiB を超えると serve は起動しない。
- 中継する文もクライアントの文として、接続ごと・アドレスごとの文の数とバイト数に数える。
- **指標**（内容は含まない）: `argus_serve_relay_connections_total{result}`、
  `argus_serve_relay_messages_total{direction}`、`argus_serve_relay_rejected_total{reason}`。

## 6. WebUI の配信

`GET /`（NIP-11 の `Accept` でも Upgrade でもないもの）は組み込みの WebUI。`GET /stats` は公開の統計のページ（`ARGUS_STATS=on` の
ときだけ。無効なら 404）で、WebUI とは別にビルドし、`/api/stats` を開いたときに読む（期間を選んでも要求は出ない。`stats_loading` の間だけ 15 秒おきに読み直す）。ほかに
`GET /assets/<ハッシュつきの名前>`・`/favicon.svg`・`/apple-touch-icon.png`・`/og.jpg`・
`/THIRD_PARTY.txt`・`/opensearch.xml` だけを配り、`/index.html`・`/stats.html` を含むそれ以外は 404。HEAD と POST `/` は 405。

- **カードのリンク**: `GET /?q=<検索文>`（WebUI の共有ボタンがコピーする形、ブラウザの検索エンジンが開く形）は
  同じ WebUI で、`public_origin` があれば `<title>`・`og:title`・`og:description`・`description` に検索文
  （1,024 バイトまで、制御文字・書式文字は空白に、表示は 80 文字まで）を、`og:url` にそのリンクを入れる。
  投稿・プロフィール・件数はカードに入れない。WebUI は開いた直後にアドレスバーを `#q=` の形に直す。
- **`/opensearch.xml`**: ブラウザの検索エンジン登録（OpenSearch description、`<link rel="search">`）。
  URL が絶対でなければならないので `public_origin` があるときだけ配り、無ければ 404。検索の URL は
  `<origin>/?q={searchTerms}`。

- **圧縮**: ビルド時に `br`・`gzip`・無圧縮の 3 つを作る。`Accept-Encoding` を解釈し、受け入れられる
  表現が無ければ 406。表現ごとの強い `ETag` と `If-None-Match` で 304。
- **キャッシュ**: `/assets/…` は `public, max-age=31536000, immutable`、それ以外の静的なファイルは
  `no-cache`。API・NIP-11・エラーは `no-store`。
- **見出し**: すべての静的な応答に CSP（`default-src 'none'; script-src 'self'; style-src 'self';
  img-src 'self' data: https:; connect-src 'self' [WebSocket の origin]; …`）、
  `X-Content-Type-Options: nosniff`、`Referrer-Policy: no-referrer`、COOP・CORP（`same-origin`。
  他のサイトがプレビューに読む `/og.jpg` だけ `cross-origin`）。画像（アイコン・バナー・本文の画像）
  だけは投稿者が指定した画像サーバから直接読む（閲覧者の設定で止められる）。
- **`public_origin`**: 設定したときだけ `connect-src` に WebSocket の origin（`wss://…`）を加え、
  `index.html` の `og:url`・`og:image` を絶対 URL にする。値は単一の正規の origin
  （`https://<DNS 名>[:port]`、開発用に `http://localhost` などのループバック）だけで、末尾の `/`、
  大文字、既定のポートの明記、パス、ワイルドカードなどは起動の失敗になる。
- **枠**: 静的な応答は検索と別に数える（アドレスごとに毎分 120・burst 40、同時 32）。
  `argus_serve_rate_limited_total` の理由は `static_rate_limited`・`static_busy`。
- **ビルド**: `argus-serve` の `build.rs` が `web/dist`（`manifest.tsv` に各表現の sha256 と長さ）を
  取り込んで照合する。`web/dist` が無ければ 1 枚のスタブ（`ARGUS_REQUIRE_WEB=1` なら失敗）。

WebUI の検索は WebSocket の REQ と COUNT だけで行い、`/api/search` は使わない（HTTP の検索は bot
などのクライアント向け）。

## 7. NIP-11

`Accept: application/nostr+json` の `GET /` に答える。`supported_nips` は `[1, 11, 40, 45, 50]`。
`limitation` に接続の全体とアドレスごとの上限、購読の実効の上限、`max_limit`・`default_limit`・
`max_filters`・`max_subid_length`・`max_message_length`、`ws_max_lifetime`、live の条件
（`search_live_opt_in` は `false`（指定は要らない）、`search_live_access` は live を使える相手）、反応を数えているか（`reaction_counts`）、`feed:` を使えるか（`feeds`）、`in:` を使えるか（`lists`）、公開の統計があるか（`stats`）、`auth_required: false` を載せる。読み取り専用のときは
`restricted_writes: true`。入口が有効なときは説明文が入口のものになり、`max_subscriptions` は検索と
背後の小さい方で、`restricted_writes` は載せない（書き込みの可否は背後のリレーが決める）。
