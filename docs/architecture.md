# Argus の構成とデータの流れ

Argus は上流の Nostr リレーの投稿を写し取り、全文検索を NIP-50 の REQ・NIP-45 の
COUNT・HTTP の API・WebUI で提供する。検索の中身は OpenSearch（Sudachi と ICU の解析）で、
リアルタイム検索は OpenSearch の percolator で照合する。Argus の WebSocket は、検索以外の文を
背後のリレーへ中継する入口にもなる。

配備は Docker Compose だけで、手順は [運用ガイド](operations.md)、設定は [設定の一覧](configuration.md)、
外から見た契約は [API](api.md) と [検索文法](query-grammar.md)。

## 1. 全体像

```text
                 上流のリレー（取り込み元）
                   │  REQ・COUNT・NEG（NIP-77）           ▲ 検索以外の文（入口）
                   ▼                                      │
 ┌──────────────── ingest ─────────────────┐      ┌───── serve ─────────────────────┐
 │ Artemis（収集）→ Minos（判定）            │      │ HTTP API・NIP-11・WebUI（8080）  │
 │   → Panoptes（書き手）                    │      │ WebSocket: NIP-50・NIP-45・入口  │
 │       meta.redb（メタデータ・墓標）       │      │   （8081）                       │
 │       作業索引 → 公開世代（snapshots/）───┼──┬──▶│ 採用世代で元イベントを引き直す   │
 │       日次の書き出し（バックアップ）      │  │   │ OpenSearch で検索・percolate     │
 └──────────────────────────────────────────┘  │   └──────────────┬──────────────────┘
        ▲ spool（JSONL）                       │                  │
   backfill（一回限り）                        ▼                  ▼
                                      argus-mirror ──────▶ OpenSearch
                                      （公開世代を写す）    argus-events・argus-live
                                                           ・argus-mirror-state
```

| サービス（Compose） | コマンド | 役割 |
| --- | --- | --- |
| `ingest` | `argus ingest` | 取り込み元との同期、判定、書き込み、世代の公開、日次の書き出し、週次の検査 |
| `serve` | `argus serve` | HTTP・WebSocket の窓口。検索、COUNT、live 配信、WebUI、入口、NIP-05 の解決 |
| `opensearch` | OpenSearch 3.5 + Sudachi・ICU | 検索の索引と live の percolator。内部ネットワークだけ |
| `argus-mirror` | `argus mirror` | 公開世代を OpenSearch に写し続ける |
| `backfill` | `argus backfill` | 一回限りの取り寄せ（期間を指定して取り込み元から、または JSONL から spool へ） |

ほかのサブコマンド: `argus meta-check`（停止したストアの検査）、`argus meta-migrate`（メタデータの
schema の移行）。`serve` と `ingest` には別名 `pythia`・`panoptes` がある。

## 2. ingest: 取り込みと同期

ingest は一つのプロセスで、データディレクトリ（`data_dir`、コンテナでは `/var/lib/argus`）を
ロック（`.ingest.lock`）して一人で書く。

### 2.1 三つの段

- **Artemis（収集）**: `[[sources]]` の取り込み元ごとに WebSocket で購読し、取り込み対象の kind
  （0、1、20、42、1111、30023 のうち設定したもの）と kind 5（削除依頼）を受ける。受信は
  `absolute_input_bytes` で制限する。要求の数と受けるイベントの数はソースごとのレートで抑える。
  spool（`backfill` が書く JSONL）も入力の一つ。
- **Minos（判定）**: 署名と ID（authenticity）、未来の時刻、大きさ（`[size_limits]`。kind 5 には
  適用しない）、kind、拒否リスト（denylist）の順に判定する。判定の列の版は記録に残る。
- **Panoptes（書き手）**: 判定を通ったイベントをバッチ（`batch_events` 件か `batch_millis`）で
  作業索引と `meta.redb` に書き、世代として公開する。

### 2.2 保存するもの

| 場所（`data_dir` の下） | 中身 |
| --- | --- |
| `meta.redb` | メタデータ（schema 2）: 出どころ（どのソースが持っているか）、kind 5 の墓標（対象の ID・アドレスごと）とソースごとの kind 5 の ID、拒否の記録、照合の状態、ジャーナル |
| `index/` | 作業索引（tantivy）。イベントの原本と属性を持つ |
| `snapshots/` | 公開した世代（作業索引の読み取り専用の写し）と `CURRENT` |
| `spool/` | backfill が置く JSONL と消化位置 |
| `ingest.prom` | ingest の指標（`/metrics` で答える） |
| `meta-check.json`・`weekly-check.json` | 停止したストアの検査の記録、週次の検査の状態 |
| `reconcile-pending/`・`reconcile-approvals/` | 消去の上限で保留した窓と、その承認 |

tantivy は今もイベントの保存と公開世代の形式として使っている（§6）。

