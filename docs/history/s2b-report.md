# Argus S2b 収集と同期

## 実装

- Artemis は WebSocket のフレームとメッセージを `absolute_input_bytes` で制限する。各ソースで対象 kind と kind 5 を購読し、EOSE の後に直近 30 日を取り戻す。ライブ購読は取り戻しと並行に動く。有界チャネルが満ちると受信側で待ち、再接続の基準は Panoptes が公開した位置を読む。
- Ping は 30 秒間隔、Pong の期限は 60 秒。5 分ごとの最新イベントの確認と、毎時の 1 日窓の照合で配送停止を検知する。日次は 30 日、月次は夜間に全期間を調べる。月次の窓は既定で 60 秒以上離す。
- COUNT が 25 万件を超える、`limited`、概算、または時間切れなら半窓を確認する。NEG の結果は完了後にのみ反映する。NEG または確認用 REQ が不完全な窓では出どころを保持する。既知の原本は Panoptes から受け取り、不足 ID は 500 件以下の REQ で取得する。
- Panoptes がコミット済み世代、最大 seq、位置、ソースと種別と時刻範囲の集合を返す。余分な ID の出どころを外す前に、全確認束の EOSE、文書 seq、同じソースの受信世代を照合する。削除後 30 日の取得フェンスと、7 日間のソース別の不正 ID・署名の記録を redb に保持する。別ソースの正しい版は引き続き入場できる。
- kind 5 の原本と墓標は通常の投稿より先に復旧する。ソースごとの全履歴の取り込み完了を redb に記録し、メタデータを喪失して再構築する場合は履歴を再取得する。ソース追加は既存の `[[sources]]` を使う。
- `argus backfill --source <設定したソースID> --since <UNIX秒> --until <UNIX秒>` は両端を含む。NEG と ids-REQ の取得結果を JSONL の一時ファイルに書き、ファイルを同期してから spool に公開する。従来の JSONL 入力も使える。
- ソースごとのレート、接続と復旧、照合の差・除外・保留・削除・不完全のメトリクスを出す。ログには設定済みソース ID、件数、時刻、世代、処理区分を記録する。承認用の ID はローカルのファイルにのみ記録する。

## 消去の承認

窓の候補が `max(10, ceil(窓の件数 × 1%))` を超えた場合、出どころの取り外しを保留する。`removal_deferred` の run 番号と `data_dir/reconcile-pending/` にある JSON を照合し、原因を確認してから対応する JSON を `data_dir/reconcile-approvals/<run>.json` に atomic rename で置く。ファイルには `run`、`source`、`since`、`until`、`ids` が入る。ingest を実行する UID に読み取り権限が必要。1 ファイルで 1 窓の候補を承認する。同じ run に複数の窓がある場合は、順番に配置する。

`approval_applied` は上流の再確認と Panoptes の反映後に出る。承認後も上流への再出現、文書の変更、ソースからの新しい受信があった候補は保持する。承認の基準は ingest プロセス内で保持する。再起動後の承認には、新しい照合で生成された候補を使う。

## 成功条件と試験

