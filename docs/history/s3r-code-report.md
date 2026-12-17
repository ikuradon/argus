# S3R コード実装とローカル検証

対象リビジョンは 当時の版。S3 ゲートで残った初回 HTTP の送出余力、ライブの障害分離、C10 の計測起点を扱う。
第 1 段 当時の版 に対する 事前レビューを受け、当時の版 で先に試験と設計を更新した。
資源の配分、再試行の終了条件、計測対象の版の集合は [設計書](s3r-code-design.md) に記載した。

## 変更

- 初回 HTTP と継続カーソルの応答バイト枠を 32 MiB ずつに分離した。初回 prepare、handoff 前の再構築、通常の送出、切断でクラスの予約を同じ所有関係で扱う。1 ページ 16 MiB、全応答 8 件、継続 4 件。Prometheus にはクラス別の使用量と既存の合計を出す。
- ライブは job 番号付きの単一枠を使う。締切後も実 worker が終了するまで枠と入力の予約を維持し、古い watchdog の通知は別の job に適用しない。回復後は巡回内で通常の仕事と繰り延べのない仕事を優先する。MAX_TOTAL の件数と個別照合の中断数は確定位置・購読版にひも付け、採用世代の更新と同じ batch の reopen でリセットしない。
- 採用時点の登録版を固定し、対象の最後の enqueue または一致なしの位置確定までを測る。対象の途中終了・別世代への遷移は未完に計上する。同じ batch の reopen は元の採用時刻と対象を引き継ぐ。完了キー、状態、成功・未完件数、当該時間と採用時の HTTP 処理中件数を 1 回の scrape で同じ更新の組として返す。
- 混合ランナーと fan-out e2e は、対象 batch・seq の当該標本を使う。200 ms ちょうどは合格、201 ms は失格。HTTP 専用の開始カウンターを使い、採用時に実際に HTTP 検索処理が進行していたかを試行ごとに記録する。

## 修正前の対照と修正後の入口

| 試験 | 当時の版 の製品コードで観測した失敗 |
| --- | --- |
| `s3r_cursor_output_saturation_spares_first_http_page` | 実カーソル応答が予約を保持した状態で、初回検索が `503 busy`。 |
| `s3r_http_rebuild_and_disconnect_release_the_page_class` | 再構築と再試行はできたが、クラス別の枠がなく会計の検査が失敗。 |
| `s3r_live_worker_stall_defers_unstarted_subscriptions` | grace を通知してから解放すると重い版は閉じたが、固有の費用超過の内部結果が空。15.5 秒固定で保持した前段では軽い版にも `CLOSED`。 |
| `s3r_live_recovery_crosses_positions_and_preserves_versions` | CLOSE と置換、lease 交替を挟むと、軽い購読の最初のフレームが `CLOSED`。 |
| `s3r_c10_rejects_delay_before_matching` | 6 秒の待機が 58.752 ms。実 scrape を使ったランナーは模擬 1,000 配送、閾値超過 0 件、終了 0。 |
| `s3r_c10_publications_freeze_versions_and_distinguish_missing_samples` | batch・seq・状態・通算数の系列が無く、対象なしと未完・完了を区別できない。 |
| `s3r_c10_reopen_preserves_the_adoption_and_sample` | 同じ batch の reopen で採用時刻が更新される。 |
| Node の 7 対照 | 先行標本がある 200/201 ms の時刻に合計差の丸めが出た。誤 batch・誤 seq・未完・欠測は終了 0。多重標本の終了 1 は旧ランナーでも観測した。 |

修正前の Rust 回帰は終了 101、既存の Rust 対照は 40 件通過で終了 0。
修正後の明示の入口は `just check-s3r`。Node.js 24 を確認した後、Rust の 7 件と Node の 7 対照を行う。
通常の `just check` にも Node を要しない Rust の 6 件を含む。
本物の HTTP/WS と運用の `/metrics` を経由して値を採取する 6 秒対照では、ランナー側のクライアント群と負荷子プロセスだけを模擬する。

## ローカル検証

Rust 1.100.0、Node.js 24.22.3、SHA-256 を固定した UniDic を使用した。
通常の検証は `RUST_TEST_THREADS=1`。e2e は `ARGUS_E2E_TEST_THREADS=1 CARGO_PROFILE_TEST_OPT_LEVEL=3 CARGO_PROFILE_TEST_DEBUG=0 ARGUS_S3_FANOUT=1` とし、serve は release バイナリを指定した。

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `just check-s3r` | 0 | 最終リビジョンで Rust 7 件・Node 7 件通過。6 秒対照は採用→enqueue を 6 秒以上と計測し、ランナーが 200 ms 超過で失格にした。 |
| `just check` 3 回 | 0 / 0 / 0 | fmt、全ターゲットの Clippy、workspace 試験、依存制限、cargo-deny。serve は各回 46 件通過。 |
| `just check-data` | 0 | 実コーパスの署名・ID、標準欄、取り込みを検証。入力 200,000、索引 199,988、期限切れ 10、サイズ除外 2、200 コミット。 |
| `just check-strfry` | 0 | `strfry_tao_canonical_id_round_trip` が通過。 |
| `just e2e` 2 回 | 0 / 0 | 各 96 件通過、fail・ignore 0 件。実行時間 815.36 秒 / 806.23 秒。 |

