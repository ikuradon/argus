# Argus S2c 実装・検証報告

対象は計画 §10.6 の ingest の可用性 3 件。S2b の安全条件は [設計書](s2c-design.md) に記載した。

| 段階 | コミット |
| --- | --- |
| 実行時コードの基点 | 当時の版 |
| 初回の再現試験と設計 | 当時の版 |
| 事前レビュー後の試験と設計 | 当時の版 |
| 実装と最終試験 | 当時の版 |

## 修正と再現

| 項目 | 実装前の観測 | 変更と検査 |
| --- | --- | --- |
| 起動引き継ぎ | 容量 4 に対する通常 EVENT の連続入力で、健全な通常購読が切れた。別ソースの EOSE を待つ場合も、通常入力だけでバッファが満ちた。 | 通常 EOSE と受理済み kind 5 のコミット応答で準備状態を更新する。入力が連続しても同じ接続で通常と spool が進む。40 日前のライブ ID は後続の 30 日照合では取得できない。 |
| 起動・月次の全履歴 | 起動の 2 回目も `until=18446744073709551615` を分割した。月次も 2 回目の `since=0` から同じ予算を使い、後半を取得できなかった。 | 起動は同一購読の未完了窓を再開する。月次は元の両端、未完了窓と期日を耐久化する。実時間予算を使った窓を未着手窓の後ろに回す。 |
| 未確認の余剰 kind 5 | 上流だけの原本を取得した後も、ローカルだけの原本の `ids_unconfirmed` が起動を止めた。 | 肯定側をコミットした起動の kind 5 に限り、未確認の余剰原本を保持して進む。NEG-ERR と肯定側欠落では引き続き閉じる。 |
| 月次の復元と承認 | 同じ索引のメタ復元でもチェックポイントが残った。期日を進めた直後の再起動で承認待ち窓を失った。未知の版は数値として読まれ、起動が失敗した。 | メタ置換前に月次を失効させ、次の夜間に全範囲を確認する。承認待ち窓は完了済みの月次から独立して保存し、新しい基準で照会する。旧整数は読み、未知版と破損したデータは次の夜間に再確認する。 |

当時の版 の試験を基点の実行時コードで実行した。14 件中 11 件が再現の
アサーションで失敗し、購読失効と混合集合の NEG／取得欠落の安全対照 3 件は成功した。
修正前の実行ログ

## 実バイナリの試験

| 試験名 | 検査したこと |
| --- | --- |
| `handoff_publishes_while_ordinary_events_fill_the_startup_buffer` | 同じ購読で 40 日前の全投稿をコミットし、通常入力中に spool を解放 |
| `startup_staging_survives_subscription_loss_and_sigkill` | 2 ソース待ち、優先入力のコミット、失効、SIGKILL、`--once` を挟んだ古い入力の順序と退避カーソル、全公開世代の墓標 |
| `startup_staging_limit_fails_closed_with_durable_prefix` | 小さい退避上限で停止し、再起動で耐久化済みの投稿を取得 |
| `bootstrap_retries_the_unfinished_split_in_the_same_subscription` | 起動が完了済みの親窓を再走査せず、不足原本と spool を処理 |
| `bootstrap_subscription_loss_discards_completed_child_coverage` | 接続の失効中に以前完了した子窓へ追加した削除要求を、全履歴の再確認で取得 |
| `monthly_resumes_the_unfinished_split_and_advances_due_after_completion` | 固定の `until` と子窓、完了した先頭窓の非再走査、全体完了後の期日 |
| `monthly_resumes_the_unfinished_split_after_restart` | 最初の試行終了直後に停止しても、同じ月次の後半を再開 |
| `monthly_scan_time_budget_yields_to_unvisited_windows_without_removal` | 750 ms の実時間予算で停止した窓の後ろのデータが先に進み、未確認の原本を保持 |
| `replacing_metadata_invalidates_monthly_checkpoint_with_same_index_identity` | 同じ ID・索引世代に古いメタを復元し、以前の月次状態を破棄して全履歴で再開 |
| `legacy_monthly_due_survives_and_unrecognized_checkpoint_runs_next_night` | 旧整数の期日、未知版と破損を検証 |
| `completed_monthly_rechecks_deferred_windows_after_restart` | 過去の run の承認を適用せず、上流に戻った ID を除いた 11 件を再確認・承認 |
| `unconfirmed_extra_kind5_allows_startup_and_retains_original_and_tombstone` | 両方の原本・出どころ・墓標と、通常・spool への公開 |
| `incomplete_kind5_neg_keeps_startup_closed`、`missing_positive_kind5_keeps_startup_closed_even_after_eose` | 無指定 REQ 上限でローカルと上流に異なる原本があるとき、NEG-ERR または不足 EVENT の欠落で全公開世代を保護 |
| `closed_startup_subscription_restarts_kind5_fence`、`disconnected_startup_handoff_restarts_kind5_fence`、`zero_req_cap_never_proves_absence` | S2b A・B の安全対照を維持 |

