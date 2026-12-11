# Argus S2b 試験

対象は計画 §3.6、§3.9、§10 と成功条件 C5(a)(b)(f)、C11、C16、C18、C23、C26(3)(4)。S2a 最終版 当時の版 に試験を追加した。C23 は strfry の書き込みから公開世代までを測る。serve の REQ への配送は S3 の測定範囲。

## 実行

```sh
just check
just e2e
cargo test --locked -p argus --test s2b foundation_ -- --ignored --nocapture
```

`just e2e` は Docker の daemon を確認し、fork `4cd3cf6` の既存イメージを使う。必要なら `spike/strfry/build.sh` が `STRFRY_SOURCE` のローカル checkout と固定されたサブモジュールからビルドする。e2e イメージには Alpine の `lmdb-tools` と、実 LMDB カーソルを保留する試験用プローブを追加する。Docker を使えない環境で明示的に省く場合は `ARGUS_E2E_ALLOW_NO_DOCKER=1`。これは Docker 有無の判定だけに適用する。並列数の既定は 4（`ARGUS_E2E_TEST_THREADS`）。C23 の許容 p95 は既定 5 秒（`ARGUS_E2E_LIVE_P95_SECONDS`）。

試験ごとの一時ディレクトリに設定、spool、メタデータ、公開世代を置く。Docker と WebSocket プロキシはそれぞれ独立したループバックポートを割り当てる。strfry への書き込みと `scan` はプロキシを経由しない。接続遮断はプロキシで既存の経路を切り、新規の接続も破棄する。購読配信だけの破棄、指定フレームの保留・置換、Docker の pause、管理者削除、実 ingest の SIGKILL を別々に使える。Docker の bind 衝突に限り、失敗したコンテナを消去・確認し、新しい名前と動的ポートで最大 5 回起動を試みる。コンテナは成功時とパニック時に破棄し、実行単位のラベルで残存を確認する。Docker の既定のネットワークを使うため、試験用ネットワークの作成はない。

同期の待ちは strfry の ACK/EOSE、実際に観測したプロキシのフレーム、`CURRENT` に対応する公開世代、メトリクス、構造化ログを使う。時間切れはハングの検出用。C11 の負荷生成、レート制限と C23 の遅延計測には単調時計、C18 の回復・期限には共有の論理時計を使う。C11 のサンプルは同じ書き込み件数でそろえ、`data.mdb` のバイト数と、`mdb_stat -e -r -ff` の reader table および freelist で算出した再利用不能ページ数を比較する。最新コミットまたは最古の稼働 reader より新しい解放トランザクションのページを数える。サンプル取得用の新規 reader は reader table の表示後に作成される。

## 一覧

「赤」は現在の S2a ingest が relay 設定を受理した上で spool writer を起動し、relay の収集と試験制御を開始しないために失敗する試験。起動のメトリクスが出た時点で `S2b 未実装` と表示する。フック無しの試験では通常の起動時メトリクスで relay 機能の有無を確認する。表の期待値はその先で検証する。運用コードで S2b が動いた時点の合否は未検証。