両回の `s3_thousand_registered_subscriptions_receive_the_entire_burst` は、同一・別条件 1,000 購読に 10 件と 100 件を配送する 4 ケースを通過した。
採用から enqueue までの最大は 62.75 / 63.07 ms。C23 の送信から WS 受信までの p95 は 0.838 / 1.202 秒。
大量 NEG の起動・再接続・backfill 対照も両回通過した。

## 200 万件の混合負荷

ローカルの固定 20 万件の入力をマニフェストで照合し、可視イベントを複製・再署名して 200 万件にした。
release serve を読み取り専用の Docker コンテナで 4 CPU に制限し、HTTP 16 接続と 480 WS 接続・登録済みの 1,000 購読を使った。
`tools/run-s3-local-load` の mixed モードで、HTTP のウォーム標本は各回 1,600 件。CURRENT を 20 回切り替え、batch と max seq を照合した。
下表の p95 は昇順の標本の `ceil(0.95 × n)` 番目。HTTP が重なった標本は採用時の `http_searches_at_adoption > 0` で抽出した。

| 試行 | 採用→enqueue p95 / 最大（全 20、ms） | 同 p95 / 最大（HTTP 処理中の 8、ms） | HTTP p50 / p95 / p99（ms） | 終了 |
| --- | ---: | ---: | ---: | ---: |
| 1 | 51.94 / 64.63 | 49.84 / 49.84 | 63.49 / 194.35 / 262.46 | 0 |
| 2 | 53.59 / 65.80 | 48.20 / 48.20 | 63.70 / 182.24 / 259.68 | 0 |
| 3 | 56.66 / 73.02 | 47.35 / 47.35 | 63.90 / 195.36 / 266.78 | 0 |

各回 HTTP 1,600/1,600 成功、計 191,000 配送。各回の重複 8 公開は 15〜16 件の HTTP 検索処理中に採用され、計 80,000 配送だった。
配送エラー、重複、欠測、200 ms 超過は各回 0。最終 scrape は batch 21・seq 2,000,191・完了 20・未完 0 で、最後の標本をランナーの JSON と突き合わせた。
各回の最大は batch 10。HTTP 負荷前後の CPU PSI some avg10 は 0.00→3.24、0.66→4.78、0.79→4.94。
release バイナリの SHA-256 は `927cb70f8a171a6f0778322ea40a141ac7d8f0d38c6f1eda29425b4f511a5a96`。
コマンド終了と試験コンテナの残存 0 件を確認し、200 万件の索引、試行の一時ファイル、作業ツリーのビルド出力を削除した。

## 配備側で確認する範囲

ライブの blocking 処理が永久に戻らなければ、単一枠の配送は保留される。停止は `argus_serve_work{resource="live_worker_stalled"}` と `worker_stuck` ログで観測する。HTTP の検索・送出枠と購読の解除は独立して進められる。
今回の負荷計測は固定コーパスを複製したローカル索引の結果。D8 (a) の全件と本番ホストの測定、および公開の判定は S3R の配備・QA の関門に残る。

## ゲートの差し戻し 1 回目の対応

対応の実装リビジョンは 当時の版。先行試験のコミットは 当時の版、e2e の試験時刻と観測の修正は 当時の版 と 当時の版。
独立の確認では初回 HTTP の出力枠、ライブ worker 停止後の回復、C10 の採用起点を独立に確認した。独立の 200 万件混合試行では最大 76.82 / 76.04 / 79.41 ms、各回欠測 0。

worker は実行の締切と reader の lease を別に保持し、両方を迎えた場合も先に到来した理由を返す。同時なら lease 失効として扱う。
個別照合を締切前に開始し、worker の締切が先に到来したときは、同じ版・同じ未確定位置の中断回数と文書費用を加算する。旧 reader が有効なまま最新世代が切り替わっても、2 回の中断で当該版を閉じる。
共有準備も実行の締切に達した分を同じ位置で計上する。lease が先に切れた場合や未着手の場合は位置を保持して繰り延べる。
C10 の採用対象は、まだ登録表に残っていても既に非アクティブな版を除く。

