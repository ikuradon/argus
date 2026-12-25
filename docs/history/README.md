# 設計と報告の履歴

Argus を作る途中の計画、設計、報告、計測の記録。内容は書いた時点のままで、今の動きとは違う
ところがある（リンクの行き先だけは移動に合わせて直した）。今の動きは [docs/](../) の文書が正しい。

- 時期: 最初に書いた日（最後に直した日）。どれも 2026 年。
- 状態: **現役**＝書いてある仕組みが今も動いている（細部は後の変更がありうる）。**一部置換**＝一部が後の
  決定で変わった。**置換済み**＝後の決定や文書に置き換わった。
- 最初の版は検索を自作のエンジン（tantivy、lindera・UniDic、BM25）で行っていた（S0a〜S5）。2026-12-14 の
  要件定義 v2 で検索の中身を OpenSearch に、12-18 にイベントの正本を events.redb に移し、12-25 に
  自作のエンジンのコード（`argus-index`、辞書、`argus events-migrate`、当時の計測の道具）を取り除いた。

## 計画と要件

| 文書 | 時期・段階 | 状態 | 内容 |
| --- | --- | --- | --- |
| [plan.md](plan.md) | 12-02（12-17）・計画 | 一部置換 | 最初の計画書（成功条件 C1〜、決定 D1〜、段階 S0〜S5）。検索の中身と意味検索の部分は要件定義 v2 で置換 |
| [requirements-v2.md](requirements-v2.md) | 12-14（12-17）・要件定義 v2 | 現役 | ゼロからの要件と方式の比較。OpenSearch を採る決定の根拠 |
| [requirements-v2-bench/](requirements-v2-bench/README.md) | 12-14・要件定義 v2 | 記録 | 上の比較に使った使い捨ての計測コード |

## S0a: 試作（PoC）

| 文書 | 時期・段階 | 状態 | 内容 |
| --- | --- | --- | --- |
| [spike-report.md](spike-report.md) | 12-03（12-17）・S0a | 置換済み | PoC のまとめ（索引、置き場所、埋め込み） |
| [spike/index-storage.md](spike/index-storage.md) | 12-03・S0a | 置換済み | 索引の方式、置き場所、同期の推奨 |
| [spike/ml-vectors.md](spike/ml-vectors.md) | 12-03・S0a | 置換済み | 埋め込みとベクトル索引の計測（意味検索は未実装） |
| [spike/qa-index-keyword.md](spike/qa-index-keyword.md) | 12-03・S0a | 置換済み | 索引の検証と日本語の判定 |
| [spike/qa-embedding-remeasure.md](spike/qa-embedding-remeasure.md) | 12-03・S0a | 置換済み | 埋め込みの測り直し |
| [spike/qa-semantic-judge.md](spike/qa-semantic-judge.md) | 12-03・S0a | 置換済み | 意味検索のブラインド判定 |

## S1〜S2: 取り込みと同期

| 文書 | 時期・段階 | 状態 | 内容 |
| --- | --- | --- | --- |
| [s1-report.md](s1-report.md) | 12-03（12-17）・S1 | 一部置換 | crate の構成、tantivy の索引、判定の土台 |
| [s2a-report.md](s2a-report.md) | 12-03（12-07）・S2a | 現役 | 書き手、復旧、spool |
| [s2b-report.md](s2b-report.md) | 12-03・S2b | 現役 | 収集と同期（ライブ、照合、削除） |
| [s2b-tests.md](s2b-tests.md) | 12-03（12-17）・S2b | 現役 | S2b の試験 |
| [s2c-design.md](s2c-design.md) | 12-04（12-08）・S2c | 現役 | ingest の可用性の設計 |
| [s2c-report.md](s2c-report.md) | 12-04・S2c | 現役 | 同じく実装と検証 |
| [ids-protocol-investigation.md](ids-protocol-investigation.md) | 12-06（12-07）・調査 | 記録 | 起動時の kind 5 の `ids_protocol` の調査 |
| [shutdown-report.md](shutdown-report.md) | 12-07（12-17）・ingest | 一部置換 | 停止とメタデータの開き方。動いている ingest の中の定期検査は §13 の改訂（週次の停止済みストアの検査）で置換 |
| [schema2.md](schema2.md) | 12-08・ingest | 現役 | `meta.redb` の schema 2（対象ごとの墓標、ソースごとの kind 5 の ID） |
| [kind5-walk.md](kind5-walk.md) | 12-08・ingest | 現役 | 起動時の kind 5 の履歴を新しい順に読む方式 |
| [invalid-rule.md](invalid-rule.md) | 12-08・ingest | 現役 | 写しを `Invalid` として記録する条件 |
| [meta-export.md](meta-export.md) | 12-08・ingest | 現役 | 日次の書き出し（形式、保持、復元、計測） |

