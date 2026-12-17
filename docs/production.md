# 本番の構成と運用（Docker だけで動かす）

Argus の本番は `deploy/compose.yaml` だけで成り立つ。ホストに Argus 用の systemd unit、timer、
socket、cron、常駐スクリプト、ファイアウォールの規則を置かない。配備ディレクトリで

```sh
docker compose --profile search up -d
```

を実行すれば全体ができ、ホストの再起動の後も Docker の restart policy だけで同じ状態に戻る。
ホストに要るのは Docker Engine と Compose、配備ディレクトリのファイル（下の表）、バックアップ用の
別ボリュームのマウント、外部ネットワーク 3 つ（relay、edge、backend）、Docker と同居する監視の
Alloy だけである。

この文書の `<配備ディレクトリ>` などの山括弧は、配備先ごとの値に置き換える。アドレスは
`deploy/compose.yaml` の既定値で、`.env` で変えられる。

- 要件: Compose 2.33.1 以降（`gw_priority`）。
- 詳しい手順: 配備と公開は [runbook.md](runbook.md)、OpenSearch は
  [runbook-opensearch.md](runbook-opensearch.md)、監視は [deploy/alloy/README.md](../deploy/alloy/README.md)。

## 1. サービス

| サービス | 起動 | 実行ユーザーと権限 | ネットワーク | restart |
| --- | --- | --- | --- | --- |
| `ingest` | 常時 | 23101:23101、capability なし | relay、metrics | `unless-stopped` |
| `serve` | 常時 | 23102:23102、capability なし | backend、edge、search、metrics、upstream | `unless-stopped` |
| `opensearch` | `--profile search` | イメージの既定、capability なし | search | `unless-stopped` |
| `argus-mirror` | `--profile search` | 23103:23103、capability なし | search、metrics | `unless-stopped` |
| `backfill` | `--profile night` の一回限り | 23101:23101、capability なし | relay | `no` |

どのサービスも `no-new-privileges`、`ipc: private`、`init: true` で、ログは json-file
（10 MB × 3）。Argus の 4 つ（ingest、serve、argus-mirror、backfill）はルートファイルシステムも
読み取り専用（OpenSearch はイメージの中に書くので除く）。停止の猶予は serve が 30 秒、ほかは
60 秒で、どれも自分の停止の上限（ingest 45 秒、serve 20 秒）より長い。

### restart policy の意味

`unless-stopped` は、運用者が `docker compose stop` などで止めたとき以外は、プロセスが終わっても
ホストが再起動しても Docker が起動し直す。

- **ingest** の初回投入（kind 5 の全履歴の取得）が終わった後は、いつ起動し直しても安全である。
  起動のたびに `meta.redb` の閉じ方を確かめ、きれいに閉じていなければ写しの全検査を経て開く
  （runbook の "Starting: fast path and full path"）。バックアップ用ボリュームが
  マウントされていないと bind の元がないので起動できず、ingest は止まったままになる
  （`ArgusIngestStopped`）。マウントしてから `docker compose up -d ingest` を実行する。
- **serve** は状態を持たないので、いつ起動し直しても安全である。設定が不正なら起動せず、
  restart policy がやり直し続ける（`docker compose logs serve` に理由が出る）。
- **argus-mirror** は OpenSearch がまだ応答しなくても終わらずに待つ（最大 30 秒間隔で再試行）。
  `depends_on` は `docker compose up` のときだけ効き、ホストの再起動のときは効かないが、
  この待ちがあるので順序は問わない。

## 2. ネットワーク