| 試験名 | 成功条件・計画 | 筋書き | 期待値 | 状態 |
| --- | --- | --- | --- | --- |
| `foundation_strfry_ingest_sets_and_faults` | 土台、§3.5–3.6 | 2 台に実 EVENT、spool で実 ingest、pause、ライブフレーム破棄、接続遮断、管理者削除、SIGKILL | ACK された集合と公開索引が元ごとに一致。pause 解除後に COUNT、配送破棄中に Pong、再開後に管理者削除を確認 | 成功 |
| `foundation_fork_limits_and_protocol_errors` | 土台、C11/C16、§3.6/§10.2 | 521 件を保存し COUNT、壊れた NEG、NEG 上限超過、501 ID で REQ | COUNT limited、PROTOCOL-ERROR、上限 NEG-ERR、500 EVENT＋EOSE | 成功 |
| `reconnect_recovers_backdated_event_within_hour` | C5(a)/C18、§3.6 | 論理 120 秒の切断中に 2 日前の投稿、NEG の応答を保留してライブ境界にも投稿 | NEG で得た切断中の投稿と境界のライブ投稿を、重複なく公開 | 赤 |
| `watchdog_recovers_stalled_delivery_while_pong_flows` | C18、§3.6 | ライブ EVENT のみ破棄し Ping/Pong は成功させる | 見張りが欠落を検知して別接続を張り、差は 0 | 赤 |
| `daily_and_monthly_respect_deadlines_night_and_window_spacing` | C18、§3.6 | 最新より古い 10 日前と 45 日前のライブを失う | 日次で前者、全期間の月次で後者を取得 | 赤 |
| `catchup_fetches_501_same_second_and_inclusive_until` | C5(a)/C11/C18、§3.6 | 同一秒に 501 件、前後 1 秒にもデータ | ID 単位で全部を回収、各束は 500 以下、until は包含し外側は次の窓で取得 | 赤 |
| `catchup_splits_a_saturated_req` | C5(a)/C11、§3.6 | 実 REQ が 500 件で飽和し EOSE | 分割が起き、完全な集合になる | 赤 |
| `late_relay_insert_after_neg_survives_confirmation` | C5(f)/C16、§3.6 | NEG が集合を読んだ後に上流へ再投入、ライブは破棄 | ids 確認で見えて保持。再挿入なしの対照では除去 | 赤 |
| `deletion_confirmation_partitions_501_ids` | C16、§3.6 | 501 の管理者削除を一度に検出 | 各 ids 束は 500 以下で EOSE まで確認。全候補を確認し、窓全体を保留 | 赤 |
| `confirmation_capped_keeps_source` | C16、§3.6 | NEG の後に候補の片方を戻し、プロキシがその EVENT を繰り返して確認の上限に達してから実 EOSE を渡す | 残りの候補についても不完全として出どころを保持 | 赤 |
| `confirmation_closed_keeps_source` | C16、§3.6 | EOSE の代わりに CLOSED | 不完全を記録し出どころを保持 | 赤 |
| `confirmation_disconnect_keeps_source` | C16、§3.6 | EOSE の手前で通信切断 | 不完全を記録し出どころを保持 | 赤 |
| `confirmation_discards_stale_seq_even_if_original_source_has_not_received_it` | C16、§3.6/§3.9 | ids 確認中に B が同じ ID を取り込み、A の基準から seq が変わる | 初回は A の出どころを保持。新しい基準の次回は A だけ外す | 赤 |
| `confirmation_discards_stale_receipt_even_if_seq_is_unchanged` | C16、§3.6/§3.9 | A の ids 確認の EOSE を保留し、その間に A で再受信してから上流で消す | seq が同じでも A の新しい受信で差し戻す。次の照合で除去 | 赤 |
| `old_fetch_and_spool_fence_expires_after_thirty_days_across_restart` | C16、§3.6 | 実 ids 取得を保留し、同じ出どころを別の処理で除去してから古い取得と spool を到着させる | どちらも復活させない。redb の記録が 30 日で切れ、確認より新しい受信で戻る | 赤 |
| `window_removal_ceiling_defers_every_candidate_until_approval` | C16、§3.6 | 30 件と 1,001 件の窓で許容値を 1 件超過、承認後に許容値ちょうどでも実施 | 10 件と切り上げ 11 件の境界。超過で全件保留しログとメトリクス、承認ファイルで反映、ちょうどなら承認不要 | 赤 |
| `count_limited_splits_before_neg` | C11/C16、§3.6 | 実 fork の COUNT が limited | 親の NEG は行わず、COUNT で確認した子窓へ分割 | 赤 |
| `count_timeout_splits_before_neg` | C11/C16、§3.6 | COUNT 応答を落として照会期限を進める | 親の NEG は行わず子窓に分割して回復 | 赤 |
| `count_threshold_splits_before_neg` | C11/C16、§3.6 | 既定 25 万件のしきい値を 2 件に設定 | COUNT が正確でもしきい値超過を分割 | 赤 |
| `neg_limit_is_incomplete_and_preserves_source` | C16、§3.6 | NEG の上限だけを下げて実 fork が NEG-ERR | 不完全な窓で削除しない | 赤 |
| `neg_protocol_error_is_incomplete_and_preserves_source` | C16、§3.6/§10.2 | プロキシで NEG ペイロードを壊し実 fork が PROTOCOL-ERROR | 不完全な窓で削除しない | 赤 |
| `neg_disconnect_is_incomplete_and_preserves_source` | C16、§3.6 | NEG 応答を返す直前に経路切断 | 不完全な窓で削除しない | 赤 |
| `neg_timeout_is_incomplete_and_preserves_source` | C16、§3.6 | NEG 応答を落として照会期限を進める | 不完全な窓で削除しない | 赤 |
| `quiet_sets_match_minus_expired_and_denied_and_admin_delete` | C5(b)(f)/C16、§3.6 | 静止した strfry から期限切れと拒否を除き、追加で管理者削除 | 差 0、除外 2 を出どころ別に記録。管理者削除を反映 | 赤 |
| `kind5_bootstrap_precedes_posts_and_reconcile_uses_redb_originals` | C5(b)(c)/C16、§3.6/§3.9 | B に 60 日前の kind 5、A に対象の投稿。作者を拒否後に解除 | 全履歴 kind 5 を先に確定、redb の原本を再取得しない。拒否を解除しても墓標が先に効き、削除対象外の同作者だけ復帰 | 赤 |
| `bad_signature_on_a_does_not_block_identical_id_from_b` | C5(b)/C16、§3.6 | A に無効署名の版を置いてから、B に同 ID の正しい版をライブ投入 | 7 日の ID＋出どころ記録。B の正しい版を取得 | 赤 |
| `future_exclusion_is_reversible_at_exact_boundary` | C5(b)/C16/C27、§3.6 | 16 分先の投稿後に時計を 59 秒、さらに 1 秒進める | しきい値より前は可逆除外、ちょうど 15 分先で取得 | 赤 |
| `second_source_merges_ids_keeps_shared_docs_and_excludes_losing_versions` | C5(b)/C26(4)、§3.6/§3.9 | 設定だけで B を足し、共通 ID と異なるプロフィール版を取り込む。A から共通 ID を削除 | 1 文書で出どころ 2 個、B の版が勝ち旧版は恒久除外。B は共有 ID を再取得なしで追加し、B にだけある ID は取得。A の削除後も B は保持 | 赤 |
| `rate_limits_are_per_source_for_events_and_requests` | C11/C26(4)、§3.6/§3.9 | A を 4 EVENT/s・4 REQ/s、B を 1,000/s にして同時取得・照合 | A は制限の合図と持続レート、B は別枠で先に進む。最終集合一致 | 赤 |
| `reconnect_uses_committed_position_under_backpressure` | C18/C26(3)、§3.9 | 書き手を止めて深さ 2 の有界チャネルを満たし、上流を切断 | 再接続は最後のコミット位置から。取り戻しで欠落なし | 赤 |
| `live_p95_stays_within_budget_during_large_spool` | C23/C8、§3.6 | 20 万件 spool の消化中に strfry のライブを 32 件送る | 同じ区間で spool も進み、公開までの p95 が設定以下（既定 5 秒） | 赤 |
| `lmdb_growth_and_pinned_pages_with_full_reconciliation_vs_control` | C11、§3.6 | 同じ履歴・定速の書き込みを 2 台に与え、片方で全期間を照合 | 実 NEG に書き込みが重なり、同じ書き込み件数の節目でファイル増分と再利用不能ページ数の両群を計測 | 赤 |
| `sigkill_during_reconcile_removal_recovers_atomically` | C5(f)/C15/C16、§3.2/§3.6 | 削除コミットの redb 耐久記録と CURRENT 公開の前後 6 点で SIGKILL | 公開済み世代は原子的で、再起動後は削除反映、seq は前進、削除記録も残る | 赤 |
| `sigkill_during_live_position_commit_recovers_without_skip_or_duplicate` | C5(a)/C15/C18/C26(3)、§3.2/§3.9 | ライブの位置を含むコミットの前後 6 点で SIGKILL | 公開位置と文書が一致し、再起動後に欠落や重複がなく redb と公開位置が一致 | 赤 |
| `kill9_backfill_does_not_publish_partial_file` | G2、§3.6 | 稼働中・SIGKILL 後で別々に ingest を起動 | 稼働中の tmp は残り、孤児 tmp は ingest 起動時に消える | 成功 |
| `invalid_spool_path_does_not_create_outside_directories` | S2a 最終レビュー、§3.6 | 存在しない外側、外向き symlink、未作成成分の後に `..` を指定 | `spool_dir` と明示 spool source の両方で、backfill と ingest が作成前に拒否し、外側に空ディレクトリを残さない | 成功 |
| `foundation_parallel_relay_start_and_bind_failure_cleanup` | 土台 | 4 fixture を同時起動し、占有済みポートで別の起動を失敗させる | 失敗したコンテナの消去を確認。各上流に独立の ID 集合 | 成功 |
| `foundation_partial_neg_transcript_has_candidate_and_continuation` | C16、§3.6/§10.2 | S1 の codec に後続範囲を持つ応答と切り詰めた応答を渡す | local-only ID と後続要求を実際に生成し、壊れた範囲は拒否 | 成功 |
| `foundation_lmdb_probe_detects_pinned_pages_in_real_neg_reader` | C11、§3.6 | 実 NEG の kind 1 LMDB 読取りを保留し、両群に同じ書き込みを流す | 保持中は対照より再利用不能ページが増え、解放後は減る | 成功 |
| `normal_cli_connects_and_ingests_without_test_control` | C5(a)/C26(4)、§3.6/§3.9 | 通常の CLI と設定だけで起動し実イベントを送る | 実購読の EOSE と索引集合が一致 | 赤 |
| `reconcile_removal_syncs_index_and_current_before_pruning` | C15/C16、§3.2 | strace で削除コミットの syscall を観測 | ジャーナル → index rename/fsync → CURRENT rename/fsync → prune | 赤 |
| `reconnect_uses_inclusive_thirty_day_window_and_production_budget` | C18、§3.6 | 再接続時の 30 日境界の内外と 2 日前の欠落 | 30 日の実 NEG、同じ時計の公開時刻と既定 1 時間の予算 | 赤 |
| `recovery_budget_is_applied_before_and_after_deadline` | C18、§3.6 | 10 秒に短縮し、実取得を 9 秒と 11 秒に解放 | 遅延側だけ期限超過の通知。両方の最終集合を確認 | 赤 |
| `missing_pong_reconnects_at_sixty_seconds` | C18、§3.6 | 実 Ping の自動 Pong を抑止 | 最後に受理した Pong から 59 秒では維持、60 秒で接続が替わる | 赤 |
| `hourly_reconcile_detects_gap_at_one_day_boundary` | C18、§3.6 | 最新 probe には届いた投稿を返し、1 日境界で欠落 | 毎時 NEG が止まりを検知し、再接続で両方の欠落を回復 | 赤 |
| `count_child_reply_gates_neg_and_split_covers_inclusive_window` | C11/C16、§3.6 | 閾値ちょうどと +1 を比べ、子 COUNT の結果を保留 | 成功応答の後だけ NEG。両端包含で半窓に過不足なし | 赤 |
| `count_over_cap_single_second_is_incomplete` | C11/C16、§3.6 | 1 秒窓で COUNT しきい値を超える | 親の NEG も削除も起こらない | 赤 |
| `count_then_growth_beyond_argus_neg_cap_preserves_document` | C11/C16、§3.6 | 成功 COUNT と実 NEG の間に縮小した Argus 上限を超える | fork が NEG-MSG を返しても不完全扱い。出どころを保持 | 赤 |
| `reconnect_recovers_all_501_same_second_ids` | C5(a)/C18、§3.6 | 同一秒に 501 ID を切断中に保存 | 再接続は複数の ids 束を使い、全 ID の公開集合と一致 | 赤 |
| `partial_neg_does_not_authorize_removal` | C16、§3.6/§10.2 | 実際に一部の差を得たことを検証し、第 2 往復で破損・切断・無応答 | 完了前の差を存在確認にも削除にも使わない | 赤 |
| `confirmation_timeout_keeps_source` / `confirmation_wrong_subscription_eose_keeps_source` | C16、§3.6 | EOSE を破棄、または別購読名へ置換 | 正しい EOSE なしに完了せず、照会期限後も保持 | 赤 |
| `approval_is_scoped_rechecks_current_state_and_cannot_be_replayed` | C16、§3.6 | 20 件と 1,001 件の子窓で各 11 件を削除し、左窓のみ上限超過。承認前に再出現、seq 更新、受信更新。窓・ID・source を変えた承認と再投入 | 正しい窓の再確認済み候補だけが外れ、残りと別出どころを保持 | 赤 |
| `approvals_respect_service_uid_permissions` | C16、§3.6 | 非 root の ingest に不可読な承認を置き、その後同 UID に読ませる | 不可読時は集合を保ち、修正後にだけ適用 | 赤 |
| `panoptes_basis_contains_source_position_windows_exclusions_and_kind5_originals` | C5(b)/C16/C26、§3.6/§3.9 | kind を異なる構成にして実 Snapshot を取得 | 世代と位置を対応づけ、両端・出どころ・対象 kind・除外・原本を正確に返す | 赤 |
| `allowed_kind5_bootstrap_fences_first_publication_and_cli_meta_loss_rebuild` | C5(c)/C21/C16、§3.6/§3.9 | 非拒否作者で初回と通常 CLI の meta 復旧。kind 5 取得を保留 | 墓標が公開より先に効き、別投稿は公開される | 赤 |
| `invalid_id_and_signature_have_source_specific_seven_day_wire_retry` | C5(b)/C16、§3.6 | ID 不一致と署名不正を別に保持し、7 日直前と到達、B の照合を比較 | 属性付き記録、期限までは A の再取得抑制、境界で実再取得。B の正しい版を照合で取得 | 赤 |

