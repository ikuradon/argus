# 本番ホストの Alloy に渡す案

`scrape.alloy` の送出先を既存の中央の remote-write receiver に合わせる。
共有 Traefik の既存 scrape で router 指標が届く場合は、その経路を使う。
新規 scrape が必要な場合は、共有 Traefik の実コンテナと内部 metrics ポートを確認し、
serve と同じ方式でホストループバック `19191` に中継する。
5xx は HTTP の親 router と WS router で集計し、親と子で同じ失敗を二重に数えない。
検索 p95 は HTTP の search 子 router の成功応答から取る。
`alerts.yaml` は 中央の Mimir テナントの ruler に取り込む。
ルールの検証には `promtool check rules deploy/alloy/{alerts,public-alerts}.yaml` を使う。
metadata の整合性チェック（D45）には `ArgusMetaIntegrityCheckFailed`（失敗は即時）と
`ArgusMetaIntegrityCheckStale`（最後の成功が 3 日より古い）がある。陽性と陰性の試験は
`meta-check-alerts.test.yaml`（`promtool test rules`）。手順は `docs/runbook.md` の
「The scheduled integrity check」。

日次の書き出し（D49、`docs/runbook.md` の「日次の書き出し」）には `ArgusMetaExportFailed`、
`ArgusMetaExportStale`（36 時間）、`ArgusR2MetaExportStale`（48 時間、または指標が 1 日ない）がある。最後のものは
ホスト側の `r2-meta-export.sh` が `/run/argus-metrics/argus-r2-meta-export.prom` に書く指標を使う。
試験は `meta-export-alerts.test.yaml`。

## 公開経路の合成監視

本番ホストの外から DNS、公開 TLS、ルーティングを通す Alloy に `public-probe.alloy` を置き、
`argus-public-probe.yaml` を `/etc/alloy/argus-public-probe.yaml` に置く。
受信先を中央の receiver に合わせる。NIP-11 は MIME と NIP-50、検索は JSON の hits と世代を
確認する。リダイレクトは追わず、TLS の信頼チェーンとホスト名を検証する。
固定の job 名を `probe_success` で確認してから、公開中だけ Mimir に
`public-alerts.yaml` を有効化する。ルーターの消失・共有 wildcard への誤ルーティング・
probe 系列の消失も発報する。意図した非公開期間はこの規則を無効化する。
外向きプローブには固定の検索語を使い、利用者の値を渡さない。

## serve の metrics

Argus は `127.0.0.1:9090` に bind する。ホスト上の root 管理の systemd socket で
`ListenStream=127.0.0.1:19190`、`Accept=yes` を設定する。
対応するテンプレートサービスを `StandardInput=socket`、`StandardOutput=socket`、
`RuntimeMaxSec=5s` とし、root 管理のスクリプトを `ExecStart` に指定する。
以下の中継はホスト側の `nsenter` と `socat` を使う。

```sh
#!/bin/sh
set -eu
pid=$(docker inspect --format '{{.State.Pid}}' <project>-serve-1)
test "$pid" -gt 1
exec nsenter --target "$pid" --net socat STDIO TCP4:127.0.0.1:9090
```

ホストローカルの Alloy で `curl -fsS http://127.0.0.1:19190/metrics` を確認する。
Alloy に Docker socket の権限を渡さず、socket とスクリプトの設置先を root 管理にする。
serve 停止後に scrape が失敗することも確認する。

## ingest の metrics

root 管理の 30 秒周期の timer で、`state/ingest.prom` を
`/run/argus-metrics/ingest.prom` に元の mtime を保って原子的に写す。
出力先は root 所有で Alloy が読める専用ディレクトリとする。例は以下のとおり。

