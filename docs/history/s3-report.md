# Argus S3 実装報告

## 実装

- `argus-query` に文法 v1、UTF-8 byte 範囲つきの診断、型付き AST、JST 相対日付、正規形を実装した。[検索文法](../query-grammar.md) と [共有ベクトル](../../tests/query-vectors.json) は S5 と共用できる。
- `argus-serve` に世代の読み取り専用採用、NIP-11/NIP-50、方式 B の区間照合と購読版、検索・構文解析 API、認証暗号つきカーソル、NIP-05、受付・期限・資源制限、内部 Prometheus を実装した。実バイナリの `serve` と `pythia` は共通の入口を使う。[API 契約](../api.md)
- 当時の版の範囲 を再照合した。S2b 確定版の差分は計画と S2b 報告書だけで、CURRENT、payload、退役時刻、origin、C23 の公開経路に設計の前提を変える変更はなかった。実装は 当時の版、fixture と世代競合の回帰試験は 当時の版、当時の版、当時の版。

## 成功条件と試験

| 条件 | 試験と観測 |
| --- | --- |
| C1 | `s3_read_only_wire_and_cursor_use_real_ingest_and_serve_processes`（両端時刻、タグの空リスト、保護イベント、filter の連結・重複除去、既定・clamp・0 件・禁止 kind）。`indexed_attributes_wire_ands_and_ignored_extensions` と `raw_tag_boundaries_and_liveness_precede_the_rank_limit`。 |
| C2 | `shared_vectors`、`character_operator_leaf_and_normal_form_budgets`、任意 UTF-8 と生成式の性質試験、`jst_midnight_monday_and_leap_day_are_inclusive`、`reply_and_mentions_use_typed_thread_keys`、`indexed_attributes_wire_ands_and_ignored_extensions`。NIP-05 の混合 IP 拒否、実 TLS の SNI・Host、証明書不一致、リダイレクト、chunked 上限、JSON 重複、同一 miss 合流と TTL。 |
| C3 | `unicode_analysis_and_cjk_boundaries_use_existing_tokenizers`、`alias_exact_sets_and_independent_token_conjunction`、`raw_or_negation_and_limit_apply_to_verified_candidates`、`fixed_corpus_keyword_pool_and_exact_recall`。関連度 24/31 は QA 判定待ち。 |
| C6、C7 | `retiring_current_uses_directory_mtime_and_live_admission_includes_origin`、`raw_tag_boundaries_and_liveness_precede_the_rank_limit`、`ram_ranges_match_disk_with_holes_duplicate_filters_and_same_evaluation_time`、`initial_fifo_catches_up_without_another_publish_and_discards_the_old_admission`、実バイナリの禁止 kind・期限とカーソル中の墓標検査。 |
| C8、C23 | `s3_polling_delivers_live_while_spool_commits`。別プロセスで開始し、WS EOSE と登録を確認してから、実 strfry への送信と ACK、spool の公開進捗と WS 受信を記録。配信 32/32 を検査。 |
| C10 | `two_million_document_quote_budget`、`matching_a_and_b_on_the_same_two_million_document_snapshots`、`s3_thousand_registered_subscriptions_receive_the_entire_burst`、`tools/loadtest`。 |
| C12 | `s3_nip11_boundaries_backed_by_wire_and_http_ingress` で意図的な構文エラー・拒否を通し、ログと metrics に識別子・検索語・エスケープ表現が出ないことを確認。`cancelled_work_holds_its_slot_until_the_blocking_worker_stops`、`json_preflight_rejects_duplicates_before_typed_decoding`、IP 別の接続・要求枠、XFF の試験。 |
| C13 serve | `s3_read_only_wire_and_cursor_use_real_ingest_and_serve_processes`（UID 65534、PID/IPC 分離、ディレクトリ bind mount の RW=false、`pythia`、writer を停止したコピーで起動）。`stale_open_cannot_recover_when_current_advances_twice_and_latest_is_broken` と退役時刻の単体試験。 |
| C20 | [wire fixture](../../tests/nip50/wire.json) と `s3_nip11_boundaries_backed_by_wire_and_http_ingress`。広告した購読数・filter 数・ID 長・分割 frame bytes の境界、NIP-11 の CORS・Accept・Upgrade、EVENT、COUNT、AUTH、NEG、CLOSE、HTTP の分割 body 期限。 |
| C24 | `cursor_authentication_query_and_restart_and_exact_expiry` と `s3_read_only_wire_and_cursor_use_real_ingest_and_serve_processes`。元の 200 位、同点 ID 順、limit の途中変更、改ざん・問い違い・別プロセスの拒否、墓標で残り 199 位が消えた場合の空ページ。`http_rebuilds_pages_when_final_confirmation_observes_a_new_generation` は初回・継続の組立後に世代を進め、古い入場を返さず、元の世代に無い候補を補充しないことを確認。 |