## 次の実装から使う試験の接点

- 通常の `argus ingest` と `[[sources]]` を使う。JSONL、redb、Tantivy、NIP-77 の差、チャネル、リレーの応答は実経路。制御は debug ビルドの localhost fixture 用。環境変数や制御口を本番構成の前提にする必要はない。
- `ARGUS_TEST_RELAY_CONTROL` のパスに Unix ソケットを開き、startup の ingest メトリクスより先に listen する。1 接続 1 JSON 行に対し `{"ok":true,…}` を 1 行返す。`advance {seconds}` は時計を進め、現在の UNIX 秒を `now` として返す。日次・月次の大きなジャンプでは通常スケジューラが各到来区分を検査する。Ping/Pong と返信期限も注入可能な時計を使う。実時間のレート計測と遅延計測は独立。
- `reconcile {source,since,until}` は通常の照合を起動し `run` 番号を返す。境界は両端包含。制御の応答は処理の終了より先。古い取得は `fetch_held {source,ids}` で通常の ids を取得し、書き手へ渡す前に保留する。応答の `ticket` を `release_acquisition` に渡す。 `acquisition_held {ticket,acquired_at}` と `acquisition_consumed {ticket}` が到達と消費を知らせる。窓スケジューラを二重起動する必要はない。
- `hold_writer` / `release_writer` はチャネルを満たすために書き手の消費を止める。`arm_checkpoint {phase,cause,source}` は次の指定コミットだけを S2a の `test checkpoint` で止める。初期化や通常保守のコミットは対象外。`before_redb`、`after_redb`、`before_commit`、`after_commit`、`before_current`、`after_current` の位置でテスト側が実 PID を SIGKILL する。
- `ARGUS_TEST_RELAY_OPTIONS` は縮尺を変える JSON。COUNT 事前確認の `count_threshold`、`query_timeout_seconds`、復旧予算の `recovery_deadline_seconds` を使う。試験の時計は既定で手動。論理時刻を 1 秒進める試験では作業中の実時間経過を境界に加えない。再接続の試行間隔、レート制限、C11/C23 の実時間ベンチは実時間の単調時計を使う。
- 合図の JSON は既存 tracing の `fields` に `phase` を置く。`source_ready` は初期復旧とライブ開始後、`relay_connected` は購読側の再接続（`source`、`position`、`now`）、`relay_disconnected`、`live_stalled`、`live_backpressure`（`depth`、`capacity`）、`denylist_reloaded`、`source_rate_limited`（`budget`）を待つ。
- 照合には `reconcile_started`（`run`、`source`、`trigger`、`since`、`basis_generation`）、`reconcile_finished`（`run`、`source`、`outcome`、`generation`、`published_at`）、`window_split` / `window_incomplete`（`run`、`reason`、`since`、`until`）、`kind5_bootstrap_finished`（`source`、`since`、`generation`）を使う。完了の合図は当該結果が公開済みで、必要なジャーナル掃除も済んだ時点を示す。差のゲージは候補の取得・確認前に正値を出し、公開後に収束した値を出す。`argus_reconcile_{missing,extra,excluded,deferred}{source="…"}` を読む。
- 消去保留の合図は `removal_deferred`（`run`、`ceiling`、`candidates`）。fixture の承認ファイルは `data/reconcile-approvals/<run>.json` に `run,source,since,until,ids` を書き、atomic rename で置く。`approval_applied`（`run`）は Panoptes の反映後。運用向けの書式を実装側で決める場合は同じ許可範囲と期待値で fixture をつなぎ替える。