| 条件 | 主な試験 |
| --- | --- |
| C5(a) | `reconnect_recovers_backdated_event_within_hour`、`catchup_fetches_501_same_second_and_inclusive_until`、`reconnect_recovers_all_501_same_second_ids`、`catchup_splits_a_saturated_req` |
| C5(b) | `quiet_sets_match_minus_expired_and_denied_and_admin_delete`、`second_source_merges_ids_keeps_shared_docs_and_excludes_losing_versions`、`panoptes_basis_contains_source_position_windows_exclusions_and_kind5_originals` |
| C5(f) / C15 | `sigkill_during_reconcile_removal_recovers_atomically`、`sigkill_during_live_position_commit_recovers_without_skip_or_duplicate`、`reconcile_removal_syncs_index_and_current_before_pruning` |
| C11 | `count_child_reply_gates_neg_and_split_covers_inclusive_window`、`count_over_cap_single_second_is_incomplete`、`count_then_growth_beyond_argus_neg_cap_preserves_document`、`rate_limits_are_per_source_for_events_and_requests`、`lmdb_growth_and_pinned_pages_with_full_reconciliation_vs_control` |
| C16 | `deletion_confirmation_partitions_501_ids`、`confirmation_*_keeps_source`、`partial_neg_does_not_authorize_removal`、`confirmation_discards_stale_seq_even_if_original_source_has_not_received_it`、`confirmation_discards_stale_receipt_even_if_seq_is_unchanged`、`approval_is_scoped_rechecks_current_state_and_cannot_be_replayed`、`approvals_respect_service_uid_permissions`、`old_fetch_and_spool_fence_expires_after_thirty_days_across_restart` |
| C16 の除外と kind 5 | `future_exclusion_is_reversible_at_exact_boundary`、`invalid_id_and_signature_have_source_specific_seven_day_wire_retry`、`kind5_bootstrap_precedes_posts_and_reconcile_uses_redb_originals`、`allowed_kind5_bootstrap_fences_first_publication_and_cli_meta_loss_rebuild` |
| C18 | `reconnect_uses_inclusive_thirty_day_window_and_production_budget`、`recovery_budget_is_applied_before_and_after_deadline`、`watchdog_recovers_stalled_delivery_while_pong_flows`、`missing_pong_reconnects_at_sixty_seconds`、`hourly_reconcile_detects_gap_at_one_day_boundary`、`daily_and_monthly_respect_deadlines_night_and_window_spacing` |
| C23 | `live_p95_stays_within_budget_during_large_spool` |
| C26(3)(4) | `reconnect_uses_committed_position_under_backpressure`、`normal_cli_connects_and_ingests_without_test_control`、`second_source_merges_ids_keeps_shared_docs_and_excludes_losing_versions`、`rate_limits_are_per_source_for_events_and_requests` |
| 上流 backfill | `relay_backfill_uses_neg_and_spool_with_inclusive_bounds` |

## 数値と実行結果

検証対象は 当時の版。Rust 1.100.0、Docker のローカル strfry fork `4cd3cf6`、固定の UniDic ZIP を使用した。e2e は `CARGO_PROFILE_TEST_OPT_LEVEL=2` と各回の既定 4 並列で実行した。3 回の実行区間は一部重なっている。

| 実行 | 終了コード | 結果 |
| --- | ---: | --- |
| `just check` 3 回 | 0 / 0 / 0 | fmt、Clippy、workspace tests、依存境界、cargo-deny。ログ 1 ログ 2 ログ 3 |
| `just check-data` | 0 | ID と署名の不一致 0 / 200,000。q22 44/44。索引 199,995 件、期限切れ 3 件、サイズ除外 2 件、200 コミット。ログ |
| `just check-strfry` | 0 | fork との署名・ID の wire 往復 1 件成功。ログ |
| `just e2e` 3 回 | 0 / 0 / 0 | 各回 56 件成功、0 件失敗、0 件 ignore。260.97 秒、274.85 秒、262.64 秒。ログ 1 ログ 2 ログ 3 |

最終 e2e の終了時に fixture ラベル付きコンテナの残存は 0 件。検証後の作業ツリーの `target` は 7.4 GiB。

### C11 の LMDB 比較

各群 24 件の書き込みを 10 件/秒で送り、全件の ACK を確認した。両群はライブ購読あり。処置群では全期間の NEG に使う reader を保持し、reader table と txn を照合した。同じ書き込み件数の txn 27 での比較を示す。ファイルの増分は開始前との差。

| 回 | `data.mdb` bytes 処置 / 対照 | 増分 bytes 処置 / 対照 | 保持中の再利用不能ページ 処置 / 対照 | 解放後の再利用不能ページ 処置 / 対照 |
| --- | ---: | ---: | ---: | ---: |
| 1 | 1,884,160 / 315,392 | 1,716,224 / 147,456 | 419 / 18 | 18 / 18 |
| 2 | 1,880,064 / 315,392 | 1,712,128 / 147,456 | 418 / 18 | 18 / 18 |
| 3 | 1,888,256 / 315,392 | 1,720,320 / 147,456 | 420 / 18 | 18 / 18 |