## 固定コーパス

コーパスの `manifest.sha256` と全 200,000 ID の集合を確認し、実バイナリで backfill と ingest を実行した。採用世代は 196、索引文書は 199,993 件（期限切れ 5 件、サイズ超過 2 件）。評価時刻は UNIX 1796337804。UniDic 主欄、UniDic と 2-gram、同じ二欄と新しさ加点の 3 条件で各問の上位 10 件を取得した。初期設定は二欄と新しさ 0。ブラインドプールには q01〜q31 が 339 候補、全 40 問で 367 候補を収録した。（プールと判定は公開版に含めない。`eval/README.md`）

| 問い | raw oracle 件数 | 返却 | 再現率 | 候補 | raw bytes | 秒 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| q28 | 581 | 10 | 1.0 | 199,993 | 129,352,834 | 1.879 |
| q29 | 1 | 1 | 1.0 | 199,993 | 129,352,834 | 1.939 |
| q30 | 25 | 10 | 1.0 | 199,993 | 129,352,834 | 1.703 |
| q31 | 9 | 9 | 1.0 | 199,993 | 129,352,834 | 1.772 |
| 200 万件の広い引用 | — | 拒否 | — | 250,001 件目で停止 | 181,766,365 | 2.578 |

200 万件は同じ本文分布を持つ再署名済みの複製を一つの公開世代にまとめた。広い引用 `"の"` は候補 250,000 件の既定上限によって `query_too_expensive`。D24 の raw 候補索引の追加はこの結果で判断する。

q21 は顔文字の核 `´・ω・` が 4 件、q22 の ⚡ は 967 件、q23 の 🍣 は 34 件。各問は 10 件を返した。q25 の raw 全件走査では英単語 Rust 162 件と「勉強」145 件の共起が 0 件で、検索も 0 件だった。q26 は iPhone 161 件と「機種変」4 件の共起が 1 件。既知 20 件の hit@10 は 0.20、MRR@10 は 0.09881。

## ローカル性能

200 万件、4 CPU、同時 16、1,600 測定要求。CJK 6・英数 2・演算子 2、limit 20/100 を同数にした。p50/p95/p99 は **381.21 / 701.06 / 836.99 ms**。拒否・失敗 0。最初の応答は集計から外した。CPU PSI some avg10 は前 6.96、後 2.57。16 並列専用に requests/min を 600,000、burst を 10,000 に設定した。計画 D8(a) の本番全件 p95 300 ms は S3R の関門。

| 新着件数 | 1,000 REQ の条件 | 方式 A 中央値 / 最大 ms | 方式 B 中央値 / 最大 ms | 実 WS B 採用〜enqueue ms |
| --- | --- | ---: | ---: | ---: |
| 10 | 同一 | 1.29 / 4.26 | 19.70 / 48.53 | 21.78 |
| 10 | 個別 | 44.42 / 56.11 | 29.38 / 33.16 | 41.20 |
| 100 | 同一 | 3.11 / 3.76 | 26.05 / 30.35 | 36.40 |
| 100 | 個別 | 388.73 / 463.08 | 39.92 / 41.00 | 44.83 |

A/B はディスクの同じ 200 万件に一つの追加コミットを作り、A の候補 DocSet をセグメントごとに一度作成し、B は区間ごとに RAM 索引を作成した。3 回、順番を入れ替え、同じ配信集合と件数を検査した。A はディスク検索の共通照合経路、B は RAM に準備した各入場のメタデータを再利用する経路。実 WS は 500 接続に 2 購読ずつ、EOSE と登録完了の両方を待ち、1 回の取り込みコミットごとに 10,000 または 100,000 配送の全件を検査した。C10 専用の接続枠は 512/IP、requests/min 600,000、burst 10,000。別途通常の受付上限を試験した。CPU 使用は A 0〜46 ticks、B 1〜5 ticks（100 ticks/秒）。比較プロセス全体の RSS 上限観測は 76,040 KiB。各試行の PSI・件数も計測 JSON に保存した。A は 100 件・個別条件で 200 ms を超えたため、B を維持した。

C23 は 20 万件の spool が pending の間に、32 件すべてを WS で観測した。1 回目の公開を確認してから残りのライブ入力を送った。各イベントの送信・ACK・公開観測・受信を単調時計で記録した。

| 全 e2e の試行 | 送信から WS p95（秒） | ACK から WS p95（秒） | 送信から公開観測 p95（秒） | spool offset / 採用世代 |
| --- | ---: | ---: | ---: | ---: |
| 2 並列 1 | 0.696 | 0.694 | 0.257 | 441,000 / 10 |
| 2 並列 2 | 0.791 | 0.788 | 0.239 | 490,000 / 11 |
| 直列 | 0.808 | 0.806 | 0.256 | 490,000 / 11 |