### レビュー対応で加えた制御と合図

- `initial_unix_seconds` は再起動を含む時計の基点。`advance_calendar` は壁時計の期日と期限判定を進める。月次・日次の大きな進行に、実施していない Ping のタイムアウトを混ぜない。`barrier` はその時点までに到来した処理と観測可能な入力を処理し、明示保留中のものは待たずに応答する。
- 問い合わせ縮尺は `max_neg_events`（本番 50 万）、`monthly_period_days`、`monthly_night_utc`、`monthly_window_interval_seconds`。 `reconcile_started.deadline_at` と `recovery_deadline_missed {run}` は復旧予算を、`watchdog_checked {source, trigger, now, eligible_gap}`、`relay_pong_received`、`relay_disconnected {source, reason, now}` は故障の区別を示す。再接続の `basis_generation` と position は同一コミット。月次の窓ごとに `monthly_window_started` と `monthly_window_completed`（`run,now` と、開始時に `since,until`）を観測する。
- `writer_ready` は上流照合前のローカル耐久復旧完了。 `snapshot {source,since,until,kind}` は実 Panoptes の返した `ReconcileSnapshot` を `snapshot` に返す。 `live_input_pending` と `live_receipt_committed` はそれぞれ有界入力への到達と永続位置を含むコミットの合図。 `source_rate_admitted {source,budget,monotonic_ns}` は実許可を 1 件ずつ付ける。4/s の試験は最大 1 秒分の burst と区間内の補充だけを許す。
- `hold_approvals` / `release_approvals` でファイルを置く競合を制御する。 `poll_approvals` は通常のスキャンを起動する。 `approval_unreadable` / `approval_rejected` は拒否した `run` を知らせる。運用の承認は ingest が自身の UID で読み、テスト制御が中身を適用する経路を増やさない。
- 通常起動の smoke は制御環境変数を与えず、設定した source ごとに起動メトリクス `argus_relay_configured{source="…"} 1`、実 REQ/EOSE、公開 ID を確認する。S2a の時点では同じ未実装の入口で止まる。