保持した reader を解放すると、ファイルのサイズは維持され、再利用不能ページは対照と同数に戻った。計測中の CPU PSI `some avg10` は 47.47–70.96。両群を同一試行で比較しており、通常負荷の絶対性能とは区別する。

### C23 の公開遅延

各回 20 万件の spool を上限 100 件/コミットで消化しながら 32 件をライブで送った。送信直前・ACK 処理時点から公開世代の読み取りまでを同じ単調時計で測った。5 秒の合否は送信直前からの p95 で判定する。

| 回 | 送信直前からの p95 | ACK 処理からの p95 | 上限 |
| --- | ---: | ---: | ---: |
| 1 | 0.190 秒 | 0.187 秒 | 5 秒 |
| 2 | 0.227 秒 | 0.225 秒 | 5 秒 |
| 3 | 0.346 秒 | 0.343 秒 | 5 秒 |

## 計画からのずれと S3 への申し送り

- C23 の今回の終点は CURRENT で新しい世代を開けた時点。開いている REQ のクライアントまでの C8 の測定は、S3 で serve を接続して実施する。C11 のコンテナ CPU・メモリ上限とバックフィルの夜間運用は S3R の配備と runbook で扱う。今回の C11 値は、故障注入で保持した reader が本当に LMDB のページを固定している場合の比較値。
- 実電源断は S6 の検証範囲。通常のメタデータ再起動では kind 5 完了マーカーを再利用する。マーカーを含まないエクスポートからの復元では全履歴を再確認する。
- 実 strfry fork の COUNT・NEG・ids-REQ で検証した。不完全な窓は出どころを保持して次の照合で確認する。最新 probe の `limit:1` は最上位の選択に使い、上限に達した ids-REQ の窓分割と区別した。
- 参考として、e2e と同じ最適化を通常チェックにも指定した並行試行では、既存 S2a の `spool_advances_when_live_stays_saturated_at_batch_size_one` が一度 `LockBusy` で失敗した。通常チェックの合否は既定のプロファイルによる 3 回で判定した。

## 差し戻し 1 回目の対応