| 回帰試験 | 修正前の観測と修正後の期待 |
| --- | --- |
| `s3r_live_worker_deadlines_count_across_adoptions` | 旧 lease が有効のまま個別照合を 2 回中断し、その都度新しい世代を採用。修正前は重い版にも `EVENT` が返った。修正後はその版だけが `CLOSED` になり、軽い版に各世代のイベントが順に一度ずつ届く。 |
| `s3r_live_lease_expiration_does_not_spend_an_individual_attempt` | 最初の中断だけ旧 lease を先に失効させる対照。両版が元の位置から配信を再開する。 |
| `s3r_c10_excludes_versions_closed_before_adoption` | CLOSE 後の登録表からの削除を遅らせて次世代を採用。旧採用規則では新世代も未完（状態 3）。修正後は残った版で新世代が完了（状態 2）。 |

## D29 月次の全履歴照合の夜間窓

既定は UTC 17:00–20:00（翌日 JST 02:00–05:00）。トップレベル TOML の `monthly_night_utc = [17, 20]` を配備成果物と揃えた。
環境変数 `ARGUS_MONTHLY_NIGHT_UTC=17,20` が TOML に優先する。`[17,20]` の表記でも指定できる。
同一 UTC 日の開始を含み終了を含まない窓で、`0 ≤ 開始 < 終了 ≤ 24` の整数時を受け付ける。
初回 kind 5 bootstrap の起動と停止は配備の夜間ガードで管理する。起動時の削除履歴とライブの引き継ぎは従来の手順で動く。

- 月次と月次承認の再照合は、その回の窓の終端をスケジュール時に固定する。COUNT・NEG・ID の取得／確認に適用し、個別試行では S2c の残り予算との早い方まで実行する。終端後は新しい検索や消去の判定に進まず、確定済みの prefix を反映して checkpoint を保存する。
- `monthly_night_cutoff_stops_active_io_and_resumes_the_checkpoint_next_night` は、月次の kind 1 の NEG を保留したまま時計を終端に進める。修正前は 4 秒以内に処理が終わらず、修正後は kind 5 の完了を保ったまま残りを保存する。プロセス再起動後、TOML で指定した翌夜の開始から残りだけを取得する。
- `monthly_night_accepts_deploy_toml_and_validates_the_environment` は、修正前に配備形式の TOML を拒否した。修正後は既定、TOML、環境変数の優先順と範囲外の拒否を確認する。

### 差し戻し対応後の検証

Rust 1.100.0、Node.js 24.22.3、SHA-256 固定のローカル UniDic を使用した。
通常検証は `RUST_TEST_THREADS=1`、e2e は `ARGUS_E2E_TEST_THREADS=1 CARGO_PROFILE_TEST_OPT_LEVEL=3 CARGO_PROFILE_TEST_DEBUG=0 ARGUS_S3_FANOUT=1` と release serve を使用。

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `just check` 3 回 | 0 / 0 / 0 | fmt、Clippy、workspace 試験、依存制限、cargo-deny。serve は各回 49 件通過。 |
| `just check-s3r` | 0 | Rust 10 件・Node 7 件通過。 |
| `just check-data` | 0 | 実コーパスの署名・ID、標準欄、backfill と ingest を確認。入力 200,000、索引 199,988。 |
| `just check-strfry` | 0 | strfry の canonical ID を往復で確認。 |
| release の `ingest --once` | 0 / 0 / 1 | 配備形式の TOML と環境変数での上書きが起動し、逆順の環境変数は起動時に拒否。 |
| 試験修正後の `just e2e` 2 回 | 0 / 0 | 各 97 件通過、fail・ignore 0 件。試験時間 804.76 秒 / 807.28 秒。 |

最初の e2e では旧既定の UTC 02:00 を待つ試験と、月次再試行の観測順に依存した 2 試験が失敗した（94 件通過、終了 101）。
`monthly_due_survives_restart_and_does_not_block_reconnect` は既定の UTC 17:00 を起点に期日の復元、UTC 20:00 での再接続を検証するよう更新した。
`incomplete_monthly_retries_allow_daily_and_hourly_across_three_nights` は当夜の締切を持つ run に絞り、前夜の打ち切りのログと区別する。
`monthly_scan_time_budget_yields_to_unvisited_windows_without_removal` は第 1 試行の前から wire を記録し、第 2 試行の最初の窓が未着手だった kind 1 であることを直接検査する。
修正後の月次関連 10 件の単独実行と、最終の試験コードに対する fmt・Clippy は終了 0。

最終 2 回とも D29 の窓の打ち切りと翌夜の継続、大量 NEG の起動・再接続・backfill、C23 のライブ配送が通過した。
1,000 購読の採用→enqueue の最大は 70.65 / 60.94 ms、C23 の送信→WS 受信 p95 は 0.857 / 1.169 秒だった。
試験コンテナの残存 0 件を確認し、一時診断・ログ・ビルド出力を削除した。