## 初版の検証記録

2026-12-03、Rust 1.100.0、just 1.59.0、Docker 29.10.1。UniDic の既存ローカル ZIP を `ARGUS_UNIDIC_ARCHIVE` に指定した。ビルドは 4 ジョブ、incremental 無効、dev のデバッグシンボルを省いた。

| 実行 | 終了コード | 実測結果 |
| --- | --- | --- |
| `just check` | 0 | 依存境界、fmt、Clippy、workspace tests、cargo-deny を通過。S2a は 23 成功、コーパス用 1 件を除外。e2e の 34 件は通常入口で ignore。 |
| `just e2e` | 101 | Docker の土台 2 件成功。残る 32 件はすべて `S2b 未実装` で期待どおり失敗。テスト本体 10.60 秒。 |
| Docker が見えない PATH で `tests/e2e/run.sh` | 1 / 0 | 既定で失敗、`ARGUS_E2E_ALLOW_NO_DOCKER=1` で明示スキップ。 |

```text
test foundation_fork_limits_and_protocol_errors ... ok
test foundation_strfry_ingest_sets_and_faults ... ok
S2b 未実装: relay test control socket missing at writer startup
test result: FAILED. 2 passed; 32 failed; 0 ignored; 0 measured; 0 filtered out
```

ローカルの実行ログは ローカルの一時ディレクトリ と ローカルの一時ディレクトリ。終了時の `target` は 2.8 GiB、e2e イメージは 31.8 MB、e2e のラベル付きコンテナは 0 件。独自のネットワークは作成していない。この結果は初版 当時の版 の記録。

