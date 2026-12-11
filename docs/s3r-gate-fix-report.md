# S3R 公開前ゲート第 1 部への対応

対象は第 1 部の公開前の指摘 1・2。起点は 当時の版。先行試験は 当時の版。

## 修正前の失敗と試験

当時の版 に受付・寿命の試験と設定の型だけを加え、動作は変えずに
`cargo test --locked -p argus-serve s3r_ws_ -- --nocapture` を実行した。
終了 101、成功 0、失敗 4、無視 0、11.24 秒。

| 指摘 | 試験 | 修正前の観測と合格条件 |
| --- | --- | --- |
| 1・全体の受付 | `s3r_ws_admission_leaves_http_search_and_nip11_available` | WS の上限を越す 3 本目が通った。修正後は 503、WS を保持したまま HTTP 検索と NIP-11 が 200、NIP-11 に実効上限を表示する。切断後に WS 枠を再利用できる。 |
| 1・利用者 IP の受付 | `s3r_ws_admission_leaves_http_capacity_for_the_same_client_ip` | 同一 IP の 3 本目が通った。修正後は 503、同一 IP の HTTP 検索と別 IP の WS が通る。 |
| 1・XFF と総枠 | `forwarded_client_connection_exhaustion_spares_other_clients_and_rejects_unknown` | 既存試験の総枠を WS 1 本と応答中の HTTP 1 本で埋める。次の同一 IP の HTTP は 429、別 IP は 200、XFF が不正・欠落の場合は 400。 |
| 1・絶対寿命 | `s3r_ws_lifetime_closes_active_subscriptions_despite_ping` | Ping に Pong が返り続け、寿命による通知を待つ試験が時間切れになった。修正後は 2 購読それぞれの `CLOSED` が Close 1001 に先行し、購読枠が戻る。 |
| 1・O1 と世代の交替 | `s3r_ws_lifetime_closes_a_parked_subscription_during_generation_change` | 待機中の購読をもつ接続が閉じず、通知待ちが時間切れになった。修正後は修復世代の照合が進行中で、WS の通常出力枠を使い切っていても、寿命理由の `CLOSED` と Close 1001 が届く。その版の対象計測は C10 状態 3 で確定し、O1 待機期限の終了件数に入らない。 |
| 2・`req_limit` | runbook §5「exact-ID の保証確認と安全側への切り替え」、既存の `bootstrap_fetches_full_id_batches_without_splitting`、`unadvertised_req_cap_does_not_prove_absence`、`zero_req_cap_never_proves_absence` | 実際の上流経路で既知の 1 件と 500 件が対応する EOSE までに全て届くこと、および COUNT・NEG の上限を確認する。再現できない間は `req_limit` を外して ingest を再起動し、不在の確定と管理者削除の反映を保留する。完全性の再確認後に復元する。 |

## 採用した値と会計

- 全体は 512 本、Upgrade 後の WS は最大 448 本、HTTP 用に 64 本を残す。
  Traefik の HTTP 親の同時 16 に対し、ヘッダーの受付や書き出し終端に余裕を取る。
  WS 枠は妥当な Upgrade を検査した後に取り、足りなければ HTTP 503 を返す。
  HTTP 自体は総枠まで受け付ける。
- 利用者 IP ごとの総枠 32 本から WS を最大 28 本に制限し、4 本を残す。
  S3 ゲートで指摘された proxy peer への 32 本の集中は、XFF の既存の信頼境界を使って
  利用者 IP に計上する。ヘッダーを待つ信頼済み proxy 接続は既存の有界な前段で扱う。
- WS の絶対寿命は Upgrade 完了から 3,600 秒。寿命では未送信のキューを解放し、
  開始済みのフレームは通常の書き出し期限まで待つ。各購読の解除を既存の live hub に通して、
  O1 待機と C10 の対象版を終了する。終了通知は購読 ID 長と同時 WS 数で有界にし、
  通常の WS 出力枠が満杯でも 1 枚ずつ送る。通知と Close の書き出し全体に既存の 5 秒を適用する。
  成功した Upgrade の枠は切断まで保持する。NIP-11 と二つのカウンターで設定と切断を確認できる。
- C10 の 1,000 購読試験は 500 接続に 2 購読ずつを張るため、ローカル e2e と隔離測定用の
  `deploy/measure/argus.toml` では WS 上限 500、HTTP の全体・IP 予約 12 を使う。
  混合負荷のローカル起動ツールは
  既存の 480 接続を維持し、HTTP 予約を全体・IP で各 32 とする。
- 配備 TOML は月次窓を UTC 17–20（翌日 JST 02–05 時）と明記した。公開前と上流設定の
  変更後の `req_limit` 確認は実経路で行う。今回の試験はローカルの経路と fixture を使った。

## 修正後の検証