| 指摘 | 直し方 | 試験 |
| --- | --- | --- |
| F1 / D1 | `absolute_input_bytes` はイベントの上限。NEG 接続には `neg_control_bytes`（既定 2 MiB）を使い、大きい非 NEG メッセージはイベントの上限を超えた時点で拒否する。NEG の容量超過は半窓に分け、分割不能なら不完全とする。backfill にも同じ上限と分割を適用した。 | `large_neg_default_limit_recovers_on_boot_reconnect_and_backfill` は既定の上限で 9,000 件ずつの 3 操作を行い、512 KiB 超の NEG-MSG の実転送を検査。 `neg_byte_overflow_splits_or_preserves_an_unsplittable_window` |
| F2 | `[[sources]]` の `req_limit` を公開経路で保証される上限の契約とし、最大 500 件で束ねる。契約が無い場合の不在確認は 1 ID ずつ。取得側で短い応答を受けた場合は未取得 ID を個別に確認する。 | `unadvertised_req_cap_does_not_prove_absence` は上限 1 の実 fork が 2 ID の要求に 1 EVENT と正常 EOSE を返すことを確認し、両 ID が索引に残ることを検査。 |
| F3 | relay backfill の取得経路と取得開始時刻を spool で保持する。Panoptes はソースと ID ごとの receipt を spool 位置と同じコミットで記録し、基準より新しい受信を古い不在判定から守る。 | `relay_backfill_receipt_fences_an_earlier_absence_with_unchanged_seq` は実 CLI、spool の完了、seq 据え置き、以前の確認を適用した後の保持と、新しい確認による削除を検査。 |
| F4 | 再接続の窓と期限を保持して試行を繰り返す。各ソースの回復スレッドを 1 本までにし、夜間待機中は月次照合の排他を解放する。COUNT も夜間と窓間隔の制約下で出す。月次の次回期日は完了時に同期して保存し、再起動後に読み戻す。 | `reconnect_retries_the_original_thirty_day_boundary`、`monthly_due_survives_restart_and_does_not_block_reconnect`、`daily_and_monthly_respect_deadlines_night_and_window_spacing` |
| F5 | kind 5 のライブを先に購読して EOSE を確認する。全履歴の取得中も同じソケットの kind 5 を優先して処理し、各ソースの保留分をコミットしてから通常購読と spool の消化を開く。 | `kind5_live_before_bootstrap_fences_other_sources_first_post` は A の全履歴照合後、B の照合を保留した間に古い kind 5 を A に送信し、全公開世代に B の対象投稿が無いことを検査。 |
| F6 | 見張りで判定列の版を含む共通の除外解決と、ソース固有の不正記録を参照する。上限 1 に達したときは次の時刻窓を調べる。 | `latest_probe_skips_valid_size_exclusion_and_checks_an_older_window`。毎時・日次の既存試験にも先行する正常配送の対照を追加。 |
| F7 | NEG ごとに全体期限、最大 4,096 ラウンド、差の増えない連続 32 ラウンドの上限を課す。WebSocket の読み取り内も単調時計の期限に従う。承認待ちは同一候補を置き換え、7 日の期限とソースごとの 128 窓・50 万候補の上限で回収する。 | `neg_repetition_with_no_progress_never_confirms_removal`、`partial_neg_does_not_authorize_removal`、`approval_is_scoped_rechecks_current_state_and_cannot_be_replayed` |
| F8 | Docker e2e の作業ディレクトリを既定で実ディスクの `/var/tmp` に置く。C23 の公開世代を試験中保持し、異常終了時は子の stdout・stderr と最新のコミット payload（spool ファイル・位置を含む）を残す。全件・初回優先・同時進捗・5 秒 p95 の判定は維持する。 | `live_p95_stays_within_budget_during_large_spool`。従来のタイムアウトの直接原因は特定に至らなかった。QA は同じ tmpfs で別試行のディスク枯渇を観測している。 |
| 軽微 / D22 R2 | 保留のゲージを各ソース・契機の残件から算出する。prune の開始・終了をコミット番号つきで syscall trace に示し、同じスレッドの区間内に成功した redb の同期があることを要求する。 | `approval_is_scoped_rechecks_current_state_and_cannot_be_replayed`、`reconcile_removal_syncs_index_and_current_before_pruning` |
| QA W1 | `argus_sync_diff` の運用上の意味を下記に明記した。 | `quiet_sets_match_minus_expired_and_denied_and_admin_delete` |

`argus_sync_diff{source,window,direction}` は、その照合が処理中の差の候補数。コミット前に seq または受信が変化して Panoptes が破棄した候補は、完了時点のゲージには残らない。同じ ID を両ソースから同時に外した場合など、ゲージが 0 の間も索引側に残り、次の照合で再確認することがある。承認保留は `argus_sync_delete_held` を確認する。

§3.9 の `Source::run(position, output)` は収集元向けの境界。現在の relay の実行と再接続は ingest の調停側から Artemis の relay API を呼ぶ。Panoptes のコミット位置を同じ公開世代から読み出す。保存・受信時刻を `created_at` の下限に使うと、切断中に保存された古い投稿が抜けるため、再照合には接続時刻から定めた両端包含の窓を使う。

月次の期日は、前回の完了か初回設定に基づく。途中で再起動した場合は残った期日に月次の全期間照合を再度行う。再接続の失敗時も元の窓と最初の期限を維持する。次の窓を検査する最新 probe は同一秒内の列挙を担当せず、毎時の NEG が同一秒を含めた差を検出する。

### 再検証

| コマンド | 終了コード | 結果 |
| --- | ---: | --- |
| `just check` 3 回（通常プロファイル） | 0 / 0 / 0 | fmt、Clippy、workspace tests、Artemis と backfill の依存境界、cargo-deny。ログ 1 ログ 2 ログ 3 |
| `just check-data` | 0 | 200,000 件の ID・署名の不一致 0、q22 成功、索引化 199,994 件、期限切れ 4 件、サイズ除外 2 件、200 コミット。ログ |
| `just check-strfry` | 0 | 実 fork との canonical ID の往復が成功。ログ |
| `just e2e` 1 | 0 | 65 件成功、失敗 0、ignore 0。333.57 秒。ログ |
| `just e2e` 2 | 0 | 65 件成功、失敗 0、ignore 0。468.72 秒。ログ |
| `just e2e` 3 | 0 | 65 件成功、失敗 0、ignore 0。425.18 秒。ログ |