## 設計からのずれと残る確認

- NIP-05 はアプリ内の専用の有界実行枠から OS の絶対名解決を呼ぶ。DNS のサーバー選定と NSS はホスト設定に従う。IP 全候補の検査、接続先固定と peer 確認、SNI・証明書と Host、proxy 非使用、3 秒の全体期限を実装した。TLS の対照はローカル証明書と検査後の接続入口で実施した。DNS 再束縛を含む隔離ネットワーク上の統合試験は 公開前の追加レビュー に残る。
- HTTP は要求ごとに接続を閉じる。ハンドシェイク待ち・HTTP body・WS 組立・送信の期限を設けた。B の購読位置は一つの係が順序づけ、各購読は未確定範囲を一つだけ持つ。実バイナリ fixture の強制タイミングは EOSE、登録、spool pending、CURRENT と ACK に基づく。§12 の逆順完了、HTTP 応答直前の期限と拒否リストを個別に切り替える barrier、slow-client の全枠の独立枯渇を網羅する専用 fixture は追加確認が必要。
- 200 万件の 16 HTTP 接続と、1,000 REQ の実 WS 測定は個別試行。両者の同時混合試行と、日本語プールの関連度・D17 の抜き取りは未実施。

## 共有 API と申し送り

- `argus-index` に `Fields::stored_event_with_size` と `Fields::stored_indexed_event_with_size` を追加した。既存入口の戻り値を保ちつつ、serve がデコード済み raw の実バイトを課金する。`argus-proto::ServeConfig` を共通設定に統合した。serve の依存木に Minos・Artemis・redb・Panoptes は入らない。ingest、Artemis、Panoptes の API 追加は 0 件。
- S3R は実クライアントと公開口・NIP-05 の公開前の追加レビュー、実配備の retention 設定照合、全件 p95、引用候補索引の要否を扱う。S3 は索引に受信時刻を追加していないため、`live_delay_seconds` は実運用で未計測。C8/C23 は実バイナリ試験の外部時計による。
- S4 は現在の採点版と正規形、固定世代のカーソル契約を起点とする。S5 は `web.rs` の配信入口、共有 AST と byte span、parse API を使う。順位方式の最終選択はブラインド判定後。

## 測定の実行入口

- `tools/prepare-s3-measurements CORPUS_DIRECTORY WORK_DIRECTORY` で固定束の確認、実バイナリ取り込みとプール作成を行う。
- 同じ作業ディレクトリを `ARGUS_S3_MEASURE_DIR` に設定する。`ARGUS_S3_BUILD_STRESS=1 cargo test --locked --release -p argus-serve two_million_document_quote_budget -- --nocapture` で 200 万件の世代と引用測定結果を生成する。`ARGUS_S3_COMPARE_LIVE=1 cargo test --locked --release -p argus-serve matching_a_and_b_on_the_same_two_million_document_snapshots -- --nocapture` が A/B の測定入口。`tools/run-s3-local-load WORK_DIRECTORY` は読み取り専用・4 CPU のローカルコンテナを起動して `tools/loadtest` を実行する。
- 実 WS の 1,000 購読では `ARGUS_S3_FANOUT=1` と `ARGUS_S3_SERVE_BINARY`（release バイナリへのパス）を設定し、`cargo test --locked -p argus --features docker-e2e --test s2b search::s3_thousand_registered_subscriptions_receive_the_entire_burst -- --exact --nocapture` を実行した。

## 検証結果

| コマンド | 回数と終了コード | 結果 |
| --- | --- | --- |
| `just check` | 3 回、各 0 | fmt、workspace 全 target の Clippy、workspace 試験、依存禁止と cargo-deny が通過。 |
| `just check-data` | 1 回、0 | 20 万件すべての署名と ID、標準欄の独立比較、実 ingest で 199,993 件の採用を確認。 |
| `just check-strfry` | 1 回、0 | ローカルの strfry fork `4cd3cf6` で canonical ID の保存と読み戻し。 |
| `just e2e` | 3 回、各 0 | 全 78 件が各回通過。2 並列の 2 回は 442.17 秒と 774.77 秒、直列は 696.42 秒。いずれも `CARGO_PROFILE_TEST_OPT_LEVEL=2`。1,000 購読の負荷 fixture と固定コーパス測定は専用の設定で別途実行した。 |

4 並列の初回は WS fixture のクライアント側がサーバーの assembly 期限より先に打ち切った。待機時間を調整し、5 秒のサーバー期限は維持した。初回と、後の 2 並列での失敗試行では既存の S2b の大量 NEG が `source_ready` を待ってタイムアウトした。後者では共有ファイルシステムの容量不足で既存のレートと spool 試験も失敗した。作成した不要なビルド物を削除して最終回を直列で実行し、既存の条件で全件通過した。

