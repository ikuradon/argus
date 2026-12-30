# Argus の運用ガイド

Argus を Docker Compose で配備し、更新し、戻し、守り、見張るための手順。仕組みは
[構成](architecture.md)、設定のキーは [設定の一覧](configuration.md)、外への契約は [API](api.md)。

- 山括弧（`<配備ディレクトリ>`、`<公開ホスト名>` など）は配備先ごとの値に置き換える。アドレスは
  `.env` の変数名で書く（既定値は `deploy/compose.yaml` の例の値）。
- コマンドは配備ディレクトリ（`compose.yaml`・`argus.toml`・`.env`・`opensearch/` を置いた場所）で、
  root として実行する（`state/` は UID 23101 の所有でモード 0750）。
- `opensearch` は Compose のプロファイル `search` にある。全体を扱うコマンドには `--profile search` を付ける。
  OpenSearch への写し（mirror）は ingest の中で動く（別のサービス `argus-mirror` は無い）。
- イベントの正本は ingest の `state/events.redb`。
- serve は OpenSearch だけで検索する（events の alias と mirror の state を読む）。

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
| `opensearch-accounts` | 一回限り（[§11](#11-opensearch-のアカウント)） | 0:0（ファイルの持ち主を変えるため。`CHOWN`・`DAC_OVERRIDE`・`FOWNER` だけ） | search | 10 秒 |
| `dashboards`・`dashboards-gate` | `--profile dashboards`（[§10](#10-opensearch-dashboards運用者だけ)） | 1000:1000 | dashboards-edge、dashboards-sso、dashboards-gate ／ dashboards-gate、search | 10 秒 |

どのサービスも（`opensearch-accounts` のほかは）capability を持たず、`no-new-privileges`、`ipc: private`、`init: true`。ログは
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
| search | Compose が作る、internal、ホストのアドレスなし（`isolated`） | serve、OpenSearch、ingest、scorer（と dashboards-gate） | 検索と写し。OpenSearch は要求ごとにアカウントを確かめる（[§11](#11-opensearch-のアカウント)） |
| metrics | Compose が作る、internal | ingest、serve | 指標の scrape。ホストはゲートウェイのアドレスを持つ |
| dashboards-gate | Compose が作る、internal、`isolated` | dashboards、dashboards-gate | Dashboards から関門へ（[§10](#10-opensearch-dashboards運用者だけ)） |
| dashboards-sso | Compose が作る | dashboards | OpenID の提供者へ |
| dashboards-edge | 外部（`ARGUS_DASHBOARDS_EDGE_NETWORK`、既定 `argus_dashboards`）、internal | リバースプロキシ、dashboards | Dashboards の入口。どちらも固定アドレス |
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
| `opensearch-secrets/` | OpenSearch と、それを使う各サービス（自分のファイルだけ、読み取り専用） | OpenSearch のパスワードなど。root だけが入れる（[§11](#11-opensearch-のアカウント)） |
| `dashboards/` | `docker compose build` | `deploy/dashboards/`（使うときだけ。[§10](#10-opensearch-dashboards運用者だけ)） |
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
  2.5 GiB（ヒープ 1 GiB）。OpenSearch のコンテナはヒープに加えて索引の大きさに応じたメモリを使い、温まった状態では
  索引の大部分がページキャッシュに載る。上限に近づいていないかを §8.3 の見張りで確かめる。
- **ディスク**: OpenSearch の索引（mapping の版 7、ベクトルと原本を持つ）は 100 万件あたり約 2.8 GB。
  作り直し（[§6.7](#67-opensearch-の索引を作り直す)）の間は古い索引と新しい索引の 2 つが載り、付け替えの後も古い
  索引は消すまで残る。流し込みの間は背景のマージの分も一時的に増える。空きが 10 GB を切ると OpenSearch の索引が
  読み取り専用になる（`opensearch/opensearch.yml`）ので、作り直しの前に「新しい索引の 1.7 倍 + 10 GB」以上の空きを
  確かめる。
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
# OpenSearch's healthcheck (uid 1000 of its image) writes its memory here; ingest reads it.
install -d -o 1000 -g 1000 -m 0755 opensearch-metrics
# The passwords of OpenSearch, made after the image is built (§3.4).
install -d -o root -g root -m 0700 opensearch-secrets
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
  ARGUS_OPENSEARCH_IMAGE=argus-opensearch:3.10.1-sudachi-security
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
- OpenSearch のイメージはベースを digest で、Sudachi のプラグインと辞書を sha256 で固定してビルドする。
  Sudachi のプラグインは OpenSearch 3.10.1 向けの配布が無いので、固定したコミットのソースからビルドの中で
  組み立て、出来た zip を sha256 で確かめる（数分かかる。GitHub、Maven Central、Sudachi の辞書の配布元、
  OpenSearch の配布元への接続が要る）。別の計算機でビルドするなら
  `docker save` と `docker load` で運ぶ。
- ビルドしたイメージには `image:` の値、つまり `.env` の `ARGUS_OPENSEARCH_IMAGE` の名前が付く。版を上げる
  ときに `.env` が前の版のタグを指していれば、新しいタグをシェルの変数で渡してビルドする
  （渡さないと、新しいイメージが前のタグを上書きし、戻し先のイメージが無くなる）。前後で前のタグの
  イメージ ID が変わらないことを確かめる。

  ```sh
  old=argus-opensearch:3.5.0-sudachi   # 今の ARGUS_OPENSEARCH_IMAGE（例は commit 55d305a の既定）
  docker image inspect --format '{{.Id}}' "$old"   # 版を上げるときだけ。控える
  ARGUS_OPENSEARCH_IMAGE=argus-opensearch:3.10.1-sudachi-security \
    docker compose --profile search build opensearch
  docker image inspect --format '{{.Id}}' "$old"   # 控えと同じ
  ```

  依存（Gradle とその取得物）が変わると zip の sha256 が合わずにビルドが止まる。そのときは zip を確かめ直してから
  固定値を更新する。
- OpenSearch のイメージができたら、アカウントを作る（ingest・serve・scorer もこのファイルが無いと起動しない。
  [§11.1](#111-作る)）。`.env` が前の版のタグなら、ここでも新しいタグを渡す:
  `ARGUS_OPENSEARCH_IMAGE=<新しいタグ> docker compose run --rm --no-deps opensearch-accounts prepare`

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

OpenSearch への写し（mirror）は ingest のスレッドで、events.redb の確定を順に索引へ書く。
別のサービスは無い。ingest は `ARGUS_OPENSEARCH_URL` を Compose から受け取るので、`[opensearch] mirror`
が既定の `auto` なら写す（[設定 §1.4](configuration.md#14-opensearch)）。OpenSearch が無い間も ingest は
動き続け、mirror は最大 30 秒間隔で再試行する。

流し込みはディスクと CPU を使う。利用の少ない時間帯に、最初は控えめな速さで始める（`.env` の
`ARGUS_MIRROR_*`、[設定 §3.3](configuration.md#33-mirror-の書き込みの速さ)。たとえば
`ARGUS_MIRROR_BULK_CONCURRENCY=2`、`ARGUS_MIRROR_BUILDERS=2`、`ARGUS_MIRROR_MAX_DOCS_PER_SEC=2000`）。
ヒープ 1 GiB では、毎秒 700〜2,000 件に絞っても OpenSearch の親の breaker が短く作動しうる。断られた要求は
mirror がすべて送り直すので、文書は失われない。作動が続くか、`argus_mirror_rejected_total` が増えるときだけ速さを下げる。
リソースの見張り（[§8.3](#83-opensearch-とホストの資源)）を先に動かしておく。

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
docker compose --profile search exec opensearch curl -s -K /run/secrets/admin.curlrc 'http://127.0.0.1:9200/argus-events/_count'
# mirror が写し終えた位置（state）と、ingest が確定した位置（source）
docker compose --profile search exec opensearch \
  curl -s -K /run/secrets/admin.curlrc 'http://127.0.0.1:9200/argus-mirror-state/_doc/state'
docker compose --profile search exec opensearch \
  curl -s -K /run/secrets/admin.curlrc 'http://127.0.0.1:9200/argus-mirror-state/_doc/source'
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

指標 `argus_serve_search_available` が 1 で、`argus_serve_os_errors_total` が増えないこと。NIP-11 の `limitation` は設定の変更のたびに保存して期待値と比べる。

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
- `--kinds 3,...` は列べた kind だけを取り寄せる（ソースの `kinds` と kind 5 の代わり。索引する kind だけ）。
  ソースの `kinds` に kind を足す前に、その kind の過去分をこれで先に取り込む（フォローの一覧なら
  `--kinds 3`）。`kinds` を変えると月次の照合の周回が最初からやり直しになる（夜間枠の REQ・NEG が増えるだけ）。
- フォローの一覧（kind 3）の過去分の例。一覧は公開鍵ごとに最新の 1 件だけが残り、件数は投稿より少ないが
  1 件が大きい（最大 1 MiB 近く）。先に `absolute_input_bytes` と取り込み元のリレーの
  `maxWebsocketPayloadSize` が `kind3_event_bytes` 以上なのを確かめ（[§7.7](#77-受信の上限とリレーのイベントの大きさ)）、
  最初は短い窓（直近 1 日）で `written` と spool の大きさを見てから窓を広げる。

  ```sh
  UNTIL=$(date +%s); SINCE=$((UNTIL - 86400))
  docker compose --profile night run --rm -T backfill \
    backfill --source <ソースの id> --since "$SINCE" --until "$UNTIL" --kinds 3
  ```

### 3.9 公開する（前段のリバースプロキシ）

例は Traefik の file provider の設定（`deploy/traefik-*.yaml`）。`<公開ホスト名>` は配備先の値に置き換える。

| ファイル | 置き方 | 内容 |
| --- | --- | --- |
| `traefik-dynamic.yaml` | 常設 | backend のサービスと transport（WebSocket の Upgrade の応答見出しに 15 秒） |
| `traefik-closed.yaml` | 常設 | 対象のホストを 418 で閉じる（優先度 10000） |
| `traefik-http.public.yaml` | 公開の間だけ（`argus-public.yaml` として） | API・NIP-11・WebUI・WebSocket の経路（WebSocket 10020、静的 10015、統計 10012、HTTP 10010） |
| `traefik-static.example.yaml` | 参考 | entryPoint の例 |

- `GET /` は、Traefik では `Accept` に部分文字列 `nostr+json` を含まない要求が静的の経路（WebUI）に入る。
  serve の判定は q 値と大文字・小文字を解釈するので、まれに食い違う（`application/nostr+json;q=0, */*`
  など）。公開の範囲は変わらず、受ける枠（API か静的か）が変わるだけ。
- HTTP の親の経路で同時 16、静的の経路（`/stats` のページも）は別に同時 8、`GET /api/stats` も別に同時 8。遅く読む相手が統計の枠を
  埋めても検索の枠は減らず、検索が混んでも統計は読める。要求と応答はバッファリングの middleware なしで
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

**metadata の schema の移行（schema 1 の古いストアだけ。公開版で作ったストアには要らない。[§5.7](#57-eventsredb-の無い古いストア) の変換より前に、その変換を持つ版で行う）。** schema 1 の `meta.redb` を持つストアに schema 2 の版を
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
  作り直しの間も検索と live は古い索引で続き、新しい投稿も出る。
  mapping 7（文法 7）の演算子は、付け替えが終わるまで 422 `unsupported_operator` になる（`--rollback` で
  mapping 6 の索引へ戻したときも同じ）。ほかの検索は変わらない。
- **OpenSearch のヒープとメモリ**: `.env` の `ARGUS_OPENSEARCH_HEAP` と `ARGUS_OPENSEARCH_MEM_LIMIT` を組で
  替え（mapping 6 の knn の欄（ruri-v3-130m、Lucene 8x）があるときは `1g`/`9g`。上限の大半はベクトルの
  ページキャッシュで、ベクトルの数とともに増える（design §6.4）。ヒープを上げるならその分だけ上限も上げる。mapping 5 の
  索引だけなら `1g`/`2560m`）、`docker compose --profile search up -d --no-deps opensearch`。作り直す間
  （1〜2 分）、検索は 503 `search_unavailable` になり、mirror は待つ（ingest は止まらない）。上限だけなら
  作り直さずに `docker update --memory 9g --memory-swap 9g <コンテナ>` でも替えられる（次の作り直しで
  `.env` の値に戻るので `.env` も替える）。
- **OpenSearch のメモリの指標**: healthcheck が 15 秒ごとに自分のコンテナの cgroup v2 の `anon`（ヒープと
  ヒープの外。ページキャッシュを含まない）と上限を `opensearch-metrics/memory.prom` に書き、ingest が
  `/metrics` に足す（`argus_opensearch_memory_anon_bytes`・`_limit_bytes`・`_metrics_file_mtime_seconds`）。
  `ArgusOpenSearchMemory` は anon が 2.5 GiB を 10 分超えたとき（上限の割合では見ない: 9 GiB のほとんどは
  ページキャッシュ）、`ArgusOpenSearchMemoryUnknown` はファイルが 5 分を超えて更新されないか無い状態が 10 分続いたとき（止まってから最短で約 15 分）。
- **OpenSearch のイメージ**: `deploy/opensearch/` を更新してビルドし、`ARGUS_OPENSEARCH_IMAGE` を替えて
  同じく作り直す。イメージ（OpenSearch・k-NN プラグイン）を替える前に、そのイメージの使い捨てのコンテナに
  `just check-os` を必ず通す（knn の recall の回帰の試験を含む。索引の並べ替えと k-NN の不具合（design §6.3）は
  統合していないセグメントにだけ出るので、これでしか見えない）。`just check-dashboards-live` も通す（アカウントの権限）。
- アラート `deploy/alloy/opensearch-alerts.yaml` は、計画した停止の間は抑える。

### 5.6 戻す

- **イメージを戻す**: 戻す版が知らない設定のキー（新しく足したもの）を先に `argus.toml` から外し、
  `.env` の `ARGUS_IMAGE` を前の digest にして、ingest は [§5.1](#51-ingest-を止める) の手順で止めてから、
  serve はそのまま作り直す。前の版が今の mapping の版を知らなければ、前の版の mirror は起動すると索引を
  自分の版で作り直す（[§6.7](#67-opensearch-の索引を作り直す)。前の版に作り直しの間の追従が無ければ、その間の
  新しい投稿は検索に出ない）。古い索引を残してあれば、作り直さずに `argus mirror --rollback` で戻せる（同じ節）。
- **OpenSearch のアカウントの前の版へ**: 先に OpenSearch を、それから Argus を戻す（[§11.2](#112-アカウントの無い版から移る)）。
- **書式**: 前の版が今の `meta.redb` の schema と `state/reconcile-schedule` の書式を読めることを確かめる。
  schema 2 から schema 1 へは `meta-migrate` で残した古いファイルか、schema 1 の書き出しからの
  `--restore-meta` でしか戻れない。
- **反応の数の前の版へ**: `[reactions]` を一度も有効にしていなければ戻せる（節は外す）。有効にした後は `events.redb` が schema 3 で、
  前の版は開けない（[§7.6](#76-反応の数)）。
- **score spool の前の版へ（score spool を読まない版）**: `events.redb` が schema 1 のときだけ戻せる。score spool の
  最初の塊を確定すると（点数が一つも当たらない空のファイルや壊れた行だけでも）schema 2 になり、それより前の版は開けない（`IndexOp::Annotate` も読めない）。
  ingest を止めてから（[§5.1](#51-ingest-を止める)）`grep '^argus_ingest_events_schema ' state/ingest.prom`
  が `1` であることを確かめる（止まった ingest が最後に書いた値）。`2` なら score spool を読む版のままにする。
  前の版はこのストアを開けず（`events.redb has format 2`）、`SAFE_MODE` を残す。その後は score spool を読む版でも
  安全モードで起動するので、その版で新しい写しから `--restore-events` する（[§6.6](#66-eventsredb-を失ったとき)。
  データは変わっていない）。
- 別の系列（`store_id`）に切り替えると、serve は mirror の state の `store_id` の変化を見て live の購読を閉じる。カーソルは再起動で失効する。

### 5.7 events.redb の無い古いストア

2026-12-18 より前の版のストア（`state/index/` があり `state/events.redb` が無い）を、この版は読めない。
`argus events-migrate` を持つ最後の版（公開リポジトリの commit `55d305a`）で `events.redb` に変換してから、この版に上げる。
変換の後の `state/index/` と `state/snapshots/` はどの版も読まない。後から削除された投稿の本文も残っているので、
この版で検索と取り込みを確かめたら消す。

### 5.8 採点係（scorer）

`argus scorer`（Compose の `scorer`）は OpenSearch から未採点の投稿（kind 1、20、42、1111、30023）を選び、
Laya で spam と NSFW を 0〜100 で付け、`state/score-spool/` に書く。ingest がそれを読み（[設定 §1.5](configuration.md#15-scorer)）、
`events.redb` に書き、mirror が `spam`・`nsfw`・`ml` を OpenSearch に写す。採点係は `events.redb` を開かず、
OpenSearch にも書かない。止めても採点が止まるだけで、検索と取り込みは変わらない（profile なしで常に動く）。

- **2 つのレーン**: 新着（`origin_seq` 順に毎秒。位置は `state.json`。10 分より遅れたら最新へ飛ばす）と
  backlog（未採点・別の版の投稿を新しい順に。過去分の採点と版の変更の付け直し）。空白だけの本文は
  Laya を通さず 0・0。同じ本文は結果を使い回す。
- **止まる条件**: 取られていない spool が 64 MiB を超えると両レーン、mirror の遅れが 60 秒を超えるか、
  ホストの CPU の圧力（`some avg60`）が 40% を超えると backlog だけ（`argus_scorer_paused{reason}`）。
- **モデル**: イメージの `/usr/share/argus/models/`（Laya の fp32 と int8、ruri-v3-130m）。ビルドは名前付きの
  build context（`laya`、`ruri`、ONNX Runtime の `ort`）から取り、`deploy/models.sha256` と照合する
  （`Dockerfile` の先頭）。版の文字列（`ml`）は checkpoint・ONNX の sha256・質問の版・`max_len`・精度から
  作る。版を変えると backlog が新しい順に付け直す。
- **起動の順**: ingest が `[scorer] spool_dir` を読んで `state/score-spool/` を作ってから
  `docker compose up -d scorer`（bind の元が無いと Compose が起動しない）。
- **指標**: 監視網の `ARGUS_SCORER_METRICS_IP:9092`（`argus_scorer_up`、`_heartbeat_timestamp_seconds`（ループの
  一巡の始まり。OpenSearch の失敗中や止まっている間も進む）、`_lag_seconds{lane}`、`_posts_total{lane,result}`、
  `_paused{reason}`、`_coverage_ratio{model}`（10 分ごと）、`_flood_cap_total{lane}`、`_spool_pending_bytes`）。
  healthcheck は `up 1` と 15 分以内の heartbeat を見る。推論が 5 分返らないワーカーがあるとプロセスが
  終わり、Compose が起動し直す。アラートは `deploy/alloy/scorer-alerts.yaml`。
- **限り**: Laya が読むのは本文の先頭の約 190 トークンまで（256 から質問と JSON の包みを除いた分）。その後ろだけに
  ある宣伝は点に表れない（しきい値は G1 で決める）。
- **state.json が壊れたとき**: 採点係は起動せず再起動を繰り返す（`cannot read the scorer state.json`）。
  `docker compose stop scorer` のあと volume `scorer-state` の `state.json` を消して起動する。新着のカーソルは
  今の `max_seq` から、spool の番号は時計と残っているファイルから決め直す（取りこぼしは backlog が拾う）。
  volume そのものは消さない。
- **索引にだけ点が無い投稿**: ストアに同じ版の点があると採点係の付け直しは `skipped_same` で何も変えない。
  mirror が諦めた文書（`rejected`）は `mirror --reconcile` か作り直しで点ごと戻る。
- **合成ベンチ（ゲート G3）**: 採点係を止めて
  `docker compose run --rm -T --no-deps scorer scorer --bench 2>/dev/null | jq -s last`（既定は 400 件、W2 と W4。
  ログの行が先に出るので最後の値が結果）。投稿は読まず、
  決まった語彙から kind 1 の長さの分布で作る。Laya fp32・int8（判定の反転の数）と ruri の速さを JSON で出す。
  採点係の CPU とメモリの上限の中で走る。
- **ruri（意味検索）**: `[scorer.ruri] enabled = true` で、投稿（上の kind）とプロフィール
  （kind 0）にも 512 次元のベクトルを付ける（掃除した本文が空なら付けない）。新着レーンは Laya と ruri を
  同じ一巡で、backlog は投稿を一巡してからプロフィールを一巡する。索引の mapping が 6 より前の間は
  ruri を使わず（`argus_scorer_ruri_active 0`、60 秒ごとに見直す）、作り直しの alias の切り替えの後に始める。
  過去分（backlog）を流すかは別に決める（速さは上の計測で確かめる。ruri は Laya より
  何倍も速く、両方を一度に流すと Laya が律速）。
- **戻す**: `docker compose stop scorer`、spool が空になる（`argus_ingest_score_spool_pending_bytes 0`）のを
  待ってから、イメージを採点係の無い版に戻す。`[scorer]` の採点係のキーは、`spool_dir` を読む版なら読まずに受け付ける。
  意味検索の無い版の採点係は `[scorer.ruri] enabled = true` で起動しないので、その版に戻すときは `false` にする。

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

**Unicode の表の更新。** `unicode-normalization`・`unicode-script` の固定版と
`rust-toolchain.toml` の Rust が正規化と文字種の判定を決める。どれかを上げて `argus-text` の
`unicode_tables_are_pinned` が落ちたら、OpenSearch の mapping の版を上げて索引を作り直す
（[§6.7](#67-opensearch-の索引を作り直す)）。

### 6.7 OpenSearch の索引を作り直す

**自動。** 次の場合、ingest の mirror は操作なしで次の版の索引（`argus-events-v<N>`）を作る:
ストアが入れ替わった（`store_id` の変化）、過去に戻った、mapping の版が変わった。開始は
`mirror: rebuild <理由> into <索引名>`、完了は `mirror: alias swapped to <索引名>`。追いつくまで別名
`argus-events` は古い索引を指す。途中で止めても続きから。作り直しの間は `argus_mirror_rebuilding` が 1。

その間の影響: mapping の版が変わったときと手で頼んだときは、mirror が古い索引にも確定を写し続けるので、
検索も live も止まらず、新しい投稿・削除・期限切れもふだんどおり反映される（古い mapping に無い欄は、
古い索引へは送らない）。採点係も古い索引を見て動き続け、付いた点数とベクトルは両方の索引に入る。
既にある点数とベクトルは events.redb から写すので、計算し直さない。
ストアが入れ替わった・過去に戻ったときは古い索引の続きを書けないので、付け替えまで検索は古い内容で答え
（結果が大きく欠けうる）、新しい順の REQ は `live updates unavailable: search index behind` で閉じ、
`ArgusMirrorLag` が鳴る。
ディスクには新旧 2 つの索引が載る（作り直しの間のマージの分も見込む）。検索と CPU・ディスクを分け合うので、
分かっている作り直しは利用の少ない時間帯に行う。書き込みの速さは [§3.6](#36-opensearch-を起動して索引を作るingest-の中の-mirror) と同じ指定が効く。

かかる時間の目安（mapping 7、ヒープ 1 GiB、700〜2,000 件/秒に制限）は 100 万件あたり 15〜20 分。途中で止めて
続きから流したときは、付け替えの前に ID の突き合わせが入る（100 万件あたり 30 秒ほど）。この速さでも OpenSearch の親の
breaker が短く作動することがある。mirror は送り直すので文書は失われないが、その瞬間に当たった serve の要求
（bot の一覧の読み直しなど）が 1 回失敗することがあり、次の回で直る。

**付け替えた後の古い索引。** 写し続けていた古い索引は、戻せるように付け替えの時点のまま残す（1 つだけ。
検索にも新しい投稿の書き込みにも使わない。消えた投稿だけは、残した索引からも同じときに消す）。問題が無いと分かったら消す。次の作り直しの始まりにも消える。

```sh
docker compose exec ingest argus mirror --drop-previous   # 残した古い索引を消す（ディスクが空く）
```

作り直しの間に頼んだ `--drop-previous` は、付け替えのときに捨てる（ログに出る）。もう一度頼む。

古い索引に書けない（壊れた、など）ときは、写すのを試し続けながら作り直しを進め、できたら付け替える
（警告 `cannot follow the searched index during the rebuild`）。その間、検索は古い内容のまま。

**前の索引へ戻す・作り直しをやめる。** ingest を止め、`--rollback` をしてから、戻す版（同じ版でもよい）の ingest を
起動する。

- 付け替えの後: 付け替えの後に消えた投稿を残した索引からも消し、それから別名を戻す（消した投稿は検索に戻らない）。
  起動した mirror は付け替えの時点の位置から続きを写し（数秒〜数分）、使わなくなった新しい索引を消す。追いつくまで、
  付け替えの後の投稿は検索に出ない。`gone_retention_days` より前の付け替えなら、どちらも ID の突き合わせになり長くかかる。
- 付け替えの前: 作りかけの索引・その位置・作り直しの要求を消す（`the rebuild is given up`）。検索はそのまま。
  作り直しがまだ始まっていなければ、前から残してある索引は消さない（もう一度実行すると、そこへ戻る）。
  前の版の ingest を起動する前に必ず行う: mapping の版が同じだと、前の版は作りかけの続きを、
  検索中の索引に新しい投稿を写さずに進め、付け替えると古い索引を消してしまう。

```sh
docker compose stop -t 60 ingest
docker compose run --rm --no-deps ingest mirror --rollback   # 今の版で。残した索引も作り直しも無ければ何も変えずに失敗する
# mapping の版が変わるリリースを戻すなら、ここで .env の ARGUS_IMAGE（と serve）を前の版にする
docker compose up -d --no-deps ingest
```

mapping の版が変わるリリースを `--rollback` の後もそのまま起動すると、索引の版が違うのでまた作り直す。

**手で。** 件数が合わない、バックアップから Argus の状態を復元した、などのとき。

```sh
docker compose exec ingest argus mirror --rebuild      # 次の版の索引へ作り直す
docker compose exec ingest argus mirror --reconcile    # ID の突き合わせだけ
docker compose logs -f ingest | grep -E 'mirror|indexing|ids reconciled'
```

ingest が止まっているときは `exec` の代わりに `docker compose run --rm --no-deps ingest mirror --rebuild`
（`--reconcile`）。動いている ingest の横で `run` を使うと、監視用ネットワークの固定アドレスがぶつかって
コンテナが起動しない。

`--rebuild`・`--reconcile`・`--drop-previous` は `state/` に要求のファイル（`mirror-rebuild`・`mirror-reconcile`・`mirror-drop-previous`）を置くだけで、ingest が動いていれば
mirror の次の一歩で、止まっていれば次の起動で行い、終わるとファイルを消す（`mirror request done`）。
作り直しは途中で止めても続きから。突き合わせは両方向の差を消して `ids reconciled missing=<件数> extra=<件数>`
を出す。終わったら [§3.6](#36-opensearch-を起動して索引を作るingest-の中の-mirror) の件数の確認をする。

**完全にやり直す。** opensearch のコンテナと OpenSearch のデータのボリュームを消して
から、[§3.6](#36-opensearch-を起動して索引を作るingest-の中の-mirror) を実行する。その間、検索は 503 になる
（ingest は止めなくてよい）。

```sh
docker compose --profile search rm -sf opensearch
docker volume ls --filter name=opensearch-data          # 実際の名前を確かめる
docker volume rm <project>_opensearch-data              # アカウントは次の起動で opensearch-secrets/ から作られる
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

### 7.5 消去要求（NIP-62）

「消去要求」（kind 62）は、公開鍵の持ち主が、自分のそれまでのイベントをすべて消すように頼むもの。Argus は次のどれかを
`relay` タグで名指しした要求に従う: `ALL_RELAYS`、Argus 自身（`[vanish] own_urls`）、取り込み元のリレー
（`[[sources]]` の URL と `[vanish] source_urls`）。URL は大文字小文字・`ws`/`wss`・既定のポート・末尾の `/` の違いを
無視して比べる。取り込み元を後から足せば、そのリレーを名指しした過去の要求にも、次の起動から従う。

**何が消えるか。** その公開鍵の、要求の `created_at` までのイベント全部（投稿、プロフィール、フォローの一覧、削除依頼）。
events.redb（原本・点数・ベクトル）、検索の索引、作り直しで残した古い索引から消える（古い索引は検索に使わない。付け替えの直後に ingest が落ちたときと、ログに
`mirror_kept_index_not_cleaned` が出たとき（古い索引が壊れていて書けない）は、そこに残る。
`argus mirror --drop-previous` で索引ごと消える）。公開鍵と時刻を `meta.redb` に
覚えるので、ほかの取り込み元・照合・backfill・再起動・復元のどれからも戻らない。その公開鍵を含む墓標と置き換えの
記録も消す（1 時間に 1 回まで、まとめて。要求の直前 15 分の削除依頼の墓標だけは、対象の時刻が要求より後かもしれないので残す）。要求より後の新しい投稿はふつうに入る。要求への削除依頼（kind 5）は効かない。
要求そのものは保存しない。

**どう読むか。** ingest が取り込み元ごとに、起動時と 1 日 1 回は全件、その間は 5 分ごとに新しい 1 ページを、別の短い接続で
読む。だから過去の要求のための backfill は要らず、復元で失われた記録も次の読み取りで戻る。リレーが読めない形で返した要求は
飛ばし、件数を `vanish_requests_unreadable` に出す。`argus_ingest_vanish_last_read_timestamp_seconds` は起動の時刻から始まり、
全件を読み終えるたびに進む。進まなければ警報 `ArgusVanishRequestsUnread` が出る。

**初めて有効にする。** 消したものは戻せないので、必ず 2 段階で行う。

1. `argus.toml` に `[vanish]` を足し、`mode = "dry_run"` と URL を書いて ingest を作り直す。何も記録せず、何も消さない。

   ```sh
   docker compose logs --since 10m ingest | grep '"phase":"vanish_dry_run"' | tail -1
   curl -fsS http://<ARGUS_INGEST_METRICS_IP>:9091/metrics | grep '^argus_ingest_vanish_'
   ```

   出るのは件数だけ: 要求の数（`requests_all_relays`・`requests_own`・`requests_source`、従わない
   `requests_other`、署名などが不正な `requests_rejected`）、従う公開鍵の数（`authors_honoured`）、消えるイベントの数
   （`events`）、1 つの公開鍵で最も多い数（`largest_author_events`）。
2. 数が見込みどおりだと確かめ、events.redb の写し（[§6.6](#66-eventsredb-を失ったとき)）が新しいことを見てから、
   `mode = "apply"` にして ingest を作り直す。`vanish_recorded` の後、保守が 1,000 件ずつ消す（`vanish_removed`、
   `argus_ingest_vanish_removed_total`）。終わったら `argus_mirror_lag_seconds` が 0 に戻ることを見る。

`mode` を `off` や `dry_run` に戻しても、それまでに従った要求は効いたままになる。`apply` で一度でも記録した後は、
この機能より前の版へ戻せない（その版はジャーナルの記録を読めず、消した人のイベントをまた取り込む）。

**どこに、いつまで残るか。**

| 場所 | 残るもの | いつまで |
| --- | --- | --- |
| 検索（serve の答え） | なし | mirror が写した時点（ふつう数秒）。開いている `following:` の購読は、終わるまで元の一覧を使う |
| OpenSearch のファイル | 消した文書の中身（検索では読めない） | 背景のマージで書き直されるまで。期限は無い |
| events.redb の空いたページ | 同上 | 次に使われるまで |
| events.redb の写しとジャーナルの保管 | 消す前のイベント | 消した後の写しが 2 つ取れるまで（ふつう 2 日）。その写しから戻すと、保管と `meta.redb` の記録が消し直す |
| 日次の書き出し | 公開鍵と ID（本文は無い） | 7 日と 4 週。消した公開鍵と時刻の記録は、戻らないようにするため残り続ける |
| 手で取った写し | 消す前のイベント | 自動では消えない。消すか、残す判断を記録する |
| 取り込み元のリレーと、ほかのリレー | Argus の外 | それぞれの判断 |

### 7.6 反応の数

`likes:`・`reposts:`・`zaps:`・`replies:` と `sort:top`・`sort:hot` のために、ingest が反応を数える
（`[reactions]`、既定は無効）。無効の間、serve はこれらを 422 `unsupported_operator` で断り（0 件とは答えない）、WebUI も出さない。
serve は同じ `argus.toml` の節を起動の時に読む。だから**先に ingest だけを作り直し**、過去を数え終えてから
（下の `argus_ingest_reactions_past_unread` が 0、`argus_ingest_reactions_due` がほぼ 0）serve を作り直す。

**始める。** 鍵を 1 度だけ作り、`argus.toml` に節を足して ingest を作り直す。鍵は画面にもログにも出さない。

```sh
# root で。23101 は ingest のグループ
(umask 077; openssl rand -hex 32 > policy/reactions.key)
chown root:23101 policy/reactions.key && chmod 0640 policy/reactions.key
```

```toml
[reactions]
enabled = true
secret_file = "/etc/argus-policy/reactions.key"
```

**鍵。** 表にあるのは、反応した人と反応の ID の鍵付きハッシュ、種類、対象の投稿、日付（時刻は捨てる）。鍵が無ければ、
ハッシュから公開鍵は求められない。ただし反応そのものはリレーで公開されているので、完全には隠せない。**events.redb の写しと `journal-archive/` は、誰が反応したかが
分かるものとして扱う**: 同じ投稿への公開の反応と突き合わせれば、ハッシュが誰のものか分かり、ジャーナルには取り消し
（kind 5）や消去要求の公開鍵とハッシュが並んで入る。配る前に消すか、渡さない。鍵は `state/` と
バックアップ用ボリュームに置かず（設定が拒否する）、写しも同じ場所に置かない。失くしたり漏れたりしたら新しい鍵を作って
ingest を作り直す。起動のときに表を空にし、下の順で初めから数え直す（過去を読み終えるまで段は一つも
変わらず、返信・取り消し・消去要求の分も古いまま残る）。

**過去の反応をどう読むか。** 有効にすると次の順で進む。どこで止めても続きから始まる。

| 段階 | 負荷 | 長さの目安 |
| --- | --- | --- |
| 過去の反応を新しい順に読む | 取り込み元に 1 秒 1 回、500 件（およそ 400 KB）の REQ 1 本。ほかの照合と同じ `requests_per_second` に従い、2 回/秒ならその半分を使う | 100 万件に 35 分。全部で何件かは読むまで分からない |
| 保存済みの投稿から返信を数える（同時に進む） | events.redb を 1 秒 5,000 件読み、返信の行とジャーナルの記録を 1 秒 1 つ書く | 100 万件で 3〜4 分 |
| 段を付けて書き直す（すべての取り込み元の過去を読み終えてから） | OpenSearch に最大で 1 秒 `documents_per_second` 件（既定 50） | 100 万件で 6 時間ほど |

長さは設計の時の見積もりで、測ったものではない。その後は届いた反応だけを数え、書き直しはそのうち段を超えた分だけ。
作り直しと違い、書き直しはふつうの更新として流れる。OpenSearch の親ブレーカーが作動したり（`argus_mirror_bulk_errors_total`
が増える）`argus_mirror_lag_seconds` が残るなら、`documents_per_second` を下げて ingest を作り直す（読んだ反応は失われない）。
索引の作り直しと同時には始めない。過去を待つのは最初の 1 回だけで、後から取り込み元を足しても、ほかの反応の更新は止まらない。

```sh
curl -fsS http://<ARGUS_INGEST_METRICS_IP>:9091/metrics | grep '^argus_ingest_reaction'
```

- `argus_ingest_reactions_past_unread`: 過去を読み終えていない取り込み元の数。0 になると段を付け始める。
- `argus_ingest_reactions_due`: 見直しを待つ投稿の数。0 に近づけば追いついた。
- `argus_ingest_reaction_steps_total`: 段が変わって書き直した投稿の数。
- `argus_ingest_reactions_total{result}`: 読んだ反応。`counted`（数えた）、`repeated`（数えてある）、`no_post`（投稿が
  Argus に無い）、`refused`（拒否リスト、消去要求をした人、取り消し済み、自分の投稿への反応）。署名が不正なものと対象の
  無いものは数えずに捨てる。どれも件数だけで、人や投稿の印は付かない。
- ログの `reactions_unreadable`: リレーが読めない形で返した反応の数。飛ばして先へ進む。

**止める。** `enabled = false` にして ingest と serve を作り直すと、読むのをやめ、演算子を断る。付けた段は索引に残る。
止めている間の取り消し・消去要求・拒否リストは、もう一度有効にした時に表へ反映する（それまで表には消した人のハッシュが残る）。

**戻せないこと。** 最初に数えた時に events.redb の形式が 3 になり（`argus_ingest_events_schema 3`）、これより前の版は
開けない。前の版へ戻すには、有効にする前の events.redb の写しから戻す（[§6.6](#66-eventsredb-を失ったとき)）。だから有効に
するのは、この版で問題が無いと分かってからの別の手順にする。

### 7.7 受信の上限とリレーのイベントの大きさ

`absolute_input_bytes`（既定 512 KiB）は取り込み元のリレーの `maxWebsocketPayloadSize`（か
`maxEventSize` + フレームの余白）以上にする。小さいと、大きなイベント 1 つが、それを含むすべての窓を
止める（backfill は `relay control message reached its byte limit`、照合は `ids_limit` で未完了、ライブは
切断）。上げても索引に入るものは広がらない（`[size_limits]` が `rejected_size` で落とす）。ただし
フォローの一覧（kind 3）は `kind3_event_bytes`（既定 1 MiB）まで索引に入るので、kind 3 を取り込むなら
`absolute_input_bytes` をそれ以上にする（下回ると起動時に `config_kind3_input_short` を警告する。配備の
`deploy/argus.toml` は 1,310,720）。kind 5 には
`[size_limits]` を適用せず、`absolute_input_bytes` だけが上限なので、読めた削除はすべて反映する。リレーの
上限を変えたら見直し、ingest と backfill を作り直す。

### 7.8 フィード（kind 31890）

`feed:` を使えるようにする手順。索引の作り直しは要らない。

1. 新しい版を今の設定のまま配備する（この時点で動きは変わらない）。
2. 必要なら過去の定義を先に取り込む（[§3.8](#38-過去の投稿を取り込むbackfill) の `--kinds 31890`）。
3. 取り込み元の `kinds` に 31890 を足して ingest を作り直す。月次の照合の周回は最初からやり直しになる（`monthly_checkpoint_invalid`）。
   承認を待っている大きな消去は、周回の中でもう一度見つかる。
4. `[serve] feeds = true` にして serve を作り直す。`public_origin` が無いと起動しない。NIP-11 の `limitation.feeds` が `true` になり、画面に「フィード」が出る。

止めるには `feeds = false` に戻して serve を作り直す。開いている購読は切れ、`feed:` は 422 になる。取り込みはそのままでよい。

**この機能より前の版へ戻すとき。** 前の版は kind 31890 を知らないので、ingest を止め、設定から 31890 と `feeds` を外し、索引から
kind 31890 の文書を消してから戻す（残すと COUNT と件数の推移に数えられ、検索が当たると 1 件短いページになる）。フィードを含む
ジャーナルや保管の記録を前の版で読み直すことはできない。

**望ましくないフィード。** 取り込み元のリレーで消すと、照合でここからも消える。作者ごと断るなら拒否リスト（[§7.1](#71-拒否リスト)）。
フィードは名前や説明を探した人と、リンクを開いた人にしか見えず、新着の一覧は無い。

### 7.9 人のリスト（kind 30000・39089）

`in:` と、フィードの `list` を使えるようにする手順。索引の作り直しは要らない。順序は [§7.8](#78-フィードkind-31890) と同じ理由でこうなる。

1. 新しい版を今の設定のまま serve と scorer に配備する（前の版は新しい kind と `lists` を含む `argus.toml` を読めない）。
2. 取り込み元の `kinds` に 30000 と 39089 を足し、ingest を新しい版で作り直す。月次の照合の周回は最初からやり直しになる。
3. 前からあるリストを取り込む（[§3.8](#38-過去の投稿を取り込むbackfill)）。古いリストも使われるので `--since 0 --kinds 30000,39089` とする。
4. `[serve] lists = true` にして serve を作り直す。NIP-11 の `limitation.lists` が `true` になる。

3 の前に 4 をすると、まだ取り込んでいないリストは 422 `list_not_found` になる。リストは検索の結果に出ず、文書は番地（`d`）だけを索引に持つ。
`[size_limits]` を超える版（タグ 2,000 個、`content_bytes`、`event_bytes`）は取り込まない。前の版があればそれを使い続け、無ければ `list_not_found` になる。

止めるには `lists = false` に戻して serve を作り直す。`in:` もリストを使うフィードも 422 `unsupported_operator` になる。

**この機能より前の版へ戻すとき。** 設定から 30000・39089 と `lists` を外し、ingest を戻し、索引から 2 つの kind の文書を消してから、serve と
scorer を戻す（残すと COUNT と `from:` に数えられる）。リストを含むジャーナルや保管の記録を前の版で読み直すことはできない。もう一度進めるときは
backfill ではなく `argus mirror --reconcile` で索引を埋める（store はリストを持ったまま）。

### 7.10 公開の統計

`GET /api/stats`（[API §3.9](api.md#39-get-apistats)）と、そのページ `/stats`。設定は [設定 §4.7](configuration.md#47-公開の統計)。

- **始める・止める。** `.env` の `ARGUS_STATS` を `on` か空にして serve を作り直す。数はメモリにだけあり、止めれば消える。
- **ページ。** `on` のとき `GET /stats` がこの数のグラフを出し、検索画面の「統計」のリンクも出る（NIP-11 の `limitation.stats`）。止めれば
  どちらも消える。公開しているなら、前段でも続けて `/stats` と `/api/stats` を通す（[§3.9](#39-公開する前段のリバースプロキシ)）。通すまで、
  リンクの先は閉じた経路の 418 になる。先に `ARGUS_STATS_HIDDEN` を見直す（通した時から数は公開される）。
- **名前を隠す。** ハッシュタグかクライアントを `ARGUS_STATS_HIDDEN` に足して serve を作り直す。空いた場所には次の名前が入る。
  クライアントの投稿は「その他」に残る。
- **指標。** `argus_serve_stats_counts_total{range,result}`（`ok` か失敗の種類）、`argus_serve_stats_count_seconds{range}`、
  `argus_serve_stats_last_success_timestamp_seconds{range}`（まだなら 0）。無効なら出ない。`argus_serve_os_errors_total` には数えない。
- **失敗したとき。** ログの `phase="stats_failed"` に期間と種類、期間が答えから外れたときは `phase="stats_dropped"`。`timeout`・`incomplete` が
  続くなら OpenSearch の負荷（[§8.3](#83-opensearch-とホストの資源)）、`no_view` なら検索も止まっている（[§9.3](#93-serve-が-healthy-にならない検索が-503)）。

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
| `alerts.yaml` | 取り込み（`ArgusVanishRequestsUnread`、`ArgusIngestStopped`、`ArgusLastEventOld`、`ArgusHourlyReconcileOverdue`、`ArgusIngestSafeMode`、`ArgusRemovalDeferred`）、serve（`ArgusSearchUnavailable`、`ArgusLiveDeliveryParked`、`ArgusLiveDeliveryInterrupted`、`ArgusInitialWorkerUnhealthy`、`ArgusSubscriptionCapacityFull`・`Rejected`）、公開の経路の Traefik の指標（`ArgusPublic5xx`、`ArgusSearchP95`）、検査と書き出し、events.redb の写しとジャーナルの保管（`ArgusEventsCopyStale`、`ArgusJournalArchiveLarge`。§6） |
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
docker compose --profile search exec opensearch curl -s -K /run/secrets/admin.curlrc \
  'http://127.0.0.1:9200/_nodes/stats/jvm,breaker?filter_path=nodes.*.jvm.mem.heap_used_percent,nodes.*.jvm.gc.collectors.old,nodes.*.breakers.parent.tripped'
```

| 項目 | 注意の目安 |
| --- | --- |
| メモリ PSI（full、avg60） | 10% 超が 10 分 |
| iowait | 40% 超が 10 分 |
| 他のサービスの読み出しの待ち時間 | 平常時の中央値の 2 倍超が 10 分 |
| OpenSearch のヒープ・GC | 85% 超が続く、old GC が増え続ける、breaker が作動 |
| OpenSearch のメモリ | anon（`argus_opensearch_memory_anon_bytes`）が 2.5 GiB 超、OOM（`OutOfMemoryError`）。上限に近いだけならページキャッシュで正常 |
| 意味検索 | p95 が 300 ms 超（`argus_serve_semantic_embed_seconds` は問いの埋め込みだけ）、503 `semantic_busy` が続く |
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
  OpenSearch が healthy なのに 401 や 403 で断られるなら、パスワードを替えた後に起動し直していないか、`apply` が要る
  （[§11.3](#113-変える)）。
- 新しい順の REQ が `live updates unavailable: search index behind` で閉じる（`ArgusSearchIndexBehind`・`ArgusMirrorLag`）: ingest の mirror が
  遅れている・止まっている（ingest が止まっていれば、起動して追いつくまで）。`argus_mirror_lag_seconds`、
  `argus_mirror_restarts_total`、ingest のログの `mirror_*`、作り直し中でないか（§6.7）。
- `argus_mirror_rejected_total` が 0 より大きい（`ArgusMirrorRejected`）: OpenSearch が受け付けない文書が
  あり、その文書は検索に出ない。`docker compose logs ingest` の `document skipped`
  （ID と理由）を確かめる。指標は ingest を起動し直すと 0 に戻るが、文書が受け付けられたわけでは
  ない。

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
  percolate の失敗を調べる。mirror の次の位置で照合が進めば解ける。ログ `live_slide_stuck`（batch、購読の数、
  `timeout`）なら、時計で動く範囲（`until:-1h`）の読み出しか照合が失敗している。1 秒ごとにやり直し、
  成功すれば解ける。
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

## 10. OpenSearch Dashboards（運用者だけ）

索引の件数を眺めるための、運用者の私用の画面。Dashboards 自身の OpenID Connect ログインで、提供者の 1 つのグループだけを
通す。何ができるかは OpenSearch の権限（[§11](#11-opensearch-のアカウント)）が決める。Compose のプロファイル `dashboards` に
あり、ほかのサービスは再起動せずに足せて、消しても影響しない。

```text
ブラウザ ─ Traefik ─ dashboards（ログイン）─ dashboards-gate（関門）─ opensearch（トークンと権限を確かめる）
                        └─ OpenID の提供者
```

### 10.1 守ること

**権限。** 要求はどれも、ログインした人の ID トークンのまま OpenSearch まで届く。OpenSearch が毎回、署名、発行者、宛先、期限と
グループを確かめ、グループにはロール `argus_dashboards_user` だけを与える。events の検索と、保存オブジェクト
（`.argus-dashboards`）の読み書きができ、events の書き込み・削除、設定の変更、アカウントの管理はできない。

**関門**（`deploy/dashboards/rules.mjs`）は重い検索を止めるためのもので、権限は持たない。OpenSearch には利用者ごとの検索の
上限が無く、短い正規表現 1 つでもヒープを使い切って落ちうるので、**許したものだけ**を組み立て直して送る。Dev Tools も
同じ関門を通る。

| 対象 | できること |
| --- | --- |
| events の alias（`argus-events`） | `_search` と項目の一覧だけ。索引を作り直しても alias についていく |
| `.argus-dashboards`（保存オブジェクトの索引） | 読み書き。索引の削除、設定の変更、events を指す alias は断る |
| それ以外の索引と、クラスタの設定、アカウントの管理 | 断る（版、health、自分のアカウントの読み取りだけ） |

events の検索には次を必ず付ける。クラスタ全体の設定は変えていないので、ingest・serve・scorer には影響しない。

- `created_at` の範囲（無ければ 400、最長 400 日）。画面の既定は直近 24 時間、自動更新は止めてある。
- 同時に 1 つ（ほかは待つ）、`timeout` 10 秒、12 秒で取り消し。ブラウザを閉じると実行中の検索も取り消す。
- 文書は 500 件、集計は 12 個・3 段、見積もりのバケットは全部で 5,000 個まで（異なり数と百分位は 1 つを 20 個と数える）。
  `bot` は 1 つの検索に 4 回まで。メモリを決める指定（百分位の精度など）は受け付けない。
- 正規表現とワイルドカードは 200 文字（正規表現を含む Lucene の検索は全体で）、1 つの検索に 100 個（対象の項目の数を
  掛ける）まで。正規表現では `{ } & ~ < > "` を使えず、`+` は 4 個まで。
- 人のリスト（kind 3・30000・39089）と期限切れの投稿を除く（公開の検索と同じ）。`sources` や `judge` は返さない。
- `pubkey` と `id` では集計も並べ替えもできず、集計の中のフィルタにも使えない（人の順位を作らない。ヒープも守る）。

関門はほかに、OpenSearch 3.10 の設定では書けない 2 つを断る。メールアドレスが未確認の人と、ロールの無い人（空の画面を
見せずに 401 で終える）。パスワードは Dashboards 自身と非常用（§10.4）のアカウントのものだけを通す。

索引に無いものを 2 つ補う。`created_at` は秒の整数なので日時として見せ、`bot` はプロフィールで bot と名乗る投稿者
（検索の `is:bot` と同じ。10 分ごとに読み直す）を `bot:true`・`bot:false` で絞れるようにする。
使えない画面: スクリプトを使うもの（Visual Builder（TSVB）、scripted field、Vega の中のスクリプト）、Discover の前後の投稿の
表示（surrounding documents）、Lucene 構文での `created_at` と `bot`（DQL かフィルタなら使える）と、項目名でない語の後の `:`。
断った理由は画面に出る。新しい項目を索引に足したら `rules.mjs` の `FIELDS` にも足す（足すまで画面に出ないだけ）。

**ログイン。**

- セッションは ID トークンの期限（提供者の既定で 1 時間）で切れ、提供者に聞き直す。提供者にログインしたままなら操作は要らない。
  **グループから外した人と、写し取られたクッキーは、最長でその期限まで使える**。すぐ全員を切る方法は §10.3。
- ログインの要求には PKCE も nonce も無い（Dashboards 3.10 が対応していない）。コードの引き換えにはクライアントの秘密が要り、
  `state` が始めたブラウザに結び付け、戻り先は固定。提供者の側では **PKCE を必須にしない**（必須にすると誰も入れない）。
- ブラウザから来た `Authorization` は Traefik が消す。Dashboards はそれでもセッションを開くため。
- ログインしていない人に答えるのは、ログインのページと、その部品（`/bootstrap.js`、翻訳、アイコン）、`/api/authtype` だけ。
- OpenSearch は提供者に接続しない。署名の鍵は `jwks.json` として渡しておく（鍵が変わったら §10.3）。
- Dashboards、関門、経路のログに URL、検索、名前、コードを出さない。OpenSearch の監査ログも切ってある（検索と名前が残るため）。

### 10.2 足す

先に [§11](#11-opensearch-のアカウント) のアカウントが要る。`.env` に `ARGUS_DASHBOARDS_HOST`・`ARGUS_DASHBOARDS_OIDC_ISSUER`・
`ARGUS_DASHBOARDS_OIDC_CLIENT_ID`・`ARGUS_DASHBOARDS_ALLOWED_GROUP` を書く（[設定ガイド §4.6](configuration.md#46-opensearch-dashboards)）。

提供者のクライアント:

| 項目 | 値 |
| --- | --- |
| 種類 | confidential（クライアントの秘密を持つ。public ではない） |
| PKCE | **必須にしない** |
| 戻り先（redirect URI） | `https://<ホスト名>/auth/openid/login` だけ |
| ログアウト後の戻り先 | `https://<ホスト名>` |
| 使える人 | 上と同じグループ 1 つだけ |
| スコープ | `openid`・`profile`・`email`・`groups` |
| ID トークンの署名 | RS256 |

```sh
# クライアントの秘密と、提供者の公開鍵。貼り付けた文字は画面に出ない。
sudo bash -euc '
  umask 077
  cd opensearch-secrets
  read -rsp "client secret: " secret && echo
  [ -n "$secret" ]
  printf %s "$secret" >client-secret' &&
  issuer=$(sed -n 's/^ARGUS_DASHBOARDS_OIDC_ISSUER=//p' .env) &&
  keys=$(curl -fsS "$(curl -fsS "$issuer/.well-known/openid-configuration" | jq -er .jwks_uri)") &&
  printf %s "$keys" | jq -e '.keys | length > 0' >/dev/null &&
  printf %s "$keys" | sudo tee opensearch-secrets/jwks.json >/dev/null &&
  docker compose run --rm --no-deps opensearch-accounts apply    # applied。動いている OpenSearch に伝える（再起動は要らない）

# リバースプロキシとの間のネットワーク（internal）。Traefik を固定アドレス 10.88.7.2 でつなぐ。
docker network create --internal -o com.docker.network.bridge.gateway_mode_ipv4=isolated \
  --subnet 10.88.7.0/29 argus_dashboards

docker compose --profile dashboards build dashboards
docker compose --profile dashboards up -d --no-deps dashboards-gate dashboards      # ここで外から見えるようになる
docker compose --profile dashboards ps          # 2 つとも healthy、公開ポートは無い
```

ログインしていない状態で `https://<ホスト名>/` が提供者のログインへ移り、`/api/status` が 401 になることを確かめてから入る。
画面の Saved objects から `deploy/dashboards/saved-objects.ndjson` を取り込むと、最初の画面「投稿の概要」（推移、種類、言語、
画像・動画、bot、クライアント、ハッシュタグ）ができる。取り込み直すと、同じ ID の保存オブジェクトを上書きする。自分で
変えるときは複製してから。終わるときは画面の右上から出る（提供者のセッションも終わる。提供者がログアウトの確認を出すことがある）。

- **経路**: Traefik の label は `compose.yaml` にある（アクセスログとトレースは切る）。`Authorization` を消す middleware を外さない。
- **外への通信**: 外へ出られるのは Dashboards だけ（提供者に届くため）。同梱のプラグインはログイン以外をすべて外し、
  地図と Vega の外部 URL を切ってある。OpenSearch には直接届かず、関門だけに届く。

### 10.3 更新と確認

- 関門が断った要求は、状態の番号と相手（events、saved objects、other）だけを `docker compose logs dashboards-gate` に出す。
  理由は画面と応答にだけ出る。
- **提供者が署名の鍵を替えたとき**: ログインが 401 で終わるようになる（公開の検索には影響しない）。§10.2 の `jwks.json` を
  取り直して `opensearch-accounts apply`（§10.2 の `issuer=` から `apply` まで）。提供者の鍵を替える予定があれば、替える前に新旧の両方を含む `jwks.json` を入れておけば止まらない。
  見張りは無い: healthcheck もアラートも気づかず、次にログインする運用者が気づく。
- **グループ、発行者、クライアント ID を変えるとき**: `.env` を直し、発行者を変えたなら `jwks.json` も
  取り直して `opensearch-accounts apply`、`docker compose --profile
  dashboards up -d --no-deps dashboards`。3 つとも空にして `apply` すると、OpenSearch はどのトークンも受け取らない。
- **クライアントの秘密を変えるとき**: `client-secret` を置き換えて `opensearch-accounts prepare`、`docker compose restart dashboards`。
- **すぐ全員を切るとき**: `docker compose --profile dashboards stop dashboards`。クッキーの鍵を作り直すには
  `opensearch-secrets/cookie-password` を消し、`opensearch-accounts prepare`、`docker compose start dashboards`。
- OpenSearch を更新するときは `deploy/dashboards/Dockerfile` も同じ minor にそろえる（Dashboards は、自分より
  古い minor と、別の major の OpenSearch に接続しない）。更新後の最初の起動で保存オブジェクトを
  `.argus-dashboards_2` のような新しい索引へ移し、古い索引は残る。途中で止まって起動しないとき（ログに
  another instance と出る）は、`dashboards` を止め、alias の付いていない**新しい方の**索引だけを §10.5 の要領で消して起動し直す。
- `just check-dashboards` が規則の試験、`just check-dashboards-live` が使い捨ての OpenSearch に対する試験
  （各アカウントが自分の仕事だけをできること、索引が変わらないこと、迂回できないこと、運用者のほかは入れないこと）。
  `deploy/dashboards/`、`deploy/opensearch/` か compose の `dashboards*`・`opensearch*` を変えたら両方。

### 10.4 入れないとき

| 見えるもの | 意味 |
| --- | --- |
| Dashboards が再起動を繰り返す | 提供者の `/.well-known/openid-configuration` に届かない。戻れば自分で起動する |
| 提供者のページで止まる | 戻り先の誤り、グループの外の人 |
| ブラウザが「リダイレクトが多すぎる」と出す | 提供者がログインの要求を断っている。クライアントで PKCE が必須になっている、クライアント ID かスコープの誤り |
| 提供者から戻って 401 | クライアントの秘密の誤り、メールアドレスが未確認、グループの名前の違い、`jwks.json` が古い、時計のずれ |
| 502 | 関門は動いているが OpenSearch に届かない |

提供者が落ちている間に見たいときは、`dashboards/emergency.yaml` を重ねて関門と Dashboards を起動し直すと、パスワードの画面に替わり（トークンは受け取らない）、
ホストの 127.0.0.1:5601 だけに出る（リバースプロキシからは外れる）。

```sh
docker compose -f compose.yaml -f dashboards/emergency.yaml --profile dashboards up -d --no-deps dashboards-gate dashboards
sudo cat opensearch-secrets/emergency           # argus-emergency:<パスワード>
# 手元で ssh -N -L 5601:127.0.0.1:5601 <ホスト> を開き、http://localhost:5601 を見る。終わったら元に戻す:
docker compose --profile dashboards up -d --no-deps dashboards-gate dashboards
docker compose run --rm --no-deps opensearch-accounts rotate emergency
```

### 10.5 消す

```sh
docker compose --profile dashboards rm -sf dashboards dashboards-gate
docker network rm <project>_dashboards-gate <project>_dashboards-sso      # emergency.yaml を使ったなら <project>_dashboards-front も
docker compose --profile search exec opensearch \
  curl -s -K /run/secrets/admin.curlrc '127.0.0.1:9200/_cat/indices/.argus-dashboards*?h=index'
docker compose --profile search exec opensearch \
  curl -s -K /run/secrets/admin.curlrc -XDELETE '127.0.0.1:9200/.argus-dashboards_1'   # 上に出た名前ごと
docker image rm argus-dashboards:3.10.0-sso
# .env の ARGUS_DASHBOARDS_OIDC_ISSUER・_OIDC_CLIENT_ID・_ALLOWED_GROUP を消して:
docker compose run --rm --no-deps opensearch-accounts apply               # もうトークンを受け取らない
# Traefik を外してから: docker network rm argus_dashboards。提供者のクライアントと、opensearch-secrets の client-secret と jwks.json も消す。
```

OpenSearch に作るのは `.argus-dashboards_1`（1 MB 未満）とその alias だけ。索引を消すと、自分で作った画面も消える
（残すなら先に画面の Saved objects から書き出す）。

## 11. OpenSearch のアカウント

OpenSearch は、アカウントの無い要求に答えない（security プラグイン）。使う側はそれぞれ自分のアカウントを持ち、自分の仕事に
要ることだけができる（`deploy/opensearch/security/roles.yml`）。

| アカウント | 使うもの | できること | ファイル |
| --- | --- | --- | --- |
| `argus-ingest` | ingest（mirror、作り直し、突き合わせ、`argus mirror`） | events の索引と mirror の state の作成、読み書き、削除、alias | `ingest` |
| `argus-serve` | serve | events の検索、state の読み取り、`argus-live` の読み書き | `serve` |
| `argus-scorer` | scorer | events の検索、state の読み取り | `scorer` |
| `argus-monitor` | OpenSearch の healthcheck | クラスタの health | `monitor.curlrc` |
| `argus-dashboards` | Dashboards 自身 | `.argus-dashboards*` だけ | `dashboards`（`dashboards.yml` の中身になる） |
| `argus-emergency` | 提供者が落ちている間の運用者（[§10.4](#104-入れないとき)） | グループの人と同じ | `emergency` |
| `argus-admin` | コンテナの中での運用の操作と `opensearch-accounts` | 全部 | `admin.curlrc` |

- HTTP は平文で、search ネットワークの中だけ。その通信を読める人はパスワードも読めるが、それにはホストの root が要り、
  root はファイルも読める。証明書を置かないので、期限切れで検索が止まることは無い。ノード間の TLS はプラグインが
  求めるので、コンテナが起動のたびに自分だけの証明書を作り、loopback だけで待つ。
- アカウントなしで答えるのは、プラグイン自身の `/_plugins/_security/health` と `whoami`（古い名前の
  `/_opendistro/_security/` でも同じ）、それに `OPTIONS` だけ（プラグインの作りで、
  止められない。索引の中身は出ない。search ネットワークの中からだけ届き、関門は通さない）。
- ID トークンの期限と署名の方式（RS256 だけ）は、関門も確かめる。プラグインは、期限の書かれていないトークンを断らないため。
- 取り込み、写し、書き出し、検査（redb だけを読むもの）は OpenSearch のアカウントを使わない。
- アカウントの要らない試験は、同じイメージを `DISABLE_SECURITY_PLUGIN=true` で起動する（`just check-os`、`just e2e`）。

### 11.1 作る

パスワードは `opensearch-accounts` が乱数（256 ビット）で作り、ファイルだけに書く。画面、環境変数、ログには出ない。各ファイルは
読む 1 つの利用者だけのもの（0400）で、各サービスには自分のものだけをマウントする。

```sh
sudo install -d -o root -g root -m 0700 opensearch-secrets
docker compose run --rm --no-deps opensearch-accounts prepare
sudo sh -c "stat -c '%a %u %n' opensearch-secrets/*"  # どれも 400（client-secret と jwks.json は自分で置くもの）
```

`prepare` は足りないものだけを作る（何度実行しても、あるパスワードは変わらない）。OpenSearch は**最初の起動でだけ**ファイルを読み、
自分の索引（`.opendistro_security`）に写す。その後の変更は `apply` で送る。`opensearch-secrets/` は秘密なので、写しを取るなら
暗号化する。失っても作り直せる（§11.3）。

### 11.2 アカウントの無い版から移る

古い OpenSearch はパスワードを付けた要求にもそのまま答えるので、先に Argus を新しい版にし、最後に OpenSearch を替える。索引は
作り直さない。順番を変えない（逆だと、古い Argus の検索が断られる）。古い OpenSearch の前では古い Argus も healthy に見えるので、
手順 4 の前に `docker compose images ingest scorer serve` で **3 つとも新しい版**であることを確かめる（`.env` に
`ARGUS_SERVE_IMAGE` があれば、それも新しくする）。

| 手順 | 検索 | 新しい投稿 | live の購読 |
| --- | --- | --- | --- |
| 1. 新しい OpenSearch のイメージを新しい名前でビルドし（[§3.4](#34-イメージ)）、§11.1 の `prepare` も `ARGUS_OPENSEARCH_IMAGE=<新しい名前>` を付けて実行 | そのまま | そのまま | そのまま |
| 2. 新しい Argus で ingest（[§5.2](#52-ingest-を更新する)）と scorer | そのまま | ingest の再起動の分だけ遅れる | そのまま |
| 3. 新しい Argus で serve（[§5.3](#53-serve-を再起動更新する)） | serve の再起動の間（十数秒）なし | 同じ間は見えない | 1001 で閉じ、つなぎ直す |
| 4. `.env` の `ARGUS_OPENSEARCH_IMAGE` を新しい名前にして `docker compose --profile search up -d --no-deps opensearch` | 約 40 秒〜1 分の間 503 | 最長で 1 分ほど遅れて届く | 開いたまま |

`opensearch` は必ず猶予（60 秒）つきで止める。強制終了すると、次の起動で書き込みの記録を読み直すので数分かかる。
手順 4 の後で確かめる:

```sh
docker compose --profile search ps opensearch                             # healthy
docker compose --profile search exec opensearch curl -s -o /dev/null -w '%{http_code}\n' '127.0.0.1:9200/'        # 401
docker compose --profile search exec opensearch curl -s -K /run/secrets/admin.curlrc '127.0.0.1:9200/argus-events/_count'
docker compose logs --since 2m ingest serve scorer | grep -E 'status 40[13]|invalid OpenSearch response'    # 何も出ない
```

serve は断られた検索をログに出さない（`argus_serve_os_errors_total` だけが増える）ので、最後に外から検索して決める。

**戻す。** 手順 4 の前なら、Argus のイメージと `compose.yaml` を戻すだけ。手順 4 の後は、Dashboards があれば外し
（`docker compose --profile dashboards rm -sf dashboards dashboards-gate`。前の `compose.yaml` はこれを知らず、公開の経路ごと残る）、
**先に OpenSearch を**古いイメージに戻し
（索引はそのまま開く。`.opendistro_security` は使われない小さな索引として残る）、それから Argus を戻す。もう一度移るときは、古いイメージが動いている
うちに `.opendistro_security` を消す（残っていると、直したファイルを読まずに前のアカウントとロールを使う）。`opensearch-secrets/` は、
OpenSearch を前の `compose.yaml` で作り直すまで消さない（マウントしているファイルが無いと、次の起動で上がらない）。

### 11.3 変える

```sh
docker compose run --rm --no-deps opensearch-accounts apply              # roles.yml、.env のログイン、jwks.json の変更を送る
docker compose run --rm --no-deps opensearch-accounts rotate serve       # 1 つのパスワードを替える。すぐ後に:
docker compose restart serve                                             # ファイルは起動のときに読む
```

- `rotate` の名前は `argus-` を除いたアカウントの名前（`ingest`・`monitor`・`admin` など）。
  替えてから再起動するまで、そのサービスの要求は断られる。`monitor` と `admin` は再起動が要らない。`dashboards` は `docker compose
  restart dashboards`。
- `roles.yml` はイメージの中にある。変えたらビルドして、`apply` で送る（OpenSearch の再起動だけでは変わらない）。`argus_admin` の
  ロールだけは REST では変えられない。
- **`admin` のパスワードを失った、アカウントの索引が壊れた**: ファイルから作り直す。検索は 1 分ほど止まる（起動 2 回分）。events の索引には触れない。

  ```sh
  docker compose run --rm --no-deps opensearch-accounts prepare
  docker compose --profile search stop -t 60 opensearch
  docker compose --profile search run -d --name opensearch-open -e DISABLE_SECURITY_PLUGIN=true opensearch
  until docker exec opensearch-open curl -fs '127.0.0.1:9200/_cluster/health?wait_for_status=yellow'; do sleep 2; done
  docker exec opensearch-open curl -fsS -XDELETE '127.0.0.1:9200/.opendistro_security'
  docker stop -t 60 opensearch-open && docker rm opensearch-open
  docker compose --profile search up -d --no-deps opensearch              # 最初の起動としてファイルを読む
  ```