| コマンド | 結果 |
| --- | --- |
| `just check` 3 回 | 最終コードで 3 回とも終了 0。serve は各回 59 件成功、失敗 0。Node 24 を使う既存の C10 対照は `check-s3r` で実行した。 |
| `just check-s3r` | 終了 0。Rust 19 件と、Node 24 を使う 6 秒注入の Rust 対照 1 件、Node 7 件が成功。 |
| `just check-data` | 終了 0。固定コーパスの署名・ID、標準フィールド、backfill の 3 検査が成功。200,000 件を読み、199,988 件を索引化した。 |
| `just check-strfry` | 終了 0。固定版のローカル strfry で `strfry_tao_canonical_id_round_trip` が成功。 |
| `just e2e` 2 回 | 両回終了 0、各 103 件成功、失敗・無視 0。810.42 秒、812.43 秒。試験のラベルが付いた残存コンテナは両回 0。 |
| `promtool check rules alerts.yaml public-alerts.yaml`、`promtool test rules live-alerts.test.yaml` | 3.16.0 でともに終了 0。内部 11 件と公開 4 件のルールを検査し、O1 の発報試験も成功。 |
| `docker compose -f deploy/compose.yaml --profile night config` | 終了 0。隔離測定用 `deploy/measure/compose.yaml` の night プロファイルも終了 0。 |

### C10 の 1,000 購読

`cargo build --locked --release -p argus --bin argus` で作った serve を
`ARGUS_S3_SERVE_BINARY="$PWD/target/release/argus"` で指定した。`just e2e` は
`ARGUS_S3_FANOUT=1`、`ARGUS_E2E_TEST_THREADS=1` で実行し、各条件で 1,000 購読を
登録してから投稿を取り込んだ。
`s3_thousand_registered_subscriptions_receive_the_entire_burst` で、全イベントの配送、欠測のない
標本 1 件、採用から enqueue まで 200 ms 以下を各条件で確認した。

| 投稿数 | 購読条件 | 1 回目 (ms) | 2 回目 (ms) | 各回の配送数 |
| ---: | --- | ---: | ---: | ---: |
| 10 | 同一 | 25.976 | 30.327 | 10,000 |
| 10 | 別々 | 67.739 | 56.297 | 10,000 |
| 100 | 同一 | 26.803 | 31.462 | 100,000 |
| 100 | 別々 | 59.640 | 65.067 | 100,000 |

最大は 1 回目 67.739 ms、2 回目 65.067 ms、欠測は両回 0。C23 の並行 spool での送信から
WS 配送までの p95 は 1.138 秒、0.664 秒だった。

## 3 回目の修正

再判定の指摘 1 を 当時の版 で再現した。先行試験は 当時の版。
`cargo test --locked -p argus-serve s3r_split_listeners -- --nocapture` は終了 101、4 件失敗。
`python3 tests/traefik-listeners.py` は v3.7.1 で終了 1。HTTP 側の試験 origin が WSS を受けたため 400 を返した。

| 試験 | 修正前の観測 | 修正後の合格条件 |
| --- | --- | --- |
| `s3r_split_listeners_http_isolated_from_ws_waiting_for_headers` | 確立した WS 1 本とヘッダー待ち 1 本で共通枠が埋まり、検索は HTTP 応答を得られなかった。 | WS 側が確立済み接続とヘッダー待ちで埋まっても、同じ利用者 IP の検索は 200。過剰な WS は 503。 |
| `s3r_split_listeners_ws_isolated_from_http_waiting_for_headers` | 応答を止めた検索と keep-alive ヘッダーの途中で止めた接続が共通枠を取り、WS は `HandshakeIncomplete`。 | WS で Upgrade が通る。停止を解除した検索は 200。 |
| `s3r_split_listeners_http_rejects_websocket_upgrade` | HTTP 側で Upgrade が成功。 | HTTP 側で 400 `http_listener`。 |
| `s3r_split_listeners_ws_rejects_http_search` | WS 側に送った検索が 200。 | WS 側で 426 `websocket_required`。 |
| `tests/traefik-listeners.py` | HTTP と WSS が同じ origin に届いた。 | それぞれの origin で HTTPS と WSS を確認。公開ファイルの撤去後は新規 HTTP と WSS が 418。WS origin を止めると既存 WS が切れ、別 Host は 200 を維持。 |

移行途中の `just check` は `replacing_a_subscription_holds_its_initial_slot_until_the_worker_exits`
の HTTP 対照が WS ポートを指していたため 426 で失敗した。対照の接続先を HTTP 専用に
移し、期待する 200 を維持して通過を確認した。

8080 は HTTP 64 本・IP ごとに 4 本、8081 は WS 448 本・IP ごとに 28 本。
HTTP の 64 本は Traefik の HTTP 親で同時 16 を処理しながら、ヘッダー待ちと応答の
書き出しに余裕を持たせる。WS は前回の 448 本を維持し、本受付は合計 512 本。
TCP 受付時に受け口専用の枠を取り、信頼済み proxy のヘッダー待ちと XFF で識別した
利用者 IP の接続数も受け口ごとに計上する。WS の 503 応答用は同じ受け口に最大 8 本、
各 1 秒の短期枠を持つ。購読の IP 当たりの件数は両接続設定の和から求め、公開設定では
従来どおり 128 件。NIP-11 に各接続上限と絶対寿命を表示する。