引用の計測時に作業ディレクトリとビルド物の合計 11,471,986,688 bytes を観測した。200 万件の索引を含む計測ディレクトリは削除済み。各全 e2e の終了時に fixture ラベルの残存コンテナを検査した。

ローカル証跡の保存先は ローカルの一時ディレクトリ。ブラインドプールの方式別順位は判定が終わるまで QA 用プールに入れない。

## 差し戻し 1 回目の対応

| レビュー指摘 | 対応 | 確認した試験 |
| --- | --- | --- |
| HTTP の出力枠で WS が脱落する（C8/C20） | HTTP と WS に 64 MiB ずつを割り当て、HTTP の枠には組立済み応答の実サイズを計上する。準備中は 4 worker と 1 応答あたり 16 MiB の制約を適用する。 | `http_output_saturation_keeps_ws_initial_and_live_delivery_and_flushes_close`、200 万件の混合負荷 |
| 送信直前の世代変更（C6） | WS は socket readiness を待ってから購読版と採用世代を確認し、その操作の中で sink に渡す。HTTP は readiness を待ってから世代・個々の期限・カーソルを確認し、ヘッダーと本文を一組で引き渡す。変更を検出した場合は同じ順位から一度だけ再組立する。 | `ws_handoff_rechecks_an_event_when_publication_wins_the_send_boundary`、`http_handoff_confirms_the_generation_and_starts_the_cursor_ttl`、`http_rebuilds_pages_when_final_confirmation_observes_a_new_generation` |
| WS 置換で初回枠が先に返る（C20） | 購読を直ちに無効にし、初回処理枠は blocking worker が抜けるまで保持する。 | `replacing_a_subscription_holds_its_initial_slot_until_the_worker_exits`（同じ ID を置換して 4 worker を停止させ、追加要求がすべて拒否されることと worker 終了後の EOSE を確認） |
| B の lease と購読位置（C8/C13） | 区間の締切を lease の残時間までに制限し、照合中にも短縮を検査する。有効性と個別購読の queue 受理・位置更新を同じ操作で確定する。 | `live_retries_an_uncommitted_interval_after_the_reader_lease_ends`、実バイナリの live と spool 併走 |
| C24 の旧世代エラー | 旧 G と最終照合先が同じとき、その reader の保存 JSON 読み取りの失敗も 409 `cursor_generation_unavailable`。 | `historical_stored_read_errors_use_the_cursor_generation_status` |
| 軽微な指摘 | 120 秒の起点を初回応答の引き渡しまで遅らせ、継続期限を固定した。peer の WS Close には期限付きで応答する。reader の有効性と再読込失敗の経過秒数を計測し、reader がないときに age を 0 にする。禁止 kind の検出は固定分類 `forbidden_kind` で記録する。 | 実 HTTP 応答から取り出したカーソルの期限と次ページ、WS Close の対照、metrics と禁止 kind の経路 |
| 偽合格の指摘 | q21 は顔文字の核 `´・ω・` を持つ表記を oracle に含め、絵文字 3 問すべてで少なくとも一つの独立 oracle ID を要求する。1,000 REQ は各バースト後の別コミットのマーカーまで読み、期待件数の後ろの余分なイベントも失敗させる。 | `fixed_corpus_keyword_pool_and_exact_recall`、`s3_thousand_registered_subscriptions_receive_the_entire_burst` |

計測だけを先に 当時の版 に入れた。続く変更では、正の語・属性の postings を候補走査と採点で共有し、Weight は検索単位で生成する。同点候補には辞書順の ordinal で閾値を適用し、上位に入りうる候補の ID だけ復号する。返却時に同じ reader を使える場合は確定した DocAddress から保存イベントを読み、世代が変わった場合はセグメントごとに ID の突き合わせをまとめる。継続ページの順位をプロセス内で最大 1,024 件キャッシュする。カーソルの世代・120 秒の期限と最新 reader での照合は維持し、キャッシュから外れた場合は元の世代で順位を再計算する。

採点式・量子化・同点 ID 順を維持した。`shared_postings_preserve_scores_and_ties` は候補走査を共有する経路と別に走査する経路の得点と順位を比較する。同じ固定束で 40 問・3 方式の上位 10 件の ID と順序が修正前後で一致し、リポジトリの QA プールとも一致した。全 40 問の 367 候補を保持した。絵文字 oracle との一致は q21 が 1 件、q22 と q23 が各 10 件。引用 4 問の再現率は各 1.0。ingest・Artemis・Panoptes の API 追加は 0 件。

### 段ごとの性能

200 万件の同じ索引を、UID 65534・読み取り専用マウント・4 CPU の release serve に渡した。各試行は 16 HTTP 接続、10 問を limit 20/100 の組み合わせで各接続 100 回、16 件の初回ウォームアップを除いて 1,600 件。混合時は 480 WS 接続に同一条件の 1,000 REQ を登録し、EOSE と登録数を確認してから HTTP と世代切替を始めた。各公開の WS 集合と重複、切替の終了マーカーを確認した。