## レビューの対応

対象は 試験レビュー（当時の版）。修正は fixture・試験・文書に限る。

| 指摘 | 直し方 | 試験名 |
| --- | --- | --- |
| R1 ポート競合、残存、timeout の誤判定 | bind 衝突のみを判別して失敗個体を掃除後に再試行する。名前・ランラベル・ディレクトリを分け、ホストの別ポートは OS に割り当てさせる。プロキシの観測時刻、送信開始、完了、接続・購読 ID を保存し、保留の解放後も追う。既存 socket の切断は Close/EOF/reset で判定する。 | `foundation_parallel_relay_start_and_bind_failure_cleanup`、`foundation_strfry_ingest_sets_and_faults` |
| R2 再照合で隠れる耐久復旧 | redb・Tantivy・CURRENT の各前後で、元の操作列、作業 payload、公開 payload、受信位置、checked_at を読む。上流を逆の集合にして遮断中に再起動し、耐久前ケースの再取得を別扱いにした。実 syscall で fsync → 公開 → prune を追う。 | `sigkill_during_reconcile_removal_recovers_atomically`、`sigkill_during_live_position_commit_recovers_without_skip_or_duplicate`、`reconcile_removal_syncs_index_and_current_before_pruning` |
| R3 障害別の C18 期限 | 30 日の実 wire と同じ時計の 1 時間予算、短縮予算の 9/11 秒、ライブ境界を分けた。Pong をクライアントが受理した状態で最新 probe の 299/300 秒と欠落無し、失った Pong の 59/60 秒、毎時の 1 日境界、日次と夜間の月次を検査する。 | `reconnect_uses_inclusive_thirty_day_window_and_production_budget`、`recovery_budget_is_applied_before_and_after_deadline`、`watchdog_recovers_stalled_delivery_while_pong_flows`、`missing_pong_reconnects_at_sixty_seconds`、`hourly_reconcile_detects_gap_at_one_day_boundary`、`daily_and_monthly_respect_deadlines_night_and_window_spacing` |
| R4 COUNT/NEG/REQ の完了 | 親の分割と子 COUNT 応答の送達を対応づけ、未送達時の NEG を検出する。閾値ちょうど/+1、単一秒、COUNT 後増加を分けた。欠落を含む応答を実 fork で作り、新しい REQ の ID 集合を検査する。多段 NEG の第 2 応答と ids 照会で異常フレームの到達を検査する。 | `count_child_reply_gates_neg_and_split_covers_inclusive_window`、`count_over_cap_single_second_is_incomplete`、`count_then_growth_beyond_argus_neg_cap_preserves_document`、`catchup_splits_a_saturated_req`、`reconnect_recovers_all_501_same_second_ids`、`partial_neg_does_not_authorize_removal`、`confirmation_*_keeps_source` |
| R5 安全な承認と除去の期限 | 子窓によって保留の有無を変え、別の窓・source・ID・再投入は拒否させる。正しい承認も上流での再出現、seq、受信時刻を確認してから反映する。取得だけを境界で保留し、再起動の前後と 30 日の境目を実 spool とライブで通した。 | `approval_is_scoped_rechecks_current_state_and_cannot_be_replayed`、`window_removal_ceiling_defers_every_candidate_until_approval`、`old_fetch_and_spool_fence_expires_after_thirty_days_across_restart` |
| R6 読取り、kind 5、除外 | Snapshot の直接照合、既存 ID と原本の wire 再取得抑制、拒否されていない作者での初回・通常 CLI 復旧、異なる source の差と除外の正値と収束、redb の理由・版・可逆性、7 日と未来日の境界での実取得を追加した。 | `panoptes_basis_contains_source_position_windows_exclusions_and_kind5_originals`、`second_source_merges_ids_keeps_shared_docs_and_excludes_losing_versions`、`kind5_bootstrap_precedes_posts_and_reconcile_uses_redb_originals`、`allowed_kind5_bootstrap_fences_first_publication_and_cli_meta_loss_rebuild`、`quiet_sets_match_minus_expired_and_denied_and_admin_delete`、`future_exclusion_is_reversible_at_exact_boundary`、`invalid_id_and_signature_have_source_specific_seven_day_wire_retry` |
| R7 満杯、レート、spool の区別 | 満杯でも切らなければライブだけで収束させる。切断側は transport の終了を観測してから書き手を開放し、停止中だけの ID と基準位置を読む。イベント実許可・送信 REQ を各区間の burst 枠で検査する。C23 は並行送信と公開世代系列で先着のライブ、spool の上限・進捗・最終 ID を検査する。 | `reconnect_uses_committed_position_under_backpressure`、`rate_limits_are_per_source_for_events_and_requests`、`live_p95_stays_within_budget_during_large_spool` |
| R8 C11 の測定区間 | fork の kind 1 検索の実カーソルを保持して txn ID を reader table に対応づける。保持有無の算出を基盤試験で校正し、定時の負荷とサンプルを並行実行する。ACK 時刻・件数、CPU PSI、稼働中と解放後のファイル増分・再利用不能ページを出す。計画に増分の数値上限はない。 | `foundation_lmdb_probe_detects_pinned_pages_in_real_neg_reader`、`lmdb_growth_and_pinned_pages_with_full_reconciliation_vs_control` |
| 通常設定と権限 | 制御なしの実 CLI で購読と公開を確認する。明示 spool source も作成前に検査する。通常の非 root ingest に対し承認の不可読/可読を切り替える。 | `normal_cli_connects_and_ingests_without_test_control`、`invalid_spool_path_does_not_create_outside_directories`、`approvals_respect_service_uid_permissions` |

