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

取り除いた設定（全体の `snapshot_retention_seconds`・`signal_socket`、`[serve] search_backend`、環境変数
`ARGUS_SEARCH_BACKEND`）だけは、残っていても起動する。値は読まず、起動のたびに警告
（`config_removed_settings`、名前の一覧）を 1 行出すので、消してよい。

## 1. argus.toml: 全体（ingest・backfill）

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `data_dir` | `"data"` | データディレクトリ。ingest だけが書く（`events.redb`・`meta.redb`・`journal-archive/` ほか） |
| `denylist` | `<data_dir>/denylist.json` | 拒否リストの JSON（[運用ガイド §7.1](operations.md#71-拒否リスト)） |
| `spool_dir` | 設定した spool のソースの場所、無ければ `<data_dir>/spool` | backfill が書き ingest が読む spool |
| `backup_dir` | `<data_dir>` に拡張子 `.backup` を付けた場所 | 日次の書き出しと events.redb の日次の写し（`events/`）の置き場（別ボリュームに置く） |
| `absolute_input_bytes` | `524288`（512 KiB） | 取り込み元から受ける 1 メッセージの上限。`[size_limits]` の `content_bytes`・`event_bytes` 以上。kind 3 を取り込むなら `kind3_event_bytes` 以上（下回ると警告）。取り込み元のリレーの最大のメッセージ（strfry の `maxWebsocketPayloadSize`）以上にする。kind 5 の大きさの上限はこれだけ |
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
| `mirror_once_wait_seconds` | `3600` | `ingest --once` が最後の確定を mirror が検索中の索引に書くまで待つ秒数。超えると失敗で終わる。始まった作り直しの完了は待たない（次の起動で続きから） |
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
| `kind3_event_bytes` | `1048576` | フォローの一覧（kind 3）の全体の上限。kind 3 には `event_bytes` と `tags` の代わりにこれを使う（`p` タグが 2,000 を超える一覧がある）。`absolute_input_bytes` を超える一覧はその前に受け取れない（kind 3 を取り込むなら `absolute_input_bytes` をこれ以上にする。下回ると起動時に `config_kind3_input_short` を警告する） |

超えたイベントは `rejected_size` として取り込まない。kind 5（削除依頼）には適用しない。このキーを知らない版へ戻すときは、先にこの行を外す（設定は未知のキーを拒む）。`kind3_event_bytes` を知らない版は kind 3 も取り込めないので、`[[sources]]` の `kinds` からも 3 を外す（その版は `kinds` の 3 を拒む）。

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
| `kinds` | `[]` | 取り込む kind。0、1、3、20、42、1111、30000、30023、31890、39089 から選ぶ（kind 5 は常に取り込む。空なら全部）。3 はフォローの一覧で、`following:` にだけ使い、検索の結果には出ない。31890 はフィードの定義で、`feed:` に使い、名指しした検索にだけ出る。30000 と 39089 は人のリストで、`in:` にだけ使い、検索の結果には出ない。一覧を変えると月次の照合の周回が最初からやり直しになる |
| `negentropy` | `false` | 照合に Negentropy（NIP-77）を使う |
| `window_seconds` | 30 日 | 再接続のときに取り戻す期間、日次の照合の範囲（イベントの時刻で数える） |
| `req_limit` | なし | ID を指定した REQ に取り込み元が必ず返す件数の下限（正の整数）。この値以下の件数で要求し、EOSE までに返らない ID を「上流に無い」と判定する。この取り込み元に対して使うすべての経路で保証される値以下にする。保証できないときは省略する（取得は続けるが、返らない ID の出どころは外さずに保留する） |
| `requests_per_second` | `10` | このソースへの要求のレート |
| `events_per_second` | `1000` | このソースから受けるイベントのレート |
| `history_events_per_second` | `2000` | 起動時の kind 5 の履歴の取得だけのイベントのレート |
| `bootstrap_requests_per_second` | なし（無効） | 起動時の kind 5 の履歴の確認の間で、かつ夜間枠の中だけ、要求の総量をこの値まで上げる。`requests_per_second` 以上、4 以下（[運用ガイド §5.4](operations.md#54-起動時の-kind-5-の確認を速める)） |
| `trust` | なし | 受け付けるが、今の版は使わない |

#### `[vanish]`（消去要求、NIP-62）

節が無ければ読まない。手順と、何がどこにいつまで残るかは [運用ガイド §7.5](operations.md#75-消去要求nip-62)。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `mode` | `"off"` | `"off"`: 読まない（前に従った要求は効いたまま）。`"dry_run"`: 読んで件数だけを出す。`"apply"`: 従う（**元に戻せない**） |
| `own_urls` | `[]` | この Argus の公開の URL（`wss://…`）。これを名指しした要求に従う |
| `source_urls` | `[]` | 取り込み元のリレーの公開の URL。`[[sources]]` の `url` はいつも含む。内部のアドレスで接続している取り込み元は、公開の名前をここに書く |

取り込み元を足したら、その公開の URL も足す。この節を知らない版へイメージを戻すときは、節を先に外す。

#### `[reactions]`（反応の数）

節が無ければ数えない。始め方、負荷、鍵の扱いは [運用ガイド §7.6](operations.md#76-反応の数)。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `enabled` | `false` | いいね・リポスト・zap・返信を数える（ingest）。`false` の間、serve は `likes:` などと `sort:top`・`sort:hot` を 422 で断る |
| `secret_file` | なし | 数えるための表の鍵（64 桁の 16 進数 1 行）。`enabled` なら必須。`data_dir` と `backup_dir` の下は拒否する |
| `documents_per_second` | `50` | 数の変わった投稿を 1 秒に何件まで見直すか。段を超えたものは OpenSearch に書き直す |

この節を知らない版へイメージを戻すときは、節を先に外す。

### 1.4 `[opensearch]`

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `url` | `"http://127.0.0.1:9200"` | OpenSearch の URL。`http://` だけ（TLS・資格情報・クエリ・`#` は不可）。環境変数 `ARGUS_OPENSEARCH_URL` が優先 |
| `credentials_file` | なし | OpenSearch のアカウントのファイル（`利用者:パスワード` の 1 行。[運用ガイド §11](operations.md#11-opensearch-のアカウント)）。起動のときに読む。無ければアカウントを付けない。環境変数 `ARGUS_OPENSEARCH_CREDENTIALS_FILE` が優先。前の版はこのキーを知らないので、Compose と同じく環境変数で渡す |
| `timeout_ms` | `2000` | 1 要求の時間の上限（正の整数） |
| `mirror` | `"auto"` | ingest が events.redb を OpenSearch へ写すか。`"auto"` は `url`（ファイルか `ARGUS_OPENSEARCH_URL`）を明示したときだけ写す。`"on"`・`"off"` で強制。環境変数 `ARGUS_MIRROR` が優先 |

serve（検索）と ingest の中の mirror（書き込み）が使う。mirror は ingest のスレッドで動く
（別のサービスは無い）。

### 1.5 `[scorer]`

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `spool_dir` | なし | 採点係（scorer）が点数を書き、ingest が読む score spool（`data_dir` の下。`data_dir` そのものや、ほかの spool の場所・その中・それを含む場所は起動時に拒否する。読み終えたファイルは消すため）。無ければ ingest は読まない。ingest が無ければ作る |

採点係（`argus scorer`、Compose の `scorer`）はこの節の残りを読む。知らないキーは拒否する。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `state_dir` | `"/var/lib/argus-scorer"` | 採点係自身の volume。`state.json`（新着レーンの位置、spool のファイル番号） |
| `metrics_listen` | なし | `/metrics`。環境変数 `ARGUS_SCORER_METRICS_ADDR` が優先（Compose は監視網の `10.88.3.5:9092`） |
| `workers` | `4` | 推論のワーカー数（各 1 スレッド）。CPU の上限（Compose の `cpus`）と合わせる。1〜64 |
| `new_lane_size` | `256` | 新着レーンが 1 回に読む件数（`origin_seq` 順） |
| `new_lane_interval_millis` | `1000` | 新着レーンの間隔 |
| `new_lane_max_lag_seconds` | `600` | 洪水の上限。未採点の最古がこれより遅れたら位置を最新へ飛ばし、間は backlog レーンに任せる |
| `backlog` | `true` | backlog レーン（未採点・旧版の投稿を新しい順に。全件の後は 60 秒休んで頭から） |
| `backlog_page` | `512` | backlog の 1 ページ（`created_at` 降順、`search_after`、PIT なし） |
| `spool_max_bytes` | `67108864` | ingest が取っていない spool がこれを超えたら両レーンを止める |
| `mirror_max_lag_seconds` | `60` | mirror の遅れがこれを超えたら backlog を止める |
| `cpu_pressure_max` | `40.0` | ホストの `/proc/pressure/cpu` の `some avg60`（%）がこれを超えたら backlog を止める |
| `cpu_pressure_path` | `"/proc/pressure/cpu"` | その PSI のファイル |
| `spool_roll_records` / `spool_roll_millis` | `1000` / `2000` | spool のファイルを閉じる件数・時間 |
| `cache_entries` | `1048576` | 同じ本文の結果を使い回す表（BLAKE3、LRU）の件数 |
| `in_flight_seconds` | `600` | spool に書いた投稿を、ingest と mirror が反映するまで選び直さない時間 |
| `coverage_seconds` | `600` | `argus_scorer_coverage_ratio` を数える間隔 |
| `laya.enabled` | `true` | Laya（spam・NSFW） |
| `laya.dir` | `"/usr/share/argus/models/laya"` | イメージに入れたモデル（[運用 §5.8](operations.md#58-採点係scorer)） |
| `laya.precision` | `"fp32"` | `"fp32"` か `"int8"`（int8 はゲート G3 の結果を見てから） |
| `laya.max_len` | `256` | 系列の token 数（質問＋本文）。版の文字列に入る |
| `ruri.enabled` | `false`（例の設定は `true`） | ruri-v3 の埋め込み（意味検索）。投稿（kind 1・20・42・1111・30023）とプロフィール（kind 0）に付ける。backlog は投稿を一巡してからプロフィールを一巡する。索引の mapping が 6 より前の間は埋め込まず（`argus_scorer_ruri_active 0`）、Laya だけが動く |
| `ruri.dir` / `ruri.size` / `ruri.precision` | `"/usr/share/argus/models/ruri"` / `"130m"` / `"fp32"` | 同上。mapping 6 のベクトルは 512 次元（130m）なので、ほかの大きさは mapping の版上げが要る（次元が違うモデルでは採点係が起動しない） |

ingest はこの節の `spool_dir` だけを読み、ほかのキー（採点係の設定）は読まずに受け付ける。採点係を
入れた版の設定のまま、採点係の無い版に戻しても起動する（design §5.5）。読んだ点数は
`IndexOp::Annotate` としてジャーナルに入り、`events.redb` の文書に書かれ、mirror が `spam`・`nsfw`・`ml`
として OpenSearch に写す（埋め込みは `vector` 表に int8 で入り、mirror が `emb`（ベクトル）と `emb_v`（版）として写す。索引を作り直しても埋め込み直さない）。ingest はイベントの塊が無いとき、またはイベントの塊が 8 回続いた後に score spool を読む。score spool の最初の塊を確定した時点で（点数が一つも当たらない空のファイルや壊れた行だけのファイルでも）`events.redb` は schema 2 になる（[運用 §5.6](operations.md#56-戻す)）。

## 2. argus.toml: `[serve]`

### 2.1 待ち受けと利用者の識別

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `listen` | `127.0.0.1:8080` | HTTP（検索 API、NIP-11、WebUI） |
| `ws_listen` | `127.0.0.1:8081` | WebSocket。`listen` と別にする |
| `metrics_listen` | `127.0.0.1:9090` | `GET /metrics`。ループバックか、公開の待ち受けと別の自分専用のアドレス（監視用ネットワーク）。後者のとき公開の待ち受けに全アドレス（`0.0.0.0`）は使えない |
| `trusted_proxies` | `[]` | `X-Forwarded-For` を信じる相手（CIDR）。前段のリバースプロキシの /32 と、信頼の鎖をなす hop だけにする |
| `public_origin` | なし | 公開の origin（`https://<名前>`）。CSP の `connect-src` とリンクのプレビュー（`og:url`・`og:image`）、フィードが指すこのリレーの URL に使う。単一の正規の origin だけを受け付ける（[API §6](api.md#6-webui-の配信)） |
| `socket_buffer_bytes` | `65536` | ソケットの送受信バッファ。`32768` か `65536` |
| `shutdown_seconds` | `20` | serve の停止の上限秒数。`stop_grace_period`（30 秒）より短くする |

### 2.2 検索のバックエンド

| キー | 既定値 | 意味 |
| --- | --- | --- |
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
| `feeds` | `false` | `feed:`（名前付きフィード）を使えるようにする。先に取り込み元の `kinds` に 31890 を足す（[運用 §7.8](operations.md#78-フィードkind-31890)）。`public_origin` が無いと起動しない（フィードは対象のリレーを公開の URL で書く）。`false` の間は `feed:` を 422 `unsupported_operator` で断り、画面にフィードを出さない |
| `lists` | `false` | `in:`（人のリスト）を使えるようにする。フィードの `list` も同じ設定で決まる。先に取り込み元の `kinds` に 30000 と 39089 を足す（[運用 §7.9](operations.md#79-人のリストkind-3000039089)）。`false` の間は 422 `unsupported_operator` で断る |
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

### 2.7 `[serve.semantic]`（意味検索）

`mode:semantic`・`mode:hybrid`（[API §3.4](api.md#34-意味検索)）の問いの埋め込み。モデルは採点係の
`[scorer.ruri]` と同じにする（serve は同じ版 `emb_v` の文書だけを探す）。意味検索の無い版の serve はこの節を
知らないので、戻すときは設定ファイルも前のものに戻す（[運用 §5.6](operations.md#56-戻す)）。

| キー | 既定値 | 範囲・意味 |
| --- | --- | --- |
| `enabled` | `false` | 偽なら `mode:semantic`・`mode:hybrid` は 422 `unsupported_mode`。真ならモデルを起動時に読み、読めないか、ベクトルの次元が索引の 512 と違えば起動しない（モデルを入れたイメージでだけ真にする。例の設定は真） |
| `dir` / `size` / `precision` | `"/usr/share/argus/models/ruri"` / `"130m"` / `"fp32"` | `[scorer.ruri]` と同じ値にする（版の文字列が一致しないと何も見つからない） |
| `embed_permits` | `2` | 同時に埋め込む問いの数（1〜8、1 つに 1 スレッドとモデルのセッション 1 つ） |
| `permit_wait_millis` | `500` | 枠を待つ時間。超えると 503 `semantic_busy` |
| `cache_entries` | `10000` | 問いの文ごとのベクトルを覚える件数（LRU、serve のメモリの中だけ） |

## 3. プロセスの環境変数

### 3.1 設定を上書きするもの

| 変数 | 上書きするキー・意味 |
| --- | --- |
| `ARGUS_CONFIG` | 設定ファイルの場所（`--config` と同じ） |
| `ARGUS_DATA_DIR` | `data_dir` |
| `ARGUS_DENYLIST` | `denylist` |
| `ARGUS_MONTHLY_NIGHT_UTC` | `monthly_night_utc`（`17,20` か `[17,20]`） |
| `ARGUS_OPENSEARCH_URL` | `[opensearch] url` |
| `ARGUS_OPENSEARCH_CREDENTIALS_FILE` | `[opensearch] credentials_file` |
| `ARGUS_MIRROR` | `[opensearch] mirror`（`auto`・`on`・`off`） |
| `ARGUS_NIP05_DENY_CIDRS` | `[serve] nip05_deny_cidrs`（空白かカンマで区切る。空で一覧を空に） |
| `ARGUS_UPSTREAM_URL` | `[serve] upstream_url`（空で無効） |
| `ARGUS_STATS`・`ARGUS_STATS_HIDDEN` | 公開の統計（[§4.7](#47-公開の統計)）。`argus.toml` のキーは無い |
| `ARGUS_ARTEMIS_CAPACITY`・`ARGUS_PANOPTES_CAPACITY` | `artemis_capacity`・`panoptes_capacity` |

### 3.2 サブコマンドの引数

| 変数 | 意味 |
| --- | --- |
| `ARGUS_INGEST_METRICS_ADDR` | ingest の `/metrics` の待ち受け（`--metrics-listen`）。常駐の ingest だけが待ち受ける。mirror の指標（`argus_mirror_*`）もここに出る |
| `ARGUS_OPENSEARCH_METRICS_FILE` | OpenSearch の healthcheck が書くコンテナのメモリの指標のファイル（`--opensearch-metrics-file`）。その `argus_opensearch_*` を ingest の `/metrics` に足し、ファイルの時刻を `argus_opensearch_metrics_file_mtime_seconds` で出す。Compose は `/run/argus-opensearch/memory.prom` を渡す |

### 3.3 mirror の書き込みの速さ

ingest の中の mirror の作り直し・修復の書き込みに効く。空か未設定なら既定値。10 進の整数でなければ起動しない。

| 変数 | 既定値 | 意味 |
| --- | --- | --- |
| `ARGUS_MIRROR_BULK_CONCURRENCY` | `8` | 同時に送る bulk の数（1 以上） |
| `ARGUS_MIRROR_BUILDERS` | `4` | 文書を組み立てるスレッド数（1 以上） |
| `ARGUS_MIRROR_BULK_BYTES` | `6291456` | bulk 1 回の大きさ（65536 以上） |
| `ARGUS_MIRROR_MAX_DOCS_PER_SEC` | `0`（無制限） | 毎秒の文書数の上限 |

### 3.4 ビルドと試験だけで使うもの

- `ARGUS_REQUIRE_WEB=1`: `web/dist` が無ければ `argus-serve` のビルドを失敗させる（無ければ WebUI は
  1 枚のスタブになる）。
- `ARGUS_TEST_*`、`ARGUS_OS_URL` などは試験と計測だけが読む。本番では設定しない。

## 4. .env（Compose）

`deploy/compose.yaml` の `${…}` を埋める。秘密は置かない。アドレスの既定値は `deploy/compose.yaml`
の先頭にある例の値で、ホストの既存の経路と重ならない範囲を選んで置き換える。

### 4.1 必須

| 変数 | 意味 |
| --- | --- |
| `ARGUS_IMAGE` | Argus のイメージ（承認した digest で固定する）。ingest・serve・backfill が使う |
| `ARGUS_BACKUP_DIR` | 日次の書き出しを置く別ボリュームの上のディレクトリ（ingest に `/var/backups/argus` としてマウント） |
| `ARGUS_RESOLVER_IP` | serve が使う管理済みの DNS resolver（IPv4 1 個、引用符なし）。`resolver.conf` と同じ値にする |
| `ARGUS_NIP05_DENY_CIDRS` | §2.5。該当が無ければ空文字を設定する（未設定なら Compose が止める） |

### 4.2 検索

| 変数 | 既定値 | 意味 |
| --- | --- | --- |
| `ARGUS_OPENSEARCH_URL` | `http://opensearch:9200` | serve と ingest（mirror）の接続先。Compose は ingest に必ず渡すので、`auto` の mirror は動く |
| `ARGUS_MIRROR` | `auto` | ingest の mirror（§1.4 の `mirror`）。OpenSearch を使わない配備では `off` |
| `ARGUS_OPENSEARCH_IMAGE` | `argus-opensearch:3.10.1-sudachi-security` | `deploy/opensearch/` からビルドしたイメージ |
| `ARGUS_OPENSEARCH_SECRETS_DIR` | `./opensearch-secrets` | OpenSearch のパスワードなどのディレクトリ（[運用ガイド §11.1](operations.md#111-作る)）。値は環境変数に書かない |
| `ARGUS_OPENSEARCH_HEAP` | `1g` | OpenSearch のヒープ |
| `ARGUS_OPENSEARCH_MEM_LIMIT` | `9g` | OpenSearch のメモリの上限（ヒープ 1 GiB と、索引とベクトル（130m、Lucene 8x）のページキャッシュ。ベクトルの数とともに増える。design §6.4）。mapping 5 の索引だけなら `2560m` で足りる |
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
| `ARGUS_DASHBOARDS_GATE_SUBNET`・`ARGUS_DASHBOARDS_SSO_SUBNET`（`dashboards/emergency.yaml` では `ARGUS_DASHBOARDS_FRONT_SUBNET` も） | OpenSearch Dashboards のネットワークの範囲（[運用ガイド §10](operations.md#10-opensearch-dashboards運用者だけ)） |

### 4.6 OpenSearch Dashboards

| 変数 | 既定値 | 意味 |
| --- | --- | --- |
| `ARGUS_DASHBOARDS_IMAGE` | `argus-dashboards:3.10.0-sso` | `deploy/dashboards/` からビルドしたイメージ（関門も同じイメージ） |
| `ARGUS_DASHBOARDS_HOST` | なし | 公開するホスト名。Traefik の経路と、ログインの戻り先に使う |
| `ARGUS_DASHBOARDS_OIDC_ISSUER`・`ARGUS_DASHBOARDS_OIDC_CLIENT_ID` | なし | OpenID の発行者の URL とクライアント ID |
| `ARGUS_DASHBOARDS_ALLOWED_GROUP` | なし | 入れる人のグループの名前を 1 つ（`groups` クレームの値。英数字と `.` `_` `-`、`argus-` で始まらない）。上の 2 つと合わせて 3 つとも書くか、3 つとも書かない（誰も入れない）。変えたら `opensearch-accounts apply` |
| `ARGUS_DASHBOARDS_EDGE_NETWORK` | `argus_dashboards` | リバースプロキシとの間のネットワークの名前 |
| `ARGUS_DASHBOARDS_IP` | `10.88.7.3` | その上の Dashboards のアドレス |
| `ARGUS_DASHBOARDS_PORT` | `5601` | `dashboards/emergency.yaml` を重ねたときに 127.0.0.1 で待つポート |

### 4.7 公開の統計

`GET /api/stats`（[API §3.9](api.md#39-get-apistats)）。serve だけに渡す。`argus.toml` に置かないのは、同じファイルを読む前の版の
サービスが知らないキーを断るため。

| 変数 | 既定値 | 意味 |
| --- | --- | --- |
| `ARGUS_STATS` | 空（無効） | `on` で数えて公開する。`off` か空で無効。ほかの値では起動しない |
| `ARGUS_STATS_HIDDEN` | 空 | 決して名前を出さないハッシュタグとクライアント。カンマで区切る（名前の中の空白はそのまま）。大文字と小文字、全角と半角は区別しない。`#` は付けない。名前の中のカンマは全角（`，`）で書く |

変えたら serve を作り直す（`docker compose up -d --no-deps serve`。再起動では読み直さない）。
`ARGUS_STATS_HIDDEN` の中身を serve はログ・指標・答えに出さない。`docker compose config` と `docker inspect` には出るので、
その出力を人に渡さない。

## 5. 例の設定を本番に合わせるときに見る所

- `[[sources]]` の `transport.url` は配備先のリレーの名前に置き換える。`req_limit` は取り込み元の
  保証（[運用ガイド §7.2](operations.md#72-exact-id-の保証の確認)）を確かめてから書く。
- `absolute_input_bytes` は取り込み元のリレーの最大のメッセージ以上。`upstream_max_message_length`
  は入口の背後のリレーの最大のメッセージ以上。リレーの上限を変えたら見直す。
- `[serve] listen`・`ws_listen`・`metrics_listen`・`trusted_proxies` は `.env` のアドレスと前段の
  リバースプロキシのアドレスに合わせる。
- 公開する前に `public_origin` を設定する（WebUI の WebSocket の接続先が CSP で許される）。