| 試行 | p50 ms | p95 ms | p99 ms | 成功 / 計測要求 |
| --- | ---: | ---: | ---: | ---: |
| 修正前・単一世代 | 326.80 | 608.85 | 715.67 | 1,600 / 1,600 |
| 修正後・単一世代 | 65.45 | 123.93 | 183.12 | 1,600 / 1,600 |
| 修正前・世代を更新 | 442.75 | 803.71 | 948.48 | 1,600 / 1,600 |
| 修正後・世代を更新 | 109.06 | 215.99 | 274.57 | 1,600 / 1,600 |
| 修正後・16 HTTP ＋ 1,000 REQ | 114.32 | 240.20 | 346.50 | 1,600 / 1,600 |
| 修正後・混合の再試行 | 88.97 | 257.85 | 477.89 | 1,600 / 1,600 |

下表は Prometheus の合計秒数と件数の差分から求めた、応答成功 1 件あたりの平均 ms。入場は HTTP 応答枠を取るまで、CPU 待ちは worker に入るまで、順位は postings と採点、再照合・JSON は最終 ID と保存イベントを確定して本文を組み立てるまで、書出しは確定後のサーバー側の完了まで。HTTP 処理中に採用世代が進んだ標本を「切替」に集計した。段別の件数には成功したウォームアップも含む。

| 試行 | 問い | 世代 | 件数 | 入場 | CPU 待ち | 順位 | 再照合・JSON | 書出し |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 前・単一世代 | CJK | 定常 | 971 | 173.65 | 90.51 | 33.56 | 11.83 | 0.21 |
| 前・単一世代 | 演算子 | 定常 | 322 | 184.79 | 90.10 | 164.65 | 11.79 | 0.21 |
| 前・単一世代 | 英数 | 定常 | 323 | 173.00 | 85.44 | 123.64 | 12.97 | 0.22 |
| 後・単一世代 | CJK | 定常 | 971 | 38.93 | 21.32 | 13.82 | 2.12 | 0.23 |
| 後・単一世代 | 演算子 | 定常 | 322 | 39.18 | 19.16 | 39.67 | 2.05 | 0.23 |
| 後・単一世代 | 英数 | 定常 | 323 | 40.50 | 22.35 | 15.73 | 2.01 | 0.17 |
| 前・世代更新 | CJK | 定常 | 900 | 236.56 | 118.50 | 49.71 | 14.32 | 0.32 |
| 前・世代更新 | CJK | 切替 | 71 | 222.21 | 130.94 | 53.33 | 23.99 | 0.37 |
| 前・世代更新 | 演算子 | 定常 | 271 | 236.00 | 119.69 | 208.51 | 14.05 | 0.33 |
| 前・世代更新 | 演算子 | 切替 | 51 | 247.85 | 146.45 | 294.02 | 18.59 | 0.42 |
| 前・世代更新 | 英数 | 定常 | 285 | 224.83 | 114.81 | 137.19 | 14.79 | 0.32 |
| 前・世代更新 | 英数 | 切替 | 38 | 270.42 | 122.47 | 258.11 | 21.62 | 0.46 |
| 後・世代更新 | CJK | 定常 | 927 | 36.28 | 26.96 | 16.18 | 3.18 | 0.26 |
| 後・世代更新 | CJK | 切替 | 44 | 33.94 | 43.81 | 13.72 | 20.83 | 0.29 |
| 後・世代更新 | 演算子 | 定常 | 295 | 34.90 | 29.89 | 55.98 | 2.84 | 0.24 |
| 後・世代更新 | 演算子 | 切替 | 27 | 41.68 | 36.49 | 56.73 | 35.49 | 0.21 |
| 後・世代更新 | 英数 | 定常 | 298 | 35.54 | 27.10 | 24.00 | 3.30 | 0.30 |
| 後・世代更新 | 英数 | 切替 | 25 | 38.92 | 36.24 | 29.86 | 33.90 | 0.19 |
| 後・混合 | CJK | 定常 | 916 | 64.42 | 36.82 | 21.26 | 3.63 | 0.24 |
| 後・混合 | CJK | 切替 | 55 | 139.17 | 95.13 | 106.66 | 46.03 | 0.16 |
| 後・混合 | 演算子 | 定常 | 286 | 56.03 | 30.80 | 55.00 | 3.29 | 0.22 |
| 後・混合 | 演算子 | 切替 | 36 | 120.51 | 125.21 | 103.22 | 34.69 | 0.28 |
| 後・混合 | 英数 | 定常 | 306 | 65.83 | 30.92 | 28.14 | 4.77 | 0.19 |
| 後・混合 | 英数 | 切替 | 17 | 297.37 | 99.34 | 33.39 | 26.34 | 0.43 |

