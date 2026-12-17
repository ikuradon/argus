# Argus の API（HTTP・WebSocket・入口）

serve が外に出す口の契約。検索文の書き方は [検索文法](query-grammar.md)、設定のキーは
[設定の一覧](configuration.md#2-argustoml-serve)、仕組みは [構成](architecture.md#4-serve-検索と配信)。

serve は OpenSearch だけで検索する（以前の tantivy バックエンドは取り除いた。[構成 §6](architecture.md#6-tantivy-の現状)）。

## 1. 口の一覧

| 待ち受け | 経路 | 内容 |
| --- | --- | --- |
| HTTP（`[serve] listen`） | `GET /` | WebUI（[§6](#6-webui-の配信)）。`Accept: application/nostr+json` なら NIP-11 |
| | `POST /api/search` | 検索（[§3.1](#31-post-apisearch)） |
| | `POST /api/query/parse` | 検索文の解析だけ（[§3.2](#32-post-apiqueryparse)） |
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
- 検索語は URL やアクセスログに入れない（POST の本文で送る）。応答とエラーは
  `Cache-Control: no-store`。
- エラーは `{code,message,span?}`。`span` は `{start,end}`（検索文の UTF-8 のバイト位置、終わりは
  含まない）。

| 状態 | 主な `code` |
| --- | --- |
| 400 | 構文の誤り、`invalid_cursor`、`sort_conflict`、`invalid_date`（`since:`・`until:` が `YYYY-MM-DD` でない）、`empty_analysis`、`search_required`、`filter_limit` |
| 408 | ヘッダーか本文の期限切れ |
| 409 | `cursor_expired` |
| 413 | `body_too_large` |
| 415 | メディア型か charset の誤り |
| 422 | 未対応（`live_requires_websocket`、`offset_requires_websocket` など）、費用の超過、解決できない NIP-05、1 件だけで応答の上限を超える |
| 429 | レートの超過（`Retry-After`） |
| 503 | 混雑、`search_unavailable`（OpenSearch に届かない・時間切れ・部分結果、mirror の状態が無い、索引の mapping が 4 より古い） |

## 3. HTTP の検索 API

### 3.1 `POST /api/search`

本文は次のどちらかの形。応答はどちらも `{hits:[{event,score}],next_cursor,generation}`。

- **`{q, limit?, cursor?, sort?}`**: `q` が検索文。`limit` は既定 20、1〜100。`sort` は
  `"newest"` か `"relevance"`（検索文の `sort:` と同じ。両方あって違えば 400 `sort_conflict`）。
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
  100 万倍を丸めた整数。
- 検索の範囲は、mirror が OpenSearch に写し終えた位置 P（`argus-mirror-state` の `max_seq`）まで。
  続きのページは最初のページの P を使う。mirror の状態が無いときは 503 `search_unavailable`。
- 各ヒットは期限（NIP-40）、kind、wire の条件を確かめてから返す。削除は mirror が索引から消した時点で
  検索から消える（serve はストアに問い合わせない）。落ちたヒットはそのまま消費し、同じ問いの続きを
  最大 3 ページまで取り直して、そこまでの結果を返す（落ちたヒットが多くてもエラーにしない）。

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

**失敗。** OpenSearch に届かない、時間切れ、5xx、部分結果（シャードの失敗など）、ヒットの確認中に
要求の期限や予算が尽きた場合は 503 `search_unavailable`。語が二つの解析のどちらでも空になる語・
引用は 400 `empty_analysis`。

### 3.2 `POST /api/query/parse`

`{q}` → `{grammar_version,ast,canonical,warnings}`（`grammar_version` は 3）。解析だけで、
NIP-05 の通信も索引への問い合わせもしない。`live:`・`offset:` も受け付ける（`live:` には警告
`ignored_live` を返す）。AST の形と例は
[検索文法](query-grammar.md) と [共有ベクトル](../tests/query-vectors.json)。WebUI は検索文の解析を
これに任せる。

### 3.3 予約したパス

`/api/similar`・`/api/profiles` は意味検索のための予約で、今は 404。検索文の `mode:` は `keyword`
だけを受け付ける。

## 4. WebSocket: NIP-50 と NIP-45

### 4.1 検索の REQ（NIP-50）

すべてのフィルタに `search` がある REQ を Argus が答える。`search` の無いフィルタの REQ は、入口が
有効なら背後のリレーへ送り（[§5](#5-入口)）、無効なら `CLOSED` で断る。両方を一つの REQ に混ぜると
`CLOSED`（`unsupported: search and filters without search in one request`）。

**新しい順は live。** 新しい順（既定の `sort:newest`）の REQ は、最初の結果の `EVENT`（0 件以上）と
`EOSE` の後も続き、新しく一致したイベントを配る（[§4.2](#42-live)）。クライアントの `CLOSE`、接続の
終了、寿命（`ws_max_lifetime`）まで続くので、EOSE の後に要らなければ `CLOSE` を送る。

**関連度順とページは一度きり。** どれか一つのフィルタが `sort:relevance` か `offset:N`（N ≥ 1）なら、
その REQ は `EVENT`（0 件以上）、`EOSE`、`CLOSED`（`live updates only in newest order without offset:`）
の順に返して終わる。`offset:0` は `offset:` が無いのと同じで live。

**過去で終わる範囲も一度きり。** すべてのフィルタの `until` が現在より前なら、その REQ も `EOSE` の後に `CLOSED`（`live updates only without an until in the past`）
で終える（`until` で遡る古いページなど）。後から索引に入った古い日付の投稿は、この REQ には
配らない。`until` の無いフィルタや未来の `until` が一つでもあれば live。検索語の `until:` はこの判定に
使わない。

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

**順序。** HTTP と同じ（既定は新しい順、`sort:relevance` でスコア順）。

### 4.2 live

新しい順の REQ は EOSE の後も続き、新しく公開された一致するイベントを配る。

- mirror の位置 P が進むたびに、前の位置から P までの文書を `origin_seq` の順に索引から読んで照合し、
  EOSE の後に順に配る。最初の検索と live の境目は P で、欠けも重なりもない。ただし最初の検索の後に
  削除されて同じイベントがまた入った場合は二度配ることがあり、索引から読んだ後に消された投稿は
  そのまま配る。
- 索引が遅れていれば、新しい順の REQ も一度きりとして答え、EOSE の後に `CLOSED`
  （`live updates unavailable: search index behind`）で終える: ストアの位置（`_doc/source` の
  `source_max_seq`、同じストアのもの）が P より先で、状態の更新が `mirror_lag_limit_seconds`（既定 60）
  より古いか、差が `mirror_lag_limit_seq`（既定 10000）を超えるとき。
- mirror の状態の `store_id` が変わったら（ストアの作り直し）、live の購読をすべて閉じる。
  `argus_serve_mirror_behind` がこの状態を 1 で示す。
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

- 件数は上限の目安で、実際の結果より多いことがある（期限切れ・削除済みでまだ索引から消えていない
  投稿を含みうる）。複数のフィルタは和集合。`limit` と `offset:` は件数に影響しない。
- 受け付け・レート・最初の処理の枠は一度きりの検索と共有し、誤りや混雑は検索と同じ理由の `CLOSED`。

### 4.4 購読と接続の上限

| 上限 | 超えたとき |
| --- | --- |
| live の購読の全体（`max_total_subscriptions`） | 一度きりで答え、EOSE の後に `CLOSED`（`live updates unavailable: subscription limit`） |
| アドレスごと（`max_subscriptions_per_ip`） | 同じく `live updates unavailable: client subscription limit` |
| 1 接続（`max_subscriptions`） | 同じく `live updates unavailable: connection subscription limit` |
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

`GET /`（NIP-11 の `Accept` でも Upgrade でもないもの）は組み込みの WebUI。ほかに
`GET /assets/<ハッシュつきの名前>`・`/favicon.svg`・`/apple-touch-icon.png`・`/og.jpg`・
`/THIRD_PARTY.txt` だけを配り、`/index.html` を含むそれ以外は 404。HEAD と POST `/` は 405。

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

`Accept: application/nostr+json` の `GET /` に答える。`supported_nips` は `[1, 11, 45, 50]`。
`limitation` に接続の全体とアドレスごとの上限、購読の実効の上限、`max_limit`・`default_limit`・
`max_filters`・`max_subid_length`・`max_message_length`、`ws_max_lifetime`、live の条件
（`search_live_opt_in` は `false`（指定は要らない）、`search_live_access` は live を使える相手）、`auth_required: false` を載せる。読み取り専用のときは
`restricted_writes: true`。入口が有効なときは説明文が入口のものになり、`max_subscriptions` は検索と
背後の小さい方で、`restricted_writes` は載せない（書き込みの可否は背後のリレーが決める）。