## 検証

Rust 1.100.0、固定の UniDic ZIP、ローカルの strfry fork `4cd3cf6`。
e2e はテストプロファイルの最適化レベル 2 と既定の 4 並列で実行した。

| コマンド | 終了コード | 結果 |
| --- | --- | --- |
| `just check` 3 回成功 | 0 / 0 / 0 | fmt、Clippy、workspace tests、依存境界、cargo-deny。1 2 3 の再試行 |
| `just check-data` | 0 | 200,000 件の ID・署名エラー 0、q22 の ⚡ 44/44。索引化 199,993 件、期限切れ 5 件、サイズ除外 2 件、200 コミット。ログ |
| `just check-strfry` | 0 | 実 fork と canonical ID の往復が成功。ログ |

`just check` の 3 回目の初回は、既存の S2a 試験 2 件
（`minos_annotations_and_rule_versions_survive_document_rewrites` と
`spool_advances_when_live_stays_saturated_at_batch_size_one`）が、
Tantivy の `LockBusy` で失敗した（終了 101）。差分を加えず同じ設定で再試行し、両方が成功した。
失敗した実行のログ

| `just e2e` | 終了コード | 成功 / 失敗 / ignore | 所要秒 | C23 公開 p95 送信 / ACK（秒） |
| --- | --- | --- | --- | --- |
| 1 回目 | 0 | 88 / 0 / 0 | 350.24 | 0.255 / 0.248 |
| 2 回目 | 0 | 88 / 0 / 0 | 346.48 | 0.261 / 0.259 |
| 3 回目 | 0 | 88 / 0 / 0 | 365.49 | 0.221 / 0.219 |

C23 の公開時間の判定は送信から 5 秒以内。C11 は同一書き込み数の txn 27 で計測した。
3 回とも試験用コンテナの残存は 0 件。

| 回 | C11 処置 / 対照の `data.mdb`（bytes） | NEG 中の再利用不能ページ | NEG 後の再利用不能ページ |
| --- | --- | --- | --- |
| 1 | 1,884,160 / 315,392 | 419 / 18 | 18 / 18 |
| 2 | 1,888,256 / 315,392 | 420 / 17 | 17 / 17 |
| 3 | 1,892,352 / 315,392 | 421 / 18 | 18 / 18 |

## S3R への申し送り

- relay の公開経路の保証に合わせ、配備の `[[sources]]` に `req_limit = 500` を明示する。
  無指定では管理者削除に必要な不在を確定できず、原本と出どころを保持する。
- `startup-staging` は ingest の永続データに含める。ソース別 64 MiB、合計 256 MiB の
  退避上限に達すると、理由を記録して ingest を止める。遅れていたソースの復帰と空きを
  確認してから同じ取得経路で再実行する。耐久化済みのレコードは順番に再開する。
  未受理の古いイベントは、上流に残っている範囲を夜間の全履歴照合で回収する。
