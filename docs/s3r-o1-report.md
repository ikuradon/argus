# S3R O1 の修正と検証

対象は D32 と QA の観察 O1。比較元は 当時の版、再現試験の先行コミットは 当時の版。

## 原因と修正前の記録

65,000 個の半角引用符を本文に含む約 130 KB のイベント 200 件を、実 WebSocket の 4 購読を受理した後に一つの世代として選択した。集約前の小さな初期世代から、採用後の照合と配送までを試験した。

当時の版 に試験と観測用の一時ログを追加し、`CARGO_PROFILE_TEST_OPT_LEVEL=3 cargo test --locked -p argus-serve s3r_o1_large_escaped -- --nocapture` を実行した。終了コード 101、試験時間 21.81 秒。
192 件を準備した時点で、入力は 25,027,478 バイトだった。個別照合に入る前の共有準備が、batch 2・位置 1・終点 201 で 3 回とも worker の 5 秒の期限に達した。旧実装は同じ共有準備を再実行し、中断回数を各購読に加算していた。3 回目で軽い購読も `CLOSED "error: live catch-up unavailable"` を受け、登録数は 0、C10 は状態 3 になった。

## 変更

- RAM 索引を準備する区間を、既存の最大 256 文書と保存 JSON 2 MiB の早い方で区切る。次の文書で収まらない場合は、処理済みの位置を境に次の区間へ引き継ぐ。
- 共有準備が worker の期限または処理予算を使い切った場合、購読の位置と個別の費用を維持して繰り延べる。残りを処理する間はバイト上限を 2 MiB → 512 KiB → 128 KiB と縮める。さらに縮める場合や 1 文書が上限を超える場合は、採用した索引を再利用して対象 `DocAddress` の 1 件を照合する。追いついた後は初期上限に戻す。
- 1 文書を既存索引で照合する経路も、従来の候補判定、タグや引用の実データ判定、購読ごとの費用を使う。有効期限で対象を絞り、同じ世代と有効な lease を確認してから enqueue と購読の位置を進める。実 worker が終了するまで枠を保持し、購読自身の費用超過を個別に計上する。
- C10 は採用時に確定した購読群の enqueue が完了するまでを測る。分割や再試行を通じて、採用時刻と対象世代の終点を維持する。

## 回帰試験

| 試験 | 修正後に確認した結果 |
| --- | --- |
| `s3r_o1_large_escaped_publication_delivers_light_subscriptions_in_order` | 軽い 3 購読に 5 件ずつを順に一度ずつ配送。対象がない購読も含む 4 購読が、続く世代のイベントを受信した。C10 は状態 2、完了標本 1、欠測の増分 0。対象単独実行では 5,645.590 ms を記録し、200 ms を超えたバーストを完了標本として観測した。 |
| `s3r_o1_repeated_preparation_deadlines_preserve_positions_and_publication_time` | 共有準備を 3 回停止して worker の期限を超過させる間、2 購読とも維持して C10 は未完了のまま待機した。再開後に元の位置から配送し、引用・タグ・有効期限を照合した。C10 の完成標本に 3 回分の待ち時間が含まれた。 |

最適化済みの試験バイナリで上記 2 件を実行し、終了コード 0、48.55 秒だった。

## 全体検証

Rust 1.100.0、Node.js 24.22.3、固定 UniDic、オフライン Cargo、試験スレッド 1 を使った。e2e はローカル Docker の strfry、最適化済み試験バイナリ、release serve、`ARGUS_S3_FANOUT=1` を使った。

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `just check` 3 回 | 0 / 0 / 0 | fmt、Clippy、workspace 試験、依存制限、cargo-deny。serve は各回 51 件通過。 |
| `just check-s3r` | 0 | Rust 12 件、Node 7 件通過。採用後 6 秒遅らせた対照で、採用からの計測とランナーの 200 ms 超過判定を確認。 |
| `just check-data` | 0 | 実コーパスの署名・ID、標準欄、backfill と ingest が通過。入力 200,000 件、索引 199,988 件。 |
| `just check-strfry` | 0 | strfry の canonical ID の往復が通過。 |
| `just e2e` 2 回 | 0 / 0 | 各 101 件通過、fail・ignore 0 件。試験時間 873.80 秒 / 849.45 秒。 |

