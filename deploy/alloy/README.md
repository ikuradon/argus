# 配備先の Alloy に渡す案

`scrape.alloy` の送出先を既存の remote-write receiver に合わせる。Alloy はホストのネットワークで
動かす（`network_mode: host`）。Argus の metrics は Compose の内部の監視用ネットワーク
（`metrics`）にだけあり、ホストはその bridge のゲートウェイのアドレスを持つので、Alloy から
直接届く（[運用ガイド §8](../../docs/operations.md#8-監視)）。
共有 Traefik の既存 scrape で router 指標が届く場合は、その経路を使う。
新規 scrape が必要な場合は、共有 Traefik の metrics の entry point をホストから届くネットワークで
scrape する（公開ポートにはしない）。
5xx は HTTP の親 router と WS router で集計し、親と子で同じ失敗を二重に数えない。
検索 p95 は HTTP の search 子 router の成功応答から取る。
`alerts.yaml` は監視基盤の該当する Mimir テナントの ruler に取り込む。
ルールの検証には `promtool check rules deploy/alloy/{alerts,public-alerts}.yaml` を使う。
metadata の整合性チェックには `ArgusMetaIntegrityCheckFailed`（失敗は即時）と
`ArgusMetaIntegrityCheckStale`（最後の成功が 8 日より古い）がある。陽性と陰性の試験は
`meta-check-alerts.test.yaml`（`promtool test rules`）。手順は
[運用ガイド §6.1](../../docs/operations.md#61-週次の停止済みストアの検査)。

日次の書き出し（[運用ガイド §6.3](../../docs/operations.md#63-日次の書き出し)）には `ArgusMetaExportFailed`、
`ArgusMetaExportStale`（36 時間）、`ArgusR2MetaExportStale`（48 時間、または指標が 1 日ない）がある。最後のものは
R2 への複製ジョブ（`deploy/maintenance/r2-meta-export.sh`）が書く指標を使う。このジョブは任意で、
動かすときに指標を scrape に載せてからこの規則を取り込む（[運用ガイド §6.4](../../docs/operations.md#64-r2-への複製ジョブの例)）。
試験は `meta-export-alerts.test.yaml`。

## 公開経路の合成監視

配備先のホストの外から DNS、公開 TLS、ルーティングを通す Alloy に `public-probe.alloy` を置き、
`argus-public-probe.yaml` を `/etc/alloy/argus-public-probe.yaml` に置く。
受信先を監視基盤に合わせる。NIP-11 は MIME と NIP-50、検索は JSON の hits と世代を
確認する。リダイレクトは追わず、TLS の信頼チェーンとホスト名を検証する。
固定の job 名を `probe_success` で確認してから、公開中だけ Mimir に
`public-alerts.yaml` を有効化する。ルーターの消失・共有 wildcard への誤ルーティング・
probe 系列の消失も発報する。意図した非公開期間はこの規則を無効化する。
外向きプローブには固定の検索語を使い、利用者の値を渡さない。

## Argus の metrics の届き方

| job | 待受（既定値） | 中身 |
| --- | --- | --- |
| `argus-serve` | `<ARGUS_SERVE_METRICS_IP>:9090` | serve の指標。serve はこのアドレスだけで待ち受ける（公開の待ち受けは backend のアドレス） |
| `argus-ingest` | `<ARGUS_INGEST_METRICS_IP>:9091` | ingest が最後に書いた `ingest.prom`、その書き込み時刻 `argus_ingest_metrics_file_mtime_seconds`、週次検査の `argus_maintenance_*`、ingest の中の mirror の `argus_mirror_*` |
| `argus-scorer` | `<ARGUS_SCORER_METRICS_IP>:9092` | 採点係の `argus_scorer_*`（[運用ガイド §5.8](../../docs/operations.md#58-採点係scorer)） |

アドレスは `.env` の `ARGUS_METRICS_SUBNET`・`ARGUS_METRICS_GATEWAY_IP`・`ARGUS_SERVE_METRICS_IP`・
`ARGUS_INGEST_METRICS_IP` で変えられる（serve は `argus.toml` の
`metrics_listen` も合わせる）。Alloy に Docker socket の権限は要らない。ホストから
`curl -fsS http://<ARGUS_SERVE_METRICS_IP>:9090/metrics` のように確かめる。serve を止めると scrape が失敗する
（`up == 0`）ことも確かめる。

ingest の停止は `argus_ingest_metrics_file_mtime_seconds` が進まないこと（ingest が書けなくなった）と
`up{job="argus-ingest"} == 0`（ingest のプロセスがない）の両方で `ArgusIngestStopped` が拾う。

週次の停止済みストア検査は ingest 自身が行う（[運用ガイド §6.1](../../docs/operations.md#61-週次の停止済みストアの検査)）。
ingest が止まっている間は `argus_maintenance_meta_check_in_progress` が 1 になり、最長 30 分だけ
`ArgusIngestStopped`・`ArgusLastEventOld` を抑える。検査の間も新しい ingest の
プロセスが `/metrics` に答えるので、この値は検査中も見える。失敗は `ArgusMaintenanceMetaCheckFailed`、
8 日以上の未実施は `ArgusMaintenanceMetaCheckMissed` が出す。状態はデータディレクトリの
`weekly-check.json` にあり、再起動しても消えない。backfill は spool の `backfill.prom` を
実行中に見る。規則の同期期限は毎時照合を対象とする。
`window="daily"` と `window="monthly"` の最終成功もダッシュボードに載せる。
安全モードと ingest 停止は同時に発報することがある。

## mirror の metrics と OpenSearch の規則

OpenSearch を動かすときに使う（[運用ガイド §8](../../docs/operations.md#8-監視)）。mirror は ingest の中で動き、
その指標は ingest の `/metrics`（job `argus-ingest`）に出る。`ArgusMirrorDown` は mirror の作り直しが 15 分に
3 回以上か、mirror の指標そのものが無い（OpenSearch の URL を渡していない ingest）ときに出る。

events.redb の写しとジャーナルの保管は `alerts.yaml` の `ArgusEventsCopyStale`（36 時間成功が無い、
または一度も無い）と `ArgusJournalArchiveLarge`（保管が 4 GiB を超えた、書き込みの失敗、記録の欠け）が見る。
試験は `events-alerts.test.yaml`。

`ArgusVanishRequestsUnread`（消去要求 NIP-62 を 2 日以上読めていない情報源がある）は `alerts.yaml` にあり、
試験は `vanish-alerts.test.yaml`。`[vanish] mode = "off"` の間は系列がなく、鳴らない。

`opensearch-alerts.yaml` は索引の流し込みの完了後に ruler へ取り込み、計画した停止の間は抑える。
試験は `opensearch-alerts.test.yaml`（`promtool test rules`）。`ArgusOpenSearchMemory`（コンテナの anon が
2.5 GiB を 10 分超える）と `ArgusOpenSearchMemoryUnknown`（その指標が 5 分を超えて古いか無い）は、OpenSearch の
healthcheck が書く cgroup の値を ingest の `/metrics` から見る（運用ガイド §5.5）。ヒープと GC には指標がないので、
ダッシュボードには `argus_mirror_lag_seconds`・`argus_mirror_opensearch_up`・
`argus_serve_os_errors_total`・`argus_serve_mirror_behind` と、ホストのメモリ PSI・iowait・
ディスク読み出しを並べ、ヒープと GC は `_nodes/stats`（[運用ガイド §8.3](../../docs/operations.md#83-opensearch-とホストの資源)）で見る。

## 採点係の規則

`scorer-alerts.yaml`（試験は `scorer-alerts.test.yaml`）: `ArgusScorerDown`（10 分 scrape できないか
`argus_scorer_up` が 0）、`ArgusScorerStalled`（ループの一巡が 15 分始まらないまま 10 分。healthcheck と同じ
境界）、`ArgusScorerNewLaneFlooded`（flood cap が 6 時間続けて毎時跳ぶ: 新着に追いつかない）、
`ArgusScorerSpoolFull`（spool が満杯で採点係が 30 分止まる）、`ArgusScorerRestarting`（1 時間に 3 回以上起動し直す）、`ArgusScorerErrors`（失敗が 30 分 2 割を超える）、
`ArgusScoreSpoolStuck`（30 分の間 spool が空にならず、ingest が 1 件も取らない）。採点係を入れたら
ruler に取り込む。OpenSearch のコンテナのメモリ（design §8.3）は `opensearch-alerts.yaml` にある。

## ラベルとログ

固定の job、site、router、source、処理区分、HTTP status を使う。
利用者 IP、URL、パス、query、著者鍵、本文、REQ の購読 ID をラベルへ変換しない。
Traefik の公開ルーターは access log と tracing を無効にする。
Loki へは Argus の構造化 stdout を既存のコンテナ収集で送り、
サービス名で絞る。write policy、承認・退避ファイル、DNS の質問ログを収集元に加えない。
canary と利用者 IP 等を Mimir/Loki の実収集結果でも確認する。

- [Grafana Alloy の textfile collector](https://grafana.com/docs/alloy/latest/reference/components/prometheus/prometheus.exporter.unix/)
- [Traefik のルーター単位の観測設定](https://doc.traefik.io/traefik/v3.4/reference/routing-configuration/http/router/observability/)