- `reconcile-schedule` は版付き。旧バイナリへ戻すときは ingest を停止してから、
  現行ファイルを退避し、次の許可夜間の Unix 秒を旧形式の期日として置く。
  メタを復元すると保存済みの進捗と期日を失効させる。
- 予算の試験は分割上限と 750 ms の時間予算で行った。約 1,000 万件の配備規模と
  900 秒の実時間経過はこの試験の対象外。

## 差し戻し 1 回目の対応

実装は 当時の版、最終検証対象は境界試験と論理時計の試験を補強した 当時の版。
関門レビュー対象の 当時の版 からの変更を示す。

| 指摘 | 対応と試験 |
| --- | --- |
| 退避 1 件ごとのバッチ待ち | 連続する退避を最大 128 件、通常の writer バッチ上限と 2 MiB の範囲でまとめる。末尾カーソルとライブ受信位置を同じ耐久コミットに入れ、公開応答後にファイルを回収する。既定のバッチ時間で 40 日前の 24 件が一世代に公開され、同じソースの初回回復が EOSE 解放から 8 秒以内に始まることを検証する。 `staging_replays_as_a_group_before_recovery_with_default_batch_time` |
| 対象 kind の縮小と未使用キュー | 再生時に現行の対象 kind を確認し、範囲外のレコードは `startup-staging-retired` に同期してから通常のカーソルで回収する。ソース ID・URL が同じでも kind 20 が公開されず、kind 1 が回復することを検証する。 `staging_archives_excluded_kind_after_source_is_narrowed` |
| 月次による日次延期 | 月次の開始と再試行では短期照合の期日を更新しない。競合時は交互に選び、月次の次の窓は短期照合の実行中に割り込まない。論理時計の連続 3 夜で、月次が `ids_unconfirmed` のままでも日次と毎時が進むことを検証する。 `incomplete_monthly_retries_allow_daily_and_hourly_across_three_nights` |
| 750 ms の試験準備 | 原本を別プロセスで耐久化し、短い実時間予算をテスト制御下の月次に限定した。短期照合と重なっても、月次の未着手窓が次に処理され、期限切れの窓から原本を外さない。 `monthly_scan_time_budget_yields_to_unvisited_windows_without_removal` |
| 適用済みの承認待ち窓 | 書き手の耐久応答を受けた後、同じ窓に保留中または処理中の承認が残っていなければ、チェックポイントから退役させる。再照会に失敗した窓は保留する。 `completed_monthly_rechecks_deferred_windows_after_restart` |
| S2a の `LockBusy` | 新規ストアの初期 payload と継続運転で同じ `IndexWriter` を使う。初期コミット直後に子プロセスを fork し、継承したロックを保持したまま exec 前で止め、`Writer::open` の完了を検証する。 `writer::tests::initial_commit_keeps_index_writer_while_child_holds_inherited_lock` |

修正前のレビューでは、既定バッチ時間で退避 12 件の公開に 15.008 秒かかった。
同じソース ID と URL で対象外の kind 20 が公開され、短い月次再試行が続く 3 夜の日次照合は
0 件だった。750 ms の試験では準備の手動照合が時間切れになった。LockBusy は子プロセスの
exec 前を引き延ばすと 60 回中 46 回、子プロセスを起動しない条件では 60 回中 0 回だった。
退避の観測
日次の観測
競合の観測

差し戻し対応後の最初の全体試験では、既存の
`old_fetch_and_spool_fence_expires_after_thirty_days_across_restart` で、
論理時計を進めた直後の spool の投稿が公開されず時間切れになった。
writer の同期応答を受けてから
同じ時刻・同じ入力で試すようにし、期限直前の保留と期限ちょうどの受理を維持した。
初回の全体試験
境界試験の単独検証

次の全体試験では新しい 3 夜の試験が、月次の窓間隔のため進めた時計で
日次の開始時刻を測り、3 夜目の開始が試験上 16 秒ずれて失敗した。
日次の期日に時計を固定して開始と完了を確認し、その後に月次のため時計を進める方式にした。
変更前の実行
変更後の単独検証