## S3〜S3R: キーワード検索と公開の準備（自作エンジン）

| 文書 | 時期・段階 | 状態 | 内容 |
| --- | --- | --- | --- |
| [s3-design.md](s3-design.md) | 12-03（12-17）・S3 | 一部置換 | キーワード検索と NIP-50 の設計。索引と順位（tantivy）は OpenSearch で置換、NIP-50・NIP-05 の規則は現役 |
| [s3-report.md](s3-report.md) | 12-04・S3 | 一部置換 | 同じく実装報告 |
| [s3r-code-design.md](s3r-code-design.md) | 12-04（12-17）・S3R | 一部置換 | serve の送出、live の障害分離、計測の設計 |
| [s3r-code-report.md](s3r-code-report.md) | 12-04・S3R | 一部置換 | 同じく実装とローカルの検証 |
| [s3r-o1-report.md](s3r-o1-report.md) | 12-04（12-05）・S3R | 記録 | 大きな live の世代での配送の修正 |
| [s3r-gate-fix-report.md](s3r-gate-fix-report.md) | 12-05・S3R | 記録 | 公開前の指摘（受け付けと寿命）への対応 |
| [s3r-limits-design.md](s3r-limits-design.md) | 12-05（12-17）・S3R | 一部置換 | 接続と購読の上限の設計（値は後に変更。今は [設定](../configuration.md)） |
| [s3r-limits-report.md](s3r-limits-report.md) | 12-05（12-17）・S3R | 一部置換 | 同じく計測と変更の報告 |
| [s3r-live-optin-design.md](s3r-live-optin-design.md) | 12-05（12-17）・S3R | 現役 | リアルタイム検索を `live:true` の opt-in にする設計と WebSocket の復旧 |
| [s3r-deploy-report.md](s3r-deploy-report.md) | 12-04（12-17）・S3R | 置換済み | 最初の配備の成果物（ホストの設定など）。Docker だけの配備に置換 |
| [runbook.md](runbook.md) | 12-04（12-17）・S3R〜 | 置換済み | 旧い配備・運用の手順書（自作エンジンの時期）。[運用ガイド](../operations.md) に置換 |
| [runbook-opensearch.md](runbook-opensearch.md) | 12-14（12-17）・要件定義 v2 | 置換済み | tantivy から OpenSearch へ切り替える手順と戻し方（実施済み）。[運用ガイド](../operations.md) に置換 |

## S5〜v3: WebUI と API

| 文書 | 時期・段階 | 状態 | 内容 |
| --- | --- | --- | --- |
| [s5-design.md](s5-design.md) | 12-06（12-17）・S5 | 一部置換 | 最初の WebUI の設計と試験の一覧（配信と安全の規則は現役、画面と検索の流れは v3 で置換） |
| [s5-report.md](s5-report.md) | 12-06・S5 | 置換済み | 最初の WebUI の実装報告。画面写しは [s5-screens/](s5-screens/) |
| [v3-ui-design.md](v3-ui-design.md) | 12-17・v3 | 現役 | WebUI・API・入口の作り直し（共有 URL、REQ のタイムライン、文法 v3、COUNT、入口） |

## 開発の道具

| 文書 | 時期・段階 | 状態 | 内容 |
| --- | --- | --- | --- |
| [formatting-migration.md](formatting-migration.md) | 12-06・整形 | 記録 | Rust・WebUI 以外の整形を入れたときのコミットと検証。今のルールは [整形](../formatting.md) |

## 履歴から外したもの

| 以前の文書 | 理由 |
| --- | --- |
| `docs/production.md` | 配備の構成の説明。内容はすべて [運用ガイド](../operations.md) と [構成](../architecture.md) に移した |
| `docs/ops/denylist.md` | 拒否リストの作り方。内容は [運用ガイド §7.1](../operations.md#71-拒否リスト) に移した |