e2e の 1,000 購読・各 4 標本で、C10 の採用→enqueue の最大は 65.72 / 58.79 ms。C23 の送信→WebSocket 受信の p95 は 1.210 / 1.012 秒だった。
各 e2e の試験コンテナは残存 0 件。一時ログとビルド出力を削除した。

## ゲートの差し戻し 1 回目の対応

再判定の比較元は 当時の版。先行試験のコミットは 当時の版。製品の判断を変える前に、停止フックを文書の読み取り直前に移して、2 件の試験を実行した。終了コード 101、2 件失敗、27.31 秒。

| 試験 | 修正前に観測した結果 | 修正後に確認した結果 |
| --- | --- | --- |
| `s3r_o1_single_document_deadlines_skip_only_the_blocked_live_admission` | 5 回の期限切れ後も位置が止まり、停止を解くと先に `signal blocked` が届いた。 | 単一文書で 2 回期限切れになると、その入場を当該位置のライブ配送から除外する。既存の 2 購読には後続と次世代のマーカーが順に届く。除外した文書は同じ世代の HTTP 検索で取得できる。C10 は状態 3、完了標本 0、欠測 1。 |
| `s3r_o1_shared_read_error_retries_and_waits_for_a_repaired_publication` | 保存 JSON が欠けた文書の最初の読み取りで、軽い購読に `CLOSED "error: live catch-up unavailable"` が返った。 | 一度再試行し、再度失敗すると購読を維持してライブの reader を待機させる。同じ batch を lease 失効後に開き直しても待機が続く。修復済みの次世代で、元の位置から修復文書と後続文書を両方の購読に順に配送する。 |

- 分割状態と失敗回数は、採用した世代と未確定位置に紐づける。別の位置では初期の分割上限を使う。lease の失効や worker の未着手は共有失敗の回数に加えない。
- 1 文書での期限切れは最大 2 回。その世代で最初の生存 origin が確定している場合、その位置にいる購読を当該 origin まで進める。欠落した対象購読がある公開を C10 の完了標本にせず、`argus_serve_live_prepare_skipped_total` と `live_prepare_skipped` ログに記録する。購読の候補数や個別の費用への加算は行わない。
- origin を確定できないまま上限に達した場合や共有の読み取りが 2 回失敗した場合は、購読位置を維持して次の採用を待つ。待機は `argus_serve_live_reader_parked` と `live_reader_parked` ログで確認できる。先に成功した購読の位置は保持し、reader は次の公開で再開する。

修正後に最適化済みの試験バイナリで O1 の 4 対照を実行し、終了コード 0、75.00 秒。26 MB の対照は 4,657.900 ms の C10 完了標本を記録した。

### 差し戻し対応後の検証

直前の検証と同じ Rust、Node.js、固定 UniDic、Cargo の設定を使用した。

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `just check` 3 回 | 0 / 0 / 0 | fmt、Clippy、workspace 試験、依存制限、cargo-deny が通過。serve は各回 53 件通過。 |
| `just check-s3r` | 0 | Rust 14 件、Node 7 件通過。採用後の 6 秒遅延を含む標本とランナーの 200 ms 超過判定を確認。 |
| `just check-data` | 0 | 実コーパスの署名・ID、標準欄、backfill と ingest が通過。入力 200,000 件、索引 199,988 件。 |
| `just check-strfry` | 0 | strfry の canonical ID の往復が通過。 |
| `just e2e` 2 回 | 0 / 0 | 各 101 件通過、fail・ignore 0 件。試験時間 827.34 秒 / 829.60 秒。 |

ローカル Docker の strfry、最適化済み試験バイナリ、release serve、試験スレッド 1、`ARGUS_S3_FANOUT=1` で e2e を実行した。1,000 購読の C10 最大は 62.16 / 68.13 ms。C23 の送信→WebSocket 受信 p95 は 0.705 / 0.821 秒だった。
各 e2e の試験コンテナは残存 0 件。一時ログとビルド出力を削除した。

## 3 回目の修正

2 回目の再判定の比較元は 当時の版。先行試験のコミットは 当時の版。修正前の製品動作に設定項目と試験用の停止位置を追加し、最適化済みの serve 試験を実行した。終了コード 101、3 件失敗、58.47 秒。