Argus 専用の Traefik サービスを 2 つに分け、Compose と firewall の宛先を 8080・8081 に揃えた。
公開・計測用の night プロファイルを評価した。ローカルの firewall 取引では固定 Traefik IP から
両ポートへの通信と確立済み応答だけを通す生成規則、およびその他の backend 通信の拒否を確認した。
Alloy の scrape は serve のループバック 9090 で、外部 probe の公開 URL も従来どおり。
計測側の C10 は閉じた loopback 上で WS 500 本に 2 購読ずつ保持する。HTTP は 12 本の別枠を使う。
ローカル混合負荷ツールは WS 480 本と HTTP 32 本を別ポートに向ける。Node の C10 対照で
HTTP 負荷と WS 購読が異なる URL を使うことを確認する。

### 検証結果

| コマンド | 結果 |
| --- | --- |
| `just check` 3 回 | 最終版で 3 回とも終了 0、serve は各 63 件成功。 |
| `just check-s3r` | 終了 0。Rust 23 件、既存の 6 秒遅延対照 1 件、Node 7 件成功。 |
| `just check-data` | 終了 0。コーパス 200,000 件を読み、199,988 件を索引化。 |
| `just check-strfry` | 終了 0。固定版 strfry で署名済みイベントの ID 往復を確認。 |
| `just e2e` 2 回 | 両回終了 0、各 103 件成功、失敗・無視 0。820.02 秒と 811.95 秒。試験コンテナの残存は両回 0。 |
| `promtool check rules alerts.yaml public-alerts.yaml`、`promtool test rules live-alerts.test.yaml` | 終了 0。内部 11、公開 4 ルールと O1 の対照に成功。 |
| `docker compose --profile night config` | 公開用 `deploy/compose.yaml` と計測用 `deploy/measure/compose.yaml` の両方で終了 0。 |
| `python3 tests/traefik-listeners.py` | Traefik v3.7.1 で終了 0。loopback 上の別々の origin で HTTP と WSS の経路と閉鎖を確認。 |

release 版の実 serve とローカル Traefik v3.7.1 を使った対照も実行した。署名済みイベント
1 件をローカル spool から取り込み、実際の XFF で NIP-11 と検索、API、WSS の EVENT → EOSE を
確認した。公開ファイルの撤去後に新規 HTTPS・WSS が 418、既存 WS は Pong を返し、serve を
停止すると切断した。実 scrape も `promtool check metrics` を通過した。

### 3 回目の C10 実測

release 版の serve を指定し、`ARGUS_S3_FANOUT=1 ARGUS_E2E_TEST_THREADS=1` で
`just e2e` を実行した。各回とも 1,000 購読を準備して採用から enqueue までを測り、
全配送と 200 ms 以下を確認した。

| 投稿数 | 購読条件 | 1 回目 (ms) | 2 回目 (ms) | 各回の配送数 |
| ---: | --- | ---: | ---: | ---: |
| 10 | 同一 | 29.665 | 32.532 | 10,000 |
| 10 | 別々 | 54.120 | 59.515 | 10,000 |
| 100 | 同一 | 29.152 | 31.307 | 100,000 |
| 100 | 別々 | 55.591 | 65.246 | 100,000 |

最大は 55.591 ms と 65.246 ms、欠測は両回 0 件。C23 の spool 並行時の送信から
WS 配送までの p95 は 0.644 秒と 1.210 秒。

## 計測用の設定

`measure.sh` はモードごとに serve の設定ファイルを選ぶ。Compose は切り替え時に
serve を再作成する。night.sh、ingest、drain、backfill は従来の `argus.toml` を使う。
各モードの本受付の合計は 512 本で、検索用は 16 並列に余裕を持たせ HTTP を 32 本、
fanout 用は 1,000 購読のために WS を 500 本確保する。

| モード | serve の設定 | HTTP 全体 / IP ごと | WS 全体 / IP ごと |
| --- | --- | ---: | ---: |
| 検索 | `argus-search.toml` | 32 / 32 | 480 / 480 |
| fanout | `argus.toml` | 12 / 12 | 500 / 500 |

当時の版 の release バイナリと署名済みイベント 100 件の同一ローカル索引を使った。
コンテナ内の loopback で、serve が NIP-11 の `limitation` に返した実効値は表のとおりだった。

| 確認 | 結果 |
| --- | --- |
| 旧設定で `tools/loadtest --connections 16 --requests 20` | HTTP の全体・IP 枠がともに 12。終了 1、320 件中 313 件、欠け 7 件、`BrokenPipeError` 7 件。 |
| `./measure.sh search 20` | 実際の `loadtest` で 16 並列 × 20 回。終了 0、320 件中 320 件成功、欠け・エラーともに 0。 |
| `./measure.sh fanout same 10` と `./measure.sh fanout distinct 10` | いずれも終了 0。500 本の WS に 1,000 購読を登録し、各 10,000 件を配送した。採用から enqueue は 48.344 ms と 55.833 ms。 |
| `docker compose --profile night config` | 公開用と計測用で終了 0。計測用は両モードで serve のマウント先を照合し、ingest と backfill が `argus.toml` を使うことも確認。 |
| `just check` 1 回 | 終了 0。 |