### 2.3 公開世代

Panoptes はバッチを確定するたびに作業索引の写しを `snapshots/<番号>/` に置き、`CURRENT` を
原子的に書き換える。世代は `{store_id, batch}` で表し、`store_id` はストアの系列（作り直すと
変わる）。古い世代は `snapshot_retention_seconds`（既定 600 秒）だけ残す。serve と argus-mirror は
`snapshots/` を読み取り専用でマウントし、`CURRENT` を毎秒読んで新しい世代を採用する。

### 2.4 同期の仕組み

- **ライブ**: 各ソースを購読し続ける。再接続のたびに、設定した窓（`window_seconds`、既定 30 日、
  イベントの時刻で数える）を取り戻す。
- **照合**: 時間の窓ごとに、上流の件数（COUNT）と ID の集合（Negentropy、NIP-77）を手元と
  突き合わせる。毎時に直近 1 日、日次に直近 30 日、月次に全期間（`monthly_night_utc` の夜間枠
  だけ）。足りない ID は 1 回 500 件以下の REQ で取り寄せる。大きすぎる窓は半分に分ける。
- **起動時の kind 5 の履歴**: 各ソースの kind 5 の全履歴を、新しい順のページで一度だけ読む。読み
  終わるまで起動のフェンスが閉じ、何も公開しない（読み終えた範囲は記録し、途中で止めても続きから）。
- **削除依頼（kind 5）**: 受けた削除はすべて反映する。対象の ID・アドレスごとの墓標を記録し、
  対象を索引から消し、以後に届く対象を入れない。
- **上流からの消去（管理者の削除）**: 照合で上流に無くなった ID は、そのソースの出どころを外し、
  出どころが一つも残らなければ索引から消す。不在の判定には、ID を指定した REQ が `req_limit`
  件まで必ず返るという取り込み元との約束を使う（無ければ保留）。