## 3 回目の修正

再ゲートで指摘された D29 の夜間終端と、750 ms の試験の wire 観測を修正した。比較元は 当時の版。

- 月次と承認再照合の名前解決を、同時最大 4 件の処理に移した。呼び出し元は問い合わせの制限時間、実時間予算、夜間終端を確認して待機を打ち切る。OS の名前解決自体が遅延し続ける場合も、実際の終了まで枠を保持する。IP リテラルは直接扱い、短期照合と再接続回復は従来の接続経路を使う。
- 照合中の snapshot・resolve・書き手への送信と応答待ちには、月次の締切を適用する。打ち切った読み取りの応答は破棄できる。受理済みの書き込みは順序どおり処理し、確認済み候補の承認 manifest と最終 flush は照合の排他を返した後に処理する。checkpoint は最終 flush の耐久世代を受け取ってから置換する。
- 巡回の打ち切り前に着手した窓と、着手を待っていた窓を区別する。どちらの期限でも、未着手の列は順序を保って先に回し、実際に試行した未完の窓を後ろに戻す。通常の月次と承認再照合に共通で、固定した対象範囲と承認再照合時の月次期日を維持する。
- wire の `source_wire_request` に照合 run を付けた。750 ms 試験は再試行の最初の COUNT を wire ID で対応づけ、その前後の不在確認がなく、後続の ID 取得があることを検査する。

### 回帰試験

当時の版 の作業用コピーに、試験、同期の名前解決箇所の保留フック、照合 run のログ項目だけを追加して対照を実行した。終了コード 101（2 件通過、4 件失敗）。修正後の同じ 6 件は終了コード 0（29.94 秒）。

| 試験 | 修正前 | 修正後に確認した結果 |
| --- | --- | --- |
| `monthly_dns_at_cutoff_releases_short_reconciliation_and_recovery` | 接続前の名前解決を保留すると終端から 4 秒以内に月次が終わらない。 | 名前解決を保留したまま終端で checkpoint を保存し、毎時照合と再接続回復が完了。翌夜は保存した対象範囲の未着手窓から開始。 |
| `monthly_snapshot_wait_ends_at_cutoff_before_checkpoint_becomes_durable` | 書き手を保留すると snapshot 待ちが終端から 4 秒以内に終わらない。 | 書き手を保留したまま窓を打ち切り、書き手が再開するまで checkpoint は据え置く。その窓で NEG を開始しない。 |
| `monthly_night_cutoff_stops_active_io_and_resumes_the_checkpoint_next_night` | 翌夜の順は 1 → 42 → 1111。 | kind 5 の完了を保持し、42 → 1111 → 1 の順に再開。 |
| `monthly_night_cutoff_before_attempt_preserves_unvisited_order` | 通過。 | 窓の間隔を待っている間に終端を迎えると、未着手の順 1 → 42 → 1111 を保持。 |
| `monthly_approval_cutoff_resumes_unvisited_windows_before_attempted_window` | 承認再照合の翌夜の順は 1 → 42 → 1111。 | 月次期日を保ったまま 42 → 1111 → 1 の順に再開し、再照合済みの承認待ち窓を退役。 |
| `monthly_scan_time_budget_yields_to_unvisited_windows_without_removal` | 通過。 | 再試行の最初の COUNT は kind 1。その前後で打ち切られた kind 5 の ID を不在確認せず、kind 1 の不足 ID を取得。 |

### 全体検証

通常検証は Rust 1.100.0、Node.js 24.22.3、固定 UniDic、オフライン Cargo、試験スレッド 1 で実行した。e2e はローカル Docker の strfry、最適化済み試験バイナリ、release serve、`ARGUS_S3_FANOUT=1` を使用した。

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `just check` 3 回 | 0 / 0 / 0 | fmt、Clippy、workspace 試験、依存制限、cargo-deny が通過。 |
| `just check-s3r` | 0 | Rust 10 件、Node 7 件が通過。 |
| `just check-data` | 0 | 実コーパスの署名・ID、標準欄、backfill と ingest。入力 200,000 件、索引 199,988 件。 |
| `just check-strfry` | 0 | strfry の canonical ID の往復が通過。 |
| `just e2e` 2 回 | 0 / 0 | 各 101 件通過、fail・ignore 0 件。試験時間 826.35 秒 / 829.15 秒。 |

1,000 購読の C10 採用→enqueue の最大は 58.82 / 62.45 ms。C23 の送信→WebSocket 受信の p95 は 1.009 / 1.215 秒だった。
ローカルの試験コンテナの残存 0 件を確認し、作業用コピー、一時診断・ログ・ビルド出力を削除した。