上表の回帰試験はすべて成功した。e2e はテストプロファイル `opt-level=2`、各回の既定 4 並列で、一部の実行区間が重なった。1 回目の集計には、取り違えで停止した試行を再実行した結果を採用した。試験終了後の fixture コンテナの残存は 0 件。

| 回 | C23 送信直前 / ACK から公開までの p95（秒） | C11 の `data.mdb` bytes（保持 / 対照） | 増分 bytes（保持 / 対照） | 保持中の再利用不能ページ | 解放後の再利用不能ページ |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 0.359 / 0.357 | 1,904,640 / 315,392 | 1,736,704 / 147,456 | 424 / 18 | 18 / 18 |
| 2 | 0.377 / 0.370 | 1,896,448 / 315,392 | 1,728,512 / 147,456 | 422 / 18 | 18 / 18 |
| 3 | 0.311 / 0.309 | 1,908,736 / 315,392 | 1,740,800 / 147,456 | 425 / 18 | 18 / 18 |

C23 の合否は送信直前からの p95 と上限 5 秒で判定した。C11 は全回で処置群と対照群に同じ 24 件の ACK があり、同じ書き込み件数の txn 27 を比較した。

## 3 回目の修正

削除の安全に関する A・B は、回帰試験だけを追加した 当時の版 の実バイナリで再現してから実装を変更した。両方ともローカルの実 strfry fork `4cd3cf6` を使った。A は 2 件、B は 1 件が想定したアサーションに失敗し、Cargo はそれぞれ 101 で終了した。 A の失敗ログ B の失敗ログ

| 指摘 | 修正前の確認 | 直し方 | 試験と結果 |
| --- | --- | --- | --- |
| A | startup の購読だけの CLOSED で対象投稿が世代 1 に公開された。通常購読の EOSE 前の切断では対象投稿が世代 2 に公開された。 | 同じ接続で kind 5 のライブを先に購読し、全履歴の照合と通常購読の EOSE までを一つの起動条件にした。失効したソースは kind 5 の購読と全履歴から再開する。必要な全ソースの引き継ぎと優先入力のコミットが済むまで通常投稿と spool を保留する。完了済みの起動マーカーは再利用する。 | `closed_startup_subscription_restarts_kind5_fence`、`disconnected_startup_handoff_restarts_kind5_fence`。どの公開世代にも対象投稿が現れず、対照の通常投稿は公開され、spool の処理も完了した。 |
| B | `maxFilterLimit=0` の実 fork が EVENT なしで正常 EOSE を返し、上流に存在する ID の出どころが外れた。 | `req_limit` を、使うすべての公開経路で保証される正の最小応答上限以下に設定する運用契約を README に記載した。正の保証がない設定では個別の取得を続け、未返却 ID の不在を確定しない。 | `zero_req_cap_never_proves_absence`、`unadvertised_req_cap_does_not_prove_absence`。上限 0 では不完全として出どころを保持し、上限 1 の取得も継続した。 |
| C | 静的レビューで、回復が保留されているだけで定期照合の開始条件を満たせないことを確認した。 | 照合済みの窓を保持し、同じ接続では未完了の部分だけを再試行する。再試行までの待機中に毎時・日次・月次を進める。新たな切断があれば、取りこぼしに備えて回復の範囲を再確認する。 | `incomplete_recovery_keeps_progress_and_allows_hourly_reconciliation`。単一秒の不完全部分を抱えた状態で、完了済みの窓の再走査をせず、毎時照合で別の窓の削除を反映した。 |
| D | 静的レビューで、同じパスへの書き出し直後に旧マニフェストの処理がそのパスを削除することを確認した。 | マニフェストの公開ごとに一意のパスを作り、置き換え時には旧パスだけを削除する。承認の JSON と配置先の名前は従来どおり。 | `retried_recovery_manifest_can_still_be_approved`。同じ run に対する回復のやり直し後に、残った実ファイルを承認に使えた。 |
| E | 静的レビューで、空の NEG 応答を収められない設定と分割木全体の上限の欠如を確認した。 | `neg_control_bytes` の最小値を 128 バイトにした。分割木の処理に 2,048 回の分割上限と 900 秒の実処理時間の上限を適用する。月次の夜間と窓間隔の待機は処理時間から外す。上限に達した未確認の窓からは削除候補を作らない。 | `neg_control_limit_must_allow_empty_neg_response`、`exhausted_split_budget_preserves_unverified_origins`、`neg_byte_overflow_splits_or_preserves_an_unsplittable_window`。設定境界、分割の上限、未確認窓の保持を確認した。 |
| F | 静的レビューで、40 日前の履歴を検出しても再接続では回復できないことを確認した。 | 最新確認をライブ対象 kind と回復可能な両端包含の範囲に絞る。上限は確認時刻、下限はソースの回復範囲と 30 日の短い方を使う。古い履歴は月次で照合する。 | `latest_probe_does_not_reconnect_for_history_outside_recovery`。正常配送済みの最新投稿の後に 40 日前の履歴がある場合に、2 回の最新確認で再接続しなかった。 |
| G | 静的レビューで、起動とライブには WebSocket の断片の組み立て中に期限が効かないことを確認した。 | EOSE 待ちとライブの read に単調時計の絶対期限を渡し、WebSocket 内部からの読み取りにも適用する。ライブは Pong 期限も考慮する。 | `startup_fragment_stream_hits_absolute_read_deadline`、`live_fragment_stream_hits_absolute_read_deadline_and_recovers`。継続中の断片を期限で打ち切り、新しい接続で起動と再取得を完了した。 |

