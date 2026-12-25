# Argus S1 実装報告

計画 v5（起点 当時の版）。実装 当時の版。Rust **1.100.0**、Tantivy **0.27.0**、lindera **7.3.0** と UniDic、negentropy **0.5.3** を使用した。依存を Cargo.lock に固定し、PoC は workspace から除外した。

## 成果物と crate の依存

矢印は Argus crate 間の直接依存を表す。

~~~mermaid
flowchart LR
    artemis[argus-artemis] --> proto[argus-proto]
    panoptes[argus-panoptes] --> proto
    proto --> nostr[argus-nostr]
    rules[argus-rules] --> proto & nostr
    minos[argus-minos] --> rules & proto & nostr
    meta[argus-meta] --> rules & proto & nostr
    index[argus-index] --> rules & proto & nostr & text[argus-text]
    obs[argus-obs] --> minos & rules & nostr
    bin[argus] --> obs & minos & text
~~~

- `argus-nostr` はイベント、ID、Schnorr、filter、Nostr の wire メッセージ、NIP-11、NIP-19、NIP-77 のクライアント状態を提供する。filter の `limit` は保存済みの結果に適用する値として保持し、ライブの照合には使わない。
- `argus-text` は幅・かな・小文字の正規化、標準・UniDic・CJK の解析器、本文 URL と親ドメイン、本文と `imeta` からの `has:image|video|url` 判定を提供する。CJK 索引は unigram と bigram を持ち、検索側解析器は複数文字の CJK 列の bigram と、単独文字の unigram を出す。
- `argus-index` は Tantivy の文書、判定 JSON、出どころ、通番、スキーマ版つきのコミット payload と、読み取り専用 Directory を提供する。ベクトルの保存は S4 の設計に委ねた。スキーマには任意の `vec_model` 欄があり、S1 の文書では空になる。保存する raw JSON は受信イベントのフィールド値を維持する。
- `argus-rules` の `Batch` はコミット済みの必要な状態とバッチ内の先行操作から、順序つきの索引・管理操作を作る。`argus-meta` は操作列と管理表を redb の同じ耐久トランザクションで記録する。`create` は明示的な初期化、`open` は既存 DB 用で、未知の版は起動エラーにする。墓標は署名者ごとに最大時刻を保持し、置き換えの勝者の時刻と ID は文書が消えた後も保持する。
- `argus-proto` の境界メッセージは serde で往復でき、版 1 の読み取りは追加フィールドを許容する。異なる版・未知の操作は拒む。Artemis と Panoptes の入口は型と有界チャネルを提供し、Minos は標準の 5 判定、判定列の指紋、観測フック、追加判定の注釈を提供する。
- `argus-obs` は TOML と環境変数、JSON ログ、秘匿型、§7 の取り込み結果・Minos の時間・チャネル深度・通番・ジャーナル滞留の Prometheus メトリクスを提供する。CLI の `serve`、`ingest`、`backfill` は設定から起動を検査する。拒否リストの作成手順は [運用手順](../operations.md#71-拒否リスト)。

### スレッド用タグの読み方

派生欄は `e:<ID>`、`p:<公開鍵>`、`a:<正規化したアドレス>`、`i:<識別子>` の形を使う。NIP-01 の `#x` 用の `tag` 欄は、生のタグ名と第 2 要素を、大文字小文字を含めて保持する。

| kind | root | reply_to | mention |
|---|---|---|---|
| 1（NIP-10） | `e/root`、marker が無い旧形式では最初の `e` | `e/reply`、root だけなら直接返信、旧形式では最後の `e` | `p`、`e/mention`、旧形式の中間の `e` |
| 1111（NIP-22） | `E/A/I` | `e/a/i` | ルートの作者 `P`、親の作者 `p` |
| 42（NIP-28） | `e/root` がチャンネル、旧形式では最初の `e` | `e/reply` が親メッセージ、旧形式で複数ある場合は最後の `e` | `p`、互換用の `e/mention` |
| その他の索引対象 | 空 | 空 | `p` |

## 成功条件と試験

| 成功条件 | 試験と実行入口 |
|---|---|
| C1（filter） | `filter_is_and_empty_lists_and_raw_tags`、`schema_indexes_cjk_phrase_symbols_raw_tags_and_judge_version` |
| C3 | `standard_folds_width_kana_and_retains_each_symbol`、`unidic_segments_normalized_japanese`、`cjk_runs_emit_overlapping_bigrams_and_single_character_terms`、`schema_indexes_cjk_phrase_symbols_raw_tags_and_judge_version`（「雪が降」のフレーズ検索も実行） |
| C5(c)、C19 | `early_deletion_and_multiple_signers_are_independent`、`deletion_only_matches_its_signer_in_either_order`（性質試験）、`address_cutoff_is_inclusive_and_uses_normalized_trailing_colon`、`deletion_never_removes_a_kind_five` |
| C5(d) | `ties_choose_smallest_id_and_late_arrival_cannot_roll_back`、`replacement_winner_independent_of_arrival_order`（性質試験） |
| C5(e) | `expiration_and_kind_allowlist_include_protected_posts`、`schema_indexes_cjk_phrase_symbols_raw_tags_and_judge_version`（期限の fast 欄） |
| C7 | `expiration_and_kind_allowlist_include_protected_posts`、`initial_checks_and_kind_five_exception`、`applying_and_reversing_denylist_exclusions_uses_current_version` |
| C12 | `json_logs_redact_event_content_pubkey_npub_and_search`、`prometheus_registers_closed_labels_and_both_serializers` |
| C22 | `cargo deny --locked check`、`help_lists_all_commands_and_aliases` |
| C25 (1)、(2) | `canonical_controls_unicode_and_surrogate_pair_verify_in_both_forms`、`malformed_unicode_and_duplicate_event_fields_are_rejected` |
| C25 (3) | `strfry_tao_canonical_id_round_trip`（`just check-strfry`、4cd3cf6 の Docker fork へ署名済み fixture を保存して REQ で読み戻す） |
| C25 (4) | `real_corpus_ids_and_signatures`（`just check-data` ではコーパスを必須とする） |
| C26 (1)、(2) | `just check-artemis-deps`、`boundary_round_trip_and_version_compatibility` |
| C27 | `initial_checks_and_kind_five_exception`、`annotations_chain_version_and_exclusions_reach_the_operations`、`schema_indexes_cjk_phrase_symbols_raw_tags_and_judge_version`、`journal_and_metadata_commit_atomically_and_reopen` |
| S1 の追加検証 | `nip10_nip22_nip28_tag_conventions`、`incompatible_commit_payload_stops_opening_the_index`、`snapshot_reader_uses_no_locks_and_refuses_writes`、`rejects_unknown_table_schema_version`、`invalid_and_removed_sources_do_not_exclude_the_id`、`wire_messages_round_trip`、`nip19_checks_prefix_tlv_checksum_and_size`、`negentropy_client_reports_both_sides`、`config_merges_environment_and_validates_source_scope`、`extracts_body_domains_and_imeta_media`、`finds_markdown_and_links_adjacent_to_japanese_text` |

## 確認結果

| コマンド | 結果 |
|---|---|
| `just check` | 終了 0。Artemis の依存検査、fmt、全 target の Clippy（警告をエラー化）、workspace の試験、cargo-deny を通過。Rust 試験は 34 PASS、Docker 専用の 1 件は別入口。通常の試験ではコーパスの場所が設定されていない場合にコーパスの検証をスキップする。cargo-deny 0.22.2 は `advisories ok, bans ok, licenses ok, sources ok`。間接依存の重複版と今回未使用の許可ライセンスに警告が出る。 |
| `just check-data` | 終了 0。`200000 tao, 0 literal, 0 malformed, 0 verification failures`。例外発見時の集計で確認した U+000B を含む 1 件も通過。 |
| `just check-strfry` | 終了 0。Docker fork 4cd3cf6 が全 C0、DEL、U+2028、絵文字を含む合成イベントを受理し、読み戻した ID と署名が一致。 |
| `docker build --progress=plain -t argus-s1:local .` | 終了 0。Bookworm 上の Rust 1.100.0 で release をビルドし、Bookworm slim イメージに辞書の NOTICE を同梱。 |
| `docker run --rm --network none argus-s1:local --help` | 終了 0。3 サブコマンドと別名 `pythia`、`panoptes` を確認。 |

## 決定と計画からのずれ

- **C25 のエスケープ規則はリード承認により変更した。** strfry（tao::json）互換を第一に使う。7 種は短縮形、残る C0 と DEL は小文字の `\u00xx`。第一の計算で ID が不一致の場合に限り、7 種だけをエスケープする NIP-01 の文字どおりの形式を試す。署名は一致した ID に対して検証し、成功時の形式を `argus_ingest_id_serialization_total{form=tao|nip01_literal}` に数える。理由は、コーパスの 1 件が U+000B を含み、`\u000b` でエスケープして初めて strfry の ID と一致するため。
- サイズ上限の初期値を本文 64 KiB、タグ 2,000、イベントの JSON 256 KiB とした。TOML の `[size_limits]` で調整できる。判定列の版には設定済みのサイズ上限と拒否リストの鍵集合も含める。NIP-40 の期限タグが複数ある場合は、有効な時刻の最小値を採る。
- UniDic のビルドは PoC の固定値（commit `55d305a` の `crates/argus-text/assets.json`）から公開 ZIP を取得し、SHA-256 検証後に展開してバイナリに含める。通常は `curl` と `unzip` が必要。ビルドホストがオフラインの場合は Cargo の依存を先に `cargo fetch --locked` または vendor で用意し、固定 ZIP の絶対パスを `ARGUS_UNIDIC_ARCHIVE` に指定して `cargo build --offline --locked` を使う。指定 ZIP も同じハッシュで検証する。単体バイナリを配る場合は展開した UniDic の `NOTICE.txt` を添付する。
- CLI は `--config` または `ARGUS_CONFIG` から TOML を読み、`ARGUS_DATA_DIR`、`ARGUS_DENYLIST`、`ARGUS_ARTEMIS_CAPACITY`、`ARGUS_PANOPTES_CAPACITY` が個別設定を上書きする。TOML の `[[sources]]` に `id`、`transport = { type = "relay", url = "ws://127.0.0.1:7777" }` または `transport = { type = "spool", directory = "data/spool" }`、kind・NEG 窓・レート上限・信頼度を記述できる。

## S2 への申し送りと未確認事項

- Minos の `evaluate` に `Metrics` を渡し、Artemis のイベントを `Judged` に変えて Panoptes へ送る。Control と Snapshot 要求・応答は判定を経由させず配線する。取得開始時刻が受信時刻より前の場合は取得開始時刻も維持し、`Batch::apply` に渡す。上流の wire サイズ制限は JSON を確保する前に適用する。
- 起動時は Tantivy の payload を読み、先に redb の `pending_after` を再適用する。索引は ID を消してから同じ ID を書く。バッチ内の同一 ID の書き換えでは `origin_seq` を維持し、同じ `BatchRecord` に同じ通番が付くようにする。入力なしの公開と redb 喪失時の安全モード、世代の完全性、公開後の prune、電源断での順序は S2 で確認する。
- 調停時の窓分割、確認 EOSE、競合検査、削除上限、背圧と再接続、2 取り込み元の e2e は S2 の範囲。削除原本と除外の redb 読み出しにはスキャン API を用意した。実規模で窓ごとのスキャン費用と保持期間を測る。受信後の書き込みが実装されるまで、期限や拒否の掃除は関数と記録の試験に限る。
- 読み取り用 Directory は不変で完全な世代を呼び出し元が保持する前提。全文の返却時の期限判定、検索の limit と複数 filter の重複排除、NIP-50 の wire、C3 の検索品質は S3 以降で確認する。大規模データの索引・世代保持・本番環境は未計測。

## 差し戻し 1 回目の対応

コードレビューと 索引の QA を反映した。Tantivy の標準・CJK 解析とタグの索引キーが変わるため、索引スキーマ版は **2** に更新した。版 1 の索引は再作成が必要。ログ試験は `argus-obs` から `argus-index` への開発依存で文書変換を通す。

| 指摘 | 修正 | 確認 |
|---|---|---|
| R1／C5(d) | 入場済みの置き換えイベントでアドレスの勝者を先に確定し、その後で墓標・期限を検査する。公開できない勝者も保持し、旧版を `Replaced` にする。 | `unavailable_newest_wins_in_every_arrival_and_commit_order`（4 事例 × 6 到着順 × 4 コミット境界）、`expiry_after_commit_does_not_reopen_an_older_version` |
| R2 | NEG の各範囲の時刻差、接頭辞、mode、fingerprint または ID list を依存に渡す前に検査。未終端・オーバーフローの varint と途中で欠けた範囲を拒む。 | `negentropy_rejects_truncated_ranges_and_accepts_normal_completion` |
| R3 | wire と spool は設定用の上限を受け取り、元のバイト数で JSON 復号前に拒む。Minos は Size → Authenticity → Future の順に適用する。サイズ超過で名乗った ID は除外表に記録しない。 | `oversized_wire_and_json_stop_before_decoding`、`spool_record_limit_precedes_json_and_recovers_at_next_line`、`size_limits_include_the_boundary_and_reject_one_more_before_authentication` |
| R4 | `decode_json` と各入力の入口は定型エラーを返す。Tantivy の構築・書き込み・読み出しには Debug が秘匿される `IndexDocument` を使う。wire の NEG ペイロードも Debug で秘匿する。 | `failed_boundary_decodes_and_index_documents_are_redacted`、`json_logs_redact_event_content_pubkey_npub_and_search` |
| R5 | 生タグ値は UTF-8 で 256 バイト以下なら従来のキー、超過なら別名前空間の SHA-256 キーで索引する。候補に対して保存済みのイベントで `Filter::matches` を実行する API を用意した。 | `raw_tag_candidates_match_filters_across_the_digest_and_tantivy_limits`（255／256／257、65,530／65,531 バイト、複数バイトの文字、タグ名の大文字小文字） |
| F1 | `grep -E` の不一致だけを成功扱いとし、禁止依存の検出と実行エラーを失敗にする。 | `just check-artemis-deps`。シェル試験で grep 不在は 127、grep のエラーは 2、禁止依存ありは 1、禁止依存なしは 0。 |
| F2 | 標準の欄で非 CJK の英数字と CJK の連を分ける。 | `standard_splits_latin_and_cjk_and_keeps_whole_emoji`、`corpus_standard_field_matches_ascii_word_ground_truth`（評価コーパス先頭 20,000 件、標準の欄だけ） |
| F3 | 絵文字を拡張書記素クラスタ単位の 1 トークンにする。国旗、肌色、ZWJ、VS16、キーキャップを分割しない。 | `standard_splits_latin_and_cjk_and_keeps_whole_emoji`、`standard_index_does_not_match_flags_across_grapheme_boundaries` |
| F4 | 本文・タグ数・イベント全体の上限ちょうどと +1、`ヶ` → `ゖ`、CJK 連の末尾の unigram を検査する。Docker が使えないときは `ARGUS_ALLOW_SKIP=1` で明示した場合だけスキップする。 | `size_limits_include_the_boundary_and_reject_one_more_before_authentication`、`small_kana_and_the_final_character_of_a_cjk_run_are_searchable`、`just check-strfry`。Docker 不在とデーモン不通もシェル試験で確認。 |
| EVENT／AUTH の型 | イベント引数は JSON オブジェクトに限定し、重複フィールドの拒否は維持する。 | `event_and_auth_require_a_json_object`、`malformed_unicode_and_duplicate_event_fields_are_rejected` |
| 取得開始時刻 | `SourcedEvent` に版 1 と互換な任意の `acquisition_started_at` を足し、判定後も保持する。 | `boundary_round_trip_and_version_compatibility`、`invalid_and_removed_sources_do_not_exclude_the_id` |
| ジャーナル | redb 再オープン後に索引の PUT → REMOVE の順序と内容を照合する。 | `journal_and_metadata_commit_atomically_and_reopen` |

### C5(d) の読み替えと次段階の契約

- **リード決定。** アドレスの勝者は、認証と入場の判定を通った中から最新時刻、同時刻は最小 ID で選ぶ。勝者が墓標や期限で公開できなくても、古い版を復帰させない。S2 でバッチ用の状態を読むときは、前の勝者が公開されていない場合も置き換えの記録と除外を取得する。
- wire の入口には WebSocket メッセージ全体のバイト上限、spool の入口には改行を除く JSONL レコードのバイト上限を渡す。Minos は復号済みイベントの追加制限を適用する。S2 は WebSocket 実装でも受信時のメッセージ上限を設定し、本文を含まないサイズ超過のメトリクスに計上する。
- S3 は生タグの候補を `Fields::tag_term` で作り、`Fields::matches_stored_filter` で原値を検査した後に件数制限を適用する。NEG の追加検査は構文上の途中切れを対象とし、同期窓の確認は S2 の完全性確認に引き継ぐ。
- 修飾つき絵文字は正規化後のクラスタ全体で一致させる。例として `👍` は `👍🏽` のみの投稿に一致しない。`nip50` と `nip-50` の展開は S3 のクエリ処理に引き継ぐ。


### 再実行結果

| コマンド | 結果 |
|---|---|
| `just check` | 終了 0。Artemis 依存検査、fmt、Clippy、workspace の試験（47 ok、Docker 専用 1 件は別入口）、cargo-deny 4 項目を通過。 |
| `just check-data` | 終了 0。20 万件の ID・署名を全件検証（Tao 200,000、literal 0、復号失敗 0、検証失敗 0）。20,000 件の標準欄の検索結果集合は、独立に走査した真値の集合と 6 語すべてで一致した。件数は rust 18、iphone 17、zap 86、twitter 49、nip 79、youtube 174。 |
| `just check-strfry` | 終了 0。Docker fork 4cd3cf6 に保存し、読み戻す試験を実行して 1 件成功。 |

## 3 回目の修正

再レビューの R3 残件と spool の指摘、索引の QA 再確認の N1 を反映した。

| 項目 | 修正 | 回帰試験 |
|---|---|---|
| R3 のサイズ上限 | TOML の `absolute_input_bytes`（既定 512 KiB）を追加し、起動時に正の値かつ `[size_limits]` の本文・イベント全体のバイト上限以上であることを検査する。wire と spool の生バイト検査と、Minos の判定列より前の事前検査に絶対上限を使う。事前拒否には `Judged` が無く、ジャーナル操作は作られない。Authenticity を通ったイベントにポリシーの本文・タグ数・イベント全体の上限を適用し、ポリシー拒否は可逆の `ExclusionReason::Size` と判定列の版を記録する。 | `absolute_input_limit_is_validated_against_both_policy_byte_limits`、`oversized_wire_and_json_stop_before_decoding`、`spool_record_limit_precedes_json_and_recovers_at_next_line`、`absolute_input_limit_precedes_id_calculation_and_journaling`、`authenticated_policy_size_limits_record_reversible_exclusions_and_version`、`tampered_id_above_policy_limit_cannot_create_a_shared_exclusion` |
| N1 の異体字セレクタ | 索引・検索が共有する正規化で U+FE0E と U+FE0F をグラフェム分割より前に除く。国旗、肌色、ZWJ のクラスタ境界を維持する。索引スキーマ版を **3** に更新した。版 2 の索引は再作成が必要。 | `standard_index_matches_both_lightning_forms_in_either_query`、`standard_index_does_not_match_flags_across_grapheme_boundaries`、`standard_splits_latin_and_cjk_and_keeps_whole_emoji`、`corpus_standard_field_matches_word_and_q22_ground_truth` |
| spool のイベント型 | envelope の `event` は JSON オブジェクトとしてデコードし、配列は既存の定型エラーに変換する。 | `spool_event_array_returns_a_redacted_json_error`、`boundary_round_trip_and_version_compatibility` |

S2 は `Config::absolute_input_bytes` を WebSocket のメッセージ上限と `from_wire`、spool の `read_spool_record` に渡す。wire のメッセージ全体と spool の改行を除くレコード全体が対象になる。Minos の `evaluate` は `Result<Judged, JsonInputError>` を返し、事前拒否は判定結果と分けて処理する。

| 再実行 | 結果 |
|---|---|
| `just check` | 終了 0。52 ok、失敗 0、Docker 専用 1 件は別入口。fmt、Clippy、Artemis 依存検査、cargo-deny も通過。 |
| `just check-data` | 終了 0。ID・署名は Tao 200,000、literal 0、復号失敗 0、検証失敗 0。20,000 件の標準欄で従来の 6 語は引き続き真値と一致し、q22 は **44/44 件**で結果集合も一致した。真値には VS16 付きの投稿 17 件を含む。 |
| `just check-strfry` | 終了 0。Docker fork 4cd3cf6 への保存・読み戻しを実行し、1 件成功。 |
| 設定の起動試験 | `absolute_input_bytes = 1` の設定で `argus serve` を起動し、定型エラーで終了 1。 |