| 試験 | 修正前の観測 | 修正後の検査 |
| --- | --- | --- |
| `s3r_o1_single_document_deadlines_preserve_order_until_repair` | 最小単位の期限切れ 2 回の後、修復の前に後続の `signal later` が届いた。 | 元の位置で待機し、修復世代で元の文書、後続、次のマーカーが順に届く。同じ世代の HTTP 検索で元の文書を取得できる。 |
| `s3r_o1_unidentified_deadline_is_not_a_second_failure_of_the_identified_event` | 最小単位の 1 回目を origin 選出前、2 回目を選出後に止めると、後続だけが先に届いた。 | origin 未確定の期限切れは投稿の費用に加えず、公開を変更せずに元の文書から順に配送する。C10 は完了する。 |
| `s3r_o1_park_deadline_survives_activity_reopen_and_adoption` | reader の開き直しと次世代の再試行後も、最初の待機からの期限で `CLOSED` が来なかった。 | 4 秒の待機上限を使い、WS 操作、同じ batch の再 open、次の採用での再待機をまたいで最初の期限を保つ。影響した 2 購読に指定理由の `CLOSED` が届き、購読枠とメモリが返る。別の位置の購読には先に後続のイベントが届く。 |
| `live-alerts.test.yaml` | promtool 終了 1。HTTP reader が有効なまま、両ルールの陽性対照が内部・公開ともに発報しなかった。 | 期限終了の増加と待機 300 秒で内部・公開ともに発報する。増加なし・299 秒の対照と reader unavailable の陰性対照が通る。 |

- 最小区間での失敗を投稿に計上する際は、稼働中の worker が期限前に確定した origin とイベント ID を照合する。同じ世代・位置・投稿の 2 回の期限切れで待機に移る。投稿未確定の上限と読み取り失敗後の再試行も、元の位置を保持して待機する。
- 待機は位置単位で扱い、購読版ごとの開始時刻を `[serve].live_park_max` の期限に使う。既定は 600 秒。購読の期限は照合 worker と別に監視し、位置が進む前に達した版は `error: live delivery interrupted; please re-subscribe` で終了する。別の位置は処理を続ける。
- スキップ経路と `argus_serve_live_prepare_skipped_total` を廃止した。待機期限で閉じた購読数と最長待機の経過秒を公開し、待機と期限終了のログには batch、位置、購読数を記録する。

最適化済みの O1 対照 6 件は終了コード 0、108.65 秒。26 MB の採用→enqueue は 5,125.068 ms。promtool のルール検査と対照は終了コード 0（ローカル Docker、ネットワーク無効）。

### 3 回目の修正後の検証

Rust 1.100.0、Node.js 24.22.3、固定 UniDic、オフライン Cargo、最適化済み Cargo 試験バイナリ、試験スレッド 1 で実行した。一時ファイルは `/var/tmp` に配置した。

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `just check` 3 回 | 0 / 0 / 0 | fmt、Clippy、workspace 試験、依存条件、cargo-deny。serve は各回 55 件通過。 |
| `just check-s3r` | 0 | Rust 16 件、Node 7 件。6 秒遅延を含む採用起点の標本とランナーの 200 ms 超過判定が通過。 |
| `promtool check rules` および `promtool test rules live-alerts.test.yaml` | 0 / 0 | 内部 11 規則、公開 4 規則。両ファイルの陽性・陰性対照が通過。 |
| `just check-data` | 0 | 実コーパスの署名・ID、標準欄、backfill と ingest。入力 200,000 件、索引 199,988 件。 |
| `just check-strfry` | 0 | strfry の canonical ID の往復が通過。 |
| `just e2e` 2 回 | 0 / 0 | 各 101 件通過、fail・ignore 0 件。試験時間 974.73 秒 / 872.10 秒。 |

e2e はローカル Docker の strfry、release serve、`ARGUS_S3_FANOUT=1` を使用した。1,000 購読の C10 最大は 79.13 / 67.27 ms。C23 の送信→WebSocket 受信 p95 は 0.827 / 1.234 秒だった。
試験コンテナの残存 0 件を確認し、一時ログとビルド出力を削除した。
