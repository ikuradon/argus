# Argus Search API v1


検索と構文解析の入出力は UTF-8 の JSON。成功時は HTTP 200。JSON のリクエストを使い、URL やアクセスログに検索語を入れない。

| 経路 | S3 の契約 |
| --- | --- |
| `POST /api/search` | 本文は次の二つの形のどちらか。応答はどちらも `{hits:[{event,score}],next_cursor,generation}`。 `event` は署名済みの元イベントの形。カーソルなしの初回は現行世代。順序と `score` は[検索バックエンド](#検索バックエンド)による。続きのページは `next_cursor` を `cursor` に入れて同じ本文で求める。検索文の `offset:` は 422 `offset_requires_websocket`、`live:` は 422 `live_requires_websocket`。<br>**`{q,limit?,cursor?,sort?}`**（従来の形。変えない）: limit は既定 20・1〜100。`sort` は `"newest"` または `"relevance"`（検索文の `sort:` と同じ。両方あって異なれば 400 `sort_conflict`）。<br>**`{filter,cursor?}`**（v3 §5）: `filter` は NIP-01 のフィルタ 1 個（REQ に書くものと同じ JSON）。`search` が検索文（必須。無ければ 400 `search_required`）、`limit` がページの件数（既定 20・1〜100）。`ids`・`authors`・`kinds`・`since`・`until`・`#x` のタグ条件は REQ と同じく結果を絞る（一覧の上限も REQ と同じで、超えると 400 `filter_limit`。ただし HTTP の本文は 16 KiB までなので、`authors` はおよそ 240 件で 413 `body_too_large` になる。長い一覧は WS の REQ で送る）。フィルタの未知のキーは REQ と同じく無視する（`kind` のような書き誤りは条件にならない）。順序は検索文の `sort:` で決める。カーソルは検索文とこれらの条件の両方に結び付き（一覧の順序と重複は問わない）、別の条件や `{q}` の形で使うと 400 `invalid_cursor`。例: `{"filter":{"search":"猫 sort:relevance","kinds":[1],"since":1767193200,"limit":50}}`。 |
| `POST /api/query/parse` | `{q}` → `{grammar_version,ast,canonical,warnings}`（`grammar_version` は 3）。パースだけで、nip05 通信も索引アクセスも行わない。 |
| `/api/similar`・`/api/profiles` | S4 のためのパス。S3 は未提供（404）。mode の keyword 以外は明示の未対応エラー。 |
| `GET /`、静的 asset | `argus-serve/src/web.rs` に S5 の組み込み配信を差せる境界。API と NIP-11 と WS の優先順位は [NIP-50 と NIP-11](s3-design.md#5-nip-50-と-nip-11)。 |

API のエラーは固定の `code` と `message`、必要な場合だけ span。
400（構文・カーソル不正・`sort` の矛盾・`since:`／`until:` が `YYYY-MM-DD` でない `invalid_date`。文法 v3 は相対日付を受け付けないので、HTTP と NIP-50 のクライアントは JST の日付を自分で計算して送る）、408（ヘッダーまたは入力の期限超過）、413（body 過大）、415（JSON のメディア型または charset が不正）、422（未対応・費用超過・解決不能・単体の結果過大）、409（`cursor_expired` または再開できない世代）、429（レート制限、`Retry-After`）、503（混雑・現行 reader の一時不調、OpenSearch バックエンドの `search_unavailable`）。
クエリ・応答・エラーとも `Cache-Control: no-store`。WebUI は同一 origin から使用し、サーバだけがパースする（`/api/query/parse`）。WebUI の検索は v3 §5 から WS の REQ と COUNT だけで、`/api/search` を使わない（HTTP の検索は bot などのクライアント向け）。TypeScript は AST の組み立て直しを共有ベクトルで確認する。

### C24

この節は tantivy バックエンド（`search_backend = "tantivy"`、既定）のカーソル。OpenSearch バックエンドのカーソルは[検索バックエンド](#検索バックエンド)。

- 母集団は初回の G と初回評価時刻の検索結果。最初から失効していた文書を除き、同時点での BM25、新しさと解決済み鍵で順位・母集団を固定する。続きも同じ G で再現する。
- 起点は消費した元の順位の最後の `(score, id)` の直後。同点は ID 昇順。採点の後で、最新の採用世代に同じ入場が生きており、今も期限内の文書だけを返す。削除・失効による除外は元の順位を消費する。
- opaque なカーソルに版、系列・世代、正規化した検索条件への認証済み結合、採点版、初回評価の時刻（失効と新しさの基準）、最後のスコアと ID、深さ、有効期限を結び付ける。改ざんや異なる問いへの流用を拒否する。
- nip05 の解決済み鍵を継続へ引き継ぎ、再解決しない。カーソルの base64url 表現は最大 2,048 bytes。デコード・復号の前に検査する。版と起動識別子を含む封筒に認証暗号を使い、封筒も認証の対象にする。
- 鍵はプロセスの起動ごとに生成する。形式とサイズが有効でも起動識別子が異なる場合は再起動後と同じ 409 `cursor_expired`。同じ起動で形式不正、認証失敗、問い違いは 400 `invalid_cursor`。
- 最初のページを確定した単調時計時刻から 120 秒、ちょうどで失効する。途中の応答確定でも検査し、時間切れでは 409 `cursor_expired`。継続で期限を伸ばさない。
- 元の 200 位で停止し、201 位以降を除外分の補充に使わない。最初の 200 順位が全滅、または残りが全滅なら、そこまで消費して `hits:[]`、`next_cursor:null`。次がある場合だけ消費位置が進んだカーソルを返す。
- 次の有効項目が単体なら上限内だが残りの応答枠に入らないときは、その項目を消費せず、消費済みの最後の順位でページを切る。一件だけでも封筒込みで上限超過なら 422 `result_too_large`、部分ページ・同じカーソルは返さない。
- 旧 G の消失・read error・再構築・採点契約の版違いは 409 `cursor_generation_unavailable`。途中で気付いても部分応答を返さない。カーソル無しの初回 G の read error や、最終確認に使う現行 reader が無い場合は 503。

### HTTP の返却確定

1. 初回と継続は同じ手順を使う。G で順位を確定し、採用世代の reader で入場と C7 を確認し、その時刻で期限切れを除く。過去 G だけが開けても検索成功にしない。
2. 応答を上限内で組み立て、送信側がヘッダーを書き始められる段階で確定を請求する。世代係は採用 reader がまだ有効か、採用世代が同じか、カーソルと各項目の期限を過ぎていないかを短く直列に検査する。すべて通った時点を応答確定点とし、ヘッダーと本文を一組で送信する。ソケットの空き待ちはこの直列操作の外で行う。
3. JSON 組立中に採用世代が変わったり失効境界を越えたりしたら、固定した順位から現時点の除外と消費位置を再計算する。応答を変更できる回数は初回に加えて 1 回まで。締切や再試行の上限に達すれば 503、カーソルそのものの失効は 409。
4. 送信側が応答を確定した後の墓標・失効・世代切替で、すでに渡した応答を取り消さない。送信開始前にキャンセルされた要求や検査に失敗した候補は送らない。送信の全体期限は §9。


構文と JSON AST の共有例は [検索文法](query-grammar.md) と [共有ベクトル](../tests/query-vectors.json) を参照。世代は `{store_id,batch}`。スコアは固定精度の整数。エラーの形式は `{code,message,span?}`。span は `{start,end}`（UTF-8 byte、終端は範囲外）。

## 検索バックエンド

`[serve] search_backend` は `"tantivy"`（既定）または `"opensearch"`。`[opensearch]` の `url`（`http://` のみ、既定 `http://127.0.0.1:9200`）と `timeout_ms`（既定 2000）で接続先を指定する。環境変数 `ARGUS_SEARCH_BACKEND` と `ARGUS_OPENSEARCH_URL` が設定ファイルより優先する。どちらの鍵も省略できる。切り戻しは `search_backend = "tantivy"` に戻して再起動する。`argus_serve_search_backend_info{backend}` が有効なバックエンドを 1 で示す。

tantivy バックエンドは上の C24 のとおりスコア順で、`sort:relevance`・`sort:newest` と body の `sort` を受け付けたうえで無視する（順序はスコア順のまま）。`sort:` はどちらのバックエンドでもキーとして解析するので、tantivy でも他の値は 400 `invalid_value`、位置の誤りは 400 `invalid_sort_placement`、検索文と body の不一致は 400 `sort_conflict` になる。これは意図した変更で、以前の tantivy は `sort:x` を普通の語として検索し、body の `sort` を 400 にしていた。以下は OpenSearch バックエンドの契約。

- 検索の範囲: `argus mirror` が OpenSearch に書いた最新の公開位置（状態文書の `max_seq`）と serve の採用世代の `max_seq` の小さい方を P とし、初回の検索は `origin_seq <= P` に限る。状態文書の `store_id` が serve の世代と異なる、または状態が無い場合は P を置かない（一度きりの検索は答える）。
- 順序: 既定は新しい順（`created_at` 降順、同時刻は ID 昇順）。`sort:relevance` または `sort:"relevance"` でスコア順（同点は新しい順・ID 昇順）。新しい順の `score` は `null`、スコア順は OpenSearch のスコアの 100 万倍を丸めた整数。
- 再照合: OpenSearch の各ヒットを serve の採用世代で ID から引き直し、生存・期限・kind・wire フィルタを確かめて元イベントを返す。落ちたヒットはそのまま消費し、同じ問いで `search_after` の続きを最大 3 ページまで取り直してから、そこまでの結果を返す。落ちたヒットが多いことはエラーにしない。一致件数による 422 や 200 位の上限は無い。1 ページの取得数は `max(2×limit, 20)`。
- カーソル（版 2）: 正規化した検索条件と順序への認証済み結合、初回の評価時刻、解決済み nip05 鍵、初回の P、最後に消費したヒット（返した、または落とした。先読みの 1 件は含めない）の並びの値を封じる。封筒・起動識別子・120 秒の失効（初回確定から、延長しない）・2,048 bytes の上限・400 `invalid_cursor`・409 `cursor_expired` は C24 と同じ。起動識別子を版より先に確かめるので、バックエンドを切り替えた（または戻した）再起動の前に発行した版 1・版 2 のカーソルは 409 `cursor_expired` になる。スコア順は OpenSearch の PIT（120 秒）で全ページを同じ時点に固定する。PIT の識別子はプロセス内に保持し、カーソルにはその参照だけを入れる。PIT を残すのは次のカーソルを返したときだけで、1 ページで終わる検索と最後のページを返した検索は PIT をその場で閉じる。serve が同時に開く PIT は 512 まで（要求の処理中と保持中の合計。OpenSearch 側の上限は 1000）。超えるときは最も古いカーソルの PIT を閉じ（そのカーソルは 409 `cursor_expired`）、全部が処理中で閉じられないときだけ新しいスコア順の検索を 503 `search_unavailable` にする。PIT が失われた場合は 409 `cursor_expired`。PIT を開けない（OpenSearch の同時 PIT 数の上限を含む）場合は 503 `search_unavailable`。世代の消失による 409 `cursor_generation_unavailable` は起きない。`generation` は元イベントを読んだ採用世代。
- 失敗: OpenSearch に接続できない、タイムアウト、5xx、部分結果（`allow_partial_search_results=false`、`timed_out`、シャード失敗）、およびヒットの再確認中に要求の期限・リース・raw の予算が尽きた場合は HTTP 503 `search_unavailable`（422 `query_too_expensive` にしない）、NIP-50 の REQ は `CLOSED`（`error: search unavailable`）。両方の解析で語が空になる語・引用は 400 `empty_analysis`。
- live: `live:true` の REQ は P から続きを配信する（初回の検索に入らなかった `(P, 採用位置]` を EOSE の後に C8 の順で配る）。ミラーの状態が無い、別の store、または serve の位置が P より先で、かつミラーが状態を最後に書いた時刻（`updated_at`）から `mirror_lag_limit_seconds`（既定 60 秒）を超えたか P との差が `mirror_lag_limit_seq`（既定 10000）を超えた場合、live の REQ は `CLOSED`（`error: search index behind`）で断る。`updated_at` の無い状態は古いとみなす。どちらも状態から読むので、再起動直後の serve でも止まったミラーを直ちに検出する。一度きりの検索は答える。`argus_serve_mirror_behind` がこの状態を 1 で示す。
- live の照合: 語と引用の葉は OpenSearch の percolator（`argus-live`）に一度ずつ登録し（参照数で共有、serve 起動後の初回使用で作り直す）、`refresh` の完了を待ってから EOSE を返す。全部が登録済みの葉はロックを待たずに使い、未登録の葉は待っている登録をまとめた一回の bulk で登録する。登録の待ちは要求の期限内に限り、超えれば `error: search unavailable` で断る（葉は参照されなくなった時点で消す）。各照合段階はその段階の文書（`content` だけ）を 32 件かつ 256 KiB までの要求に分けて percolate し（それより大きい文書は単独、同時に最大 8 要求、各要求で番兵を確かめる。`argus-live` の `content` 自体は形態素解析しない）、葉の真偽を既存の照合木に渡す。一つでも要求が失敗すれば、その段階全体を失敗として扱い、部分的な結果では配信しない。ただし OpenSearch が文書から percolate の問い合わせを作れずに拒んだ要求（400 `failed to create query`。例: `content.gram` の offset が逆行する文書。単独の文書は解析のされ方が違い、多くは通る）は、その要求の文書を一つずつ percolate し直す。単独でも拒まれた文書は語と引用のどの葉にも一致しないものとして扱い、`argus_serve_os_rejected_documents_total` に数えて警告を記録する（行は上のキャッシュに入るので、同じ文書で繰り返し記録しない）。段階は失敗にせず、縮めも待機もしない。NOT・OR・属性・相対日付・期限・wire フィルタは従来どおり serve が評価する。percolate の失敗は共有準備の失敗として扱い、上の待機と `live_park_max` に従う（CLOSED にしない）。percolate のタイムアウトは準備の予算切れと同じく段階を縮め、最後は 1 文書ずつにして、時間内に照合できない文書を切り分ける。percolate の結果は文書（イベント ID）ごとに保持し（最大 8 MiB、古いものから捨てる。葉の登録や `argus-live` の作り直しで全部捨てる）、同じ段階をやり直すときは未照合の文書だけを percolate する。準備・percolate・照合の間に次の世代が採用されて段階が捨てられた場合も（準備が期限切れやリース切れで終わった場合を含む）、タイムアウトと同じく段階を縮めて数え、縮めた状態は世代をまたいで、位置の待機中も持ち越す。タイムアウトや段階の破棄で手放した percolate は OpenSearch 上で最後まで走る（接続が閉じると取り消し扱いになるが、文書の解析は止まらない。`cancel_after_time_interval` も本文の `timeout` も同じ）。そのため手放したあとは、OpenSearch で走っている percolate（`X-Opaque-Id: argus-live-percolate` を `_tasks` で数える）が serve の送信中のぶん以下になるまで次の percolate を送らない。遅い OpenSearch で後続の要求がすべて検索キューの後ろでタイムアウトし続けるのを防ぐためである。待つのは最長 5 秒（live の段階の作業上限）で、超えた段階は何も送らずに percolate のタイムアウトとして扱う（段階を縮め、1 文書で待機する）。数を読めないときは待たない。これで照合に世代の間隔（約 1 秒）より長くかかる段階も、公開が続く間に配信される。待機中の位置は OpenSearch の復旧後、次の世代の採用で欠落なく再開する。
- 観測: `argus_serve_os_errors_total{kind}`、`argus_serve_os_dropped_hits_total`、`argus_serve_os_overfetch_pages_total`、`argus_serve_os_rejected_documents_total`、`argus_serve_live_stage_seconds_total{stage="percolate"}`。
- 一つの OpenSearch を共有できる serve は一つ（`argus-live` を起動ごとに作り直すため）。作り直すたびに番兵の ID を新しくし、percolate の応答に自分の番兵があることを確かめる。`argus-live` が消えた（404）、percolator の欄が無い、または他者に作り直されて自分の番兵が無い場合、その段階を失敗として待機させ、次の使用で作り直して葉を登録し直す（欠落はない）。二つの serve が同じ OpenSearch を使うと互いに作り直し続けるので、検証用の serve やテストを本番の OpenSearch に向けない。
- 検証: `ARGUS_OS_URL`（使い捨ての OpenSearch）を設定した `cargo test --release -p argus-serve os_container -- --ignored --skip os_live_step_latency` が（`ARGUS_OS_URL` が無ければ失敗する。毎秒の世代に対する live の時間を見るテストがあるので release で動かす） `tests/os-vectors.json` を検索と live の両方で照合し、カーソルの往復、再照合での除外、遅れたミラーの境界、OpenSearch の停止を確かめる。live の段階時間は `os_live_step_latency`（`--ignored`）で測る。

## 起動と公開世代

`argus --config argus.toml serve` と `pythia` は同じサーバーを起動する。HTTP 検索・API・NIP-11 は `[serve].listen`（既定 `127.0.0.1:8080`）、WS は
`[serve].ws_listen`（既定 `127.0.0.1:8081`）、Prometheus の `GET /metrics` は `[serve].metrics_listen`（既定 `127.0.0.1:9090`）で受け付ける。metrics はループバックに bind する。

取り込みと同じ `snapshot_retention_seconds` を配備設定から渡す。既定は 600 秒、serve の下限は 260 秒。serve に bind mount する単位は `data_dir/snapshots/` ディレクトリで、`CURRENT` はその中の原子的に置換されるテキストファイル。読み取り側の UDS は `signal_socket`（既定 `data_dir/generation.sock`）に bind する。合図なしでも毎秒 CURRENT を読む。

起動時に開いた世代の `store_id` と同じ系列を追う。store ID のない旧形式は、起動時に開いた一つの世代の再オープンを許す。別系列への切り替えには serve の再起動が必要。正規に公開された索引をディレクトリごとコピーして読み取る場合も同じ設定を使う。

`trusted_proxies` は CIDR の一覧。既定では TCP peer の IP を用いる。信頼済み peer からの `X-Forwarded-For` は右から信頼済み hop を除いて評価する。`requests_per_minute`（既定 120）と `request_burst`（既定 30）は WS の REQ と HTTP で共有する。

HTTP の JSON 入力は最大 16 KiB。応答の最大は 16 MiB。リクエスト本体には `Content-Type: application/json` を設定する。charset を添える場合は UTF-8 を使う。期限はヘッダー 5 秒、ボディ 5 秒、検索 5 秒、応答送信 5 秒で、接続全体に 20 秒の上限がある。HTTP は要求ごとに接続を閉じる。

HTTP は応答の実サイズを 64 MiB の出力枠に計上する。WS の出力には別の 64 MiB の枠があり、使用量は `argus_serve_work` の `http_output_bytes` と `ws_output_bytes` で個別に観測できる。

`argus_serve_reader_available` は有効な採用 reader の有無を 1 または 0 で示す。`argus_serve_reader_age_seconds` は保持している最古の reader の経過秒数で、保持中の reader がなければ 0。`argus_serve_reload_failure_seconds` は継続中の再読込失敗の経過秒数で、復旧すると 0 に戻る。

`argus_serve_http_search_stage_seconds` は成功した HTTP Search API の所要時間を入場、CPU 枠待ち、順位計算、返却 ID の再照合と JSON、書き出しに分ける。問いの分類と応答中の採用世代の変更を固定ラベルで記録する。

HTTP と WS は TCP 受付から独立した接続枠を持つ。`[serve]` の HTTP は
`http_connections`（既定 64）と `http_connections_per_ip`（既定 4）、
WS は `ws_connections`（既定 448）と `ws_connections_per_ip`（既定 28）で設定する。
公開設定の総枠は HTTP 512 本・WS 4,096 本、利用者 IP ごと各 64 本。それぞれの受け口で信頼済み proxy のヘッダー待ちを
接続枠の内数として最大 64 本まで許す。XFF を検査して、その受け口で利用者 IP の枠を
取得した時点でヘッダー待ち枠を返す。信頼済み proxy からの XFF が欠落、不正、
または信頼済み hop しか含まない場合は 400 `forwarded_client_required`。

HTTP 側の Upgrade は 400 `http_listener`、WS 側の通常の HTTP 要求は
426 `websocket_required` と `Upgrade: websocket` を返す。公開 HTTPS と WSS の URL は同じで、
proxy が受け口を選ぶ。WS の接続上限では 503 `busy` を返す。TCP 受付で枠を取れないときは、
WS 専用の最大 8 本・1 秒の枠でヘッダーを待ち、503 を書く。この応答枠も満杯なら接続を閉じる。
NIP-11 の `limitation` に両方の全体・IP ごとの接続上限、購読の実効上限、`ws_max_lifetime` を載せる。
以前の `connections`、`connections_per_ip`、`http_reserved_connections`、
`http_reserved_connections_per_ip` を使った設定は上の 4 項目に移行する。

WS は受信フレームが 300 秒なければ Close 1001 で終了する。ただし live 購読を持つ接続には、
受信フレームが 120 秒ないと Ping を送る（ブラウザは Pong を返すので、受信するだけの購読は
この終了にかからない。Pong も返さなければ 300 秒で終了する）。`[serve]` の
`ws_max_lifetime`（正の整数秒、既定 3,600 秒）は Upgrade から満了までの上限。
接続ごとの期限はその 90〜100% に分散し、Ping、Pong や購読操作でも延びない。
満了時は書き出し中のフレームを既存の送信期限内で
完了させ、未送信のキューを破棄して Close 1001（`connection lifetime reached`）を送る。
購読ごとの `CLOSED` は送らない。クライアントは再接続し、REQ を送り直して購読を再開できる。
再送の初回結果は再接続までの空白を補える。rx-nostr は元のフィルタを再送するため、
`since` を省略した REQ では約 1 時間ごとの寿命切断後に受信済みの投稿が再び届くことがある。
クライアントはイベント ID で重複を除く。
購読枠の拒否など購読単位の終了には、理由付きの `CLOSED` を返す。
受付済みの REQ は、メッセージ受信から IP のレート、初回の受付枠と実行 worker の開始を最大 10 秒待てる。
解析 job の実行開始からは、初回処理のための 5 秒予算を使う。
一時的な混雑で受付期限に達した場合は Close 1001 で切断し、再接続したクライアントが REQ を再送できるようにする。
停止猶予を超えた worker の異常では対象 REQ だけに `CLOSED`（`error: initial search worker unavailable`）を返す。
`argus_serve_ws_upgrade_rejected_total` は WS 側の接続枠で断った接続、
`argus_serve_ws_lifetime_closed_total` は寿命に達した接続を数える。

WS の入力は接続ごとに毎分 600 コマンド、burst 64 の固定枠を持つ。
この枠は `requests_per_minute` や `request_burst` の設定から独立している。一度きりの検索が既定なので、
同じ接続で検索を連続して送るクライアントは送信間隔と短時間の件数を管理する。
この枠を超えると接続を理由欄が空の Close 1008（ポリシー違反）で閉じる。
利用者 IP の入力上限などでも同じ close code を返す。

WS は JSON の検査・復号前に利用者 IP でもコマンド数とバイトを課金する。IP ごとの件数の既定値は 600/min・burst 64 で、要求の設定値が大きい場合はその値を用いる。バイトの burst は `max_message_length` の 4 倍（下限 64 KiB）、毎分の回復量は burst の 8 倍。REQ は従来の HTTP 共通の要求枠にも入る。wire のタグ値は 1 値 1,024 bytes 以内。保持する購読には全体 64 MiB、利用者 IP ごとに 8 MiB、購読の版ごとに 4 MiB の計上枠を適用する。受付時に組み立てたキーワード条件もこの枠に含める。別枠の通常 HTTP 検索が使えるよう、WS 初回検索と継続カーソルは通常 HTTP 検索と worker を分ける。カーソルは同時に 4 件まで受理する。

検索 REQ は既定で一度きり。初回の EVENT（0 件以上）、EOSE、`CLOSED`（`live updates require live:true`）の順に返す。
クライアントはこの理由を検索の正常完了として扱い、この REQ の再送は不要。
nostr-tools では `oneose` の直後の `onclose` に理由が渡る。rx-nostr では EOSE とその後の
`CLOSED` を確認する。`error:` や `invalid:` で始まる `CLOSED` は理由に応じて失敗として扱う。
`search` の式で `live:true` を指定した時だけ、EOSE 後も購読が続く。複数フィルタは
全て true、または全て false／省略に揃える。フィルタの未知キー `"live"` は指定として効かない。
NIP-11 の `limitation.search_live_opt_in` と `search_live_access` で実効条件を確認できる。
`[serve] live_access` は既定の `"anyone"` を受け付ける。将来用の `"authenticated"` は設定エラー。
結果を返す HTTP 検索では明示した `live:true`／`live:false` を 422 `live_requires_websocket` で返す。
`POST /api/query/parse` は [文法 v3](query-grammar.md) を検査し、両方の指定を受け付ける。

#### ページと件数（v3 §4）

- `offset:N`（[文法 v3](query-grammar.md#値と照合先)）は NIP-50 の REQ だけで使う。一度きりの検索で、先頭から N 件を飛ばした次のページを返す（`sort:newest` と `sort:relevance` のどちらでも）。N は 0〜999、REQ の `limit` は `1000 − N` までに切り詰めるので、どのページも先頭から 1,000 件の範囲に収まる。OpenSearch バックエンドは検索の `from` を使い、ページ同士は別の時点の検索になる。重複はクライアントがイベント ID で除く。`live:true` との組み合わせは `CLOSED`（`invalid: offset: is a page of the first results, not with live:true`）。新しい順の続きは従来どおり REQ の `until` で取る（上限なし）。
- HTTP の `POST /api/search` に `offset:` を書くと、どちらの本文の形でも 422 `offset_requires_websocket`（HTTP は `next_cursor` でページを送る）。
- NIP-45 `COUNT`: `["COUNT", <id>, <filter>...]` の各フィルタに `search` が必要（無ければ `CLOSED`（`unsupported: COUNT needs search`））。応答は `["COUNT", <id>, {"count": N, "approximate": true}]`。件数は上限の目安で、実際の結果より多いことがある。tantivy の索引では式の索引条件（語・kind・著者・期間など wire の条件を含む）に一致する文書数で、raw 本文・引用・タグを文書ごとに確かめる前の数。どちらの索引でも、期限切れ（NIP-40）・削除済みでまだ索引から消えていない投稿を含みうる。複数フィルタは和集合。受付・レート・初回の枠は一度きりの検索と共有し（初回の枠は応答を返すまで持つ）、誤りや混雑は検索と同じ理由の `CLOSED` で返す。`limit` と `offset:` は件数に影響しない。
- NIP-11 の `supported_nips` は `[1, 11, 45, 50]`。

live 購読の公開設定は全体 `max_total_subscriptions = 4096`（[v3-ui 設計](v3-ui-design.md#21-負荷試験と上限の提案)）、利用者 IP ごと
`max_subscriptions_per_ip = 512`、1 接続 `max_subscriptions = 8`。
分類後の初回処理・配信待機中も件数に含める。一度きりの検索は件数を消費しない。
初回の保持数（全体 1,024、IP 512、WS 32）およびバイトの上限は両方に適用する。
live の件数だけが満杯なら、一度きりの検索は続けられる。共有バイトが満杯なら両方とも拒否する。全体・IP・接続・保持バイトの上限を超えた REQ には、
それぞれ `error: subscription limit`、`error: client subscription limit`、
`error: connection subscription limit`、`error: subscription memory limit` の
`CLOSED` を返す。EOSE の後、一致がない購読も接続の寿命まで保持できる。
購読単位の出力超過では当該版に `error: subscription output limit` を返す。

ライブの共有準備が繰り返し失敗した場合は、影響を受けた購読を最後に確定した位置で待機させる。次の索引世代を採用すると、同じ版の保存位置からイベントを順に照合する。この継続区間に C8 の一致と順序を適用する。
待機期限を超えた場合は、その版が属する WS を Close 1001（`live delivery interrupted; please reconnect`）で閉じる。
同じ WS で最初に満了した版の期限から 0〜5 秒に終了処理の開始を分散し、進行中のフレームには別の書込み猶予を使う。
当該 WS の健全な購読も再接続して再送する。新しい版は切断前の位置を引き継がない。
切断前後の空白に入った投稿は、再送した REQ の初回結果と、`limit:0` や履歴上限で不足する場合の通常の HTTP 検索で補う。

`[serve]` の `live_park_max` は正の整数秒で、既定は 600 秒。購読が同じ位置で最初に待機した時刻から測る。WS の通信や購読操作、同じ世代の reader の開き直し、次世代で同じ位置の再試行が失敗することでは期限を延長しない。その位置を越えて照合と enqueue が進むと待機を解除する。

公開の live 上限は 4,096（以前は 1,024）。C10 のライブ照合は live 1,024 本で、HTTP 16 並列と一度きりの初回検索を重ね、
採用から対象版の最後の enqueue までを各コミット 500 ms 以内とする（計画 §10.11）。

API POST の Content-Type は単一の `application/json` とし、charset を添える場合は `utf-8` を 1 回だけ指定できる。重複や不正な引用符は 415。

## 入口（v3 §6）

`[serve] upstream_url`（環境変数 `ARGUS_UPSTREAM_URL`、空なら無効）に `ws://` の URL を設定すると、Argus の WS は検索以外を背後の relay へ中継する入口になる。設定しなければ従来どおり読み取り専用（`search` のない REQ は `CLOSED`、EVENT は `OK` false の `blocked: read-only`）。URL は `ws://` だけ（同じ内部ネットワークの relay を想定し、TLS は付けない）で、利用者名・パスワード・`#` は書けない。不正なら serve は起動しない。

- 振り分け: REQ と COUNT は、すべてのフィルタに `search` があれば Argus が答える（NIP-50・NIP-45）。どのフィルタにも無ければ背後の relay へ送る。混ぜると `CLOSED`（`unsupported: search and filters without search in one request`）。EVENT・AUTH（NIP-42）・`NEG-*`（NIP-77）とその他の文は背後へ送る（NEG の ID は振り直さない）。CLOSE はその ID を持つ側（Argus と背後の両方にあれば両方）で効く。
- 接続: クライアントの接続 1 本ごとに背後への接続を 1 本、背後へ送る最初の文が来たときに開く（検索だけのクライアントは背後に接続しない）。`X-Forwarded-For` にはクライアントのアドレス（`trusted_proxies` で決めたもの）だけを入れる。背後の relay はこの見出しを信用する設定にする（strfry なら `realIpHeader`）。strfry は送り元を問わずこの見出しを使うので、見出しを付けたまま背後の relay に届く経路は、見出しを自分で書き直す入口（Argus や前段の proxy）だけにする。背後の relay が TCP の送り元アドレスで特権を与える設定（strfry の特権読み取りの送り元の範囲など）に Argus のアドレスを入れない（入れると、Argus を通る誰でもその範囲から来たことになる）。複数のクライアントで 1 本の接続を共有しない（見出しが付けられず、購読や認証が利用者の間で混ざるため）。
- 中継する文と背後からの文は文字列のまま渡し、索引にも保存にも入れず、内容をログに出さない。読むのは文の種類、購読 ID、各フィルタの `search` の有無、EVENT・AUTH の `id`（送れなかったときの `OK` のため）だけ。
- 購読 ID は Argus と背後で一つの空間。背後へ送る REQ と COUNT の ID は Argus が振り直す（`r1`・`c2` など、接続ごとに使い回さない）。背後からの文の ID はクライアントの ID に戻して渡すので、閉じた・置き換えた購読の遅れて届いた文が、同じ ID の新しい購読の文と取り違えられることはない。REQ と COUNT は別々に数え、同じ ID の REQ と COUNT は並んで続く（relay と同じ）。背後の購読と同じ ID で検索の REQ、混在した REQ、CLOSE、新しい REQ が来ると、その購読はその場で終わる（背後へ `CLOSE` を送る。この `CLOSE` は混雑でも断らない。まだ背後へ書いていない REQ は、`CLOSE` を送る代わりに書かずに捨てるので、`CLOSE` が REQ を追い越して背後に購読が残ることはない）。COUNT（検索でも背後でも）、混在した COUNT、CLOSE は、同じ ID の答えを待つ背後の COUNT だけを終わらせる。すでにクライアントへの出力に並んでいた文も、送る直前に確かめて捨てる。検索の購読と同じ ID で検索でない REQ が来ると、検索の購読を黙って置き換える（REQ の置き換えと同じで `CLOSED` は出さない）。背後の購読は 1 接続 `upstream_max_subscriptions`（既定 64）まで、答えを待つ COUNT と開いた NEG もそれぞれ同じ数まで。超えると `CLOSED`（`error: too many subscriptions`、NEG は `NEG-ERR`）。背後の relay の 1 接続あたりの購読の上限がこれより小さければ、それに合わせる。背後の `CLOSED` で購読は数から外れる。COUNT は答え（`COUNT` か `CLOSED`）か、背後へ書いてから 30 秒で数から外れる（NIP-45 の無い relay は ID の無い `NOTICE` で答えることがあるため）。
- NIP-42: 背後の relay の `AUTH`（challenge）はそのまま届き、クライアントの `AUTH` もそのまま背後へ送る。認証は背後の接続に結び付く（背後の接続が切れるとクライアントの接続も閉じるので、つなぎ直した接続で認証し直す）。AUTH イベントの `relay` タグはクライアントが接続した URL（入口）になるので、背後の relay がその URL を受け付ける必要がある。背後の relay が受け付ける URL が 1 つだけ（strfry の `relay.auth.serviceUrl`）なら、入口と relay 本体の二つの URL の両方では認証できない（relay 本体の URL を Argus 経由にしたときは一つにそろう）。
- 背後の relay が止まっているとき: 接続（5 秒まで）に失敗すると、およそ 10 秒（5〜15 秒のゆらぎ）はどのクライアントも接続を試さない。その間、背後へ送る文は待ち行列で待ち、止まりが明けると接続し直して送る（relay の再起動なら、クライアントには遅い答えに見えるだけ）。失敗の後は、全体で 1 本の接続だけが背後を試し、つながってからほかの接続が続く。最初の文から 30 秒たってもつながらなければ、待っていた文に答える（REQ・COUNT は `CLOSED`、EVENT・AUTH は `OK` false、開いた NEG は `NEG-ERR`。どれも `error: relay unavailable`。`OK` を待つ EVENT・AUTH は 1 接続 256 件まで覚え、それを超えた分には答えない）。その後に来た文は、また最大 30 秒待つ。検索は影響を受けず、クライアントの接続も閉じない。
- 背後の接続が切れたとき（つながった後）: 背後の relay が持っていたこのクライアントの購読・認証・答えを待つ EVENT は失われるので、1〜3 秒（ゆらぎ）おいてクライアントの接続を close code 1012（`relay connection lost`）で閉じる。relay に直接つないでいて切れたときと同じく、クライアントはつなぎ直して購読し直し、認証し直す（`CLOSED` だけを返すと、それで購読をやめるクライアントや、`CLOSED` に気づかないクライアントのライブの購読が黙って止まるため）。閉じるまでの間、背後へ送る文には `error: relay unavailable` で答える。閉じた接続の検索の購読も終わる（クライアントがつなぎ直して送り直す）。つなぎ直したときに背後の relay がまだ止まっていれば、上の「止まっているとき」と同じく最大 30 秒待つ。
- 混雑と記憶: 背後への接続は全体で `upstream_max_connections`（既定 64。`ws_connections` 以下）本まで、一つのアドレス（IPv6 は /64）からは `upstream_max_connections_per_ip`（既定 8）本まで、同時に始める接続は 16 本まで。空きが無ければ `error: relay busy`。背後へ書く待ちの文は 1 接続 256 件・`max_message_length` の 4 倍（512 KiB 以上）まで（クライアントがつなぎ直して大きなフォローの一覧の REQ をまとめて送り直しても入る大きさ）。超えた文には `error: relay busy` で答える。終わらせた REQ は、背後へ書く前ならその場で文ごと捨てる。背後からの文は 1 つ `upstream_max_message_length`（既定 1,376,256 バイト、64 KiB〜3,968 KiB。クライアントへの出力に収まる大きさまで）までで、読み始めた文は 5 秒以内に読み終える。この値は背後の relay が送る最大の文（strfry なら `maxWebsocketPayloadSize`）以上にする。超える文が来たら背後の接続を切り、背後で待っていた購読・`OK`・NEG に `error: relay message too large` で答える（クライアントの接続は閉じない。つなぎ直しても同じ文が来るだけなので。次の文で開く背後の接続は認証されていないので、クライアントは新しい `AUTH` の challenge か `auth-required` の断りで認証し直す。このクライアントは大きな文で伸びた送信のバッファを持ったままなので、背後への接続の枠も閉じるまで持ち続ける）。背後からの文がクライアントへの出力で待てるのは 1 接続につき最大の文 1 つ分までで、検索の配信が使う全体の出力の枠は使わない（背後からの文をゆっくり読むクライアントがいても、ほかのクライアントの検索は切られない）。大きな文でクライアントへの送信のバッファ（コーデック）が伸びる分も、検索と共有する枠ではなく中継専用の枠（`upstream_max_connections` 本分）から取る。空くまで背後からの読み込みを止め（背後の relay から見ると遅い読み手になる）、30 秒空かなければ遅いクライアントとして接続を切る。背後の 1 接続は、読みかけの文とその ID を戻した写し、出力待ち、背後へ書く待ち行列、書きかけの文とそのバッファ、コーデックの伸びを合わせて、既定の大きさで最悪およそ 10 MiB（`max_message_length` が 64 KiB なら 7.5 MiB）を使いうるので、既定の上限で全体およそ 650 MiB（480 MiB）。設定は全体で 1 GiB を超えると起動しない。Argus 自身の答え（断りの `CLOSED` など）は検索の答えと同じ枠に入る。
- 中継する文もクライアントの文として、接続ごと・IP ごとの文の数とバイト数の上限に数える。`limitation` の `max_limit`・`max_filters` などは検索の値で、背後へ送る文には背後の relay の上限が効く。
- NIP-11: 説明文が入口のものになり、`limitation.max_subscriptions` は検索と背後の小さいほう、`restricted_writes` は載せない（書き込みの可否は背後の relay の方針）。`supported_nips` は `[1, 11, 45, 50]` のまま（背後の relay の NIP は載せない）。
- 指標（内容は含まない）: `argus_serve_relay_connections_total{result=connected|failed|lost|too_large}`、`argus_serve_relay_messages_total{direction=to_upstream|from_upstream|dropped}`（`dropped` は閉じた・置き換えた購読に遅れて届いた文）、`argus_serve_relay_rejected_total{reason=unavailable|busy|subscriptions|mixed}`。

## WebUI の配信（S5）

`GET /`（NIP-11 の `Accept` でも WebSocket の Upgrade でもないもの）は埋め込みの WebUI。ほかに `GET /assets/<ハッシュつきの名前>`・`/favicon.svg`・`/apple-touch-icon.png`・`/og.jpg`（リンクのプレビュー画像）・`/THIRD_PARTY.txt` だけを配信し、`/index.html` を含むそれ以外は 404（HTML に戻さない）。HEAD と POST `/` は 405。

- 圧縮はビルド時に作る（`br`・`gzip`・identity の 3 表現）。`Accept-Encoding` は q 値・`*`・`identity;q=0`・複数ヘッダを解釈し、受け入れ可能な表現がなければ 406（`no-store`）。強い `ETag` は選んだ表現ごとで、`If-None-Match` は一覧・`*`・`W/` を解釈して 304 を返す。`/` は `Vary: Accept, Accept-Encoding`、アセットは `Vary: Accept-Encoding`。
- キャッシュ: `/assets/…` は `public, max-age=31536000, immutable`、`index.html`・`favicon.svg`・`apple-touch-icon.png`・`og.jpg`・`THIRD_PARTY.txt` は `no-cache`。API・NIP-11・エラーは従来どおり `no-store`。
- リンクのプレビュー: `[serve].public_origin` があるときだけ、`index.html` の `<!--argus:og-->` を `og:url`・`og:image`（`<public_origin>/og.jpg`）の絶対 URL に置き換えて送る。この 1 表現だけは圧縮せず（実行時に圧縮しない）、ETag は置き換えた内容の sha256 から作る。`public_origin` が無ければ印をそのまま残し、`og:image` は出さない。
- すべての静的応答に CSP（`default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: https:; connect-src 'self' [WS の origin]; …`）、`X-Content-Type-Options: nosniff`、`Referrer-Policy: no-referrer`、COOP/CORP を付ける。CORP は `same-origin`。ただし他サイトのページがプレビューに直接読み込む `/og.jpg` だけは `cross-origin`。インラインのスクリプト・スタイルと外部の読み込みは許さない。例外は画像だけで、`img-src https:` によりアイコン（kind 0 の picture）・バナー・本文の画像のプレビューを投稿者が指定した画像サーバから直接読み込む（`referrerpolicy=no-referrer`・遅延読み込み。画像サーバには閲覧者の IP が伝わるため、設定の「画像とアイコンを表示」で止められる）。
- `[serve].public_origin`（任意）は**単一の正規の origin** だけを受け付ける: `https://<DNS 名>[:port]`（ラベルは小文字の `a-z0-9-`、2 ラベル以上）、開発用に限り `http://localhost`・`http://127.x.y.z`・`http://[::1]`（port 可）。文字列がパースした origin の正規形と一致しなければ起動を失敗させる（末尾の `/`・大文字・既定の port の明記・ワイルドカード `*`・パス・クエリ・フラグメント・ユーザ情報・区切り・CSP の語 `'self'`/`data:`・IP リテラルの https・ループバックでない http）。ここから WS の origin（`wss://`／`ws://`）を作って CSP の `connect-src` に加える。未設定なら `'self'` のみ。リクエストの `Host` は CSP に入れない。
- 静的な応答は検索の枠と別に課金する: IP ごとの別バケット（毎分 120・burst 40）と同時 32。API・NIP-11 の IP レート（`requests_per_minute`・`request_burst`）、`http_requests`（36）、JSON の出力枠は使わない。TCP 受付の接続枠とヘッダー待ちは 8080 で共有する。
- `argus-serve` の `build.rs` が `web/dist`（`manifest.tsv`: パス・MIME と、identity・`.br`・`.gz` の 3 表現それぞれの sha256 と長さ）を取り込む。3 表現すべてを自分の digest と長さで照合し、`index.html`・`favicon.svg`・`THIRD_PARTY.txt` が無ければ失敗する。br・gz が元に戻ることはパック時（`web/scripts/pack.mjs`）と `web/scripts/verify-dist.mjs` が保証する。`web/dist` が無ければ 1 枚のスタブ、`ARGUS_REQUIRE_WEB=1` では失敗。壊れた `dist` は常に失敗。詳細は [S5 設計](s5-design.md#105-ビルドと配信の失敗条件重要-5)。