混合時は 20 公開の 191,000 配送が全件一致した。HTTP の実行中に開始した 15 公開は 150,000 配送で、採用から B の照合・queue 受理までの中央値 / 最大は 31.81 / 395.10 ms。公開操作から全 WS 受信までの中央値 / 最大は 1,004.91 / 2,654.67 ms で、CURRENT の poll 待ちを含む。単独の実 WS 試験での採用から queue 受理は、10 件・同一条件 22.26 ms、10 件・個別条件 35.79 ms、100 件・同一条件 34.84 ms、100 件・個別条件 58.58 ms。定常の順位計算と最終照合は短縮した。混合と切替の残りの遅延は主に応答枠と CPU の待ち、切替後の再照合に出た。S3R では実データ全件で p95 を判定する。

世代更新の再現には、既存の 200 万件の索引に `ARGUS_S3_LOAD_FIXTURES=1 cargo test --locked --release -p argus-serve prepare_load_generation_switches -- --nocapture` を実行する。`ARGUS_S3_LOAD_MODE=switch` または `mixed` を `tools/run-s3-local-load` に渡すと、合図用の CURRENT 更新と前後の Prometheus scrape が加わる。既定の定常モードは従来と同じワークロード。Node.js の WebSocket を利用し、バイナリの指定は `ARGUS_S3_LOAD_BINARY` で行う。

### 差し戻し後の検証

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `RUST_TEST_THREADS=1 just check` | 0、0、0 | fmt、全 target の Clippy、workspace 試験、依存制限、cargo-deny。 |
| `just check-data` | 0 | 実コーパスの署名・ID、標準欄の独立検査、実 ingest のコーパス採用。 |
| `just check-strfry` | 0 | ローカル strfry の canonical ID 往復。 |
| `just e2e` | 0、0、0 | 直列で 78 件ずつ通過。808.71 / 717.85 / 680.17 秒。1,000 REQ の fixture を有効にし、serve は release バイナリ、試験と ingest は `CARGO_PROFILE_TEST_OPT_LEVEL=3 CARGO_PROFILE_TEST_DEBUG=0`。 |
| 200 万件の定常、切替、混合負荷 | 0、0、0 | 成功件数と段別の時間は上表。混合は再試行も終了コード 0。 |

並列の検証では既存の大量 NEG が `source_ready` 待ちでタイムアウトし、最適化レベル 2 の serve で実行した 1,000 REQ の個別条件 100 件が 212.70 ms だった。最終の全 e2e は `ARGUS_E2E_TEST_THREADS=1 ARGUS_S3_FANOUT=1 ARGUS_S3_SERVE_BINARY=target/release/argus` で通過し、C10 の採用から queue 受理は全 12 標本で 67.86 ms 以下、C23 の送信から WS の p95 は 2.261 / 1.232 / 1.188 秒だった。試験の締切・期待値は維持した。

ローカルの実行ログ・段ごとの Prometheus scrape・負荷結果は ローカルの一時ディレクトリ に保存した。200 万件の測定索引と測定用のコーパスコピーを削除し、この作業の Docker コンテナが残っていないことを確認した。

## 3 回目の修正

- CURRENT の観測に単調性の検査を適用してから、採用済み reader に退役期限を適用するかを決める。退役ディレクトリの mtime は世代係の mutex の外で読む。既存の stale-open 試験に、G2 の open が失敗した後で CURRENT が G1 を指しても、残存 lease と保持期限の範囲で同じ G1 が HTTP 200 を返し、登録済みの WS が次の正常な世代からも配送を受ける対照を加えた。
- ライブ照合の開始前に reader が失効しても、有効な reader が採用済みなら、前回確定した位置から再試行する。`catch_up_retries_on_a_healthy_reopen_of_the_same_batch` は同じ batch の reopen を照合開始前に挟み、購読を維持して EVENT を 1 回配送することを確認した。修正前は 503 相当の reader 選択失敗と WS の `CLOSED` をそれぞれ再現し、修正後は両対照が通過した。
- 混合ランナーは各コミットで `argus_serve_live_match_seconds` の標本が 1 件増えたことを確認する。採用から照合・enqueue 完了までが 200 ms を超えたコミットを記録し、応答・配送集合の検査後に終了コード 1 を返す。負荷中の公開と HTTP 完了後の公開の両方に適用する。

### C10 混合負荷の再計測

200 万件、4 CPU、16 HTTP、同一条件で登録済みの WS 1,000 購読。各回は HTTP 1,600/1,600 件が成功し、20 コミットの計 191,000 配送が欠落・重複なし。各回とも HTTP と重なった 9 コミットで 90,000 配送を確認した。p95 は実測値を昇順に並べ、標本数の 0.95 倍を切り上げた順位の値。

