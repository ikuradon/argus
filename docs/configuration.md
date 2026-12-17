# 設定の一覧（argus.toml と .env）

Argus の設定は 3 か所にある。

1. **`argus.toml`**: すべての `argus` サブコマンドが読む TOML（`--config` または環境変数
   `ARGUS_CONFIG`。Compose では `/etc/argus.toml` に読み取り専用でマウントする）。例は
   [`deploy/argus.toml`](../deploy/argus.toml)。
2. **プロセスの環境変数**: 一部のキーを上書きする（§3）。
3. **`.env`**: Compose が `deploy/compose.yaml` を展開するときの値（§4）。イメージ、アドレス、
   ネットワーク名などで、Argus のプロセスに渡るのはその一部。

`argus.toml` は知らないキーを拒否し、不正な値なら起動しない（`invalid Argus configuration TOML`
などの固定の文言で終わる）。設定は起動時にだけ読む。変えたらそのサービスを作り直す。キーを
足した版から古い版へイメージを戻すときは、先にそのキーを外す（古い版が起動しない）。

## 1. argus.toml: 全体（ingest・backfill）

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `data_dir` | `"data"` | データディレクトリ。ingest だけが書く（`events.redb`・`meta.redb`・`journal-archive/` ほか） |
| `denylist` | `<data_dir>/denylist.json` | 拒否リストの JSON（[運用ガイド §7.1](operations.md#71-拒否リスト)） |
| `spool_dir` | 設定した spool のソースの場所、無ければ `<data_dir>/spool` | backfill が書き ingest が読む spool |
| `backup_dir` | `<data_dir>` に拡張子 `.backup` を付けた場所 | 日次の書き出しと events.redb の日次の写し（`events/`）の置き場（別ボリュームに置く） |
| `signal_socket`・`snapshot_retention_seconds` | なし | 廃止（R3 で公開世代が無くなった）。書いてあっても無視する。消してよい |
| `absolute_input_bytes` | `524288`（512 KiB） | 取り込み元から受ける 1 メッセージの上限。`[size_limits]` の `content_bytes`・`event_bytes` 以上。取り込み元のリレーの最大のメッセージ（strfry の `maxWebsocketPayloadSize`）以上にする。kind 5 の大きさの上限はこれだけ |
| `neg_control_bytes` | `2097152`（2 MiB） | NEG の制御フレームの上限。最小 128 |
| `artemis_capacity` | `1024` | 収集から判定への待ち行列の長さ |
| `panoptes_capacity` | `1024` | 書き手への待ち行列の長さ（バッチの上限にも効く） |
| `batch_events` | `1000` | 1 バッチの最大件数 |
| `batch_millis` | `1000` | バッチを確定するまでの最大の待ち（ミリ秒） |
| `spool_batch_events` | `250` | spool から 1 回に読む最大件数 |
| `maintenance_seconds` | `60` | 定期の保守の間隔: 拒否リストの読み直し、期限切れ（NIP-40）・拒否・拒否の解除の反映、期限の過ぎた記録の掃除、events.redb の写しの要否の確認 |
| `shutdown_seconds` | `45` | ingest（ingest の中の mirror を含む）の停止の上限秒数。超えると終了コード 1。Compose の `stop_grace_period`（60 秒）より短くする |
| `gone_retention_days` | `7` | 削除の記録（events.redb の `gone`）を mirror が書いた後に残す日数（1 以上）。mirror がこれより長く止まると、次の起動で照合（reconcile）になる |
| `journal_archive_max_bytes` | `2147483648`（2 GiB） | ジャーナルの保管（`journal-archive/`）がこれを超え、最新の写しが 1 時間より古ければ、日次を待たずに events.redb の写しを取る |
| `mirror_once_wait_seconds` | `3600` | `ingest --once` が最後の確定を mirror が書くまで待つ秒数。超えると失敗で終わる |
| `mirror_drain_seconds` | `15` | 止まる ingest が、mirror に残りの確定を書かせる秒数（`shutdown_seconds` の内側） |
| `monthly_night_utc` | `[17, 20]` | 夜間枠（UTC の時の範囲、終わりは含まない）。月次の全期間の照合と週次の検査はこの中だけで動く |
| `backfill_threads` | `1` | JSONL からの backfill の並列数 |
| `backfill_source` | `"backfill"` | JSONL からの backfill で付ける出どころの名前 |

### 1.1 `[size_limits]`（kind 5 以外のイベントの大きさ）

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `content_bytes` | `65536` | 本文の上限 |
| `tags` | `2000` | タグの数の上限 |
| `event_bytes` | `262144` | イベント全体の上限 |

超えたイベントは `rejected_size` として取り込まない。kind 5（削除依頼）には適用しない。

### 1.2 `[weekly_meta_check]`（週次の停止済みストアの検査）

節が無ければ週次の検査はしない。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `weekday_utc` | （必須） | 夜間枠が始まる UTC の曜日（`sun`〜`sat`） |
| `start_delay_seconds` | `300` | 夜間枠の始まりから検査を始めてよいまでの秒数 |
| `margin_seconds` | `5400` | 夜間枠の終わりの何秒前までに始めるか |

始めてよい時間が空になる組み合わせは起動時に拒否する。

### 1.3 `[[sources]]`（取り込み元）

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `id` | （必須） | ソースの名前。英数字・`-`・`_`、ソースの間で重複しない |
| `transport` | （必須） | `{ type = "relay", url = "ws://…" }`（`ws`・`wss`）か `{ type = "spool", directory = "…" }` |
| `kinds` | `[]` | 取り込む kind。0、1、20、42、1111、30023 から選ぶ（kind 5 は常に取り込む） |
| `negentropy` | `false` | 照合に Negentropy（NIP-77）を使う |
| `window_seconds` | 30 日 | 再接続のときに取り戻す期間、日次の照合の範囲（イベントの時刻で数える） |
| `req_limit` | なし | ID を指定した REQ に取り込み元が必ず返す件数の下限（正の整数）。この値以下の件数で要求し、EOSE までに返らない ID を「上流に無い」と判定する。この取り込み元に対して使うすべての経路で保証される値以下にする。保証できないときは省略する（取得は続けるが、返らない ID の出どころは外さずに保留する） |
| `requests_per_second` | `10` | このソースへの要求のレート |
| `events_per_second` | `1000` | このソースから受けるイベントのレート |
| `history_events_per_second` | `2000` | 起動時の kind 5 の履歴の取得だけのイベントのレート |
| `bootstrap_requests_per_second` | なし（無効） | 起動時の kind 5 の履歴の確認の間で、かつ夜間枠の中だけ、要求の総量をこの値まで上げる。`requests_per_second` 以上、4 以下（[運用ガイド §5.4](operations.md#54-起動時の-kind-5-の確認を速める)） |
| `trust` | なし | 受け付けるが、今の版は使わない |

### 1.4 `[opensearch]`

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `url` | `"http://127.0.0.1:9200"` | OpenSearch の URL。`http://` だけ（TLS・資格情報・クエリ・`#` は不可）。環境変数 `ARGUS_OPENSEARCH_URL` が優先 |
| `timeout_ms` | `2000` | 1 要求の時間の上限（正の整数） |
| `mirror` | `"auto"` | ingest が events.redb を OpenSearch へ写すか。`"auto"` は `url`（ファイルか `ARGUS_OPENSEARCH_URL`）を明示したときだけ写す。`"on"`・`"off"` で強制。環境変数 `ARGUS_MIRROR` が優先 |

serve（検索）と ingest の中の mirror（書き込み）が使う。mirror は R3 で ingest のスレッドになった
（別のサービス `argus-mirror` は無い）。

## 2. argus.toml: `[serve]`

### 2.1 待ち受けと利用者の識別

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `listen` | `127.0.0.1:8080` | HTTP（検索 API、NIP-11、WebUI） |
| `ws_listen` | `127.0.0.1:8081` | WebSocket。`listen` と別にする |
| `metrics_listen` | `127.0.0.1:9090` | `GET /metrics`。ループバックか、公開の待ち受けと別の自分専用のアドレス（監視用ネットワーク）。後者のとき公開の待ち受けに全アドレス（`0.0.0.0`）は使えない |
| `trusted_proxies` | `[]` | `X-Forwarded-For` を信じる相手（CIDR）。前段のリバースプロキシの /32 と、信頼の鎖をなす hop だけにする |
| `public_origin` | なし | 公開の origin（`https://<名前>`）。CSP の `connect-src` とリンクのプレビュー（`og:url`・`og:image`）に使う。単一の正規の origin だけを受け付ける（[API §6](api.md#6-webui-の配信)） |
| `socket_buffer_bytes` | `65536` | ソケットの送受信バッファ。`32768` か `65536` |
| `shutdown_seconds` | `20` | serve の停止の上限秒数。`stop_grace_period`（30 秒）より短くする |

### 2.2 検索のバックエンド

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `search_backend` | なし | 廃止。serve はいつも OpenSearch で検索する。`"opensearch"` は警告を出して受け付け、`"tantivy"` は起動を止める（[構成 §6](architecture.md#6-tantivy-の現状)） |
| `mirror_lag_limit_seconds` | `60` | ストア（`_doc/source`）が mirror の位置（`_doc/state`）より先にいて、mirror の状態の更新がこれより古ければ、新しい順の REQ も一度きりで答える（`live updates unavailable: search index behind`） |
| `mirror_lag_limit_seq` | `10000` | 同じく、ストアと mirror の位置の差がこれを超えたら同じく一度きりにする |

### 2.3 接続と要求の上限

| キー | 既定値 | 範囲・意味 |
| --- | --- | --- |
| `http_connections` | `64` | HTTP の同時接続（1〜512） |
| `http_connections_per_ip` | `4` | 利用者のアドレスごとの HTTP の同時接続 |
| `ws_connections` | `448` | WebSocket の同時接続（1〜4096。`ws_connections × (64 KiB + 3 × max_message_length)` は 1 GiB 以下） |
| `ws_connections_per_ip` | `28` | アドレスごとの WebSocket の同時接続 |
| `requests_per_minute` | `120` | アドレスごとの検索要求のレート（HTTP と WS の REQ で共有） |
| `request_burst` | `30` | 同じく burst |
| `max_message_length` | `524288` | WebSocket の 1 メッセージの上限（1 KiB〜512 KiB） |
| `ws_max_lifetime` | `3600` | WebSocket 1 本の寿命の秒数（実際は 90〜100% に分散） |

公開の待ち受け（ループバック以外）では、アドレスごとの接続はそれぞれ 64 以下、アドレスごとの
購読は 512 以下、`subscription_memory_per_ip` は 8 MiB 以下でなければ起動しない。

### 2.4 検索と購読

| キー | 既定値 | 範囲・意味 |
| --- | --- | --- |
| `max_limit` | `100` | 1 回の検索の件数の上限（1〜100） |
| `default_limit` | `20` | `limit` を省いたときの件数 |
| `max_filters` | `8` | REQ のフィルタの数（1〜8） |
| `max_subscriptions` | `32` | 1 接続の検索の購読（1〜32） |
| `max_total_subscriptions` | `1024` | live の購読（新しい順の REQ は CLOSE まで live。過去で終わる `until` と空きの無いときは一度きり）の全体（1〜4096） |
| `max_subscriptions_per_ip` | 接続の上限から計算 | アドレスごとの live の購読。省略時は `(http_connections_per_ip + ws_connections_per_ip) × 4` を 32〜1024 に収め、全体以下にした値 |
| `subscription_memory_per_ip` | `8388608` | アドレスごとの購読が使うメモリの計上枠（全体は 64 MiB） |
| `max_subid_length` | `64` | 購読 ID の長さ（1〜64） |
| `live_park_max` | `600` | live の配信が同じ位置で待てる秒数。超えると接続を閉じる |
| `live_access` | `"anyone"` | live を使える人。`"anyone"` だけ |

live の購読の上限（全体・アドレスごと・1 接続の `max_subscriptions`）に達しても REQ は断らない。
一度きりで答え、EOSE の後に `CLOSED`（`live updates unavailable: ...`）で終える（[API §4.4](api.md#44-購読と接続の上限)）。

### 2.5 NIP-05

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `nip05_deny_cidrs` | `[]` | NIP-05 の取得が接続しない宛先（CIDR か単独のアドレス）。予約・私用の範囲はこれと関係なく常に拒否する。ホスト自身のすべての公開アドレスと、自組織の公開の範囲を入れる。環境変数 `ARGUS_NIP05_DENY_CIDRS` が置き換える |

### 2.6 入口（背後のリレー）

| キー | 既定値 | 範囲・意味 |
| --- | --- | --- |
| `upstream_url` | なし | 検索以外を中継する背後のリレー（`ws://` だけ、資格情報と `#` は不可）。無ければ読み取り専用。環境変数 `ARGUS_UPSTREAM_URL`（空で無効） |
| `upstream_max_subscriptions` | `64` | 1 接続が背後に持てる購読（COUNT・NEG もそれぞれ同じ数）（1〜4096） |
| `upstream_max_connections` | `64` | 背後への接続の全体（1〜`ws_connections`） |
| `upstream_max_connections_per_ip` | `8` | アドレス（IPv6 は /64）ごとの背後への接続 |
| `upstream_max_message_length` | `1376256` | 背後から受ける 1 メッセージの上限（64 KiB〜3,968 KiB）。背後のリレーの最大のメッセージ以上にする |

## 3. プロセスの環境変数

### 3.1 設定を上書きするもの

| 変数 | 上書きするキー・意味 |
| --- | --- |
| `ARGUS_CONFIG` | 設定ファイルの場所（`--config` と同じ） |
| `ARGUS_DATA_DIR` | `data_dir` |
| `ARGUS_DENYLIST` | `denylist` |
| `ARGUS_MONTHLY_NIGHT_UTC` | `monthly_night_utc`（`17,20` か `[17,20]`） |
| `ARGUS_OPENSEARCH_URL` | `[opensearch] url` |
| `ARGUS_MIRROR` | `[opensearch] mirror`（`auto`・`on`・`off`） |
| `ARGUS_SEARCH_BACKEND` | `[serve] search_backend`（廃止。空で未設定） |
| `ARGUS_NIP05_DENY_CIDRS` | `[serve] nip05_deny_cidrs`（空白かカンマで区切る。空で一覧を空に） |
| `ARGUS_UPSTREAM_URL` | `[serve] upstream_url`（空で無効） |
| `ARGUS_ARTEMIS_CAPACITY`・`ARGUS_PANOPTES_CAPACITY` | `artemis_capacity`・`panoptes_capacity` |

### 3.2 サブコマンドの引数

| 変数 | 意味 |
| --- | --- |
| `ARGUS_INGEST_METRICS_ADDR` | ingest の `/metrics` の待ち受け（`--metrics-listen`）。常駐の ingest だけが待ち受ける。mirror の指標（`argus_mirror_*`）もここに出る |

### 3.3 mirror の書き込みの速さ

ingest の中の mirror の作り直し・修復の書き込みに効く。空か未設定なら既定値。10 進の整数でなければ起動しない。

| 変数 | 既定値 | 意味 |
| --- | --- | --- |
| `ARGUS_MIRROR_BULK_CONCURRENCY` | `8` | 同時に送る bulk の数（1 以上） |
| `ARGUS_MIRROR_BUILDERS` | `4` | 文書を組み立てるスレッド数（1 以上） |
| `ARGUS_MIRROR_BULK_BYTES` | `6291456` | bulk 1 回の大きさ（65536 以上） |
| `ARGUS_MIRROR_MAX_DOCS_PER_SEC` | `0`（無制限） | 毎秒の文書数の上限 |

### 3.4 ビルドと試験だけで使うもの

- `ARGUS_UNIDIC_ARCHIVE`: `argus-text` のビルドに使う UniDic の zip の場所。
- `ARGUS_REQUIRE_WEB=1`: `web/dist` が無ければ `argus-serve` のビルドを失敗させる（無ければ WebUI は
  1 枚のスタブになる）。
- `ARGUS_TEST_*`、`ARGUS_OS_URL` などは試験と計測だけが読む。本番では設定しない。

## 4. .env（Compose）

`deploy/compose.yaml` の `${…}` を埋める。秘密は置かない。アドレスの既定値は `deploy/compose.yaml`
の先頭にある例の値で、ホストの既存の経路と重ならない範囲を選んで置き換える。

### 4.1 必須

| 変数 | 意味 |
| --- | --- |
| `ARGUS_IMAGE` | Argus のイメージ（承認した digest で固定する）。ingest・serve・backfill・events-migrate が使う |
| `ARGUS_BACKUP_DIR` | 日次の書き出しを置く別ボリュームの上のディレクトリ（ingest に `/var/backups/argus` としてマウント） |
| `ARGUS_RESOLVER_IP` | serve が使う管理済みの DNS resolver（IPv4 1 個、引用符なし）。`resolver.conf` と同じ値にする |
| `ARGUS_NIP05_DENY_CIDRS` | §2.5。該当が無ければ空文字を設定する（未設定なら Compose が止める） |

### 4.2 検索

| 変数 | 既定値 | 意味 |
| --- | --- | --- |
| `ARGUS_OPENSEARCH_URL` | `http://opensearch:9200` | serve と ingest（mirror）の接続先。Compose は ingest に必ず渡すので、`auto` の mirror は動く |
| `ARGUS_MIRROR` | `auto` | ingest の mirror（§1.4 の `mirror`）。OpenSearch を使わない配備では `off` |
| `ARGUS_OPENSEARCH_IMAGE` | `argus-opensearch:3.5.0-sudachi` | `deploy/opensearch/` からビルドしたイメージ |
| `ARGUS_OPENSEARCH_HEAP` | `1g` | OpenSearch のヒープ |
| `ARGUS_OPENSEARCH_MEM_LIMIT` | `2560m` | OpenSearch のメモリの上限（ヒープ + 1.5 GiB） |
| `ARGUS_OPENSEARCH_CPUS` | `4` | OpenSearch の CPU の上限 |
| `ARGUS_SERVE_IMAGE` | `ARGUS_IMAGE` | serve だけのイメージ。serve だけを入れるときに設定する。空なら `ARGUS_IMAGE`。OpenSearch だけで検索する前の serve へ戻すときは、この変数だけでなく `compose.yaml` も前のものに戻す（[運用ガイド §5.6](operations.md#56-戻す)） |
| `ARGUS_MIRROR_BULK_CONCURRENCY` ほか 3 つ | 空 | §3.3 |

### 4.3 入口

| 変数 | 既定値 | 意味 |
| --- | --- | --- |
| `ARGUS_UPSTREAM_URL` | 空 | §2.6。背後のリレーの upstream ネットワークのアドレス（`ws://<アドレス>:<ポート>/`） |
| `ARGUS_UPSTREAM_NETWORK` | `<project>_upstream` の形の固定の名前 | upstream ネットワークの名前。背後のリレーの Compose はこの名前で外部ネットワークとして参加する |
| `ARGUS_UPSTREAM_SUBNET` | 例の値 | upstream ネットワークの範囲 |
| `ARGUS_SERVE_UPSTREAM_IP` | 例の値 | serve の upstream のアドレス（背後のリレーのアドレスと別にする） |

### 4.4 外部ネットワークと serve のアドレス

| 変数 | 意味 |
| --- | --- |
| `ARGUS_RELAY_NETWORK` | 取り込み元のリレーがいる外部ネットワークの名前 |
| `ARGUS_EDGE_NETWORK` | serve が外（NIP-05）へ出る外部ネットワークの名前 |
| `ARGUS_BACKEND_NETWORK` | 前段のリバースプロキシと serve だけが参加する internal な外部ネットワークの名前 |
| `ARGUS_SERVE_BACKEND_IP` | backend での serve の固定アドレス。`argus.toml` の `listen`・`ws_listen` と前段の設定に合わせる |
| `ARGUS_SERVE_EDGE_IP` | edge での serve の固定アドレス |

### 4.5 Compose が作るネットワーク

| 変数 | 意味 |
| --- | --- |
| `ARGUS_SEARCH_SUBNET`・`ARGUS_SEARCH_IP_RANGE`・`ARGUS_OPENSEARCH_IP` | search ネットワークの範囲、動的に配る範囲、OpenSearch の固定アドレス（動的な範囲の外）。3 つをまとめて変える |
| `ARGUS_METRICS_SUBNET`・`ARGUS_METRICS_IP_RANGE`・`ARGUS_METRICS_GATEWAY_IP` | metrics ネットワークの範囲、動的な範囲、ホスト側のゲートウェイのアドレス |
| `ARGUS_SERVE_METRICS_IP` | serve の metrics のアドレス。`argus.toml` の `metrics_listen` と合わせる（serve の healthcheck もこれを使う） |
| `ARGUS_INGEST_METRICS_IP` | ingest の metrics のアドレス（ポート 9091） |

## 5. 例の設定を本番に合わせるときに見る所

- `[[sources]]` の `transport.url` は配備先のリレーの名前に置き換える。`req_limit` は取り込み元の
  保証（[運用ガイド §7.2](operations.md#72-exact-id-の保証の確認)）を確かめてから書く。
- `absolute_input_bytes` は取り込み元のリレーの最大のメッセージ以上。`upstream_max_message_length`
  は入口の背後のリレーの最大のメッセージ以上。リレーの上限を変えたら見直す。
- `[serve] listen`・`ws_listen`・`metrics_listen`・`trusted_proxies` は `.env` のアドレスと前段の
  リバースプロキシのアドレスに合わせる。
- 公開する前に `public_origin` を設定する（WebUI の WebSocket の接続先が CSP で許される）。