### 修正後の検証

既定の 4 並列で、各回に `just check` と `just e2e` を実行した。通常チェックでは S2a が 23 件成功し、e2e は codec fixture の 1 件成功と 54 件の ignore。Docker の入口では 50 件の失敗理由を個別に数え、すべて `S2b 未実装: relay startup capability missing` と一致した。

| 回 | `just check` | `just e2e` | e2e の実行時間 |
| --- | --- | --- | --- |
| 1 | 終了 0 | 終了 101。土台 5 件成功、未実装 50 件 | 17.07 秒 |
| 2 | 終了 0 | 終了 101。土台 5 件成功、未実装 50 件 | 16.79 秒 |
| 3 | 終了 0 | 終了 101。土台 5 件成功、未実装 50 件 | 16.24 秒 |

ローカルログは ローカルの一時ディレクトリ と ローカルの一時ディレクトリ。各回とも実行ラベル付きコンテナの残存は 0 件。独自の Docker ネットワークは作成していない。土台の試験では実ポート占有からの掃除、実 LMDB reader の保持・解放、NEG の途中差と次ラウンドの生成を観測した。S2b 実装後に、受け入れ条件の実データ経路、12 個の SIGKILL ケース、C11/C23 の比較を実行する。

### 再レビューの対応（S2b 実装前）

