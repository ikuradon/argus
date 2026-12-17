# Argus の運用ガイド

Argus を Docker Compose で配備し、更新し、戻し、守り、見張るための手順。仕組みは
[構成](architecture.md)、設定のキーは [設定の一覧](configuration.md)、外への契約は [API](api.md)。

- 山括弧（`<配備ディレクトリ>`、`<公開ホスト名>` など）は配備先ごとの値に置き換える。アドレスは
  `.env` の変数名で書く（既定値は `deploy/compose.yaml` の例の値）。
- コマンドは配備ディレクトリ（`compose.yaml`・`argus.toml`・`.env`・`opensearch/` を置いた場所）で、
  root として実行する（`state/` は UID 23101 の所有でモード 0750）。
- `opensearch` は Compose のプロファイル `search` にある。全体を扱うコマンドには `--profile search` を付ける。
  OpenSearch への写し（mirror）は R3 から ingest の中で動く（別のサービス `argus-mirror` は無い）。
- イベントの正本は ingest の `state/events.redb`（R3 から。それまでの作業索引 `state/index` と公開世代
  `state/snapshots` は R3 の戻しのために残すだけで、R3 の ingest は読みも書きもしない）。
- serve は OpenSearch だけで検索する（events の alias と mirror の state を読む）。
  `ARGUS_SEARCH_BACKEND` は要らない（`tantivy` を渡すと serve は起動しない。[構成 §6](architecture.md#6-tantivy-の現状)）。

## 1. 原則

- **Docker だけで動かす。** ホストに Argus 用の systemd unit、timer、cron、常駐のスクリプトを置かない。
  定期の仕事（照合、日次の書き出し、週次の検査）はすべて ingest のプロセスの中で動く。
  `docker compose --profile search up -d` で全体ができ、ホストの再起動の後も restart policy
  （`unless-stopped`）だけで同じ状態に戻る。
- **ingest は猶予を付けて止める。** `docker kill`、`-t 0`、`docker compose down -t 0` を ingest に使わない。
  `meta.redb` が閉じられず、次の起動が写しの全検査の経路（数分）になる（[§5.1](#51-ingest-を止める)）。
- **ingest を更新する前に停止したストアを検査する**（`just meta-check`、[§5.2](#52-ingest-を更新する)）。
- **一つの OpenSearch に向ける serve は一つだけ。** serve は live の percolator 索引 `argus-live` を
  起動ごとに作り直すので、検証用の serve や試験を本番の OpenSearch に向けると互いに作り直し続け、
  live の配信が止まりがちになる。
- **新しいキーを足したイメージから戻すときは、先にそのキーを設定から外す**（古い版は知らないキーで
  起動しない）。

## 2. 構成

### 2.1 サービス

| サービス | 起動 | 実行ユーザー | ネットワーク | 停止の猶予 |
| --- | --- | --- | --- | --- |
| `ingest` | 常時 | 23101:23101 | relay、search、metrics | 60 秒（自分の上限 45 秒） |
| `serve` | 常時 | 23102:23102 | backend、edge、search、metrics、upstream | 30 秒（自分の上限 20 秒） |
| `opensearch` | `--profile search` | イメージの既定 | search | 60 秒 |
| `backfill` | `--profile night` の一回限り | 23101:23101 | relay | 60 秒 |
| `events-migrate` | `--profile migrate` の一回限り（R3 の変換） | 23101:23101 | なし | 60 秒 |

どのサービスも capability を持たず、`no-new-privileges`、`ipc: private`、`init: true`。ログは
json-file（10 MB × 3）。Argus のサービスはルートファイルシステムも読み取り専用。spool のファイルは
モード 0600 で作るので、ingest と backfill は同じ UID を使い、backfill は spool だけをマウントする。

再起動の扱い:

- **ingest**: 起動のたびに `meta.redb` の閉じ方を確かめ、きれいに閉じていなければ写しの全検査を
  経て開く。バックアップ用ボリュームがマウントされていない（marker が読めない）と起動しない
  （`ArgusIngestStopped`）。マウントしてから `docker compose up -d ingest`。ingest の中の mirror
  （events.redb から OpenSearch への写し）は OpenSearch が応答しなくても ingest を止めず、最大 30 秒
  間隔で再試行する。mirror のスレッドが落ちたら ingest が作り直す（`argus_mirror_restarts_total`）。
- **serve**: 状態を持たないので、いつ起動し直してもよい。設定が不正なら起動せず、理由がログに出る。

### 2.2 ネットワーク

| 名前 | 種類 | 参加するもの | 用途 |
| --- | --- | --- | --- |
| relay | 外部（`ARGUS_RELAY_NETWORK`） | ingest、backfill、取り込み元のリレー | 取り込み |
| edge | 外部（`ARGUS_EDGE_NETWORK`）、外へ出られる | serve | NIP-05 の外向き通信。serve の既定の経路 |
| backend | 外部（`ARGUS_BACKEND_NETWORK`）、internal | 前段のリバースプロキシ、serve | 公開の HTTP（8080）と WebSocket（8081） |
| search | Compose が作る、internal、ホストのアドレスなし（`isolated`） | serve、OpenSearch、ingest | 検索と写し |
| metrics | Compose が作る、internal | ingest、serve | 指標の scrape。ホストはゲートウェイのアドレスを持つ |
| upstream | Compose が作る（固定の名前 `ARGUS_UPSTREAM_NETWORK`）、internal、`isolated` | serve、入口の背後のリレー | 入口の中継 |

- backend に参加するのは前段のリバースプロキシと serve だけにする。edge・upstream を serve と共有する
  コンテナは信頼できるものに限る。XFF は `trusted_proxies` のプロキシからだけ信じる。
- metrics の指標は、各サービスがこのネットワークの自分のアドレスだけで待ち受ける。ホストのネットワークで
  動く監視（Alloy など）から直接届く。ポートは公開しない。
- 範囲はホストの既存の経路と重ならないものを選ぶ（[設定 §4](configuration.md#4-envcompose)）。serve の
  metrics のアドレスを変えたら `argus.toml` の `metrics_listen` も合わせる。
- **upstream** はこのプロジェクトのもので、背後のリレーの Compose が外部ネットワークとして固定の
  アドレスで参加する。リレーのコンテナが動いている間は `docker compose down` でも消えない。リレーを
  止めている間に `down` や `docker network prune` で消えると、リレーは `start`・`restart` では起動しない。
  serve の側で `up -d` してネットワークを作り直し、リレーの側も `up -d` で作り直す。消すときは先に
  リレーの側を外す。

### 2.3 serve の通信

- **待ち受け**: 公開の HTTP（8080）と WebSocket（8081）は `listen`・`ws_listen` で backend の serve の
  アドレスだけに、metrics（9090）は metrics ネットワークの serve のアドレスだけに bind する。edge・
  search・upstream では何も待ち受けない。metrics に専用のアドレスを使うとき、公開の待ち受けに全
  アドレスは使えない（起動しない）。
- **外への通信**: NIP-05 の取得（`/.well-known/nostr.json`）だけ。名前の解決結果がすべて公開の
  アドレスで（予約・私用・リンクローカル・CGNAT などと `nip05_deny_cidrs` を一つでも含めば解決できない
  扱い）、TCP 443 で、確かめたアドレスに接続し、TLS の名前を照合し、リダイレクトを追わず、大きさと
  時間に上限がある。ホストの公開アドレスは外部と区別できないので、`ARGUS_NIP05_DENY_CIDRS` に
  ホストのすべての公開アドレス（NAT や付け替え用を含む）と自組織の公開の範囲を入れる。
- **DNS**: `resolver.conf` の管理済み resolver（`ARGUS_RESOLVER_IP`）を使う。
- **権限**: 23102:23102、capability なし、`no-new-privileges`、読み取り専用のルート、IPv6 は無効。
  `just check-serve-identity`（`tests/serve-identity.sh`）が Compose の設定と実際の権限を確かめる。
- **入口の背後のリレー**: serve は `X-Forwarded-For` に利用者のアドレスを入れ、リレーはそれを信じる
  （strfry の `realIpHeader`）。リレーの待ち受けを公開せず、リレーへ届く他の経路も見出しを書き直す
  プロキシだけにする。リレーが送り元で特権を与える範囲（strfry の `privilegedReaderSources` など）に
  upstream のアドレスを入れない（[API §5](api.md#5-入口)）。

### 2.4 ファイルとボリューム

| パス（配備ディレクトリ） | 使うもの | 内容 |
| --- | --- | --- |
| `compose.yaml` | Compose | `deploy/compose.yaml` |
| `.env` | Compose | イメージ、アドレス、ネットワーク名など（秘密は置かない） |
| `argus.toml` | 全サービス（読み取り専用） | `deploy/argus.toml` を元にした設定 |
| `resolver.conf` | serve（`/etc/resolv.conf`） | `nameserver <ARGUS_RESOLVER_IP>` |
| `policy/denylist.json` | ingest（読み取り専用） | 拒否リスト |
| `state/` | ingest（読み書き） | `events.redb`（イベントの正本）、`meta.redb`、`journal-archive/`（確定の記録の保管）、spool、指標と検査の記録 |
| `opensearch/` | `docker compose build` | `deploy/opensearch/`（OpenSearch のイメージ、`watch.sh`） |
| `ARGUS_BACKUP_DIR` | ingest | 別ボリュームの上の日次の書き出しと events.redb の日次の写し（`events/`、2 つ）。marker `.argus-backup-volume` |

名前付きボリュームは `opensearch-data`（OpenSearch の索引）だけ。`docker compose down` は
コンテナとネットワークを消すが、`state/` と `opensearch-data` は残る。

## 3. 初めての配備

### 3.1 事前の確認

```sh
docker version --format '{{.Server.Version}}'   # 28.0 以上（isolated ネットワーク）
docker compose version                          # 2.33.1 以上（gw_priority）
sysctl vm.max_map_count                         # 262144 以上（OpenSearch）
free -h
df -h "$(docker info --format '{{.DockerRootDir}}')"
ip route                                        # .env のアドレスの範囲と重ならないこと
```

- **メモリ**: 上限は ingest 6 GiB（mirror と events.redb の日次の写しを含む）、serve 8 GiB、OpenSearch
  2.5 GiB（ヒープ 1 GiB）、一回限りの events-migrate 8 GiB。OpenSearch のコンテナはヒープに加えて索引の大きさに応じたメモリを使い、温まった状態では
  索引の大部分がページキャッシュに載る。上限に近づいていないかを §8.3 の見張りで確かめる。
- **ディスク**: OpenSearch の索引（mapping の版 4、原本を `_source` に持つ）は 100 万件あたり約 0.75 GB。
  流し込みの間とその直後は背景のマージが終わるまで一時的に約 1.7 倍になる（100 万件あたり最大約 1.3 GB）。作り直し（[§6.7](#67-opensearch-の索引を作り直す)）の間は古い索引と新しい索引の 2 つが載り、古い索引は
  別名を切り替えた後に消える。空きが 10 GB を切ると OpenSearch の索引が読み取り専用になる
  （`opensearch/opensearch.yml`）ので、作り直しの前に「新しい索引の最大（100 万件あたり約 1.3 GB）+ 10 GB」
  以上の空きを確かめる。
- **Argus の状態ディスク**: `state/` には events.redb（100 万件あたり約 1 GiB）、meta.redb、ジャーナルの保管
  （`journal-archive/`、`journal_archive_max_bytes` を超えると写しを早めて縮める）が載る。バックアップ用
  ボリュームには events.redb の写しが 2 つ（events.redb の約 2 倍）と日次の書き出しが載る。
- **外部ネットワーク**: relay・edge・backend があり、取り込み元のリレーの名前が relay で引けること、
  backend に前段のプロキシだけが参加していることを `docker network inspect` で確かめる。

### 3.2 ディレクトリとバックアップ用ボリューム

バックアップ用の別ボリュームを専用のマウントポイントに用意し、シェルで
`ARGUS_BACKUP_MOUNT=<マウントポイント>`、`ARGUS_BACKUP_DIR="$ARGUS_BACKUP_MOUNT/exports"` を設定する。
マウントしていない下層のディレクトリには `exports` を作らない。

```sh
install -d -o 23101 -g 23101 -m 0750 state state/spool
install -d -o root -g 23101 -m 0750 policy
mountpoint -q -- "$ARGUS_BACKUP_MOUNT" &&
  install -d -o 23101 -g 23101 -m 0750 "$ARGUS_BACKUP_DIR" &&
  printf '%s\n' argus-backup-v1 > "$ARGUS_BACKUP_DIR/.argus-backup-volume"
```

既存のデータがあるときは UID とモードを現状と照合する。拒否リスト `policy/denylist.json` を
[§7.1](#71-拒否リスト) のとおりに置く（`root:23101`、`0640`）。

### 3.3 設定

- `argus.toml`: `deploy/argus.toml` を元に、取り込み元（`[[sources]]`）、`absolute_input_bytes`、
  `[serve]` の待ち受けと `trusted_proxies`、`public_origin` を配備先に合わせる
  （[設定 §5](configuration.md#5-例の設定を本番に合わせるときに見る所)）。`req_limit` は
  [§7.2](#72-exact-id-の保証の確認) の確認を済ませてから書く。
- `.env`:

  ```dotenv
  ARGUS_IMAGE=argus@sha256:<承認した digest>
  ARGUS_BACKUP_DIR=<マウントポイント>/exports
  ARGUS_RELAY_NETWORK=<取り込み元のリレーのネットワーク>
  ARGUS_EDGE_NETWORK=<外へ出られるネットワーク>
  ARGUS_BACKEND_NETWORK=<前段のプロキシと serve だけのネットワーク>
  ARGUS_SERVE_BACKEND_IP=<backend での serve のアドレス>
  ARGUS_SERVE_EDGE_IP=<edge での serve のアドレス>
  ARGUS_RESOLVER_IP=<管理済みの resolver の IPv4>
  ARGUS_NIP05_DENY_CIDRS=<ホストのすべての公開アドレスと自組織の公開の範囲>
  ARGUS_OPENSEARCH_IMAGE=argus-opensearch:3.5.0-sudachi
  ```

  アドレスを変えるときは `.env`、`argus.toml`、前段のプロキシの設定の 3 か所を合わせる。
- `resolver.conf`: `.env` と同じ値で作る（Compose が実際に使う値とも一致させる）。

  ```sh
  (
    set -e
    resolver=$(sed -n 's/^ARGUS_RESOLVER_IP=//p' .env)
    test -n "$resolver"
    test "$resolver" = "$(docker compose config --environment | sed -n 's/^ARGUS_RESOLVER_IP=//p')"
    printf 'nameserver %s\noptions timeout:1 attempts:1\n' "$resolver" > resolver.conf
    chmod 0644 resolver.conf
  )
  ```

  `resolver.conf` は bind mount なので、変えるときは原本を置き換えて serve を作り直す。

```sh
docker compose config -q
docker compose --profile search config -q
```

### 3.4 イメージ

- Argus のイメージは承認した digest で固定する。
- OpenSearch のイメージはベースを digest で、Sudachi のプラグインと辞書を sha256 で固定してビルドする
  （GitHub、Sudachi の辞書の配布元、OpenSearch の配布元への接続が要る）。別の計算機でビルドするなら
  `docker save` と `docker load` で運ぶ。

  ```sh
  docker compose --profile search build opensearch
  ```

### 3.5 ingest を夜間枠で起動する

初回は取り込み元の kind 5 の全履歴を読み終えるまで何も公開しない（起動のフェンス）。夜間枠
（`monthly_night_utc`）が始まってから起動する。

```sh
mountpoint -q -- "$ARGUS_BACKUP_MOUNT" &&
  grep -qx argus-backup-v1 "$ARGUS_BACKUP_DIR/.argus-backup-volume" &&
  docker compose up -d --no-deps ingest
```

- 進み具合はページごとの `history_progress`（`until`・`oldest`・`next` は時刻、`frames`・`events`・
  `duplicates`・`malformed` は件数）。`next` が過去へ進み、`step=done`・`frames=0` の行（または秒 0 を
  NEG で確かめた `step=second`・`until=0` の行）の後に `kind5_bootstrap_finished` が全ソースで出れば
  読み終わり。速さは `history_events_per_second`（既定 2,000 件/秒）で決まる。
- 夜間枠のうちに終わらなければ `docker compose stop ingest` し、次の夜間枠に再開する。次の起動は
  読み終えた範囲を NEG で確かめ直し（`history_recheck_started`・`history_rechecked`）、続きから読む。
- 終わらない、同じ所で止まるときは [§9.4](#94-起動時の-kind-5-の履歴が進まない)。

### 3.6 OpenSearch を起動して索引を作る（ingest の中の mirror）

R3 から OpenSearch への写し（mirror）は ingest のスレッドで、events.redb の確定を順に索引へ書く。
別のサービスは無い。ingest は `ARGUS_OPENSEARCH_URL` を Compose から受け取るので、`[opensearch] mirror`
が既定の `auto` なら写す（[設定 §1.4](configuration.md#14-opensearch)）。OpenSearch が無い間も ingest は
動き続け、mirror は最大 30 秒間隔で再試行する。

流し込みはディスクと CPU を使う。利用の少ない時間帯に、最初は控えめな速さで始める（`.env` の
`ARGUS_MIRROR_*`、[設定 §3.3](configuration.md#33-mirror-の書き込みの速さ)。たとえば
`ARGUS_MIRROR_BULK_CONCURRENCY=2`、`ARGUS_MIRROR_BUILDERS=2`、`ARGUS_MIRROR_MAX_DOCS_PER_SEC=2000`）。
既定値は OpenSearch 4 CPU・ヒープ 1 GiB で拒否・breaker の作動・old GC が出ない程度の速さ。リソースの見張り（[§8.3](#83-opensearch-とホストの資源)）を先に動かしておく。

```sh
docker compose --profile search up -d opensearch
docker compose --profile search ps opensearch        # healthy になるまで待つ
docker compose logs -f ingest | grep -E 'mirror|indexing'
```

- mirror は索引が無ければ作り、events.redb の全体を流し込む。進み具合は `indexing`（`done`/`total`）、
  終わりは `mirror: alias swapped to <索引名>`。
- 止めずに再開できる: ingest を止めると mirror も止まり、次の起動で続きから流す（`mirror: resuming fill of
  <索引名> from seq <番号>`。進み具合は 50,000 件ごとに記録するので、最大 50,000 件を送り直す）。
- 速さを変えるときは `.env` を直して `docker compose up -d ingest`（`restart` では `.env` の変更が
  反映されない）。ingest の停止は [§5.1](#51-ingest-を止める) のとおり。
- mirror が `gone_retention_days`（既定 7 日）より長く止まっていると、削除の記録が掃除された後なので、
  追いついた後に ID の突き合わせ（`mirror: reconcile after outage`、`ids reconciled`）が走る。

**写し終えたことを確かめる。**

```sh
# Argus 側: events.redb の文書数と、確定した batch
awk '/^argus_index_docs/ { s += $2 } END { print s }' state/ingest.prom
grep '^argus_ingest_batch ' state/ingest.prom
# OpenSearch 側
docker compose --profile search exec opensearch curl -s 'http://127.0.0.1:9200/argus-events/_count'
# mirror が写し終えた位置（state）と、ingest が確定した位置（source）
docker compose --profile search exec opensearch \
  curl -s 'http://127.0.0.1:9200/argus-mirror-state/_doc/state'
docker compose --profile search exec opensearch \
  curl -s 'http://127.0.0.1:9200/argus-mirror-state/_doc/source'
```

ingest の `/metrics`（metrics ネットワーク、ポート 9091）の `argus_mirror_lag_seconds` が 5 以下で安定し、
`argus_mirror_lag_generations` が 0 で、`argus_mirror_rejected_total` が 0 で、件数の差が取り込み中の分で
説明できれば合格。何度か測って差が広がり続けたり固定で残ったりするなら、検索を公開せず、ID の
突き合わせを頼む（[§6.7](#67-opensearch-の索引を作り直す)）。

### 3.7 serve を起動して直接確かめる

```sh
docker compose config -q && docker compose up -d --no-deps serve
docker compose ps serve
```

mirror の state（`argus-mirror-state/_doc/state`）と mapping 4 以上の events の索引を読むまで
`argus_serve_search_available` は 0 で、healthcheck は `starting`（猶予の後は `unhealthy`）。ingest の mirror が
索引を作った後に 1 と `healthy` になることを確かめる。索引の mapping が 4 より古いと serve は
`phase="search_index_too_old"` を記録して 503 `search_unavailable` で答える（[§6.7](#67-opensearch-の索引を作り直す)）。

serve への直接の確認は、serve のネットワーク名前空間に一回限りの curl のコンテナ（`$CURL_IMAGE`、
digest で固定）を加えて行う。

```sh
serve_curl() {
  docker run --rm --network "container:$(docker compose ps -q serve)" "$CURL_IMAGE" \
    --noproxy '*' "$@"
}
backend=<ARGUS_SERVE_BACKEND_IP の値>
serve_curl -fsS -H 'Accept: application/nostr+json' "http://$backend:8080/" | jq .limitation
serve_curl -fsS -H 'Content-Type: application/json' \
  -d '{"q":"<確認用の語>","limit":1}' "http://$backend:8080/api/search"
# HTTP の待ち受けへの Upgrade は 400、WebSocket の待ち受けへの通常の HTTP は 426
serve_curl -sS -i --http1.1 -H 'Connection: Upgrade' -H 'Upgrade: websocket' \
  -H 'Sec-WebSocket-Version: 13' -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==' "http://$backend:8080/"
serve_curl -sS -i -H 'Accept: application/nostr+json' "http://$backend:8081/"
```

指標 `argus_serve_search_backend_info{backend="opensearch"}` が 1 で、`argus_serve_os_errors_total` が
増えないこと。NIP-11 の `limitation` は設定の変更のたびに保存して期待値と比べる。

### 3.8 過去の投稿を取り込む（backfill）

起動の kind 5 の履歴を読み終えた後、過去の投稿は期間の窓ごとに一回限りの `backfill` で spool に
取り寄せ、ingest が消化する。窓は UNIX 秒の両端を含む範囲で、次の下限は前の上限 + 1 秒。新しい窓から
順に、夜間に流す。

```sh
docker compose --profile night run --rm -T backfill \
  backfill --source <ソースの id> --since "$SINCE" --until "$UNTIL"
docker compose logs --since 30m ingest
cat state/spool/backfill.prom
```

- `backfill spool published` の `written`・`rejected`・`malformed`、spool の消化、
  `argus_ingest_spool_pending`、`argus_ingest_batch` を突き合わせて窓ごとに記録し、成功した窓は流し直さない
  （取り込みは冪等だが上流の負荷が増える）。
- COUNT の事前の上限は 25 万、NEG は 50 万、1 回の呼び出しの予算は 900 秒。超えた・時間切れ・無応答の
  窓は境界を半分に分ける。最初は短い窓で、上流の遅延と spool の消化の速さを見て調整する。
- `requests_per_second` はソースのクライアントごと。ingest と backfill の合計は設定値を超えうる。
  spool の backfill は同時に 1 本にする。spool が増え続ける、空きが足りない、上流が遅いときは次の
  窓を流さない。
- 窓は手で流す。自動化するときもホストの timer にはしない。

### 3.9 公開する（前段のリバースプロキシ）

例は Traefik の file provider の設定（`deploy/traefik-*.yaml`）。`<公開ホスト名>` は配備先の値に置き換える。

| ファイル | 置き方 | 内容 |
| --- | --- | --- |
| `traefik-dynamic.yaml` | 常設 | backend のサービスと transport（WebSocket の Upgrade の応答見出しに 15 秒） |
| `traefik-closed.yaml` | 常設 | 対象のホストを 418 で閉じる（優先度 10000） |
| `traefik-http.public.yaml` | 公開の間だけ（`argus-public.yaml` として） | API・NIP-11・WebUI・WebSocket の経路（WebSocket 10020、HTTP 10010、静的 10015） |
| `traefik-static.example.yaml` | 参考 | entryPoint の例 |

- `GET /` は、Traefik では `Accept` に部分文字列 `nostr+json` を含まない要求が静的の経路（WebUI）に入る。
  serve の判定は q 値と大文字・小文字を解釈するので、まれに食い違う（`application/nostr+json;q=0, */*`
  など）。公開の範囲は変わらず、受ける枠（API か静的か）が変わるだけ。
- HTTP の親の経路で同時 16、静的の経路は別（同時 8）。要求と応答はバッファリングの middleware なしで
  転送する。本文の上限・期限は serve が持つ。公開の経路の access log と tracing は無効にする。
- 前段の entryPoint、TLS の設定、証明書が `<公開ホスト名>` を覆うこと、対象のホストに一致する他の
  経路（優先度 10000 以上や TCP の HostSNI）が無いことを確かめる。共有の HTTP（平文）の待ち受けも
  対象のホストを拒否するか HTTPS へ転送する。
- 公開: file provider が見るディレクトリを `TRAEFIK_DYNAMIC`、同じマウントにある見ないディレクトリを
  `TRAEFIK_STAGED` とし、レビューした公開ファイルを `"$TRAEFIK_STAGED/argus-public.yaml"` に用意して
  原子的に移す。

  ```sh
  (
    set -e
    : "${TRAEFIK_DYNAMIC:?}" "${TRAEFIK_STAGED:?}"
    test "$(findmnt -n -o ID -T "$TRAEFIK_DYNAMIC")" = "$(findmnt -n -o ID -T "$TRAEFIK_STAGED")"
    tmp=$(mktemp "$TRAEFIK_STAGED/.argus-public.XXXXXX")
    trap 'rm -f -- "$tmp"' EXIT
    cp --preserve=mode -- "$TRAEFIK_STAGED/argus-public.yaml" "$tmp"
    mv -T -- "$tmp" "$TRAEFIK_DYNAMIC/argus-public.yaml"
  )
  ```

- 公開の後に HTTPS・WSS、NIP-11 と OPTIONS の CORS、検索、本文の上限、XFF、指標が公開されていないこと、
  5xx と p95、他のホストの応答を確かめる。隔離した環境で前段を含めて確かめるには
  `python3 tests/traefik-listeners.py`（`just web-traefik`）。
- 閉じるのは [§9.1](#91-緊急に公開を閉じる)。

## 4. 日々の運用

| したいこと | コマンド |
| --- | --- |
| 状態 | `docker compose --profile search ps`、`docker compose logs --since 20m ingest serve` |
| 指標を見る | ホストから `curl -fsS http://<ARGUS_INGEST_METRICS_IP>:9091/metrics` など（[§8.1](#81-指標の口)） |
| serve の再起動・更新 | [§5.3](#53-serve-を再起動更新する) |
| ingest の更新 | [§5.2](#52-ingest-を更新する) |
| 週次の検査を今すぐ | `just meta-check` の後に `docker compose up -d ingest` |
| 全体を止める | `docker compose --profile search stop`（ingest は 60 秒の猶予で止まる） |

**ホストの再起動。** Docker が `unless-stopped` のコンテナ（ingest、serve、OpenSearch）を
順序なしで起動する。serve は OpenSearch の mirror の state を読めば healthy、ingest は marker を確かめて `meta.redb` を開く
（きれいに閉じていれば速い経路、電源断などなら全検査の経路で数分）。ingest の中の mirror は OpenSearch を
待ってから追従を続ける。確かめる:

```sh
docker compose --profile search ps          # 3 つとも Up (healthy)
docker compose logs --since 15m ingest | grep -E '"phase":"(meta_validate_[a-z]+|writer_ready)"'
```

ingest と serve は互いのプロセスに依存せず、OpenSearch の索引と mirror の state だけでつながるので、どちらの順で
起動し直してもよい。ingest が止まっている間も検索と live の購読は答え続ける（新しい投稿は出ない）。

## 5. 更新と戻し

### 5.1 ingest を止める

`docker compose stop -t 60 ingest`。停止の後に `docker inspect --format '{{.State.ExitCode}}' <コンテナ>`
が 0 であることを確かめる。

- **止まり方**: SIGTERM で、作りかけのバッチを次のバッチの境目で終え、照合中の窓を「未完了」として
  捨て（チェックポイントとソースの位置は確定していないデータを越えない）、`meta.redb` をきれいに閉じて
  終了コード 0。確定したものはすべて events.redb にある。mirror には `mirror_drain_seconds`（既定 15 秒）だけ
  残りの確定を書かせ、書けなかった分は次の起動で書く。spool は消化位置から再開する。上流への待ち（レート、
  COUNT、NEG、取り寄せ）は 25 ms 以内に理由 `shutdown` で終わる。ログは `shutdown_started`、
  `meta_close_started`、`meta_close_finished`、`shutdown_finished` の順。
- **上限**: 全体を `shutdown_seconds`（既定 45 秒）で区切る。超えると `shutdown_timeout`
  （`bound_exceeded`）で終了コード 1 になり、kill と同じく次の起動は全検査の経路。最後のログの段階
  （日次の書き出し、長い保守、遅いディスクなど）を調べる。
- **起動中に止める**: `meta.redb` に書き込みの口がまだ無い間（検査と写し）はすぐ終わる
  （`shutdown_during_meta_open`）。書き込みの口ができた後は普通に止まる。
- **止めた後に取り直すもの**: 待ち行列にあって確定しなかったイベントは、再接続の取り戻し
  （`window_seconds`、既定 30 日、イベントの時刻で数える）で取り直す。それより古い時刻のものは月次の
  全期間の照合で取り直す。起動のフェンスが閉じている間に止めても、spool は留まり、次の起動で履歴を
  読み直してから公開する。
- 安全モードで止めると終了コード 0 で、安全モードの印は残る。

### 5.2 ingest を更新する

```sh
just meta-check     # ingest を 60 秒の猶予で止め、meta.redb の写しを完全に検査する
```

`just meta-check` は `docker compose -f deploy/compose.yaml stop -t 60 ingest` と
`docker compose -f deploy/compose.yaml run --rm --no-deps ingest meta-check`。配備ディレクトリでは
`just meta-check compose.yaml` のように Compose のファイルを渡すか、同じ 2 つのコマンドを実行する。

- 終了コードが 0 でなければ（`meta_check_finished` の `result` が `failed`・`skipped`）、**更新をやめ**、
  [§6.2](#62-検査が失敗したとき) に従う。`disk_space` は `meta.redb` と同じ大きさの空きが無い。`locked` は
  ingest が動いている。ほかの理由は `integrity_failed`（破損）、`read_failed`・`copy_failed`（読み書きの
  失敗）、`state_unwritable`（記録を書けない）、`lock_unavailable`・`in_use`（ロック）、`unusual_file`
  （通常のファイルでない）、`open_failed`（開けない）、`schema_one`（schema 1 のまま）。
- 0 なら、停止が終了コード 0 と `meta_close_finished` で終わったことを確かめ、`.env` の `ARGUS_IMAGE` を
  替え、夜間枠の条件（起動の kind 5 の履歴が要る場合）を確かめて起動する。

  ```sh
  docker compose up -d --no-deps ingest
  docker compose logs -f ingest | jq -c 'select(.fields.phase | startswith("meta_") or . == "writer_ready")'
  ```

`argus meta-check` はデータディレクトリのロックを取ってから、前の記録を失敗の印で無効にし、写しを
作って検査し、成功したときだけ記録する。途中で止まった検査は失敗の印を残す（次の起動は全検査の経路）。
元のファイルは変えない。

**起動の二つの経路。**

| 経路 | 条件 | ログ |
| --- | --- | --- |
| 速い経路 | `meta-check.json` の成功の記録がこのファイル（inode）を指し、きれいに閉じていて、通常のファイルでリンクが 1 つ、修復なしで開ける | `meta_validate_skipped`（`clean_close`）。写しも全検査もしない |
| 全検査の経路 | それ以外（kill・電源断・`shutdown_timeout`、記録が無い・失敗、ファイルの入れ替え、`--restore-meta` など） | `meta_validate_fallback`（理由: `unclean_close`、`clean_flag_unreadable`、`file_replaced`、`unusual_file` など）、`meta_validate_started`・`finished`（写しと全検査）、必要なら `meta_repair_*` |

全検査の経路は `meta.redb` と同じ大きさの空きを使い、10 秒ごとに `meta_open_progress`（`read_mib` が
増えていれば進んでいる）を出す。破損を見つけたら安全モードになる。通った全検査は成功として記録され、
次の起動は速い経路になる。速い経路はすべてのページを読まないので、きれいに閉じたファイルのページの
破損は週次の検査（[§6.1](#61-週次の停止済みストアの検査)）か `just meta-check` が見つける。

`state/ingest.prom` は開いた後にしか書かれないので、開く間はログを見る。指標は
`argus_meta_open_seconds`、`argus_meta_validate_seconds`、`argus_meta_repairs_total`。

**metadata の schema の移行（古いストアだけ）。** schema 1 の `meta.redb` を持つストアに schema 2 の版を
入れると、ingest は `meta_open_failed`（`schema_one`）で止まり、`meta-check` は `skipped`
（`schema_one`）を返す。破損ではない（安全モードにはならない）。移行は一度だけ、停止したストアで行う。

```sh
just meta-check                       # 古い（schema 1 の）イメージで。0 で終わること
ls -l state/meta.redb; df -h state    # meta.redb と同じ大きさの空き
# 最新の書き出しを別の場所へ写しておく。ARGUS_IMAGE を schema 2 の版にして:
docker compose run --rm --no-deps ingest meta-migrate
```

`argus meta-migrate` はロックを取り、新しいファイルを書いて全行を照合し、古いファイルを
`state/meta-schema1-<unix>.redb` として残して入れ替え、最後に `meta-check` をする（`meta_migrate_finished`、
`result: migrated`）。入れ替えの前の失敗は何も変えない。最後の `meta-check` の失敗は入れ替えの後なので、
新しいイメージで `just meta-check` をやり直し、それも失敗したら残した古いファイルを戻して報告する。
戻せるのは新しい ingest が最初のバッチを確定するまで（その後は古いイメージで `--restore-meta`）。
残した古いファイルは、週次の検査を一度通った後に消す。

### 5.3 serve を再起動・更新する

```sh
docker compose stop -t 30 serve
docker inspect --format '{{.State.ExitCode}}' "$(docker compose ps -aq serve)"   # 0
docker compose logs --tail 20 serve | jq -c 'select(.fields.phase | startswith("shutdown_"))'
# 更新なら .env の ARGUS_IMAGE を替えて
docker compose up -d --no-deps serve
```

- 止まり方: 公開の待ち受けをすぐ閉じ（前段からは 502・503、WebSocket の接続の失敗）、処理中の HTTP を
  終え、すべての WebSocket を Close 1001（`server shutting down`）で閉じて、終了コード 0。上限
  `shutdown_seconds`（既定 20 秒）を超えたら `shutdown_timeout` で 1。
- 起動の後に `Argus serve listening` と `argus_serve_search_available 1` を確かめる。live の購読は
  クライアントが送り直して続く。発行済みのカーソルは使えなくなる（409 `cursor_expired`）。
- `compose.yaml` を置き換えた後に、サービス名を付けない `docker compose up -d` を実行しない。serve の定義が
  変われば serve が、`ARGUS_IMAGE` が変われば ingest も作り直される。対象のサービス名を指定する。
  serve だけを別のイメージにするときは `.env` の `ARGUS_SERVE_IMAGE` を使う（空なら `ARGUS_IMAGE`）。戻すときは
  [§5.6](#56-戻す)。

### 5.4 起動時の kind 5 の確認を速める

`[[sources]]` の `bootstrap_requests_per_second` は、起動時の kind 5 の履歴の確認の間で、かつ夜間枠の
中だけ、そのソースへの要求の**総量**（履歴の読み出しと通常の要求の合計）を毎秒この値までにする。
取り込み元のリレーへの負荷が増えるので、リレーの運用者の了承を得てから有効にする（上限は 4）。

- 要求は二つの残高から取る。通常の要求は `requests_per_second` の残高から取り、引き上げの間は総量の
  残高からも取る。履歴の読み出しは総量の残高だけから取る。だから通常の要求は自分のレートを超えず、
  合計は総量を超えない。
- フェンスが開く（全ソースで `kind5_bootstrap_finished`）か夜間枠が終わると、すぐ通常に戻る。
- `requests_per_second` 以上で 4 以下でなければ起動しない。既定の `requests_per_second`（10）は上限より
  大きいので、有効にするには `requests_per_second` を 4 以下に明示する。複数のソースの合計は自動では
  守らない。
- 確かめる: ログの `request_rate_switched`（`bootstrap_boost=true`）と
  `argus_artemis_source_request_rate{source}`。
- 有効・無効の切り替えは設定を書き換えて ingest を作り直す（起動時にだけ読む）。この行を持つ設定で、
  このキーを知らない古いイメージへ戻さない（先に行を外す）。

### 5.5 OpenSearch と mirror

- **mirror の更新**: mirror は ingest の一部なので、ingest の更新（[§5.2](#52-ingest-を更新する)）と同じ。
  mapping の版が変わるリリースでは、起動すると索引の作り直しが始まる（[§6.7](#67-opensearch-の索引を作り直す)）。
  作り直しの間は検索が古い索引で答え、live の REQ が断られることがあるので、利用の少ない時間帯に行う。
- **OpenSearch のヒープ**: `.env` の `ARGUS_OPENSEARCH_HEAP` と `ARGUS_OPENSEARCH_MEM_LIMIT` を組で
  替え（`1g`/`2560m`、`2g`/`3584m`、`4g`/`5632m`。上限はヒープ + 1.5 GiB）、
  `docker compose --profile search up -d --no-deps opensearch`。作り直す間、検索は 503
  `search_unavailable` になり、mirror は待つ（ingest は止まらない）。
- **OpenSearch のイメージ**: `deploy/opensearch/` を更新してビルドし、`ARGUS_OPENSEARCH_IMAGE` を替えて
  同じく作り直す。
- アラート `deploy/alloy/opensearch-alerts.yaml` は、計画した停止の間は抑える。

### 5.6 戻す

- **イメージを戻す**: 戻す版が知らない設定のキー（新しく足したもの）を先に `argus.toml` から外し、
  `.env` の `ARGUS_IMAGE` を前の digest にして、ingest は [§5.1](#51-ingest-を止める) の手順で止めてから、
  serve はそのまま作り直す。前の版が今の mapping の版を知らなければ、前の版の mirror は起動すると索引を
  自分の版で作り直す（[§6.7](#67-opensearch-の索引を作り直す)。その間のディスクと検索への影響も同じ）。
- **R3 より前（作業索引の ingest と別の argus-mirror）へ戻す**: イメージだけでは戻らない。`compose.yaml`
  と `.env`（`ARGUS_MIRROR_IMAGE` などを含む）を R3 の更新の前の写しに戻す。
  - R3 の ingest が最初のバッチを確定する前なら、`state/index` と `meta.redb` は変換の前のままなので、
    前の版の ingest と argus-mirror を起動するだけ（`state/events.redb` は退避して残す）。
  - 確定した後は、`meta.redb` が作業索引より先にいる。R3 の更新の直前（変換の前）の日次の書き出し
    （[§5.7](#57-r3-へ移るevents-migrate) の手順 2 で `pre-r3/` に複製したもの）で前の版の `--restore-meta` をし
    （[§6.5](#65-メタデータを復元する)。パスは `/var/backups/argus/pre-r3/<file>`）、作業索引に戻す。
    `state/events.redb` は退避しておく（前の版は読まない）。R3 で取り込んだ分は
    上流の取り直し（再接続の窓と月次の照合）で戻り、前の版の argus-mirror は索引の位置の後退を見て
    OpenSearch の索引を作り直す。`state/index` と `state/snapshots` は R4 まで消さない。
- **書式**: 前の版が今の `meta.redb` の schema と `state/reconcile-schedule` の書式を読めることを確かめる。
  schema 2 から schema 1 へは `meta-migrate` で残した古いファイルか、schema 1 の書き出しからの
  `--restore-meta` でしか戻れない。
- 別の系列（`store_id`）に切り替えると、serve は mirror の state の `store_id` の変化を見て live の購読を閉じる。カーソルは再起動で失効する。

### 5.7 R3 へ移る（events-migrate）

作業索引（tantivy）を events.redb に一度だけ変換する。`store_id` と `seq` を引き継ぐので、OpenSearch の
索引は作り直さない。夜間枠に、ingest を止めて行う（止めている間も検索と live は答える。新しい投稿は
再接続の窓の取り戻しで拾う）。

1. 前の版のイメージで `just meta-check`（ingest を止めて `meta.redb` を検査する）。0 で終わること。
   `meta.redb` が schema 1 なら先に `meta-migrate`（[§5.2](#52-ingest-を更新する)）。
2. 日次の書き出しを一つ取ってあること（[§6.3](#63-日次の書き出し)）を確かめ、その世代（データと manifest）を
   `ARGUS_BACKUP_DIR/pre-r3/` に複製する（`cp -p`、所有者 23101:23101。戻しに使う。同じ UTC 日に R3 の ingest が
   書き出すと、保持の規則がその日の世代を置き換えるので、元の場所のものは残らないことがある）。`state/` に
   events.redb と作業の一時ファイルぶん（作業索引の約 2 倍）、バックアップ用ボリュームに events.redb の
   写し 1 つぶんの空きがあることを確かめる。
3. argus-mirror が ingest の最後の確定まで写したこと（`argus_mirror_lag_generations` が 0）を確かめ、
   前の `compose.yaml` のまま argus-mirror を止めて消す（`docker compose --profile search rm -sf argus-mirror`。
   OpenSearch は動かしたまま。追いつく前に消しても R3 の mirror が ID の突き合わせで埋めるが、そのぶん遅い）。それから `compose.yaml` を R3 のものにし（`argus-mirror` のサービスが無くなり、
   ingest が search ネットワークに入る）、`.env` の `ARGUS_IMAGE` を R3 の digest にし、`ARGUS_MIRROR_IMAGE` を消す。
4. 変換する（ネットワークなし、メモリ 8 GiB、CPU 6 の一回限りのコンテナ）:

   ```sh
   docker compose --profile migrate run --rm events-migrate
   ```

   読み、書き、照合（件数、`max_seq`・`batch`・`store_id`、1 万件の標本の内容、ソースごとの件数、redb の
   整合性）を終えてから `events.redb` を置き、最初の写しをバックアップ用ボリュームの `events/` に取る。
   照合に失敗すると終了コード 1 で何も残さない（作りかけの events.redb と一時ファイルも消す）。写しだけに失敗すると終了コード 2（events.redb は残る）で、
   写しが取れるまで先へ進まない（`--copy-only` で写しだけを取り直す）。
5. ingest を起動する（`docker compose up -d --no-deps ingest`）。ログで `writer_ready` と mirror の
   `mirror started` を確かめ、ID の突き合わせを一度頼む:

   ```sh
   docker compose exec ingest argus mirror --reconcile
   docker compose logs -f ingest | grep -E 'ids reconciled|mirror request done'
   ```

   `ids reconciled missing=0 extra=0` なら変換と索引は一致している。
6. 検索、live の購読、`argus_mirror_lag_seconds`、`argus_ingest_events_copy_last_success_timestamp_seconds`
   を確かめる。`state/index` と `state/snapshots` は R4 まで残す（戻しに使う）。

## 6. 検査・書き出し・復元

### 6.1 週次の停止済みストアの検査

動いている ingest は `meta.redb` の完全な検査をしない（数 GB の写しが書き込みを数分止めるため）。
検査は停止したストアに対して、更新の前（`just meta-check`）と週に一度だけ行う。週次の検査は
`argus.toml` の `[weekly_meta_check]` で決め、ingest が自分で行う。

1. 時刻になると `weekly-check.json` に要求を書き（`weekly_check_requested`）、SIGTERM と同じ方法で止まる。
2. 同じコンテナの中で自分を実行し直す（`weekly_check_restart`。コンテナは止まらず、RestartCount も
   増えない）。
3. 新しいプロセスが何かを開く前に `argus meta-check` と同じ検査をする（`weekly_check_started`、
   `meta_check_*`、`weekly_check_finished`）。
4. 結果を記録し、いつもどおり開く（失敗でも開く。失敗の印で全検査の経路になり、本当に壊れていれば
   安全モード）。`writer_ready` で終わり。

- **時間**: 夜間枠の始まりから `start_delay_seconds`（既定 5 分）後から、終わりの `margin_seconds`（既定
  90 分）前までに 1 回。月次の照合と同じ夜間枠を使い、止めた窓は再起動の後にやり直す。窓の中で ingest が
  動いていなければその週は飛ばす（成功の時刻は進まず、見逃しのアラートになる）。
- **影響**: 止まっている間（要求から `writer_ready` まで）は新しい投稿の反映が遅れるだけで、serve は
  OpenSearch の索引で答え続ける。検査は `meta.redb` の約 3 倍を読み書きする（時間はディスクの速さと `meta.redb` の大きさで決まる）。
  `argus_maintenance_meta_check_in_progress` が 1 の間は、最長 30 分だけ `ArgusIngestStopped`・
  `ArgusLastEventOld` を抑え、healthcheck も healthy のままにする。
- **途中で止まった検査**（`docker compose stop`、ホストの停止）は次の起動で失敗（`reason: interrupted`）と
  して数え、やり直さない。
- **指標**: `argus_maintenance_meta_check_*`（回数、失敗、最後の成功・実行の時刻、結果、時間、
  ingest が止まっていた秒数、実行中）、`argus_meta_check_last_success_timestamp_seconds`、
  `argus_meta_check_failed`。
- **アラート**: `ArgusMaintenanceMetaCheckFailed`、`ArgusMaintenanceMetaCheckMissed`（8 日以上成功が無い）、
  `ArgusMetaIntegrityCheckFailed`、`ArgusMetaIntegrityCheckStale`。節を入れずにアラートを取り込むと、
  見逃しのアラートが出る。

### 6.2 検査が失敗したとき

1. 更新しない。
2. ingest をきれいに止める（`docker compose stop -t 60 ingest`）。`state/meta-check.json` は消さない
   （次の起動を全検査の経路に送る失敗の印がある）。
3. 起動し直す（週次の検査ではこれを自分で行う）。全検査の経路が新しい写しで検査をやり直す。本当に
   壊れていれば安全モードになるので [§6.5](#65-メタデータを復元する) で復元する。二度目が通れば一時的な
   失敗で、記録はその成功で消える。

### 6.3 日次の書き出し

ingest は UTC の 1 日に 1 回（起動時と日付の変わり目）、`meta.redb` の読み取りスナップショットを取り、
取り込みを続けながら別のスレッドで `ARGUS_BACKUP_DIR` に書き出す。`--once` の実行は終わる前に書き出す。

| ファイル | 内容 |
| --- | --- |
| `meta-<UNIX 日番号 10 桁>-<sha256 の先頭 12 桁>.jsonl.zst` | zstd で圧縮した書き出し（版 3） |
| 同じ名前の `.manifest.json` | `format_version`、`schema_version`、`file`、`sha256`、`size`、`rows`、`created_at`、`generation_kind`（`daily`・`weekly`）、`store_id`、`batch` |

- **完全な世代**: manifest があるものだけ。manifest は最後に原子的に置く。manifest の無いデータと
  `.export-*.tmp` は作りかけで、次の書き出しが消す。媒体の外へ写すのは manifest のある世代だけ。
- **保持**: 新しい 7 世代と、それより古い `weekly`（ISO 週の最初の書き出し）を 4 世代。古い世代は新しい
  世代が完成した後にだけ消す。書き出しの名前を持つ通常のファイルだけを消し、marker、サブディレクトリ、
  他の名前のファイルには触れない。
- **容量**: 削除 100 万件あたり 1 世代約 0.18 GB（合成のストアの実測）。作成中の 1 本を含めて 12 本ぶんに
  余裕を足して確保する。記録には公開鍵などが含まれるので、ログの収集や公開の場所へ送らない。
- **失敗**: 容量不足や I/O エラーでは取り込みを止めない。作りかけを消し、`backup_failed`（`reason`）を
  出して `argus_backup_failed_total{reason}` を増やす。`no_space`・`io` は同じ日に 1 時間おきに 3 回まで
  再試行する。直した後すぐ取り直すには ingest を起動し直す。
- **指標とアラート**: `argus_backup_last_success_timestamp_seconds`。`ArgusMetaExportFailed`、
  `ArgusMetaExportStale`（36 時間）。
- バックアップ用ボリュームは索引と別のマウントに置き（`findmnt -T` で照合）、再起動の後はマウントと
  marker を確かめてから ingest を起動する。

### 6.4 R2 への複製（ジョブの例）

日次の書き出しを外部のオブジェクトストレージ（R2 など）へ写すのは Argus の外のジョブで、**Argus は
資格情報を持たず、R2 と通信しない**。`deploy/maintenance/r2-meta-export.sh` はジョブの例
（`tests/r2-meta-export.sh` が `just check` の中で動きを確かめる）。導入するときはホストの timer に
せず、rclone と資格情報だけを持つコンテナとして Compose に加え、書き出しのディレクトリを読み取り専用で
渡す（UID 23101 で実行する）。ジョブは任意。動かすときは指標 `argus_r2_meta_export_newest_timestamp_seconds` を監視に
届けてから `ArgusR2MetaExportStale` を取り込む。

| 変数 | 既定値 | 意味 |
| --- | --- | --- |
| `ARGUS_BACKUP_DIR` | なし（必須） | 書き出しのディレクトリ |
| `ARGUS_R2_REMOTE` | スクリプトの既定値 | 複製先（`<remote>:<bucket>/<パス>`） |
| `ARGUS_METRICS_DIR` | `/run/argus-metrics` | 指標のファイルの出力先 |
| `ARGUS_R2_LOCK` | `/run/lock/argus-r2-meta-export.lock` | 二重起動を防ぐロック |

ジョブは manifest のある世代だけを、ローカルと同じ保持（7 + 4）で写す。データを送って読み戻した
sha256 を比べてから manifest を送り、すべての送信に成功した後で保持から外れた世代を消す（ローカルに
無いことだけを理由には消さない）。終了コードは 0（完了）、1（失敗。消さない）、75（別の実行が動作中）。

### 6.5 メタデータを復元する

`meta.redb` を失った・壊れた（安全モード、`SAFE_MODE`・`argus_ingest_safe_mode 1`）ときの手順。
自動の再起動で安全モードを解除しない。

1. 必要なら公開を閉じる（[§9.1](#91-緊急に公開を閉じる)）。ingest を止め、データとバックアップを退避する。
2. 使う世代を新しい順に選ぶ。manifest の `store_id` が events.redb の値と一致し、`batch` が events.redb の
   batch 以下であること（events.redb の値は events.redb の写しの manifest か、止まる前の
   `argus_ingest_batch` で見る）。

   ```sh
   jq '{store_id, batch}' "$ARGUS_BACKUP_DIR/events/$(ls "$ARGUS_BACKUP_DIR/events" | grep '^events-.*\.json$' | sort | tail -n 1)"
   jq . "$ARGUS_BACKUP_DIR/$MANIFEST"
   (cd "$ARGUS_BACKUP_DIR" && echo "$(jq -r .sha256 "$MANIFEST")  $(jq -r .file "$MANIFEST")" | sha256sum --check)
   ```

3. 復元する（大きさ、sha256、schema、行数はコマンドが照合し、合わなければ拒否して `meta.redb` を
   変えない）。

   ```sh
   docker compose stop ingest
   docker compose run --rm -T --no-deps ingest ingest --once \
     --restore-meta "/var/backups/argus/$META_EXPORT"     # manifest の file の値
   ```

4. 常駐の ingest を夜間枠で起動する（kind 5 を取り直す）。復旧のログ、安全モードの解除、kind 5 の
   照合し直し、`argus_ingest_batch` と検索を確かめる。OpenSearch の索引は ID の突き合わせ
   （[§6.7](#67-opensearch-の索引を作り直す) の `mirror --reconcile`）で確かめる。

- `batch` が 0 で `rows` がすべて 0 の初期の書き出しには墓標の履歴が無い。kind 5 の取り直しと、上流に
  残っていない削除の照合を公開の前に行う。
- 以前の版の非圧縮の `meta-<日番号>.jsonl` も同じコマンドで復元できる（manifest なし）。
- バックアップが無いときは、判断を記録したうえで `--restore-meta …` の代わりに `--accept-meta-loss` を
  使う。上流から消えた kind 5 の墓標は取り直せない。
- **R2 から**: 1 世代（データと manifest）を `ARGUS_BACKUP_DIR` の下のサブディレクトリ（保持の規則は
  触れない）に取り出し、`chown 23101:23101`、sha256 を確かめてから、そのパスで同じく復元する。媒体を
  作り直した場合は先に marker を置く（[§3.2](#32-ディレクトリとバックアップ用ボリューム)）。

### 6.6 events.redb を失ったとき

ingest は UTC の 1 日に 1 回、events.redb の写しを `ARGUS_BACKUP_DIR/events/` に取る（`events-<日番号>-<batch>.redb`
と manifest `events-<日番号>-<batch>.json`、日番号は UNIX 時刻の日数 8 桁、batch は 20 桁。新しい 2 つを残す）。確定のたびに、その確定の記録（ジャーナル）を
`state/journal-archive/` に追記してから `meta.redb` から消す。写しにジャーナルの保管を足せば、失った時点の
events.redb に戻る。

- **写しの指標とアラート**: `argus_ingest_events_copy_last_success_timestamp_seconds`、
  `argus_ingest_events_copy_failures_total`（停止の要求で中断した写しは数えない。`ArgusEventsCopyStale`: 36 時間成功が無い）。保管は
  `argus_ingest_journal_archive_bytes`、`argus_ingest_journal_archive_failures_total`、
  `argus_ingest_journal_archive_gap`（`ArgusJournalArchiveLarge`）。保管が `journal_archive_max_bytes` を超えると、
  最新の写しが 1 時間より古ければ日次を待たずに写しを取り、古い保管を消す。保管の書き込みに失敗しても
  取り込みは止まらない（記録は `meta.redb` に残り、1 分後からの確定で書き直す）。
- **写しは事後に検査する**: 写しは redb の整合性の検査と sha256 を済ませてから manifest を置く。manifest の
  無い写しと `.events-*.tmp` は作りかけで、次の写しが始めに消す（失敗した写しは自分の `.tmp` を消す）。

**戻す（S7）。**

1. 公開を閉じる必要は無い（serve は OpenSearch で答え続ける）。ingest を止め、壊れた `state/events.redb` を
   退避する（`mv state/events.redb state/events.redb.broken`）。
2. 新しい写しから戻す。`--restore-events` は sha256、redb の整合性、`store_id`（`meta.redb` の値）を確かめ、
   写しを置いてからジャーナルの保管と `meta.redb` の未消化の記録を順に再生して終わる。

   ```sh
   ls "$ARGUS_BACKUP_DIR/events/"
   docker compose run --rm -T --no-deps ingest ingest --once \
     --restore-events "/var/backups/argus/events/events-<日番号>-<batch>.json"
   docker compose up -d --no-deps ingest
   ```

3. 新しい写しが使えない（壊れている、保管にその後の記録が欠けている）と拒否する。古い方の写しで同じく
   戻す。保管は古い方の写しより後の記録を残しているので、どちらからでも同じ位置まで戻る。
4. 両方とも使えなければ、判断を記録したうえで空のデータ領域から始める（kind 5 の全履歴を先に取り直し、
   backfill で全件を流す）。上流に残っていない削除の記録がある場合は、墓標の引き継ぎ方を決めるまで
   公開しない。新しいストアは `store_id` が変わるので、mirror が OpenSearch の索引を作り直す。

起動の後の mirror は、写しと同じ `store_id` と、OpenSearch の state 以上の位置を見て、そのまま続きから写す。

**`state/` を丸ごと失ったとき**（バックアップ用ボリュームは無事）。`--restore-events` は `meta.redb` の
`store_id` を、`--restore-meta` は events.redb を前提にするので、順に置く: 新しい写しの `.redb` を
`state/events.redb` として手で置き（manifest の sha256 を `sha256sum` で確かめ、`chown 23101:23101`）、
[§6.5](#65-メタデータを復元する) の手順 3 で `meta.redb` を復元する。書き出しは、manifest の `batch` が写しの
`batch` 以下のうち最も新しいものを使う（写しより新しい書き出しは「does not match the working index」で
拒否される。失敗した復元は `SAFE_MODE` を残すので、正しい組で復元し直す）。写しより後の確定はジャーナルの保管とともに
失われているので、backfill と kind 5 の取り直しで埋め、mirror の突き合わせ（[§6.7](#67-opensearch-の索引を作り直す)）で
索引を合わせる。

**Unicode の表の更新。** `unicode-normalization`・`unicode-segmentation`・`unicode-script` の固定版と
`rust-toolchain.toml` の Rust が正規化・分割・引用の畳み込みを決める。どれかを上げて `argus-text` の
`unicode_tables_are_pinned` が落ちたら、OpenSearch の mapping の版を上げて索引を作り直す
（[§6.7](#67-opensearch-の索引を作り直す)）。

### 6.7 OpenSearch の索引を作り直す

**自動。** 次の場合、ingest の mirror は操作なしで次の版の索引（`argus-events-v<N>`）を作る:
ストアが入れ替わった（`store_id` の変化）、過去に戻った、mapping の版が変わった。開始は
`mirror: rebuild <理由> into <索引名>`、完了は `mirror: alias swapped to <索引名>`。追いつくまで別名
`argus-events` は古い索引を指し、付け替えた後に古い索引を消す。途中で止めても続きから。

その間の影響: 検索は古い索引の内容で答える（新しい投稿が出ない。ストアが入れ替わった場合は結果が
大きく欠けうる）。新しい順の REQ は古い索引の遅れが `mirror_lag_limit_seq` 以内の間は live で続き、超えると一度きりで答えて
`live updates unavailable: search index behind` で閉じる（ストアが入れ替わった場合はすぐ）。`ArgusMirrorLag` が鳴る。
ディスクには新旧 2 つの索引が載る。復元や mapping の版が変わるリリースは事前に分かるので、利用の少ない
時間帯に行う。書き込みの速さは [§3.6](#36-opensearch-を起動して索引を作るingest-の中の-mirror) と同じ指定が効く。

**手で。** 件数が合わない、バックアップから Argus の状態を復元した、などのとき。

```sh
docker compose exec ingest argus mirror --rebuild      # 次の版の索引へ作り直す
docker compose exec ingest argus mirror --reconcile    # ID の突き合わせだけ
docker compose logs -f ingest | grep -E 'mirror|indexing|ids reconciled'
```

ingest が止まっているときは `exec` の代わりに `docker compose run --rm --no-deps ingest mirror --rebuild`
（`--reconcile`）。動いている ingest の横で `run` を使うと、監視用ネットワークの固定アドレスがぶつかって
コンテナが起動しない。

どちらも `state/` に要求のファイル（`mirror-rebuild`・`mirror-reconcile`）を置くだけで、ingest が動いていれば
mirror の次の一歩で、止まっていれば次の起動で行い、終わるとファイルを消す（`mirror request done`）。
作り直しは途中で止めても続きから。突き合わせは両方向の差を消して `ids reconciled missing=<件数> extra=<件数>`
を出す。終わったら [§3.6](#36-opensearch-を起動して索引を作るingest-の中の-mirror) の件数の確認をする。

**完全にやり直す。** opensearch のコンテナと OpenSearch のデータのボリュームを消して
から、[§3.6](#36-opensearch-を起動して索引を作るingest-の中の-mirror) を実行する。その間、検索は 503 になる
（ingest は止めなくてよい）。

```sh
docker compose --profile search rm -sf opensearch
docker volume ls --filter name=opensearch-data          # 実際の名前を確かめる
docker volume rm <project>_opensearch-data
docker compose --profile search up -d opensearch
```

## 7. 取り込みの管理

### 7.1 拒否リスト

ingest は拒否リストの作者のイベントを取り込まず、すでにあるものを消す。kind 5 はリストに関係なく
判定する。ファイルは `denylist`（Compose では `policy/denylist.json`）。

```json
{"source":"<リストの出どころと版>","pubkeys":["<64 桁の小文字の hex 公開鍵>"]}
```

`source` は空でない文字列、`pubkeys` は 32 バイトの公開鍵の hex の配列（重複は読み込みでまとめる。全件の
解除は空の配列）。ファイルが無い・壊れていれば ingest と backfill は起動しない。動いている ingest は
`maintenance_seconds`（既定 60 秒）ごとに読み直し（`denylist_reloaded`）、壊れたファイルは無視して前の
リストを使い続ける。

鍵の一覧（1 行に 1 つ）から作る例:

```sh
set -euo pipefail
umask 077
out=$(mktemp policy/.denylist.XXXXXX)
trap 'rm -f "$out"' EXIT
jq -e -n --arg source "<出どころ>@<版>" --rawfile keys "$keys_file" '
  ($keys | split("\n") | map(select(length > 0))) as $pubkeys
  | if all($pubkeys[]; test("^[0-9a-f]{64}$")) then
      {source: $source, pubkeys: ($pubkeys | sort | unique)}
    else error("invalid denylist key format") end' > "$out"
chown root:23101 "$out" && chmod 0640 "$out"
mv -T "$out" policy/denylist.json
```

同じディレクトリで新しく作って原子的に置き換える。反映の確認は `denylist_reloaded`、削除の処理、
`argus_ingest_batch` の前進、検索から消えたこと（除外が複数のバッチに分かれる場合は、最初のバッチで確認を終えない）。
緊急に隠すときは先に公開を閉じる（[§9.1](#91-緊急に公開を閉じる)）。

鍵をリストから外すと、定期の保守がその作者の拒否による除外の記録を消す（索引から消した投稿そのものは
戻さない）。その後に上流から取り込まれた投稿（ライブ、照合、[backfill](#38-過去の投稿を取り込むbackfill)）から検索に載る。

### 7.2 exact-ID の保証の確認

`req_limit` を書く前と、取り込み元のリレーの版・設定・認証・プロキシ・経路が変わったときに確かめる。
ingest と同じネットワーク・名前解決・認証の条件で、設定した URL に接続する。

- 独立の在庫で今存在すると確かめた、重複の無い完全な ID を `req_limit` 個（例では 500）用意し、
  そのうち 1 件と、全件について `["REQ","req-limit-check",{"ids":[…],"limit":<ID の数>}]` を送る。
  返った `EVENT` の ID の集合が要求と完全に一致し、`EOSE` までに全件届くこと。重複、余分な ID、早すぎる
  EOSE、`CLOSED`、切断、時間切れがあれば保証は確かめられていない。終わったら `CLOSE` を送る。
- 同じ経路で、COUNT の上限と `limited`・`approximate` の扱い、NEG の上限（strfry の `maxSyncEvents`
  など）を確かめる。既知の小さい窓で COUNT と NEG の結果がそろうこと。全期間の一括の COUNT・NEG は
  しない。
- 確かめられない、または運用中に欠けを見つけたら、`docker compose stop ingest`、そのソースの
  `req_limit` の行を外し、`docker compose up -d --no-deps --force-recreate ingest`。外している間は返らない
  ID から不在を決めず、出どころの削除を保留する（上流の管理者の削除は反映されない）。保証を失っていた
  期間に決まった削除が疑わしければ、対象の期間を上流と照合し直す。
- 戻すのは、原因を直して上の確認をやり直した後。

### 7.3 消去の上限の承認

1 つの窓の消去の候補が `max(10, ceil(窓の件数 × 1%))` を超えると、消さずに保留する
（`removal_deferred`、`ArgusRemovalDeferred`、`state/reconcile-pending/<run>.json`）。

1. ログの run・ソース・窓と pending の JSON を照合し、取り込み元のリレーの運用者に削除の意図とリレーの
   完全性を確かめる。
2. 承認するなら、照合した pending の JSON をそのまま（書き換えずに）
   `state/reconcile-approvals/<run>.json` に原子的に置く。`RUN` はファイル名ではなく JSON の `.run` から
   取る。

   ```sh
   RUN=$(jq -er '.run | select(type == "number" and . >= 0 and . == floor)' "$APPROVED_JSON") || exit 1
   dir=state/reconcile-approvals
   install -d -o 23101 -g 23101 -m 0700 "$dir"
   temp=$(mktemp "$dir/.approval.XXXXXX")
   if install -o 23101 -g 23101 -m 0600 "$APPROVED_JSON" "$temp"; then
     mv -T -- "$temp" "$dir/$RUN.json"
   else
     rm -f -- "$temp"; exit 1
   fi
   ```

3. 同じ run の次の窓は `approval_applied` とその確定（`argus_ingest_batch` の前進）を確かめてから置く。期限切れや拒否のときは新しい
   pending を確かめる。ingest を起動し直した後は、新しい照合で作られた候補を使う。上流に再び現れた
   項目は残る。

### 7.4 上流の削除が反映される時期

- **kind 5（削除依頼）**: 受けた時点で反映する（ライブ、照合、起動の履歴のどれで届いても）。
- **上流の管理者の削除**（kind 5 なしに上流から消えたもの）: 照合で不在が確定し、その確定を ingest の mirror が
  OpenSearch に写した時点で検索から消える。直近 1 日は毎時、30 日は日次、それより古いものは月次（夜間枠、数晩かかりうる）。
  ingest の起動時の照合も過去 30 日を見る。急ぐときは照合の時刻を待たず、[§9.1](#91-緊急に公開を閉じる) で
  閉じる。
- 月次の照合を早めるには、ingest を止めている間に `touch state/reconcile-schedule-reset` を置く。次の
  起動ですべてのソースの月次の照合が期日になり、次の夜間枠から最初から始める（進行中の月次の進み具合と、
  承認待ちの月次の窓は捨てる）。`state/reconcile-approvals/` に承認が残っている間は使わない。

### 7.5 受信の上限とリレーのイベントの大きさ

`absolute_input_bytes`（既定 512 KiB）は取り込み元のリレーの `maxWebsocketPayloadSize`（か
`maxEventSize` + フレームの余白）以上にする。小さいと、大きなイベント 1 つが、それを含むすべての窓を
止める（backfill は `relay control message reached its byte limit`、照合は `ids_limit` で未完了、ライブは
切断）。上げても索引に入るものは広がらない（`[size_limits]` が `rejected_size` で落とす）。kind 5 には
`[size_limits]` を適用せず、`absolute_input_bytes` だけが上限なので、読めた削除はすべて反映する。リレーの
上限を変えたら見直し、ingest と backfill を作り直す。

## 8. 監視

### 8.1 指標の口

| job | アドレス | 中身 |
| --- | --- | --- |
| `argus-serve` | `<ARGUS_SERVE_METRICS_IP>:9090` | serve の指標 |
| `argus-ingest` | `<ARGUS_INGEST_METRICS_IP>:9091` | ingest が最後に書いた `ingest.prom`、その書き込み時刻 `argus_ingest_metrics_file_mtime_seconds`、週次の検査の `argus_maintenance_*`、ingest の中の mirror の `argus_mirror_*` |

どれも metrics ネットワークにだけある。監視（Alloy）はホストのネットワークから 2 つを scrape する
（`deploy/alloy/scrape.alloy`、説明は [deploy/alloy/README.md](../deploy/alloy/README.md)）。ingest が止まると
scrape が失敗し（`up == 0`）、動いていても書けなくなれば `argus_ingest_metrics_file_mtime_seconds` が
進まない。`ArgusIngestStopped` はその両方を拾う。ラベルに利用者のアドレス・URL・検索語・鍵・本文・
購読 ID を入れない。

### 8.2 アラート

規則は `deploy/alloy/` にあり、`promtool test rules` の試験（`*.test.yaml`）が付く。

| ファイル | 主なアラート |
| --- | --- |
| `alerts.yaml` | 取り込み（`ArgusIngestStopped`、`ArgusLastEventOld`、`ArgusHourlyReconcileOverdue`、`ArgusIngestSafeMode`、`ArgusRemovalDeferred`）、serve（`ArgusSearchUnavailable`、`ArgusLiveDeliveryParked`、`ArgusLiveDeliveryInterrupted`、`ArgusInitialWorkerUnhealthy`、`ArgusSubscriptionCapacityFull`・`Rejected`）、公開の経路の Traefik の指標（`ArgusPublic5xx`、`ArgusSearchP95`）、検査と書き出し、events.redb の写しとジャーナルの保管（`ArgusEventsCopyStale`、`ArgusJournalArchiveLarge`。§6） |
| `opensearch-alerts.yaml` | `ArgusOpenSearchDown`、`ArgusMirrorDown`、`ArgusMirrorLag`、`ArgusMirrorRejected`、`ArgusMirrorBulkErrors`、`ArgusSearchBackendErrors`、`ArgusSearchIndexBehind` |
| `public-alerts.yaml` | 外からの合成監視（`public-probe.alloy`）: `ArgusPublicNip11Unavailable`、`ArgusPublicSearchUnavailable`、`ArgusPublicLive*` など |

- `public-alerts.yaml` は公開している間だけ取り込み、計画した閉鎖では外す（`alerts.yaml` の `ArgusPublic5xx`・`ArgusSearchP95` は常に取り込んだままにする。閉鎖の間は `argus-closed` の router が答えるので、これらの router には要求が来ない）。
- `opensearch-alerts.yaml` は索引の流し込みが終わってから取り込む。

### 8.3 OpenSearch とホストの資源

`opensearch/watch.sh` は読み取りだけのスクリプトで、1 分ごとにメモリ PSI、iowait、ページキャッシュ、
指定したデバイスの読み出しの量と待ち時間を出し、しきい値を超えると `TRIGGER` の行を出す。同じホストに
重い読み出しをする他のサービス（リレーなど）がある場合に、流し込みや作り直しの前後で比べる。

```sh
RELAY_DEVICE=<デバイス名> BASELINE_AWAIT_MS=<平常時の待ち時間の中央値> \
  OPENSEARCH_CONTAINER=$(docker compose --profile search ps -q opensearch) \
  nohup ./opensearch/watch.sh >> watch.log &
docker compose --profile search exec opensearch curl -s \
  'http://127.0.0.1:9200/_nodes/stats/jvm,breaker?filter_path=nodes.*.jvm.mem.heap_used_percent,nodes.*.jvm.gc.collectors.old,nodes.*.breakers.parent.tripped'
```

| 項目 | 注意の目安 |
| --- | --- |
| メモリ PSI（full、avg60） | 10% 超が 10 分 |
| iowait | 40% 超が 10 分 |
| 他のサービスの読み出しの待ち時間 | 平常時の中央値の 2 倍超が 10 分 |
| OpenSearch のヒープ・GC | 85% 超が続く、old GC が増え続ける、breaker が作動 |
| OpenSearch のメモリ | 上限に張り付く、OOM（`OutOfMemoryError`） |
| mirror の遅れ | `argus_mirror_lag_seconds` が 60 秒超 |
| 検索 | p95 が 300 ms 超、503 |

当たったら mirror の書き込みを絞り（`.env` の `ARGUS_MIRROR_MAX_DOCS_PER_SEC` などを下げて
`docker compose up -d ingest`）、急ぐなら OpenSearch を止める（mirror は待ち、ingest は止まらない）。それでも続くならヒープと上限を見直す（[§5.5](#55-opensearch-と-mirror)）。

## 9. 障害の対応

### 9.1 緊急に公開を閉じる

1. 前段のプロキシの公開ファイルを見ない場所へ移す（閉鎖のファイルは残す）。

   ```sh
   mv -T -- "$TRAEFIK_DYNAMIC/argus-public.yaml" "$TRAEFIK_STAGED/argus-public.yaml"
   ```

2. 外から新しい検索・NIP-11・Upgrade が 418 になることを確かめ、すぐ `docker compose stop -t 0 serve` で
   既存の WebSocket と送りかけの応答を切る（serve は状態を持たないので `-t 0` でよい。ingest には使わない）。
   反映を確かめられないときも serve を止めてから調べる。他のホストが応答していることを確かめる。
3. 再開は、公開ファイルを外したまま serve を起動し、mirror の state の位置と除外を確かめてから
   [§3.9](#39-公開する前段のリバースプロキシ) の手順でファイルを戻す。

### 9.2 安全モード

`ArgusIngestSafeMode`、ログの `SAFE_MODE`、`argus_ingest_safe_mode 1`。ingest は書かずに待ち、serve は
OpenSearch の索引で答え続ける。原因（ログの `meta_open_failed` など）を確かめ、[§6.5](#65-メタデータを復元する) か
[§6.6](#66-eventsredb-を失ったとき) で直す。必要なら公開を閉じる。

### 9.3 serve が healthy にならない・検索が 503

- `argus_serve_search_available 0`（`ArgusSearchUnavailable`）: mirror の state か mapping 4 以上の events の
  索引を読めていない。ログの `phase="search_index_too_old"`（§6.7 で作り直す）、`argus_serve_os_errors_total{kind}`、
  `argus-mirror-state/_doc/state` と alias（§3.6）を見る。
- 503 `search_unavailable`・`ArgusSearchBackendErrors`: OpenSearch に届かない・遅い。
  `docker compose --profile search ps opensearch`、ヒープと GC（§8.3）、`argus_serve_os_errors_total{kind}`。
- 新しい順の REQ が `live updates unavailable: search index behind` で閉じる（`ArgusSearchIndexBehind`・`ArgusMirrorLag`）: ingest の mirror が
  遅れている・止まっている（ingest が止まっていれば、起動して追いつくまで）。`argus_mirror_lag_seconds`、
  `argus_mirror_restarts_total`、ingest のログの `mirror_*`、作り直し中でないか（§6.7）。
- `argus_mirror_rejected_total` が 0 より大きい（`ArgusMirrorRejected`）: OpenSearch が受け付けない文書が
  あり、その文書は検索に出ない。`docker compose logs ingest` の `document skipped`
  （ID と理由）を確かめる。指標は ingest を起動し直すと 0 に戻るが、文書が受け付けられたわけでは
  ない。
- serve は旧方式の `tantivy` では動かない。過去の切り替えの記録は
  [history/runbook-opensearch.md](history/runbook-opensearch.md)。

### 9.4 起動時の kind 5 の履歴が進まない

フェンスは閉じたままで、取りこぼしは無い。夜間枠の終わりにはいつもどおり ingest を止める。

- **同じ `until` の `history_page_failed`**（warn）が続く: そのページをリレーが返せていない（`reason` を見る）。
  `history_count_nonzero` はリレーが REQ には空で答えつつ kind 5 を数えている（履歴を REQ で返さない
  リレー）、`history_count_approximate` は COUNT が概数しか返さず終わりを確かめられない。どちらも
  リレーの運用者に確かめる。
- **`history_neg_retry` が同じ `since`・`until` で続く**（その前に `ids_missing` の `window_incomplete` と
  `window_checked`）: リレーが NEG では ID を挙げるのに、ID の指定では返さない。待ちは 250 ms から倍々で
  最大 30 秒。`argus_sync_incomplete_total{reason="history_neg_incomplete"}`・`{reason="ids_missing"}` が
  増える。行の `since`・`until` を添えてリレーの運用者に知らせる。
- **`reason=page_unreadable` が続く**: そのページに確定したフレームが一つも無い（`created_at` が読めない、
  ID の指定で写しが返らない）。リレーの保存データかリレーの不具合。行の `until` を添えて知らせる。
  読めないソースが一つあると全ソースのフェンスが閉じたままになる。そのソースを `[[sources]]` から外すかは
  運用の判断。
- 照合の進み具合は窓ごとの `window_checked`（`result`、`count_ms`・`snapshot_ms`・`neg_ms`・`resolve_ms`・
  `fetch_ms`・`total_ms`、`local`・`missing`・`fetched`・`reloaded`）で見る。

### 9.5 不正な上流イベント

- **`malformed`**（復号できない形。`"content": null`、型の違いなど）: そのイベントだけを隔離し、窓、
  backfill、ライブは止まらない。`argus_relay_malformed_events_total{source,stage}`、ログの
  `malformed_event_isolated`（件数だけ）。照合の ID 指定の取り寄せで隔離したものは `(ID, ソース)` を
  7 日間記録し（`argus_sync_excluded{reason="malformed"}`）、期限の後に取り直す。ライブの復号の失敗は
  数えるだけ。少数の増加は上流のデータの問題で、対応は要らない。窓ごとの要求の数に近い規模で増え続ける
  なら、リレーの版・変換・経路を疑う。
- **`Invalid`**（ID・署名の検査に落ちた写し）: `argus_ingest_events_total{result="rejected_sig"}`。7 日間の
  記録（`argus_sync_excluded{reason="invalid_signature"}`）を書くのは、ID を指定して取り寄せた写しが
  その ID にハッシュが一致したうえで署名が不正なときだけ。ライブ・spool の写しは記録しない（正しい
  イベントを 7 日間隠さないため）。照合のたびに `rejected_sig` が同じ数だけ増え続けるなら、リレーの
  保存した写しの破損を疑い、運用者に確かめる。
- ID を要求していない応答や読めない ID は `ids_protocol`（`wire_decode`）で窓を未完了にする。リレーが
  壊れた応答を返しているので、`ids_stage`・`ids_detail` を見てリレーを調べる。

### 9.6 live の配信が止まった

- `ArgusLiveDeliveryParked`: 最古の live の購読の待ちが 300 秒に達した。`argus_serve_live_park_oldest_seconds`
  とログ `live_reader_parked`（batch、位置、購読の数）を見て、OpenSearch からの読み出し（`_source.event`）と
  percolate の失敗を調べる。mirror の次の位置で照合が進めば解ける。
- `ArgusLiveDeliveryInterrupted`: `live_park_max` を超えて接続を閉じた（`argus_serve_live_park_expired_total`、
  ログ `live_park_expired`）。クライアントは再接続して購読し直す。
- `ArgusInitialWorkerUnhealthy`: 最初の検索の worker が取り消しの後も止まらない（ログ `worker_stuck`）。
  新しい WebSocket の最初の検索は理由付きの `CLOSED` になる。原因を確かめてから serve を起動し直し、
  ゲージが 0 に戻ることを確かめる。
- `ArgusSubscriptionCapacityFull`・`Rejected`: 購読の全体が満ちている（新しい REQ は一度きりで答えて
  `live updates unavailable: subscription limit` で閉じる。検索は止まらない）。使用数（`argus_serve_open_subscriptions`、
  `argus_serve_live_replacement_credits`）、実効の上限（NIP-11）、`argus_serve_rate_limited_total` の
  `subscription_limit_global` を見る。上限を上げるなら負荷を測ってから。

### 9.7 入口の背後のリレー

- クライアントに `error: relay unavailable`: 背後のリレーに届かない。リレーのコンテナ、upstream ネットワーク
  （[§2.2](#22-ネットワーク)）、`ARGUS_UPSTREAM_URL` を確かめる。`argus_serve_relay_connections_total{result="failed"}`。
- `error: relay busy`: 背後への接続の上限（`upstream_max_connections*`）か待ち行列が満ちている。
- `error: relay message too large`: 背後のリレーの最大のメッセージが `upstream_max_message_length` より
  大きい。設定を合わせる。
- 検索は入口の状態に影響されない。