重なっていた試行は、いずれも同じ秒に C23 のスプール取り込みで
`No space left on device` を記録した。空き容量の回復後、最終差分で
全体試験を直列にやり直した。
最終差分の枯渇時ログ

| 検証 | 終了コード | 結果 |
| --- | --- | --- |
| `just check` 5 回連続 | 0 / 0 / 0 / 0 / 0 | 5 回とも `LockBusy` の発生なし。 1 2 3 4 5 |
| `just check-data` | 0 | 20 万件の ID・署名エラー 0、q22 の ⚡ 44/44。索引化 199,993 件。 ログ |
| `just check-strfry` | 0 | 実 fork との canonical ID の往復が成功。 ログ |

| `just e2e` | 終了コード | 成功 / 失敗 / ignore | 所要秒 | C23 公開 p95 送信 / ACK（秒） | EOSE 解放から退避 24 件の公開・初回回復開始まで（秒） |
| --- | --- | --- | --- | --- | --- |
| 1 回目 | 0 | 91 / 0 / 0 | 352.12 | 0.233 / 0.231 | 4.165 |
| 2 回目 | 0 | 91 / 0 / 0 | 381.56 | 0.282 / 0.280 | 4.191 |
| 3 回目 | 0 | 91 / 0 / 0 | 381.17 | 0.257 / 0.254 | 4.169 |

C11 の同一書き込み数（txn 27）での NEG 中の再利用不能ページは、
処置 / 対照で 422 / 18、417 / 18、426 / 18。NEG 解放後は各回とも 18 / 18。
判定は従来どおり C23 の送信から公開までの p95 が 5 秒以内、
退避試験の EOSE 解放から回復開始までが 8 秒未満。
差し戻し対応の全試行で使用した Docker コンテナの残存は 0 件。

S3R で無効なキューが全体の枠を使う場合は、`startup_staging_inactive` のキュー名と
バイト数を確認する。ingest を停止し、現行構成で未使用と確認したキューを
`startup-staging` の外にディレクトリごと退避し、再起動する。対象外 kind の退避先
`startup-staging-retired` も ingest の永続領域に置き、別途容量を管理する。

## 3 回目の修正

検証対象は 当時の版。関門レビュー 2 回目は、書き手が受け取り済みの退避ライブを
同じ反復の spool が追い越し、直後に置き換わる古い kind 0 を公開したことを確認した。

- 同じ反復で退避グループと spool を受け取ったら、spool の選択枠を保ったままコミットを後ろに置く。
  書き手は通常のライブ、受け取り済みの退避、spool の順に反映する。
  退避グループは末尾カーソルを含めて耐久コミットし、公開応答を返す。
  退避側のファイル回収は応答後に行い、spool 側は自身のコミット後に回収する。
- `staged_live_replaces_older_spool_profile_before_publication` を追加した。
  `run` の前に同じ著者の新しい kind 0 を退避グループ、古い kind 0 を spool に置く。
  修正前は第 1 世代に旧版が出て失敗した。修正後は第 0 世代から最新版まで旧版が出ず、
  新しい版、同じ退避グループの投稿、spool の投稿の seq が順に 1、2、3 だった。
  退避応答の世代に、グループ全体と末尾カーソルが揃っていることも検証した。

| 検証 | 終了コード | 結果 |
| --- | --- | --- |
| `just check` 3 回 | 0 / 0 / 0 | 回帰試験を含む S2a 24 件が各回成功。 |
| `just check-data` | 0 | 20 万件の ID・署名エラー 0、q22 の ⚡ 44/44。索引化 199,992 件、期限切れ 6 件、サイズ除外 2 件。 |
| `just check-strfry` | 0 | 実 fork と canonical ID の往復が成功。 |