- R2: strace のスレッドごとの開始行と再開行を結び、成功した呼び出しを完了順に照合する。実際の世代の rename、親ディレクトリの同期、CURRENT 用一時ファイルの同期も検証する。ジャーナルの存在と掃除は SIGKILL 停止点で照合する。
- R3: 再接続後は新しいライブ購読の REQ、EOSE、境界の EVENT を同じ接続と購読 ID で照合してから NEG を解放する。Pong の書き込みだけを抑えた状態で EVENT の転送と公開も確認する。
- R4: 送信した上限 500 に届く実応答を使い、分割の合図と残りのイベントの取得を照合する。複数束の削除確認では EOSE が転送されたことを確認し、2 つ目の EOSE が保留中は消去判定を許さない。
- R6: kind 5 の初回取り込みと再構築で世代の保持期間を固定し、公開履歴の欠落を試験の失敗とする。
- R7: ライブ履歴は各秒最大 2 件にし、不足イベントは別の秒に置く。A の最後のライブイベントと COUNT 子窓を保留して B の独立した完走を測る。実際の入場時刻と送信時刻によるレートの上限は維持する。
- R8: 負荷ドライバの 2 接続をスレッド生成前に開く。接続に失敗しても開始 Barrier で他スレッドが待つことはない。

### 実リレーを使った検証で確定した fixture の扱い

- strfry の管理 CLI で追加したデータもライブ購読から見える場合がある。NEG・COUNT のみの経路を測る箇所では、取り込み元へのライブ配送を明示的に止める。kind 5 原本共有の対照は、A の集合比較に使う投稿を A 自身が削除しない別の削除原本で行う。
- 同じイベントの再受信は、最初のライブ配信で観測した真正な EVENT をプロキシから元の接続と購読に再送する。ストアに追加済みと返す strfry の OK と、ライブ転送が起きることを区別する。
- 299 秒では probe が送られず、300 秒で欠落の有無を比較する。5 分は購読側の確認周期であり、未配信のイベントを初めて保存した時刻は upstream の REQ 応答からは観測できない。
- 実 REQ、COUNT、NEG のフレームを送信側の許可ログに購読 ID と動詞で対応づけ、同じ 4/s の式を送信側の単調時刻に適用する。プロキシのスケジューリングで到着時刻だけが詰まる場合を区別する。
- C23 は投稿送信直前と ACK 処理時点の両方から公開観測までを報告し、5 秒の合否は送信直前からの値で判定する。C11 は比較する両群が同じライブ購読を持つ。
- Docker を使う 56 件は `docker-e2e` 機能を指定する `just e2e` で全件実行する。承認権限の対照を含むため、実行には非 root のホスト UID と Docker が必要。

- 消去上限の比較で候補を再投入するときは、管理 CLI の import と上流集合の検査で再保存を確認し、通常の照合で公開したことを確かめてから次の削除を始める。SIGKILL 後の上流対照も管理 CLI の操作後に集合を直接検査する。