```sh
#!/bin/sh
set -eu
source=<deploy-dir>/state/ingest.prom
install -d -m 0755 /run/argus-metrics
test -f "$source" || exit 0
tmp=$(mktemp /run/argus-metrics/.ingest.XXXXXX)
trap 'rm -f -- "$tmp"' EXIT
mtime=$(setpriv --reuid=23101 --regid=23101 --clear-groups stat -c %Y -- "$source")
setpriv --reuid=23101 --regid=23101 --clear-groups cat -- "$source" > "$tmp"
touch -m -d "@$mtime" "$tmp"
chmod 0644 "$tmp"
mv -f -- "$tmp" /run/argus-metrics/ingest.prom
```

週次の停止済みストア検査（`deploy/maintenance/weekly-meta-check.sh`、docs/runbook.md の
"The weekly maintenance step"）は、同じ `/run/argus-metrics` に `argus-maintenance.prom` を原子的に書く
（`argus_maintenance_meta_check_*`）。ingest が止まっている間は `argus_maintenance_meta_check_in_progress`
が 1 になり、最長 30 分だけ `ArgusIngestStopped`・`ArgusLastEventOld`・`ArgusReaderOld` を抑える。
失敗は `ArgusMaintenanceMetaCheckFailed`、8 日以上の未実施は `ArgusMaintenanceMetaCheckMissed` が出す。
停止時も時刻を更新しないため、scrape 自体が成功していても mtime で検出できる。
導入時に実際の `node_textfile_mtime_seconds{file=...}` の値を確かめ、
名前が異なる場合はルールと揃える。backfill は spool の `backfill.prom` を
実行中に見る。規則の同期期限は毎時照合を対象とする。
`window="daily"` と `window="monthly"` の最終成功もダッシュボードに載せる。
reader age は保持中の最古の reader の年齢で、更新のない期間にも増える。
安全モードと ingest 停止は同時に発報することがある。

## argus-mirror の metrics と OpenSearch の規則

検索を OpenSearch で動かすときだけ使う（`docs/runbook-opensearch.md`）。`argus-mirror` は
内部ネットワークだけで `19191` を待つので、serve と同じ形の systemd socket で
`ListenStream=127.0.0.1:19192` を受け、コンテナの netns の `127.0.0.1:19191` へ中継する。
コンテナの指定には名前ではなく Compose の問い合わせを使う。

```sh
#!/bin/sh
set -eu
cd <配備ディレクトリ>
pid=$(docker inspect --format '{{.State.Pid}}' "$(docker compose --profile search ps -q argus-mirror)")
test "$pid" -gt 1
exec nsenter --target "$pid" --net socat STDIO TCP4:127.0.0.1:19191
```

`opensearch-alerts.yaml` は backfill の完了後に ruler へ取り込み、戻すときは先に外す。
試験は `opensearch-alerts.test.yaml`（`promtool test rules`）。ヒープと GC には指標がないので、
ダッシュボードには `argus_mirror_lag_seconds`・`argus_mirror_opensearch_up`・
`argus_serve_os_errors_total`・`argus_serve_mirror_behind` と、ホストのメモリ PSI・iowait・
ディスク読み出しを並べ、ヒープと GC は runbook の `_nodes/stats` で見る。

## ラベルとログ

固定の job、site、router、source、処理区分、HTTP status を使う。
利用者 IP、URL、パス、query、著者鍵、本文、REQ の購読 ID をラベルへ変換しない。
Traefik の公開ルーターは access log と tracing を無効にする。
Loki へは Argus の構造化 stdout を既存のコンテナ収集で送り、
サービス名で絞る。write policy、承認・退避ファイル、DNS の質問ログを収集元に加えない。
canary と利用者 IP 等を Mimir/Loki の実収集結果でも確認する。

- [Grafana Alloy の textfile collector](https://grafana.com/docs/alloy/latest/reference/components/prometheus/prometheus.exporter.unix/)
- [Traefik のルーター単位の観測設定](https://doc.traefik.io/traefik/v3.4/reference/routing-configuration/http/router/observability/)
