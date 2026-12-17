# Argus S2a 実装と検証

対象は書き手、復旧、テキストの spool。S1 の 当時の版 を基準に、計画 §3.2・§3.5 の第一案を実装した。

## 実装

- `argus-artemis` は公開済みの JSONL をバイト位置から読み、設定した絶対上限で行を切る。壊れた行も消化位置に含める。`argus-ingest` はライブと spool の入力を有界チャネルで受け、Minos に渡す。ライブを先に判定し、spool の判定後にもライブ側を確認して、同じコミットではライブから先に反映する。
- `argus-panoptes` が作業索引、redb、スナップショットを管理する。Tantivy と redb から当該バッチに必要な状態を読み、`argus-rules` で作った操作列を redb に耐久記録する。Tantivy の PUT は ID の削除と追加で、同じ ID を更新するときは `origin_seq` を維持する。payload の `max_seq` は索引の操作で増え、`batch` は管理情報や spool の位置だけを更新した場合にも増える。
- コミット payload はスキーマ版、store ID、バッチ番号、最大 seq、取り込み元の位置、spool ごとのファイル名とバイト位置を持つ。公開は `snapshots/<batch>/` と `snapshots/CURRENT` を fsync と rename で更新する。UDS のデータグラムは世代番号だけを送る。受信側は `CURRENT` を再確認できる。旧世代の保持時間は CURRENT から外れた時刻を基準にする。
- 起動時は `CURRENT` と作業索引の payload を確認し、redb の未反映の操作を記録時の判定で再生する。入力がなくても最新コミットを公開する。redb の喪失・破損・store ID の不一致は `SAFE_MODE` に残し、設定された復旧操作まで公開を止める。
- 期限と拒否リストを定期確認する。文書の削除と、拒否リストから外れた作者の可逆除外の解除は、通常のバッチと同じ経路を通る。kind 5 と受理済みの置き換えの勝者は、検索文書がなくても管理情報に持つ。
- `argus backfill` は JSONL イベントの構造と絶対バイト上限を確認し、指定の本数の CPU ワーカーで envelope を作る。ファイルの fsync と rename で spool に公開する。認証とポリシーは ingest の Minos で適用する。コミットでファイル末尾を覆い、世代の公開が終わってから ingest がファイルを消す。

## ローカルでの実行

```sh
argus --config argus.toml backfill /path/to/events.jsonl
argus --config argus.toml ingest --once
argus --config argus.toml ingest
```