| `just e2e` | 終了コード | 成功 / 失敗 / ignore | 所要秒 | C23 公開 p95 送信 / ACK（秒） | EOSE 解放から退避 24 件の公開・初回回復開始まで（秒） |
| --- | --- | --- | --- | --- | --- |
| 1 回目 | 0 | 91 / 0 / 0 | 385.26 | 0.282 / 0.280 | 4.347 |
| 2 回目 | 0 | 91 / 0 / 0 | 453.19 | 0.259 / 0.257 | 4.153 |

2 回とも終了後の試験用コンテナと一時ディレクトリの残存は 0 件。

## 仕上げ

QA の §4、§5.1、§6 に対応した。

- 再起動時は kind 5 とライブ購読の起動条件が揃った後、全ソースの起動時退避を
  耐久反映してから通常の spool を開く。退避グループのカーソルを同じコミットに
  入れ、公開応答を受けてからファイルを回収する。
  `restarted_ingest_replays_staged_profile_before_spool` は実バイナリと strfry fork で
  2 ソース構成を 4 回、1 ソース構成を 1 回試した。新しい kind 0 を退避して
  SIGKILL し、停止中に CLI のファイル backfill で同じ著者の旧版を spool に置いた。
  修正前の 当時の版 では 5 回とも旧版を公開し、計 14 世代に現れた。
  新版の seq は 5 回とも spool の対照投稿より後だった。修正後の単独試験では、
  全 5 回のすべての公開世代に旧版が出ず、新版の seq が対照投稿より先だった。
- `regression::large_neg_default_limit_recovers_on_boot_reconnect_and_backfill` は、
  起動と再接続で各照合の完了ログを待ち、その照合が示す公開世代を読む。backfill 後は
  新しい公開世代の spool カーソルの完了を待つ。窓の分割または世代の進行が 120 秒
  止まるか、待機が 900 秒に達したら失敗する。3 回に分けた各 9,000 件の
  ID 集合の完全一致と、512 KiB を超える NEG 応答が 3 件以上という判定を維持した。
- `rules_maintenance_spool_and_notifications` は debug ビルドの既存の試験用時計を
  使い、取り込みの完了後に期限の 1 秒前と期限ちょうどを検査する。
  `live_precedes_spool_while_bounded_channel_waits` は満杯のチャネルと送信側の合図で
  開始し、世代の通知と `CURRENT` で 32 件の公開を観測する。送信試行から公開確認までの
  p95 は 5 秒未満を維持し、測定の前後に CPU PSI と load average を出力する。

16 論理 CPU のホストで CPU を占有するプロセス 24 本（nice +5）を動かし、
`just check` 3 回と `just e2e` 2 回を直列に実行した。Rust は 1.100.0、
テストプロファイルは `CARGO_PROFILE_TEST_OPT_LEVEL=2`、strfry fork は `4cd3cf6`。

| `just check` | 終了コード | 所要秒 | ライブ公開 p95（ms） | CPU PSI some avg10（開始 → 終了、%） |
| --- | --- | --- | --- | --- |
| 1 回目 | 0 | 23.02 | 161.8 | 45.83 → 49.66 |
| 2 回目 | 0 | 8.58 | 162.2 | 51.61 → 54.94 |
| 3 回目 | 0 | 8.86 | 207.0 | 53.93 → 54.31 |

| `just e2e` | 終了コード | 成功 / 失敗 / ignore | 所要秒 | CPU PSI some avg10 の観測範囲（%） | 大規模 NEG の公開待ち（起動 / 再接続 / backfill 後、秒） | C23 公開 p95（送信 / ACK、秒） |
| --- | --- | --- | --- | --- | --- | --- |
| 1 回目 | 0 | 92 / 0 / 0 | 1083.71 | 41.58〜62.93 | 30.78 / 35.09 / 17.00 | 0.872 / 0.870 |
| 2 回目 | 0 | 92 / 0 / 0 | 951.77 | 42.62〜54.00 | 28.27 / 34.88 / 15.54 | 0.555 / 0.553 |

2 回とも今回の試験用コンテナと一時ディレクトリの残存は 0 件。CPU 負荷用プロセスも終了した。