### 3 回目の検証

検証対象は実装コミット 当時の版。Rust 1.100.0、固定の UniDic ZIP、ローカルの実 strfry fork `4cd3cf6` を使用した。e2e は `CARGO_PROFILE_TEST_OPT_LEVEL=2`、各回既定の 4 並列で、実行区間は一部重なった。

| コマンド | 終了コード | 結果 |
| --- | ---: | --- |
| `just check` 3 回 | 0 / 0 / 0 | fmt、Clippy、workspace tests、依存境界、cargo-deny。 ログ 1 ログ 2 ログ 3 |
| `just check-data` | 0 | ID と署名の検証失敗 0 / 200,000、q22 の対象 44/44。索引化 199,993、期限切れ 5、サイズ除外 2、200 コミット。 ログ |
| `just check-strfry` | 0 | 実 fork との canonical ID の往復が成功。 ログ |
| `just e2e` 1 | 0 | 74 件成功、失敗 0、ignore 0。405.04 秒。 ログ |
| `just e2e` 2 | 0 | 74 件成功、失敗 0、ignore 0。388.94 秒。 ログ |
| `just e2e` 3 | 0 | 74 件成功、失敗 0、ignore 0。359.67 秒。 ログ |

既存の試験の期待値を変更せず、上記の回帰試験を追加した。検証後の試験用コンテナの残存は 0 件で、作業ツリーの `target` は 7.0 GiB。

| 回 | C23 送信直前 / ACK から公開までの p95（秒） | C11 の `data.mdb` bytes（保持 / 対照） | 増分 bytes（保持 / 対照） | 保持中の再利用不能ページ | 解放後の再利用不能ページ |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 0.225 / 0.221 | 1,916,928 / 315,392 | 1,748,992 / 147,456 | 427 / 18 | 18 / 18 |
| 2 | 0.256 / 0.255 | 1,904,640 / 315,392 | 1,736,704 / 147,456 | 424 / 18 | 18 / 18 |
| 3 | 0.237 / 0.234 | 1,896,448 / 315,392 | 1,728,512 / 147,456 | 422 / 17 | 17 / 17 |

C23 は送信直前からの p95 と上限 5 秒で判定した。C11 は各回、両群 24 件ずつの ACK を確認し、同じ書き込み件数の txn 27 を比較した。