| 試行 | 採用→enqueue p95 / 最大 ms（全 20） | 同 p95 / 最大 ms（HTTP と重なった 9） | HTTP p50 / p95 / p99 ms | 200 ms 超過 / 終了コード |
| --- | ---: | ---: | ---: | ---: |
| 1 | 56.78 / 63.07 | 63.07 / 63.07 | 67.35 / 179.80 / 239.82 | 0 / 0 |
| 2 | 44.81 / 60.40 | 60.40 / 60.40 | 65.60 / 160.53 / 197.51 | 0 / 0 |
| 3 | 45.20 / 62.01 | 62.01 / 62.01 | 62.86 / 171.72 / 220.62 | 0 / 0 |

各回の最大は batch 10。クライアント側の CURRENT 更新操作から採用観測までは 721.15 / 726.43 / 753.51 ms、採用観測から全 WS 受信までは 221.90 / 189.97 / 210.34 ms だった。200 ms の検査にはサーバー側で計時した採用から enqueue までを使う。CPU PSI の some avg10 は各回の前後で 0.24→5.19、1.69→5.07、1.83→7.26。採用観測時刻の記録漏れで中断した初回計測は、修正後に実行した上表の 3 回から除いた。全件での判定は S3R の本番ホストで行う。

### 3 回目の修正後の検証

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `RUST_TEST_THREADS=1 just check` | 0、0、0 | fmt、Clippy、workspace 試験、依存制限、cargo-deny。 |
| `just check-data` | 0 | コーパスの署名・ID、標準欄の照合、実 ingest。 |
| `just check-strfry` | 0 | canonical ID の保存・読み戻し。 |
| `just e2e` | 0、0 | 最終の直列 2 回はいずれも 78 件通過。679.90 秒と 1,238.33 秒。 |
| 200 万件・混合負荷 | 0、0、0 | 各回 C10 の全コミットが 200 ms 以内。 |

全 e2e は `CARGO_PROFILE_TEST_OPT_LEVEL=3 CARGO_PROFILE_TEST_DEBUG=0 ARGUS_E2E_TEST_THREADS=1 ARGUS_S3_FANOUT=1` で実行し、serve には release バイナリを指定した。初回は既存の大量 NEG が `reconcile_finished` 待ちでタイムアウトし、77 件成功・終了コード 101。負荷測定の終了後、同じ条件で 2 回通過した。成功した 2 回の C23 の送信→WS p95 は 1.233 / 1.442 秒だった。

ローカル証跡は ローカルの一時ディレクトリ に保存した。200 万件の索引、コーパスの一時コピー、この作業で起動した Docker コンテナは削除済み。

## ゲートの差し戻し 1 回目の対応

| 指摘 | 対応 | 対照 |
| --- | --- | --- |
| proxy 初期枠の共有 | 信頼済み proxy のヘッダー待ちを全体接続枠内の最大 64 本に分けた。XFF の検査後に利用者別の接続枠に移し、欠落・破損・信頼済み hop のみの場合は 400。WS は 300 秒受信がなければ Close 1001 で接続を返す。 | `unresolved_proxy_connections_have_their_own_bounded_admission`、`forwarded_client_connection_exhaustion_spares_other_clients_and_rejects_unknown`。隔離した Traefik v3.6.2 と release serve で 1 IP の 32 本と他の 32 IP の各 1 本を同時に保持し、前者の追加要求が 429、新しい IP の API 要求が 200。要求レートによる制限と切り分けるため、対照だけ 6,000 requests/min・burst 1,000 に設定した。実バイナリの無通信 WS は 300.00 秒で 1001 を受信した。 |
| 型復号前の WS 課金と購読の保持量 | 利用者 IP を共有するコマンド数とバイトを JSON 検査・型復号前に課金する。復号入力の全体枠は 16 MiB。タグは 1 値 1,024 bytes。保持購読を全体 32 MiB、IP 当たり 8 MiB で計上し、初回処理・登録・照合が実際に保持している間は予約を維持する。通常 HTTP は WS の初回と継続カーソルから worker を分け、継続の同時受付を 4 件とした。 | `ws_input_is_charged_per_client_before_decoding_on_either_socket` は同一 IP の別ソケットで共通のバイト枠を消費し、不正 JSON が復号される前の Policy Close を確認。`retained_subscription_bytes_are_bounded_and_leave_http_search_available` は複数 IP の有効な購読で全体枠を消費し、別 IP の検索成功と全予約の返却を確認。`replacing_a_subscription_holds_its_initial_slot_until_the_worker_exits` は WS の初回 worker がすべて使用中でも HTTP 200 を確認。 |
| 高費用の購読とライブ障害の分離 | 1 区間は最大 256 文書。RAM の共通準備と最大 32 購読ずつの照合を分け、区間中の購読ごとに 80 ms・2,048 候補・raw 照合量 8 MiB を上限にした。タグ候補の個数を保守的に raw 照合量へ反映する。上限超過した購読を個別に閉じ、成功購読だけ reader の lease 内で enqueue と位置を確定する。 | `expensive_live_subscription_does_not_close_or_advance_another_clients_subscription` は同位置で重いタグ条件だけが閉じ、別 IP の軽い購読が同じ公開の 12 件と次の公開のマーカーを受け取ることを確認。 |
| Content-Type の曖昧さ | Content-Type は単一。charset は高々 1 個で、UTF-8 と整合した引用符を受け付ける。 | `search_rejects_ambiguous_content_types_and_accepts_one_charset` は複数ヘッダー、comma 連結、charset 重複、不均衡な引用符の 415 と単一の引用付き指定の 200 を確認。 |
| 照合共有キーの span | span を持たない意味表現、正規化した wire 条件、固定した NIP-05 の結果から 32-byte digest を作る。保持する filter から初回専用の search と limit を除き、タグの並び・重複を正規化する。 | `live_keys_share_equivalent_filters_and_ignore_spans` は括弧・空白・span・タグ順・重複の差を共有し、別の kind の条件を区別することを確認。 |