`ingest` は常駐し、`--once` は spool を消化して終了時にその日の書き出しを更新する。通常の常駐時は UTC 日ごとに書き出す。拒否リストの既定の場所は `<data_dir>/denylist.json`。書式は [拒否リストの運用手順](../operations.md#71-拒否リスト) を参照。

| TOML 設定 | 既定と用途 |
|---|---|
| `batch_events`, `batch_millis` | 1,000 件と 1,000 ms。受信側の上限には `panoptes_capacity` も適用。 |
| `spool_batch_events`, `artemis_capacity` | 250 件と 1,024 件。spool は有界チャネルに入る分までを 1 回で読む。 |
| `absolute_input_bytes`, `size_limits` | S1 の絶対上限と認証後のポリシー上限を使用。 |
| `spool_dir`, `backfill_source`, `backfill_threads` | spool の出力先は設定の最初の spool、指定がなければ `<data_dir>/spool`。出どころは `backfill`、ワーカーは 1 本。 |
| `maintenance_seconds`, `snapshot_retention_seconds` | 60 秒ごとの掃除と 600 秒の世代保持。 |
| `backup_dir`, `signal_socket` | 既定はデータディレクトリに隣接する `.backup` ディレクトリと `<data_dir>/generation.sock`。運用では `backup_dir = "/backup"` を別ボリュームに置く。 |

ingest は `<data_dir>/ingest.prom` を原子的に更新する。安全モード、seq、未処理ジャーナル、spool ファイル数と不正行、チャネル深度、結果別件数、コミット時間、文書数、索引と現在世代のバイト数を出す。backfill は spool 内の `backfill.prom` に現在の進捗を 0〜1 で出す。JSON ログにイベント本文や作者の鍵を含めない。

安全モードの常駐プロセスを停止してから、`argus ingest --restore-meta /backup/meta-<day>.jsonl` で戻す。書き出しは墓標、kind 5 原本、恒久除外、置き換えの勝者を含み、30 世代残す。書き出しから作業索引のコミットまでに失われた管理情報は、現在見えている勝者と payload の位置を除き、上流との同期で回復する必要がある。明示的に `--accept-meta-loss` を選ぶと、作業索引の位置と見えている勝者を基準に再開する。ソースから消えた削除要求の墓標が失われ得ることを JSON ログに出す。

## 成功条件と試験

S2a のプロセス試験と統合試験は [tests/s2a.rs](../../tests/s2a.rs) に置いた。

| 条件 | 試験と観測 |
|---|---|
| C5(c) | `kill9_journal_commit_and_publication` で作者本人の削除、再着による復活防止、kind 5 原本を確認。`rules_maintenance_spool_and_notifications` で別作者の要求とアドレス墓標を確認。 |
| C5(d) | 同じ 2 試験で同一バッチの操作順、再起動後の旧版拒否、公開できない勝者による旧版の抑制、複数ソースからの更新で `origin_seq` 維持を確認。 |
| C5(e)、拒否リスト | `rules_maintenance_spool_and_notifications` で期限の物理削除と可逆除外を確認。`running_ingest_reloads_denylist_and_keeps_writer_exclusive` で稼働中の再読込、件数上限をまたぐ掃除、二重起動の拒否を確認。 |
| C13 ingest 側、UDS | `published_snapshot_opens_read_only_in_separate_process` は Docker の別 PID・IPC 名前空間、ネットワークなし、読み取り専用 bind mount で世代を開き、payload・文書の読み出しと書き込み失敗を検査。`rules_maintenance_spool_and_notifications` は UDS の最後の番号と CURRENT を比較。 |
| C15 | 下の SIGKILL の表。 |
| C21 | `metadata_loss_corruption_and_foreign_store_are_safe_and_restore` は redb 無し・壊れたファイル・別 store のそれぞれで安全モード、CURRENT の維持、失敗した復旧、正しい書き出しからの復旧を確認。`daily_exports_keep_thirty_generations` は保持数を確認。 |
| C23、C26(3) | `live_precedes_spool_while_bounded_channel_waits` は容量 4 を使い、満杯で送信が待つこと、spool より先の seq、全 152 件の索引、確定済みの取り込み元の位置、公開までの p95 を確認。 |
| C26 の依存境界、絶対上限 | `just check-artemis-deps` と `just check-backfill-deps` は通常・ビルド・開発依存から Tantivy と redb を検査。`absolute_rejection_does_not_authenticate_or_journal` は事前拒否が認証結果や除外を残さないことを確認。 |
| C27 | `minos_annotations_and_rule_versions_survive_document_rewrites` は試験用の本文長判定を通し、更新後の注釈と列の版を検査。ポリシー除外の理由・可逆性は corpus と拒否リストの試験で検査。 |
| 評価コーパス | `corpus_backfill_spool_ingest` は 20 万件を CLI で backfill → spool → ingest に通し、独立集計と最終世代の ID 集合、redb の除外理由を全件照合。 |

### SIGKILL

試験は debug ビルドの停止点で子プロセスを待たせ、シグナル 9 で停止したことを検査してから同じデータで起動する。

| 停止点 | 再起動時に確認したこと |
|---|---|
| `before_redb` | ジャーナル無し。残った spool から再開し、予定した操作がすべて入る。 |
| `after_redb` | 作業索引と CURRENT は旧世代。spool を取り去っても耐久済みの操作だけから復旧する。 |
| `before_commit` | 索引への途中の反映は未コミット。記録済みの削除・置き換え・追加を再生する。 |
| `after_commit` | 作業索引は新世代、CURRENT は旧世代。入力を除いた再起動で新世代を公開し、削除が公開世代にも反映される。 |
| `before_current` | rename 済みの世代を検査して再利用し、CURRENT を更新する。 |
| `after_current` | 公開済み世代を維持して残ったジャーナルを掃除する。spool の分割消化では、コミット済みバイト位置から残り 3 件だけを取り込む。 |
| `backfill_writing` | 一時ファイルだけ残る。ingest はこれを読まず、backfill の再実行で公開されたファイルを 1 回取り込む。 |

各ジャーナル停止点で seq は元の値から予定どおり増え、削除と旧版は再着しても復活しなかった。

## 計測と検証結果

| コマンド | 結果 |
|---|---|
| `just check` | 終了 0。依存境界、fmt、全 target の Clippy、workspace の試験、cargo-deny の 4 項目を通過。S2a 統合試験は 12 件成功、コーパス専用の 1 件は別入口。 |
| `just check-data` | 終了 0。200,000 件の ID が Tao 形式、署名失敗 0。標準欄と q22 の S1 試験を通過。S2a は 199,998 件の索引とサイズポリシーによる可逆除外 2 件を照合。置き換えと期限による除外は 0、コミットは 200。 |
| `just check-strfry` | 終了 0。ローカル Docker の strfry fork 4cd3cf6 の往復試験が 1 件成功。 |
| `cargo test --locked -p argus --test s2a live_precedes_spool_while_bounded_channel_waits -- --exact --nocapture` | 試験用のライブ送信開始から公開世代で読めるまでの p95 は **203.3 ms**（32 件、spool 120 件）。 |

実コーパスの release 計測は backfill 2 スレッド・spool 上限 1,000 件で、backfill **1.60 秒**、ingest **62.01 秒**。読み取り専用の試験は Docker 29.10.1 の `debian:bookworm-slim` を使用した。実行前の CPU PSI `some avg10` はライブ **0.41**、コーパスの検証入口 **0.80**。試験用の索引と展開したコーパスは一時ディレクトリごと削除した。Docker の子プローブは glibc の弱い版参照の警告を出し、終了コードは 0 だった。

## 計画からのずれと S2b への申し送り

- 実データの通し試験中、統合と GC の競合で Searcher が持つ mmap の元パスを失うケースがあった。Searcher に加えて作業索引側の `IndexMeta` を追跡させ、Tantivy のメタデータロック下で取り込んだ版を照合する。参照を揃えた世代だけを公開し、第一案で 20 万件を通した。
- spool のジャーナルは自己完結する操作列を保存する。再生に spool ファイルが要らない。位置は取り込み元の中のファイル名・オフセットで、ファイル名は一意とする。停止で残った一時ファイルは次の backfill が片付ける（差し戻し 1 回目の F5）。
- S2b は Artemis の既存チャネルから `SourcedEvent` と位置更新を供給できる。再接続では有界チャネルに入れた時点の位置ではなく、Panoptes のコミット payload の位置を使う。突き合わせの Snapshot 要求は S2a では `Unavailable` を返すため、基準世代と消去条件の実装は S2b で接続する。
- S2b で上流の kind 5 全履歴の取得を `--accept-meta-loss` からの再構築に組み込む。C8 の上流から REQ 配送までの計測は serve と接続した段階で行う。電源断とストレージを同時に失う復旧手順は S6 で検証する。

## 差し戻し 1 回目の対応

レビュー と QA の指摘を反映した。`strace` の試験は本物の CLI 子プロセスを追跡する。syscall で停止させる試験は debug の停止点を使わない。

| 項目 | 修正 | 試験と結果 |
|---|---|---|
| R1／C15・C21 | 復旧フラグがあるときも現在の redb の同一性とジャーナルの連続性を先に検証し、検証できた操作列を再生する。安全モードは再生と公開の成功後に解除する。 | `explicit_restore_replays_valid_journal_even_after_safety_latch` 成功。記録後に SIGKILL、redb を退避して安全モード、元に戻して復旧。公開直前に再度停止してもラッチは残り、対照と同じ batch・seq に復旧し、kind 5 の原本・削除・墓標も一致。 |
| R2／C15 | Tantivy の作業ディレクトリは `meta.json` の rename の直後に fsync する。並行統合にも同じ処理を適用する。既存コミット採用時も公開前に fsync する。spool は採用前にファイル本体と格納ディレクトリを fsync し、作成したディレクトリの名前を親にも同期する。 | `fsync_precedes_publication_pruning_and_spool_acknowledgement`、`startup_syncs_adopted_working_commit_before_republishing` 成功。syscall の順序を確認。 |
| 先行レビューの C5(c)(d) | kind 5 と置き換えを含む CLI 取り込みを、作業索引の `meta.json` の rename 直前に SIGKILL した。未コミットの削除ファイルが残ると、再生で同じ名前を使う際に衝突することを確認した。Tantivy のファイル登録を耐久化し、再生前に未コミットのファイルを Tantivy の GC で片付ける。 | `kill9_at_working_meta_rename_preserves_deletion_and_replacement` 成功。ジャーナルが残ること、入力なしの再生、seq の増分、削除と旧版が再着でも復活しないことを確認。 |
| R3／C7、先行レビューの軽微、F5 | backfill が JSON 復号後、envelope 化する前に共通の kind 規則を適用する。起動時に spool の一時ファイルを走査し、実行中の backfill がロックしているファイルを残す。 | `kill9_backfill_does_not_publish_partial_file` 成功。131 件のうち最初の 64 件を処理したところで停止し、一時ファイルの 63 件と別実行の公開ファイルの 129 件を検査。禁止 kind はどちらにも 0 件。通常 kind と kind 5 は通過し、稼働中の一時ファイルは維持、SIGKILL で残った一時ファイルは次回起動時に回収された。 |
| R4／C23・C26(3) | ライブだけのバッチが 8 回続くと、次のバッチに spool の 1 枠を確保する。混在時はライブから反映する。容量が 1 なら、そのバッチで spool を 1 件処理する。 | `spool_advances_when_live_stays_saturated_at_batch_size_one` 成功。ライブチャネルが満杯の状態で、第 9 バッチの spool の seq と消化位置を確認。上流入力のライブ優先と遅延計測は S2b で実施する。 |
| F1／世代のリンク | QA の異常終了時の errno は不明。作業索引の統合と競合する元パスの再取得や、前回の一時ディレクトリにリンク先が残る場合を想定し、1 回ごとに独立した一時ディレクトリで `ENOENT` と `EEXIST` を再試行する。CLI の JSON エラーには原因連鎖と対象のファイルの種類が出る。 | `snapshot_link_retries_with_fresh_stage_and_keeps_errno_context` 成功。両 errno を注入後に公開し、旧形式と新形式の一時ディレクトリを掃除。容量エラー `EDQUOT` は errno 付きで終了し、以前の CURRENT を維持して再起動で公開した。 |
| F2／読み取り権限 | 公開の `meta.json` は参照するセグメントのファイルモードに合わせる。空の世代は 0644。世代ディレクトリは親に当たる snapshots ディレクトリと同じアクセス権を持つ。既存の現在世代も起動時に整える。 | `published_snapshot_opens_read_only_in_separate_process` 成功。各ファイルのモードを比較し、UID 1000 の Docker から読み取り専用マウントで開いた。 |
| F3・F4／安全モード | 安全モードの `ingest --once` を終了 1 とする。置き換え前の redb は、データディレクトリに時刻付きの 0600 の写しを fsync して保管する。 | `metadata_loss_corruption_and_foreign_store_are_safe_and_restore` 成功。喪失・破損・別 store を検査し、退避の内容とモード、復旧後の状態を確認。 |
| F6／同じ spool の順番 | 各 spool 内はファイル名順の FIFO で、1 ファイルを末尾まで読み切ってから次のファイルへ進む。同じディレクトリの小ファイルは前の大ファイルの消化を待つ。別 spool 間はラウンドロビン。 | QA の同一 spool での観測を設計上の特性として記録。 |

### 再実行結果

| コマンド | 結果 |
|---|---|
| `just check` | 終了 0。S2a 統合試験 18 件に加え、fmt、全 target の Clippy、両クレートの依存境界、cargo-deny の 4 項目を通過。 |
| `just check-data` | 終了 0。ID と署名の不一致 0、q22 は 44/44。CLI 通し試験は 200,000 件中 199,998 件を索引化し、サイズ方針による可逆除外 2 件、200 コミット。release の backfill は 1.63 秒、ingest は 57.77 秒。 |
| `just check-strfry` | 終了 0。ローカルの strfry fork 4cd3cf6 で往復試験 1 件成功。 |
| release の CLI を使った syscall SIGKILL 試験 | `kill9_at_working_meta_rename_preserves_deletion_and_replacement` 成功。 |

実電源断での耐久性確認は S6 に残る。

## 3 回目の修正

再レビュー と QA の所見から、指定された 3 点を修正した。

| 項目 | 修正 | 回帰試験と結果 |
|---|---|---|
| R2 の残件 | spool ディレクトリを作成後、実パスの直上からファイルシステムのルートまで親ディレクトリを fsync する。先行プロセスが作った祖先も同期対象に含める。 | `backfill_syncs_ancestor_created_by_another_process` 成功。先行 backfill を祖先の mkdir が成功した直後に strace で停止し、後続 backfill が祖先の名前を含む親とデータルートを fsync してから JSONL を公開したことを確認。先行プロセスにデータルートの fsync はなく、停止したまま終了させた。 |
| R4 の試験 | 容量 20 のライブチャネルを事前に満たし、容量 1 の ingest を完走させる。公開済み世代を直接開いて順序と位置を読む。 | `spool_advances_when_live_stays_saturated_at_batch_size_one` 成功。第 8 世代でライブ 8 件、第 9 世代で spool の先頭 1 件と実際のバイト位置、第 18 世代で spool の末尾を確認。最終世代は 22 件。 |
| G1 | metadata の原本は読み取り専用で開き、名前のない一時ファイルにコピーする。redb の整合性、store ID、ジャーナルの連続性を一時ファイル側で検証し、成功後に原本を書き込み用で開く。検証中は redb 1 ファイル分の一時領域を使う。 | `foreign_metadata_hash_is_unchanged_on_rejection_and_archival` 成功。別 store の正しい redb の SHA-256 が安全モード判定後と復旧時の退避ファイルで一致。未反映のジャーナルを再生する既存の SIGKILL 試験も通過した。 |

| 実行 | 終了コード | S2a 統合試験 |
|---|---:|---|
| `just check` 1 回目 | 0 | 20 成功、0 失敗、1 件はコーパス専用 |
| `just check` 2 回目 | 0 | 20 成功、0 失敗、1 件はコーパス専用 |
| `just check` 3 回目 | 0 | 20 成功、0 失敗、1 件はコーパス専用 |
| `just check` 4 回目 | 0 | 20 成功、0 失敗、1 件はコーパス専用 |
| `just check` 5 回目 | 0 | 20 成功、0 失敗、1 件はコーパス専用 |

5 回の所要時間は順に 13、8、9、9、9 秒。いずれも標準の試験並行度で実行し、fmt、Clippy、依存境界、cargo-deny の 4 項目も通過した。

| 実行 | 結果 |
|---|---|
| `just check-data` | 終了 0。20 万件の署名検証失敗 0、q22 は 44/44。199,998 件を索引化し、サイズ除外 2 件、200 コミット。backfill 1.76 秒、ingest 59.16 秒。 |
| `just check-strfry` | 終了 0。ローカルの strfry fork 4cd3cf6 で往復試験 1 件成功。 |

電源断での確認は S6 に残る。

## 4 回目の修正

`data_dir` を耐久化済みの基点として扱い、spool の直上から基点までを fsync する。基点より上に必要な権限はパスの検索権限。既存の祖先も基点以下なら同期し、他のプロセスが作成した直後のエントリを確定できる。個別の `spool_dir` と spool ソースの `directory` は、実パスが `data_dir` 内に収まる場所を指定する。同期エラーの終了理由には、対象ディレクトリのパスと OS エラーを含める。

| 確認 | 試験と結果 |
|---|---|
| 基点より上が検索権限のみ | `backfill_and_ingest_accept_search_only_ancestor_above_data_dir` 成功。祖先を 0111 にして backfill が JSONL を 1 本公開し、ingest が消化して 1 文書を公開。 |
| 並行作成の耐久化 | `backfill_syncs_ancestor_created_by_another_process` 成功。先行プロセスを祖先の mkdir の直後に止め、後続の syscall に、公開前の祖先と `data_dir` の fsync があることを確認。基点より上の openat と fsync は 0 件。 |
| エラーの診断 | `spool_sync_failure_reports_directory_path` 成功。fsync に EIO を注入し、終了コード 1、対象ディレクトリと errno の表示、spool が未公開であることを確認。 |

| 実行 | 結果 |
|---|---|
| `just check` 1 回目 | 終了 0、11 秒。S2a 統合試験 22 成功、0 失敗、コーパス専用 1 件。 |
| `just check` 2 回目 | 終了 0、8 秒。S2a 統合試験 22 成功、0 失敗、コーパス専用 1 件。 |
| `just check` 3 回目 | 終了 0、9 秒。S2a 統合試験 22 成功、0 失敗、コーパス専用 1 件。 |
| `just check-data` | 終了 0。20 万件の署名検証失敗 0、q22 は 44/44。199,995 件を索引化し、実行時点での期限切れ 3 件、サイズ除外 2 件を照合。200 コミット、backfill 1.71 秒、ingest 68.36 秒。 |
| `just check-strfry` | 終了 0。ローカルの strfry fork 4cd3cf6 で往復試験 1 件成功。 |

## D45 addendum: the per-start full check moved off the start path

(Details and measurements in `docs/shutdown-report.md`.)

G1 above (read-only open, copy to an unnamed file, full integrity check and identity/journal checks
on the copy, then the real open) is unchanged **for every start that cannot prove a clean close**.
Decision D45 replaced the every-start full check with this:

- A start that can prove the close was clean skips the copy and the full check (log
  `meta_validate_skipped`, reason `clean_close`). Proof: `state/meta-check.json` is valid, records
  no failure and names this file's inode; the file is a regular, singly linked file;
  `redb::ReadOnlyDatabase::open` accepts it; the real open, with repair aborted, succeeds; the
  identity and journal checks pass on the live snapshot.
- Anything else (kill, crash, unreadable flag, odd file, missing or failed record, restore,
  accept-loss, any error on the fast path) takes G1 exactly as before. Corruption still enters
  safe mode and the original is never repaired in place before the copy passed.
- The full check runs **only against a stopped store** (D46, which replaced the first D45 draft
  of an in-process daily check that paused the writer): by hand (`argus meta-check`,
  `just meta-check` before every upgrade or restart) and in a weekly maintenance step in the night
  window (`deploy/maintenance/weekly-meta-check.sh`). It holds the data directory lock, works on a
  copy of the pinned file, invalidates the previous record before it starts, and a failure raises
  `ArgusMetaIntegrityCheckFailed`, is recorded in `meta-check.json` and sends the next start
  through G1.
- A start uses one pinned file for the record check, the read-only snapshot and the writable open,
  and requires the path to still name it afterwards (rework 1, `docs/shutdown-report.md` section 13).
- Residual risk, stated plainly: a cleanly closed file with a damaged data page passes the fast
  start; only the weekly or by-hand check, or G1 after a kill, finds it (up to about a week).