| 名前（Compose） | 種類 | 参加するもの | 用途 |
| --- | --- | --- | --- |
| relay | 外部、internal | ingest、backfill、上流の relay | 上流 relay からの取り込み |
| edge | 外部、外へ出られる | serve だけ | NIP-05 の外向き通信（DNS と TCP 443）。serve の既定経路 |
| backend | 外部、internal | 共有 Traefik、serve | 公開の HTTP（8080）と WebSocket（8081） |
| search | Compose が作る、internal、`gateway_mode_ipv4: isolated` | serve、OpenSearch、argus-mirror | 検索と索引の写し。ホストのアドレスもない |
| metrics | Compose が作る、internal | ingest、serve、argus-mirror | metrics の scrape |
| upstream | Compose が作る（名前は固定の `argus_upstream`）、internal、`gateway_mode_ipv4: isolated` | serve、入口の背後の relay | 入口（[api.md](api.md#入口v3-6)）から背後の relay へ。ホストのアドレスもない |

- **metrics** は internal なので外へは出られないが、ホストは bridge のゲートウェイのアドレス
  （既定 `10.88.3.1`）を持つ。だからホストのネットワークで動く Alloy は、メンバーの metrics の
  アドレスへ直接届く。ポートは公開しない。3 つとも metrics は、このネットワークの自分の
  アドレスだけで待ち受ける。
- 逆向きに、メンバーはこのネットワークからホストのゲートウェイのアドレスへ届く。ホストで
  全アドレス（`0.0.0.0`）やこのアドレスで待ち受けるサービスには、ホスト側で制限していなければ
  接続できる（argus-mirror は以前は search ネットワークだけで、ホストに届かなかった）。ingest は
  relay、serve は backend と edge のゲートウェイを通じて、以前から同じ立場にある。
- 外部ネットワークの名前は `.env` の `ARGUS_RELAY_NETWORK`、`ARGUS_EDGE_NETWORK`、
  `ARGUS_BACKEND_NETWORK`。Compose が作る 2 つのアドレスは `ARGUS_SEARCH_SUBNET` など
  （search）と `ARGUS_METRICS_SUBNET`、`ARGUS_METRICS_IP_RANGE`、`ARGUS_METRICS_GATEWAY_IP`、
  `ARGUS_SERVE_METRICS_IP`、`ARGUS_INGEST_METRICS_IP`、`ARGUS_MIRROR_METRICS_IP`（metrics）、
  `ARGUS_UPSTREAM_SUBNET`、`ARGUS_SERVE_UPSTREAM_IP`、`ARGUS_UPSTREAM_NETWORK`（upstream）。
  ホストの既存の経路と重ならない範囲を選ぶ。serve の metrics のアドレスを変えたら `argus.toml` の
  `[serve] metrics_listen` も合わせる。

## 3. serve の通信

serve にファイアウォールは置かない。通常の入口はネットワークと bind するアドレスが決め、serve が
外へ出るのは NIP-05 の取得だけで、その宛先はアプリが確かめる。

**入口。** 公開の HTTP（8080）と WebSocket（8081）は `argus.toml` の `listen`、`ws_listen` で
backend ネットワークの serve のアドレスだけに bind する。backend は internal で、参加するのは
共有 Traefik と serve だけ。metrics（9090）は metrics ネットワークの serve のアドレスだけに
bind する。edge、search、upstream では何も待ち受けない。serve は metrics に専用のアドレスを使うとき、
公開の待ち受けが全アドレス（`0.0.0.0`）であることを拒んで起動しない。ホストは各ブリッジの
ゲートウェイのアドレスを持つので、ホスト自身からは届く。

ファイアウォールがないことで残る限界:

- bind は届く相手を限らない。Linux はどのインターフェースに来た包みでも自分のアドレス宛てなら
  受けるので、edge を serve と共有するコンテナと upstream の背後の relay は、Docker の既定の
  capability（NET_RAW）だけで serve の backend や metrics のアドレスへ包みを送れる（search と
  metrics の他の参加者は capability をすべて捨てている）。届くのは公開の検索 API（TLS や Traefik の middleware を
  通らない）と serve の指標。送り元のアドレスを自由に選べるので、IP ごとの上限ではなく全体の
  接続数の上限だけが効く。その送り元の XFF は信頼しない。
- 乗っ取られた serve（23102、capability なし）は、自分のネットワークが通す所へはどこへでも
  接続できる: edge 経由の公開アドレスの任意のポート、edge の他のコンテナ（共有 Traefik の後ろの
  サービス）、各ブリッジのゲートウェイにあるホストのサービス（`0.0.0.0` で待ち受けるもの）、backend
  の Traefik、search の OpenSearch、metrics の ingest と argus-mirror の指標、upstream の背後の
  relay（入口を使わないときも届く）。以前のホストの
  ファイアウォールはこれを絞っていた。

**出口。** NIP-05 の取得（`/.well-known/nostr.json`）は次をすべて満たすときだけ接続する。

- 名前の解決結果が全部、公開のアドレスである。ループバック・私用・リンクローカル・CGNAT・
  マルチキャスト・文書用などの予約の範囲と、`[serve] nip05_deny_cidrs`（`.env` の
  `ARGUS_NIP05_DENY_CIDRS`）に挙げたアドレスが一つでも混ざれば、その名前は解決できないものとして
  扱う。
- ポートは 443 だけ。確かめたアドレスにそのまま接続し、接続先がそのアドレスであることも確かめる。
- TLS の証明書は名前と照合する。リダイレクトは追わず、応答の大きさと時間に上限がある。

ホストの**公開アドレス**は外部の公開アドレスと区別できないので、`ARGUS_NIP05_DENY_CIDRS` に
ホストのすべての公開アドレス（NAT や付け替え用のアドレスを含む）と、自組織の公開の範囲を
入れる。空白かカンマで区切り、単独のアドレスでも範囲（`192.0.2.0/24`）でもよい。該当がなければ
空文字を設定する（未設定なら Compose が止める）。不正な値なら serve は起動しない。DNS は
`resolver.conf` の管理済み resolver を使う。OpenSearch へは search ネットワークで接続する。

**権限。** serve は最初から 23102:23102 で動き、capability を持たず、`no-new-privileges` が付き、
ルートファイルシステムは読み取り専用（§1）。`tests/serve-identity.sh`（`just check-serve-identity`）が
Compose の設定とその設定で動くプロセスの権限を確かめる。

**入口の背後の relay。** `ARGUS_UPSTREAM_URL` を設定すると serve は検索以外の文を背後の relay へ
送る（[api.md](api.md#入口v3-6)。空なら読み取り専用のまま）。背後の relay への道は upstream
ネットワークだけ。このプロジェクトが固定の名前で作り（既定 `10.88.4.0/29`、serve は
`10.88.4.3`）、relay の側の Compose が外部ネットワークとして固定のアドレス（`10.88.4.2`）で
参加する。そのときの値は `ARGUS_UPSTREAM_URL=ws://10.88.4.2:7777/`。internal で
`isolated` なので、どちらのメンバーもここからホストや外へは出られない。

- serve は `X-Forwarded-For` に利用者のアドレスを入れ、relay はそれを信用する（strfry の
  `realIpHeader`）。relay の待ち受けポートを公開せず、relay へ届く他の経路も見出しを書き直す
  proxy だけにする。
- relay が TCP の送り元で特権を与える範囲（strfry の `privilegedReaderSources` など）に upstream
  ネットワーク（serve のアドレス）を入れない。入れると、Argus を通る誰でもその範囲から来たことになる。
- このネットワークは serve のプロジェクトのもの。relay のコンテナが動いている間は `docker compose down`
  でも消えずに残る（使用中と報告される。serve の作り直しには影響しない）。relay を止めている間に
  `down` や `docker network prune` で消えると、relay は `start`・`restart` では起動しない（消えた
  ネットワークを探す）。serve の側で `up -d` してネットワークを作り直し、relay の側も `up -d` で
  作り直す。relay を止めている間は消さない。消すときは先に relay の側を外す。

## 4. ファイルとボリューム

配備ディレクトリ（`<配備ディレクトリ>`）に置くもの:

| パス | 使うもの | 内容 |
| --- | --- | --- |
| `compose.yaml` | Compose | `deploy/compose.yaml` |
| `.env` | Compose | イメージ、アドレス、ネットワーク名、`ARGUS_NIP05_DENY_CIDRS` など。秘密は置かない |
| `argus.toml` | 全サービス（読み取り専用） | `deploy/argus.toml` を元にした設定 |
| `resolver.conf` | serve（`/etc/resolv.conf`） | `nameserver <ARGUS_RESOLVER_IP>` |
| `policy/denylist.json` | ingest（読み取り専用） | 拒否リスト |
| `state/` | ingest（読み書き） | `meta.redb`、作業索引、spool、`ingest.prom`、`meta-check.json`、`weekly-check.json` |
| `state/snapshots/` | serve、argus-mirror（読み取り専用） | 公開した世代 |
| `opensearch/` | `docker compose build` | OpenSearch のイメージ |
| `ARGUS_BACKUP_DIR` | ingest | 別ボリューム上の日次の書き出し。marker `.argus-backup-volume` |

名前付きボリュームは `opensearch-data`（OpenSearch の索引）だけ。

## 5. metrics

| job | アドレス（既定） | 中身 |
| --- | --- | --- |
| `argus-serve` | `10.88.3.3:9090` | serve の指標 |
| `argus-ingest` | `10.88.3.4:9091` | ingest が最後に書いた `ingest.prom`、その書き込み時刻 `argus_ingest_metrics_file_mtime_seconds`、週次検査の `argus_maintenance_*` |
| `argus-mirror` | `10.88.3.5:19191` | mirror の指標 |

どれも metrics ネットワークにだけあり、公開ポートはない。Alloy はホストのネットワークから
この 3 つを scrape する（`deploy/alloy/scrape.alloy`）。ingest の `/metrics` は ingest の
プロセスが答えるので、ingest が止まると scrape が失敗する（`up == 0`）。ingest が動いていても
書けなくなれば `argus_ingest_metrics_file_mtime_seconds` が進まない。`ArgusIngestStopped` は
その両方を拾う。

## 6. 定期の仕事

ホストの timer は使わない。どれも Argus のプロセスの中で動く。

| 仕事 | いつ | どこで |
| --- | --- | --- |
| 毎時・月次の照合 | 常時、月次は `monthly_night_utc` の夜間枠 | ingest |
| 日次の書き出し | UTC の日付が変わるとき、と起動時 | ingest（`ARGUS_BACKUP_DIR`） |
| 週次の停止済みストア検査 | `[weekly_meta_check]` の曜日、夜間枠の始めから 5 分後 | ingest が自分を止めて検査し、起動し直す |

### 週次の停止済みストア検査（D46）

`argus.toml` の `[weekly_meta_check]`（`weekday_utc`、`start_delay_seconds`、`margin_seconds`）で
決める。既定の配備では日曜 17:05 UTC（月曜 02:05 JST）から 18:30 UTC までに 1 回。

1. ingest が時刻を見て `weekly-check.json` に要求を書き（`weekly_check_requested`）、SIGTERM のときと
   同じ方法で止まる（バッチの境目、`meta.redb` をきれいに閉じる、ロックを放す）。
2. 同じプロセスが自分を実行し直す（`weekly_check_restart`。コンテナは止まらず、RestartCount も
   増えない）。
3. 新しいプロセスは何かを開く前に要求を見つけ、`argus meta-check` と同じ検査を停止済みの
   ストアに行う（`weekly_check_started`、`meta_check_*`、`weekly_check_finished`）。
4. 結果を記録し、いつもどおり開く。検査が通れば速い経路で開く。失敗なら失敗の印が残っているので
   写しの全検査の経路を通り、本当に壊れていれば安全モードになる。どちらでも ingest は起動し直す。

止まっている間（要求から `writer_ready` まで）は `argus_maintenance_meta_check_in_progress` が 1 で、
最長 30 分だけ取り込みの停止のアラートを抑え、ingest の healthcheck も healthy のままにする。
検査の途中でプロセスが終わった場合（`docker compose stop` やホストの停止）は、次の起動で失敗として
数え（`reason: interrupted`）、やり直さない。そのときは失敗の印で写しの全検査の経路を通る。
所要時間と影響は runbook の "The weekly maintenance step"。

### R2 への複製（D49、未導入）

`deploy/maintenance/r2-meta-export.sh` は日次の書き出しを R2 に写すジョブの例で、まだ本番に
入っていない。入れるときもホストの timer にはせず、資格情報を Argus のコンテナに渡さない形の
コンテナ（rclone と資格情報だけを持つ一回限りか常駐のもの）として Compose に加える。指標の
受け渡しもそのときに決める。それまで `ArgusR2MetaExportStale` は取り込まない。

## 7. ホストの再起動で起きること

1. Docker が起動し、restart policy が `unless-stopped` のコンテナ（ingest、serve、OpenSearch、
   argus-mirror）をまとめて起動する。Compose は関与しないので順序はない。
2. serve: Argus を 23102 で起動する。最初の世代を読めば healthy になる。
3. ingest: バックアップのマウントの marker を確かめ、`meta.redb` を開く。ホストが止まる前に
   きれいに閉じていれば速い経路、電源断などなら写しの全検査の経路（数分）を通る。
4. OpenSearch が healthy になるまで argus-mirror は待ち、なったら追従を続ける。
5. Alloy が 3 つの metrics を再び scrape し始める。

確認:

```sh
docker compose --profile search ps          # 4 つとも Up (healthy)
docker compose logs --since 15m ingest | grep -E '"phase":"(meta_validate_[a-z]+|writer_ready)"'
```

## 8. 日々の運用

| したいこと | コマンド |
| --- | --- |
| 状態 | `docker compose --profile search ps`、`docker compose logs --since 20m ingest serve` |
| serve の再起動・更新 | runbook の "Serve: restart and deploy"（`docker compose stop -t 30 serve` → `ARGUS_IMAGE` を替える → `docker compose up -d serve`） |
| ingest の更新 | runbook の "Stopping, upgrading and starting ingest"（`just meta-check` の後に替える） |
| 週次検査を今すぐ | `just meta-check` の後に `docker compose up -d ingest`（同じ検査を手で） |
| metrics の確認 | ホストから `curl -fsS http://10.88.3.4:9091/metrics` など（§5） |
| 全体を止める | `docker compose --profile search stop`（ingest は 60 秒の猶予で止まる） |

止めるときは `docker kill` や `-t 0` を使わない（ingest のメタデータが閉じられず、次の起動が
全検査の経路になる）。`docker compose down` はコンテナとネットワークを消すが、`state/` と
`opensearch-data` は残る。

## 9. 以前のホスト側の仕組みからの移行

以前はホストに次があった。どれもこの構成で要らなくなる。

| 以前 | 代わり |
| --- | --- |
| serve の metrics をホストのループバックへ中継する systemd socket と、接続ごとの nsenter と socat | serve の metrics を metrics ネットワークで待ち受け、Alloy が直接 scrape |
| argus-mirror の同じ中継 | 同上 |
| serve の iptables の規則（`DOCKER-USER`、`INPUT`、`OUTPUT`）を入れる oneshot の unit | なし。入口はネットワーク、出口は NIP-05 の宛先の検査と `nip05_deny_cidrs`（§3） |
| 週次の停止・検査・起動を行う timer とスクリプト | ingest の中の週次検査（§6） |
| `/run` に置いた週次検査の指標を起動時に戻す unit | `state/weekly-check.json`（再起動しても消えない） |
| `ingest.prom` を textfile collector の場所へ写す 30 秒ごとの timer | ingest の `/metrics` |

移す順序は、新しい構成を古い仕組みと並べて動かし、確かめ、監視の向き先を替え、最後に古い
ものを外す。古い iptables の規則は serve の backend と edge のアドレスにだけ掛かり、metrics
ネットワークのアドレスには掛からないので、残っていても新しい構成の確認を妨げない。