購読のバイト計上は入力の大きさと型付き構造の保守的な見積りに基づく。R4 の reader と lease、R5 の初回 worker の寿命と既存の送出確認は引き継いだ。公開構成、拒否リストの運用、XFF と NIP-05 の配備境界は S3R で扱う。

### ゲート修正後の検証

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `RUST_TEST_THREADS=1 just check` | 0、0、0 | fmt、Clippy、workspace 試験、依存制限、cargo-deny。serve の 40 試験を含む。 |
| `just check-data` | 0 | 実コーパスの署名・ID、標準欄、実 ingest の照合。 |
| `just check-strfry` | 0 | canonical ID の保存と読み戻し。 |
| `just e2e` | 0、0 | 直列の再検証は各 78 件。674.83 秒と 684.25 秒。 |
| 隔離 Traefik と WS アイドル対照 | 0、0 | 64 本の WS 接続を保持した状態で制限対象 IP の 429、新規 IP の 200 を確認。無通信の実 WS は 300.00 秒で Close 1001。 |

全 e2e は `CARGO_PROFILE_TEST_OPT_LEVEL=3 CARGO_PROFILE_TEST_DEBUG=0 ARGUS_E2E_TEST_THREADS=1 ARGUS_S3_FANOUT=1` で実行し、serve には release バイナリを使用した。初回は既存の大量 NEG が `reconcile_finished` 待ちでタイムアウトした（終了 101、77 件成功）。他の検証と分けて直列で再実行し、同じ試験条件で 2 回通過した。成功した 2 回で 1,000 購読の採用→enqueue は最大 69.63 / 65.47 ms、C23 の送信→WS p95 は 0.683 / 1.055 秒だった。

ローカルの証跡は ローカルの一時ディレクトリ に保存した。試験用スナップショット、設定の一時コピーと起動したコンテナは削除済み。

## S2c 関門版 main の取り込み

S3 の 当時の版 に main の 当時の版 をマージした（マージコミット 当時の版）。衝突は `tests/e2e/s2b.rs` のモジュール宣言 1 件で、S2c の `mod s2c;` と S3 の `mod search;` を両方残した。`Cargo.lock` は自動マージされた。S2c の ingest・Artemis・Panoptes および e2e の回帰試験は main と、S3 の serve・query および検索 e2e はマージ前の S3 と差分がないことを確認した。

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `just check` | 0、0 | fmt、Clippy、workspace 試験、依存制限、cargo-deny。 |
| `just check-data` | 0 | 実コーパスの署名・ID、標準欄と実 ingest を確認。 |
| `just check-strfry` | 0 | canonical ID の保存と読み戻し。 |
| `just e2e` | 0、0 | 初回・2 回目とも 96 件成功、失敗・ignore 0 件。試験実行は 814.12 秒と 804.58 秒。 |

`large_neg_default_limit_recovers_on_boot_reconnect_and_backfill` は初回から通過し、2 回とも起動・再接続・backfill 後の集合検査を完了した。各段階の公開待ちは初回 12.96 / 15.67 / 4.43 秒、2 回目 13.39 / 16.08 / 4.42 秒だった。

検証はコマンドごとに直列化した。`just check` は `RUST_TEST_THREADS=1`、e2e は `ARGUS_E2E_TEST_THREADS=1 CARGO_PROFILE_TEST_OPT_LEVEL=3 CARGO_PROFILE_TEST_DEBUG=0` で、release serve と `ARGUS_S3_FANOUT=1` を使用した。両回とも試験コンテナと一時ディレクトリの残存は 0 件。コマンドの終了コードとログは ローカルの一時ディレクトリ に保存した。