- **消去のブレーキ**: 1 つの窓の消去の候補が `max(10, 窓の件数の 1%)` を超えたら消さずに保留し、
  運用者の承認を待つ（[運用ガイド §7.3](operations.md#73-消去の上限の承認)）。
- **不正な写し**: 復号できない、または ID・署名が合わない写しは隔離して数えるだけで、窓や接続を
  止めない。ID を指定して取り寄せた写しの署名が不正なときだけ、`(ID, ソース)` を 7 日間拒否として
  記録する。

### 2.5 保守

- **日次の書き出し**: UTC の 1 日に 1 回、`meta.redb` の内容を zstd で圧縮した JSONL と manifest に
  書き出す（`backup_dir`）。新しい 7 世代と週ごとの 4 世代を残す。
- **週次の停止済みストアの検査**: `[weekly_meta_check]` の曜日の夜間枠に、ingest が自分を止め、
  `meta.redb` の写しを完全に検査して、起動し直す。動いている ingest は完全な検査をしない。
- **安全モード**: メタデータの破損などを見つけると、書かずに止まる（`SAFE_MODE`、
  `argus_ingest_safe_mode 1`）。自動では解除しない。

## 3. argus-mirror: OpenSearch への写し

argus-mirror は公開世代を読み取り専用で読み、OpenSearch の索引を同じ内容に保つ。ingest は
mirror も OpenSearch も知らない。

| OpenSearch の索引 | 中身 |
| --- | --- |
| `argus-events-v<N>`（別名 `argus-events`） | イベントの文書。本文は二つの解析にかける: 照合用の `gram`（NFKC_Casefold、カタカナをひらがなに、記号で区切り、ICU の語分割と CJK の 2 文字組）と、スコア用の Sudachi（モード A） |
| `argus-mirror-state` | mirror がどの `store_id` のどの位置（`max_seq`）まで写したか、と更新時刻 |
| `argus-live` | serve が live の照合に使う percolator（serve が起動ごとに作る） |

- **流し込み（backfill）**: 索引が無ければ作り、現行の世代全体を流し込む。途中で止めても続きから。
- **追従**: 新しい世代の差分を写す。OpenSearch に書けない間は待ち、つながったら続ける。止まって
  いた間に世代が消えていれば、ID の突き合わせをやり直す。
- **作り直し**: ストアが入れ替わった（`store_id` の変化）、過去に戻った、mapping の版が変わった
  ときは、次の版の索引を作り、追いついてから別名を付け替える。

## 4. serve: 検索と配信

serve は状態を持たない。`snapshots/` を読み取り専用で読み、OpenSearch に問い合わせる。

- **検索**: 検索文を解析し（[検索文法](query-grammar.md)）、OpenSearch で候補を探す。各ヒットは
  採用した世代で ID から引き直し、生きているか、期限（NIP-40）、kind、wire のフィルタを確かめて
  元のイベントを返す。検索の範囲は、mirror が写し終えた位置と serve の採用世代の小さい方まで。
  順序は既定が新しい順、`sort:relevance` でスコア順。
- **live**: `live:true` の REQ は、初回の検索の後も新しい世代を照合して配る。語と引用の照合は
  OpenSearch の percolator（`argus-live`）に任せ、否定・OR・属性・wire のフィルタは serve が評価する。
  mirror が遅れていれば live の REQ を断る。
- **COUNT**（NIP-45）: 検索の条件に一致する件数の目安を OpenSearch で数える。
- **入口**: 検索の無い REQ・COUNT、EVENT、AUTH、NEG などを背後のリレーへ中継する（`upstream_url`）。
- **WebUI**: 組み込みの単一ページ（Svelte 5）。検索は WebSocket の REQ と COUNT だけ（rx-nostr）。
- **NIP-05**: `from:name@domain` の解決だけが外への通信（TCP 443）。宛先は公開のアドレスに限る。

一つの OpenSearch を使う serve は一つだけにする（`argus-live` を起動ごとに作り直すため）。

## 5. ネットワークと監視

Compose は 6 つのネットワークを使う（詳細は [運用ガイド §2](operations.md#2-構成)）。

| ネットワーク | 参加するもの | 用途 |
| --- | --- | --- |
| relay（外部） | ingest、backfill、取り込み元のリレー | 取り込み |
| backend（外部、internal） | 前段のリバースプロキシ、serve | 公開の HTTP と WebSocket |
| edge（外部） | serve | NIP-05 の外向き通信 |
| search（internal） | serve、OpenSearch、argus-mirror | 検索と写し |
| metrics（internal） | ingest、serve、argus-mirror | 指標の scrape |
| upstream（internal） | serve、入口の背後のリレー | 入口の中継 |

指標（Prometheus 形式）は metrics ネットワークの各サービスのアドレスでだけ答える。監視の設定例は
[deploy/alloy/README.md](../deploy/alloy/README.md)。

## 6. tantivy の現状

最初の版は検索を自作のエンジン（tantivy と lindera・UniDic、BM25 の採点）で行っていた。
2026-12-14 の要件定義 v2（[履歴](history/requirements-v2.md)）で検索の中身を OpenSearch に移すと決め、
本番は OpenSearch で動いている。コードの現状:

- **イベントの保存と公開世代は今も tantivy の索引**（`argus-index`、`argus-panoptes`）。mirror は
  そこから OpenSearch に写し、serve は OpenSearch のヒットをそこで引き直す。
- **serve の tantivy 検索バックエンドはコードに残っている。** `[serve] search_backend`
  （環境変数 `ARGUS_SEARCH_BACKEND`）の既定値は今も `tantivy` で、`deploy/compose.yaml` の既定も
  `tantivy`。OpenSearch で動かすには `.env` に `ARGUS_SEARCH_BACKEND=opensearch` を書く
  （[運用ガイド](operations.md) の手順はこれを前提にする）。
- tantivy バックエンドはスコア順だけで（`sort:` を受け付けて無視する）、引用は本文の連続部分文字列で
  比べ、カーソルの形も違う。違いは [API](api.md#8-tantivy-バックエンド旧方式) と
  [検索文法](query-grammar.md) に注記した。自作の採点は廃止すると決めており、このバックエンドは
  取り除く予定。

## 7. crate の一覧

| crate | 役割 |
| --- | --- |
| `argus` | 実行ファイル（サブコマンド） |
| `argus-artemis` | 取り込み元との通信（WebSocket、REQ・COUNT・NEG、レート）と spool の読み取り |
| `argus-minos` | 判定（署名、時刻、大きさ、kind、拒否リスト） |
| `argus-panoptes` | 書き手、公開世代、復旧、書き出し、検査、移行 |
| `argus-ingest` | ingest の本体（照合、起動の kind 5 の履歴、ライブ） |
| `argus-backfill` | backfill |
| `argus-meta` | `meta.redb` の表と schema |
| `argus-rules` | 取り込みと削除の規則（墓標、出どころ、拒否の記録） |
| `argus-index` | tantivy の索引の形式 |
| `argus-text` | 正規化、語の分割、引用の照合（UniDic を含む） |
| `argus-query` | 検索文の解析と正規形 |
| `argus-nostr` | Nostr のイベント、フィルタ、wire、NIP-19、Negentropy |
| `argus-os` | OpenSearch の mapping、文書、問い合わせへの変換、クライアント |
| `argus-mirror` | argus-mirror の本体 |
| `argus-serve` | serve の本体と WebUI の組み込み |
| `argus-obs` | 設定の読み込み、ログ、指標、停止の扱い |
| `argus-proto` | プロセス間で共有する型（serve の設定など） |

`web/` は WebUI（Svelte 5 + Vite + TypeScript）。ビルドした `web/dist` を `argus-serve` が埋め込む。
