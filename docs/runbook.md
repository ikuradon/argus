# Argus S3R 配備・運用

適用は運用担当が行う。本番ホストでの計測配備と公開はそれぞれオーナーの了承を得てから行う。
D15 に沿い、公開ホスト名（例 `search.yabu.me`）の DNS と共有 Traefik を使う。
旧検索サービスがあれば、切り替え後も 1〜2 週間維持する。

## 1. 初回の準備と非公開の計測配備

作業ディレクトリは `<deploy-dir>`。承認済みの Argus イメージを digest で
固定し、`deploy/` の Compose、TOML、Traefik 設定例を配置する。
この手順のホスト側コマンドは、rootful Docker を使う本番ホストで root として実行する。
Compose の `gw_priority` には 2.33.1 以降が必要。Docker Engine 側も、edge が
実際にデフォルト経路になったことを確認する。
以下のディレクトリは初回用。既存データがある場合は UID とモードを現状と照合する。
別ボリュームを専用のマウントポイントに用意し、先にシェルで
`ARGUS_BACKUP_MOUNT=<backup-mount>`（配備先の専用マウントポイント）と `ARGUS_BACKUP_DIR="$ARGUS_BACKUP_MOUNT/exports"` を設定する。
未マウント時の下層ディレクトリには `exports` を作らない。
この媒体には日次の書き出しが約 11 世代と作成中の 1 世代ぶん残る（容量の目安は §6 の「日次の書き出し」）。

```sh
install -d -o 23101 -g 23101 -m 0750 state state/spool
install -d -o 23101 -g 23101 -m 0755 state/snapshots
install -d -o root -g 23101 -m 0750 policy
mountpoint -q -- "$ARGUS_BACKUP_MOUNT" &&
  install -d -o 23101 -g 23101 -m 0750 "$ARGUS_BACKUP_DIR" &&
  printf '%s\n' argus-backup-v1 > "$ARGUS_BACKUP_DIR/.argus-backup-volume"
```

D4 に沿い、運用担当が write policy と照合した JSON を `policy/denylist.json` に置く。
形式は `{"source":"write-policy","pubkeys":["<64桁の16進公開鍵>"]}`。
`root:23101`、`0640` とする。spool ファイルは作成時に `0600` のため ingest と
backfill は UID/GID 23101 を共有し、backfill は spool だけをマウントする。
serve は UID/GID 23102 で、永続データのマウントは snapshots の読み取り専用バインドだけ。
PID/IPC は別。serve の一時 UDS はコンテナ内に閉じ、ingest との世代通知は CURRENT の
毎秒ポーリングを使う。

次を配備用 `.env` に設定する。IP は設定例の値。既存ネットワークと重なる場合は予約済み
アドレスに置換し、`.env`（Compose）、TOML、Traefik の三か所を合わせる。
本番の構成全体（サービス、ネットワーク、metrics、再起動時の動き）は [production.md](production.md)。

```dotenv
ARGUS_IMAGE=argus@sha256:<approved-digest>
ARGUS_BACKUP_DIR=<backup-mount>/exports
ARGUS_RELAY_NETWORK=<relay-network>
ARGUS_EDGE_NETWORK=<edge-network>
ARGUS_BACKEND_NETWORK=<backend-network>
ARGUS_SERVE_BACKEND_IP=10.88.0.3
ARGUS_SERVE_EDGE_IP=10.88.1.3
ARGUS_RESOLVER_IP=<managed-resolver-ipv4>
ARGUS_NIP05_DENY_CIDRS=<every public address of this host, then organization-owned public prefixes, separated by spaces or commas>
```

`.env` の `ARGUS_RESOLVER_IP` は引用符なしの管理済み IPv4 1 個で設定する。
serve を起動する前に、同じ値で Compose の bind mount 元の `./resolver.conf` を作る。
シェルからの上書きがあれば、Compose が実際に使う値とも一致させる。

```sh
(
  set -e
  resolver=$(sed -n 's/^ARGUS_RESOLVER_IP=//p' .env)
  test -n "$resolver"
  environment=$(docker compose config --environment)
  test "$resolver" = "$(printf '%s\n' "$environment" | sed -n 's/^ARGUS_RESOLVER_IP=//p')"
  printf 'nameserver %s\noptions timeout:1 attempts:1\n' "$resolver" > resolver.conf
  chmod 0644 resolver.conf
)
```

`<relay-deploy-dir>` の実ネットワーク名、取り込み元の URL（`deploy/argus.toml` の `[[sources]]`、配備先ごとに必須）の名前解決、COUNT と
NEG の上限、`maxFilterLimit` と `req_limit` を照合する。公開前に §5 の「exact-ID の保証確認」を実施する。
relay 網に入るのは ingest と backfill。
serve の edge 網は NIP-05 の外向き通信に使い、HTTP の待受は内部 backend 網の IP に
固定する。共有 edge 網の IP は予約して、動的払い出しと重ならないようにする。
既存 edge 網に固定 IP を割り当てられる明示的な IPAM がなければ、運用担当が別途設計を
確認する。既存ネットワークを作り直す操作はここでは行わない。

共有 Traefik の `<edge-network>`、既存のデフォルト経路、Argus backend 網への接続を
`docker network inspect` で確認する。backend 網は配備先で用意する内部 bridge（`ARGUS_BACKEND_NETWORK`、必須）で、
Traefik の固定 IP は例では `10.88.0.2`。参加コンテナは共有 Traefik と serve の 2 つに限る。
この配備手順では共有 Traefik の Compose を変更しない。backend 網への接続が
未整備なら運用担当が既存構成を確認し、必要な作業をオーナーの判断に上げる。
初回は Argus の公開ルーターファイルを置かず、対象 Host の拒否を維持する。
ここでは serve だけを起動する。空の snapshots では
`argus_serve_reader_available 0` のまま最初の世代を待つ。
この間 Docker の healthcheck は `starting`、猶予と再試行後は `unhealthy` になる。
初回投入の作業時間内はこの状態を予定どおりとして扱う。
監視が先に稼働していれば、2 分続く reader 不在で `ArgusReaderUnavailable` が発報し得る。
初回投入の間に通知を抑える場合は対象インスタンスと作業時間を絞る。ingest 起動と初回投入の後に
`argus_serve_reader_available 1` と `healthy` を確認し、回復しなければ通常の障害として調べる。

```sh
docker compose config -q && docker compose up -d --no-deps serve
docker compose ps
```

Traefik の HTTPS で対象 Host を引いても Argus が応答しないことを、外部から確認する。
既存の汎用ルーターに吸収される場合は明示的に閉じる。
serve 自身への直接の確認は、serve のネットワーク名前空間に一回限りの curl のコンテナを
加えて行う。`$CURL_IMAGE` は curl を含む、digest で固定したイメージ。

```sh
serve_curl() {
  docker run --rm --network "container:$(docker compose ps -q serve)" "$CURL_IMAGE" \
    --noproxy '*' "$@"
}
serve_curl -fsS -H 'Accept: application/nostr+json' "http://${ARGUS_SERVE_BACKEND_IP:-10.88.0.3}:8080/"
```

計測専用の HTTP 16 並列では、同じ測定元 IP のレート上限に当たらないよう負荷経路を
用意する。変更した計測用上限は記録し、公開版の値へ戻して再検証する。

D8(a) は非公開で全件テキストを作り、HTTP 16 並列と一度きりの初回検索を重ねて C10 を測る。
§10.11 に従い、live 1,024 本で同じ問い・違う問いと 10／100 件の各対照を繰り返す。
各採用から最後の enqueue まで 500 ms 以内、配送の欠けと計測の欠測は 0 を確認する。
検索の p50/p95/p99、 429/503、CPU PSI、メモリとディスクを記録する。
RSS と cgroup の `memory.current`、`memory.peak` がある場合は peak、
`memory.stat` の anon/file、`memory.events`、swap を分ける。WS の受信バッファ、
組立中のフレーム、復号 16 MiB の枠、購読の見積り、HTTP/WS の保留出力、RAM 索引、
mmap/page cache、Traefik のバッファを含める。WS が受け口の上限に達していても、HTTP が自分の枠で受け付けることを確認する。
最大正規 EVENT では本文 64 KiB とイベント 256 KiB の両端、JSON エスケープ、
HTTP 16 MiB と WS 4 MiB の送出封筒、NIP-11 の広告と wire を照合する。
計測できない場合は計画 §4 の D8(b) へ切り替える判断をオーナーに通知する。

## 2. XFF と NIP-05 のネットワーク境界

- Traefik の HTTPS entryPoint は `forwardedHeaders.insecure=false`。前段 LB が実在する
  場合に限り、その IP だけを `trustedIPs` に設定する。Argus の
  `trusted_proxies` は backend 上の Traefik の /32 と、受信 XFF で実際に信頼チェーンを
  なす hop に限定する。コンテナ網・利用者網全体を登録しない。
- `resolver.conf` と Compose の `dns` は §1 で同じ値にする。ファイルは bind
  mount するので、変更時には原本を置き換え、serve を再作成する。管理済み resolver は
  本番ホストのホスト上の IP でなく、Docker の転送経路上で到達する専用のアドレスを使う。
  resolver の再帰先、ログ保持と転送先を監視担当と確認する。
- serve にファイアウォールは置かない（[production.md](production.md) §3）。通常の入口は
  ネットワークで決まる: 8080・8081 は backend の serve のアドレス（`listen`、`ws_listen`）、9090 は
  metrics ネットワークの serve のアドレス（`metrics_listen`）だけに bind し、edge と search では
  待ち受けない。backend は internal で、参加するのは共有 Traefik と serve だけ。ただし bind は
  届く相手を限らない: edge を serve と共有するコンテナは Docker の既定の capability（NET_RAW）だけで
  serve のそのアドレスへ届く。届くのは公開の検索 API と serve の指標で、送り元を選べるので IP ごとの
  上限は効かず、全体の接続数の上限だけが効く。その送り元の XFF は信頼しない。
- 出口は NIP-05 の取得だけで、アプリが宛先を確かめる: 解決結果が全部公開のアドレスであること
  （RFC1918、loopback、link-local、メタデータ、CGNAT、予約域は拒否）、`ARGUS_NIP05_DENY_CIDRS` に
  ないこと、TCP 443 だけ、確かめたアドレスにだけ接続、TLS の名前の照合、リダイレクトなし、大きさと
  時間の上限。ホストの公開アドレスは外部の宛先と区別できないので、ホストのすべての公開アドレスを
  `ARGUS_NIP05_DENY_CIDRS` に入れる。値が不正なら serve は起動しない。
- serve は最初から 23102 で、capability なし、`no-new-privileges`、読み取り専用のルートで動く
  （`just check-serve-identity` が Compose の設定と実際の権限を確かめる）。IPv6 は serve の
  名前空間で無効にしている。
- 以前の版はホストの `DOCKER-USER`・`INPUT`・`OUTPUT` に所有印 `argus-s3r-managed` 付きの jump と
  `ARGUS-SERVE-FWD`・`ARGUS-SERVE-IN`・`ARGUS-SERVE-OUT` を入れていた。残っている環境では、
  新しい serve が動いて確認が済んだ後に jump を外してから 3 つのチェーンを消す。

入口と egress の確認は非公開環境で行う。8080・8081・9090 を外部と edge 上の無関係な
コンテナから試し、経路を足さない通常の状態で到達しないことを確かめる（上の限界は残る）。
backend ネットワークが internal で、参加するのが共有 Traefik と serve だけであることも
`docker network inspect` で確かめる。コンテナでは末端 Traefik だけが backend の HTTP 8080 と
WS 8081 へ到達する。9090 は監視用ネットワークの serve のアドレスで待ち受け、そのゲートウェイ
（ホスト）から届く。
HTTP と WSS のそれぞれで、同じ IP から偽の XFF を変えても同じ枠を消費し、
実際に異なるクライアントは別の枠になることを確認する。
管理下の検証用の名前で NIP-05 検索を行い、公開 TCP/443 上の応答で解決できることを確かめる。
解決結果が内部・予約・ホストの公開アドレス・`ARGUS_NIP05_DENY_CIDRS` の宛先になる名前は
`nip05_unresolved` になることを、アプリ経路で確かめる。resolver の送信先を照合し、既存サービスの
DNS・入口に変化がないことを確認する。

## 3. 全件テキスト backfill

まず上流の稼働・空き容量と CPU/memory PSI を確認する。初回や redb 復元など、
kind 5 の全履歴 bootstrap が必要な ingest は、公開を閉じたままにする。
ホストの時刻を確認し、承認済み夜間枠が始まった後に起動する。
別のシェルで作業する場合は §1 の `ARGUS_BACKUP_MOUNT` と `ARGUS_BACKUP_DIR` を設定し直す。

```sh
mountpoint -q -- "$ARGUS_BACKUP_MOUNT" &&
  grep -qx argus-backup-v1 "$ARGUS_BACKUP_DIR/.argus-backup-volume" &&
  docker compose up -d --no-deps ingest
```

`kind5_bootstrap_finished` を全ソースで確認できないまま夜間枠が終わる場合は
`docker compose stop ingest` し、次の夜間枠に再開する。
起動時の kind 5 履歴は新しい順のページ読み（`REQ`、500 件ずつ）で 1 度だけ読む（
`docs/kind5-walk.md`）。進み具合はページごとの `history_progress`（info。`until`・`oldest`・`next` は
秒の時刻、`frames`・`events`・`duplicates`・`malformed` は件数、`ms` はページの時間）で見る。`next` が
過去へ進み、`step=done`・`frames=0` の行（または秒 0 を NEG で確かめた `step=second`・`until=0`・`next` なしの行）の後に
`kind5_bootstrap_finished` が出れば読み終わり。
既定の 2,000 件/秒なら 100 万件あたりおよそ 8〜9 分。途中で止めた場合、次の起動は `history_recheck_started`
で読み終えた範囲を NEG で確かめ直し（`history_rechecked`）、続きから読む。同じ `until` の
`history_page_failed`（warn）が続くときは、そのページを relay が返せていない（`reason` を見る）。
空のページの後は `COUNT {kinds:[5], until}` がちょうど 0（`approximate`・`limited` の印がない）のときだけ
読み終わりとする。`reason` が `history_count_nonzero` で続くときは、relay が REQ には空で答えつつ kind 5 を
数えている（履歴を REQ で返さない relay。relay の運用者に確認する）。`history_count_approximate` で続くときは
relay の COUNT が概数しか返さず、終わりを確かめられない（relay の運用者に確認する）。
ページの各フレームは、検証済みのイベント（ページの写しか、ID 指定で取り直した写し）か、ID 指定で
relay が返した写しも壊れているもの（復号できない、または ID にハッシュが一致したうえで署名が不正。従来どおり隔離。`isolated`）なら確定とする。それ以外（ID や `created_at` が
読めない、ID 指定の写しが返らない、ID 指定で返った写しの内容が ID にハッシュ一致しない、など）は未確定で、その時刻ではページの位置を決めず、カーソルを進める前に
ページの範囲を NEG で確かめる（`history_page_unresolved`、warn）。未確定のフレームには拒否（`Invalid`）を
記録しない。取り直した正しい写しは取り込む（`history_progress` の `refetched`）。content が null の kind 5 を
持ち続ける relay でも、そのページごとに ID 指定の要求が 1 回増えるだけで止まらない。内容が ID にハッシュ一致しない
kind 5 を保存している relay では、そのページごとに範囲の NEG（`history_page_unresolved`）が 1 回増えるが、NEG の
ID 指定の取得がその写しを拒否して窓は完了するので、やはり止まらない（記録も書かない）。
**`history_neg_retry` が同じ `since`・`until` で続くとき**（warn。その前に理由 `ids_missing` の
`window_incomplete` と、結果 `ids_missing` の `window_checked`（trigger `bootstrap`）が出る）: その範囲の
履歴の NEG（`history_page_unresolved` の後の範囲、1 秒に 500 件以上ある秒、読み直しの確認）で、relay が NEG
では ID を挙げるのに ID 指定では返さない。NEG が終わらないのでカーソルは進まず、フェンスは閉じたまま
（取りこぼしはない）。`attempt` が増え、待ち（`retry_ms`）は 250 ms から倍々で最大 30 秒になる。
`argus_sync_incomplete_total{reason="history_neg_incomplete"}` が再試行ごとに、`{reason="ids_missing"}` が
未完了の窓ごとに増える。行の `since` と `until` を添えて relay の運用者とオーナーに知らせ、夜間枠の終わりには
いつもどおり ingest を止める。その取り込み元を `[[sources]]` から外すかどうかはオーナーが決める。
**`reason=page_unreadable` が続くとき**: そのページに確定したフレームが 1 つもなく（`created_at` が読めない、
ID 指定の写しが返らない、など）、時刻の位置が決まらないので、カーソルは進まずフェンスも閉じたまま（取りこぼしはない）。`attempt` が増え、
待ち（`retry_ms`）は 250 ms から倍々で最大 30 秒になる。`argus_sync_incomplete_total{reason="page_unreadable"}`
も試行ごとに増える。relay の保存データか relay 自体の不具合なので、行の `until` を添えて relay の運用者と
オーナーに知らせ、夜間枠の終わりにはいつもどおり ingest を止める。読めない取り込み元が 1 つでもあると
全取り込み元のフェンスが閉じたままになるが、その取り込み元を `[[sources]]` から外すかどうかはオーナーが決める。
フェンスは閉じたままで、取りこぼしはない。古い版の `reconcile-bootstrap/` は使わない（残っていてよい）。
照合（読み直しの確認、1 秒に 500 件以上ある秒、毎時・日次・月次）の進み具合は窓ごとの
`window_checked`（info、件数と時間だけ）で見る。`result` は照合が
採用した結果で、`done`（完了）か、分割・不完全・打ち切りの理由（停止要求なら `shutdown`）。
時間の欄（ミリ秒）はどれもレート待ちと書き手の待ち行列を含む: `count_ms`（relay の COUNT）、
`snapshot_ms`（手元の集合を書き手が作る時間）、`neg_ms`（NEG）、`resolve_ms`（NEG の差分を書き手が
手元と突き合わせる時間）、`fetch_ms`（不足の取得と書き込みの完了待ち。途中で終わった窓は
そこまでの時間）。`total_ms` は欠落の確認なども含む窓全体の時間で、欄の合計とは一致しない。
`missing` は relay にだけある件数、`fetched` は取得した件数、`reloaded` は手元の原本から出し直した件数。
`local` は手元の件数。`result` が `local_limit`（手元が `max_neg_events` を超えて窓を分割）のときは、
書き手が上限を 1 件超えた時点で読むのをやめるので、`local` は上限 + 1 になる。
`missing` が 0 の `done` は、空の窓か、すでに揃っている窓（前の夜に終えた窓など）の確認である。daemon 再起動による昼間の
自動起動を避けるため、ingest は自動再起動しない。bootstrap 完了後は稼働させたまま
毎時・日次照合の成功を確認する。毎回の日中停止やスケジュールファイルの書き換えで
月次照合を制御しない。

### 起動時の kind 5 確認の間だけ relay への要求の総量を上げる（既定は無効）

`[[sources]]` の `bootstrap_requests_per_second` は、起動の kind 5 履歴確認（起動のフェンスが
開く前）の間で、かつ `monthly_night_utc` の夜間枠の中にいる間だけ、そのソースへの要求の**総量**
（履歴スキャンと通常の要求の合計）を毎秒この値までにする。**本番 relay への負荷が増えるため、
オーナーの承認なしに有効にしない。** 承認済み（2026-12-07）: relay 1 つへの合計 4 リクエスト/秒まで。
未設定が既定で、従来どおり `requests_per_second` だけを使う。

- 残高は 2 つに分かれる。通常のバケット（`requests_per_second`。常に存在し、境界の外ではこれだけ）と、
  引き上げの間だけ有効な総量のバケット（`bootstrap_requests_per_second`）。履歴の読み出し（起動時の
  kind 5 のページと、その NEG）の要求は総量のバケットだけから 1 つ取る。それ以外の要求（承認の再確認、手動・毎時の照合、
  kind 5 以外の窓）は通常のバケットから 1 つ取り、引き上げの間は総量のバケットからも 1 つ取る。
  したがって通常の要求は自分のレートを超えず、履歴と通常の合計は総量を超えない。履歴スキャンが
  使えるのは、通常の要求が使わなかった分。
  総量は先着順で、通常の要求に優先を与えない。履歴スキャンが続く間は総量を使い切りうるので、重なった
  通常の要求（たとえば承認の再確認）は、引き上げが終わるまで待たされることがある。
- 総量のバケットは引き上げの開始時に空から始まり、終了時に残りを捨てる。条件は要求ごとと
  スケジューラの周期で判定し、フェンスが開く（`kind5_bootstrap_finished` が全ソースで出て
  `source_ready`）か、夜間枠の終わり（終端の時刻は含まない）で直ちに通常のバケットだけに戻る。
  枠の外で起動した場合は引き上げず、枠に入った時点で適用する。イベントのレート
  （`events_per_second`）と backfill には影響しない（この構成では、この間 backfill は止めている）。
- 履歴の読み出しのイベントは、別の `history_events_per_second`（任意、既定 2,000 件/秒。オーナーの決定）
  のバケットから取る。他のイベントは従来どおり `events_per_second`。要求の数は
  この値では増えない（上の総量と通常のバケットのまま）。
- 起動時に検証する。正の整数で、`requests_per_second`（未設定なら既定の 10）以上、かつ上限 4 以下
  でなければ起動しない（`bootstrap_requests_per_second must be positive, not lower than
  requests_per_second and at most 4`）。既定の 10 は上限より大きいので、有効にするには
  `requests_per_second` を 4 以下に明示する（本番は 2）。複数ソースがあれば各ソースの値の合計を見る。
  この設定はソースをまたいだ合計を自動では守らない。
- 観測: `argus_artemis_source_request_rate{source}` は今の要求レート上限（毎秒）。引き上げの間は総量、
  それ以外は設定値。切り替えのたびにログ `request_rate_switched`（`source`、`requests_per_second`、
  `bootstrap_boost`、`bootstrap_pending`）が 1 行出る。`bootstrap_pending=true` は起動の履歴確認が
  まだ終わっていないこと。
- 有効にする: 承認を得て、対象の `[[sources]]` に `requests_per_second = 2` と
  `bootstrap_requests_per_second = 4` を書き、§3 の手順で ingest を作り直す（設定は起動時に読む）。
  ログの `request_rate_switched` が `bootstrap_boost=true` で出て、メトリクスが 4 になることを確認する。
- 無効にする: `bootstrap_requests_per_second` の行を外して ingest を作り直す。起動中の ingest は設定を
  再読込しないので、緊急に戻すには `docker compose stop ingest` してから作り直す。
- **バイナリを巻き戻す前に、この行を外す。** 旧版の設定の読み取りは未知のフィールドを拒否するので、
  `bootstrap_requests_per_second` が残ったままバイナリを戻すと ingest が起動しない。
  順序: 設定から行を外す → ingest を止める → 旧バイナリで作り直す。

bootstrap 完了後、最古対象から基準時刻までを UNIX 秒の窓に分ける。
窓は両端を含むので次の下限は前の上限 + 1 秒。夜間は新しい窓から順に取り込む。
COUNT の既定の事前上限は 25 万、NEG 上限は 50 万、CLI の 1 呼び出しの予算は 900 秒。
上限超過、時間切れ、無応答の窓は境界を半分に分け、成功済みの窓と区別する。
初回は負荷が低い短い窓で始め、上流の遅延、絶対量、spool の消化速度を測って窓を調整する。
`requests_per_second=2` はソースクライアントごと。ingest と backfill の合計は
同じ設定値を超えうるので、同時の上流負荷を測る。spool の同時 backfill は 1 本にする。

```sh
docker compose --profile night run --rm -T --name <project>-backfill-window \
  backfill backfill --source yabu-me --since "$SINCE" --until "$UNTIL"
docker compose logs --since 30m ingest
cat state/spool/backfill.prom
```

`backfill spool published` の `written` と `rejected`、spool ファイルの消化、
`argus_ingest_spool_pending`、CURRENT、検索の採用世代を突き合わせて窓台帳に記録する。
relay の進捗率は kind の完了を基にするため、件数比率ではない。成功した窓の重複実行は
原本の取り込みが冪等でも上流負荷を増やすので、台帳から再開する。spool が増え続ける、
空き容量が不足する、上流が遅い場合は次の窓を流さない。

窓は手で一つずつ流す。自動化するときもホストの timer は使わない（[production.md](production.md)
の原則）。窓を置いた夜だけ動かし、翌朝に成否を記録して次の入力へ進む。

自動の月次全履歴照合は CLI timer とは別。`deploy/argus.toml` の
`monthly_night_utc = [17, 20]` は翌日 02:00–05:00 JST に当たる。
配備する release と実効設定で窓終端の打ち切りと残りの窓の翌夜への持ち越しを確認する。

### The receive limit and the relay's event size

`absolute_input_bytes` (default 512 KiB) must be at least the source relay's
`maxWebsocketPayloadSize` (or its `maxEventSize` plus the frame overhead). Otherwise one large
event blocks every window that holds it: backfill fails with
`relay control message reached its byte limit`, reconcile stays incomplete (`ids_limit`) and
the live connection drops when such an event arrives. Set it to at least the relay's
`maxWebsocketPayloadSize`. The shipped configs use `absolute_input_bytes = 1310720`, an example for
a relay with `maxEventSize = 1024000` and `maxWebsocketPayloadSize = 1310720`. Raising it does not widen what is indexed: `[size_limits]`
still rejects the event (`rejected_size`). Check it again whenever the relay's limits change.
Ingest and backfill read the setting at start.

Deletion requests (kind 5) are the exception: `[size_limits]` does not apply to them, so
`absolute_input_bytes` is their only size limit and every deletion that can be read is applied.
(The backfill spool counts its record around the event too, a few hundred bytes.)

#### Deletion requests an earlier release rejected for their size

A release whose size policy covered kind 5 recorded such a request as `rejected_size` and did
not apply it. After the upgrade the record no longer holds, and the request is fetched and
applied by the next reconciliation that covers its `created_at`:

- the last 30 days (`window_seconds`): by the reconciliation of the first start;
- older ones: by the monthly whole-history reconciliation;
- a source whose kind 5 history walk is not finished yet: by the walk.

There is no date by which this is sure to have happened. The monthly pass becomes due every 30
days, but it runs only inside `monthly_night_utc`, it may take several nights, and a night on
which the relay cannot be reached adds to that. A request is applied when a pass gets to its
`created_at` and the relay still holds it.

To make the monthly pass due earlier, create the file `reconcile-schedule-reset` in the data
directory while ingest is stopped (`touch state/reconcile-schedule-reset`). The next start
makes the monthly pass of every source due at once, so it can begin in the next
`monthly_night_utc` window. It starts from the beginning: progress of a monthly pass that was
under way is dropped. It also drops the monthly re-check windows waiting for removal approval; the
new pass defers them again. Do not reset while an approval under `state/reconcile-approvals/` is outstanding.

### Stopping, upgrading and starting ingest

Stop ingest with a grace period, never with a kill. `deploy/compose.yaml` and
`deploy/measure/compose.yaml` set `stop_grace_period: 60s`; the measurement scripts use
`docker compose stop -t 60 ingest`. Do not use `docker stop -t 0`, `docker kill` or
`docker compose down -t 0` on ingest.

- **Why.** A kill leaves `state/meta.redb` marked as not closed. The next open then copies the file,
  runs the full integrity check on the copy and repairs the real file by scanning all of it. A
  graceful stop closes the file, and a start that can prove the close skips the copy and the full
  check (see "Starting").
- **What a graceful stop does.** On SIGTERM or SIGINT ingest finishes the batch it is building at
  the next batch boundary, drops the live channel so every relay worker abandons its current
  reconciliation window (reported incomplete, never complete; the persisted checkpoint and the
  source positions do not move past uncommitted data), closes the redb file cleanly and exits 0.
  Everything committed is already durable and published (CURRENT). An unfinished spool file keeps
  its committed byte offset and is resumed on the next start.
  A reconciliation snapshot or resolve the writer is answering when the request arrives is
  abandoned between rows, and none is started after it (a resolve can name up to 250,000 IDs;
  since metadata schema 2 a snapshot reads only its window, but a whole-history window can still
  hold that many).
  Relay steps that wait (rate-limit waits, COUNT, NEG, exact-ID fetches) end within 25 ms with the
  fixed reason `shutdown` and send nothing new. A TCP connect (up to 2 s), handshake (up to 3 s)
  or DNS lookup already in progress is not interrupted, but it runs on a relay worker thread and
  does not delay the exit. The window is logged as `window_checked` with `result: shutdown` and
  `window_incomplete` with `reason: shutdown` if the worker gets to log it before the process
  exits. It is never split, completed (no `monthly_window_completed`) or treated as absent, and
  the startup kind 5 check stays open (`kind5_bootstrap_finished` is not logged). A stop during
  the startup staging drain is a stop, not `startup_staging_blocked`: staged events not yet
  committed are drained on the next start.
  Log phases, in order: `shutdown_started` (with `bound_seconds`), `meta_close_started`,
  `meta_close_finished`, `shutdown_finished`. Confirm with
  `docker inspect --format '{{.State.ExitCode}}' <container>` (0) after the stop.
- **Bound.** The whole shutdown is bounded by `shutdown_seconds` (default 45, below the 60 s
  grace). If it is exceeded ingest logs `{"phase":"shutdown_timeout","reason":"bound_exceeded"}`
  and exits 1. That is equivalent to a kill: the next start takes the full path. Investigate the
  last logged phase (a daily export, a very long maintenance pass, a slow disk). A scheduled
  integrity check never runs inside ingest (it runs against the stopped store, see "The weekly
  maintenance step"), so it cannot delay a stop.
- **Stopping during a start.** An immediate exit (`shutdown_during_meta_open`, exit 0) happens
  only while the metadata file has no writable handle yet (the read-only checks, the copy and the
  check of the copy) and during a repair that is already under way (not in its last stage, which is followed by the writable initialization): the file is then exactly as a
  kill would leave it, and if it was being repaired it is still not clean, so the next open
  repairs again. **Once the writable handle exists the stop is carried out the normal way**: the
  open finishes, ingest reaches its first loop boundary, closes the database
  (`meta_close_finished`) and exits 0 inside the 45 s bound, so a clean file stays clean. The
  `--once` runs and the `--restore-meta` / `--accept-meta-loss` runs exit non-zero when stopped
  during the open; `--once` (and only `--once`) also exits non-zero when stopped before the spool
  is drained, so the stop is not mistaken for a finished run. A restore or accept-loss run is not
  a long-running ingest and has no spool-drain status.
  In safe mode (`SAFE_MODE`), a stop exits 0 and leaves the latch in place.
- **What is fetched again after a restart.** Events that were still queued from a relay when the
  stop came are not committed; their source positions did not advance, so the restart fetches them
  again through its reconnect recovery. That recovery asks for the **configured window, 30 days by
  default, counted by event timestamp**. An event received recently but timestamped more than 30
  days ago is outside it and is only found again by the monthly full-history reconcile. Stopping
  while the kind 5 startup fence still holds is safe: the spool stays gated, nothing is published,
  and the restart takes the kind 5 history again before it publishes (e2e
  `sigterm_while_the_kind5_startup_fence_holds_keeps_the_spool_and_the_fence`).
- **Upgrade.** One step first, then the swap:

  ```sh
  just meta-check          # stop ingest (60 s grace), then the full integrity check on a copy
  ```

  `just meta-check` is `docker compose -f deploy/compose.yaml stop -t 60 ingest` followed by
  `docker compose -f deploy/compose.yaml run --rm --no-deps ingest meta-check`. It exits non-zero
  and logs `{"phase":"meta_check_finished","result":"failed","reason":...}` when the check fails;
  **stop the upgrade there** and follow "When the integrity check fails". Only when it exits 0:
  confirm the earlier stop ended with exit code 0 and `meta_close_finished`, swap the image
  (`ARGUS_IMAGE`), start under the §3 conditions, and watch the open phases below.
  `argus meta-check`:
  - **takes the data directory lock** (`state/.ingest.lock`, the lock every ingest takes before it
    touches `meta.redb`) first and holds it through the copy, the check and the publication of the
    record, so a writer cannot start in between. If the lock is held it refuses with
    `reason":"locked"` and exit 1 and changes nothing. The redb lock probe stays as an extra guard
    for a process that does not use the application lock (`reason":"in_use"`);
  - **invalidates the previous record before it copies anything, for every kind of file.** A file
    with more than one link (a hard link was added) is still copied and checked, but a success is
    never recorded for it: the check ends `result":"failed"`, `reason":"unusual_file"`, and the
    failed marker stays, also after the extra link is gone, so that file never keeps or regains a
    fast-path proof until a check of the plain file succeeds;
  - needs free space equal to `meta.redb` next to it (otherwise `meta_check_finished` with
    `result":"skipped"`, `reason":"disk_space"`, exit 1, nothing changed);
  - never changes the original and works on a private copy read through the one file descriptor it
    pinned, so the record names the file that was actually copied: if the path is replaced during
    the check, the success belongs to the old file and the next start takes the full path
    (`meta_validate_fallback`, `file_replaced`);
  - **invalidates the previous record before it starts** (`meta-check.json` gets the failed marker,
    `failure_reason":"check_incomplete"`, durably) and replaces it only with a recorded result. A
    check that fails, is killed (SIGTERM, a lost host) or cannot write its result leaves the failed
    marker, never an old success: the next start goes to the full path (`meta_validate_fallback`,
    `check_failed`) and `argus_meta_check_failed` is 1 at the next metrics write of an ingest. If
    the marker cannot even be written the check does not run (`reason":"state_unwritable"`);
  - exits 1 for any outcome except a recorded success.
  If the stop logged `shutdown_timeout` or the process was killed, expect the full path at the
  next start (below).
- **First upgrade to a release that has `meta-check`.** The gate runs the command from the image
  that is selected *now*. An image from before this release has neither the subcommand nor the
  `meta_close_finished` log. For that one upgrade: stop the old ingest (`docker compose stop -t 60
  ingest`; the old stop is a kill-equivalent full-path stop if it was not graceful), run the check
  with an **approved one-off checker image** that has the command and the same state mount, before
  the new ingest is started:

  ```sh
  docker run --rm --user 23101:23101 --read-only --cap-drop ALL \
    -v "$PWD/state:/var/lib/argus" -v "$PWD/argus.toml:/etc/argus.toml:ro" \
    -e ARGUS_CONFIG=/etc/argus.toml "$NEW_ARGUS_IMAGE" meta-check
  ```

  Then start the new ingest. It finds no record (or the one the checker wrote), so this first start
  takes the full copy-and-check path once and the fast path from then on. From the next upgrade
  on, `just meta-check` with the running (new) image is the gate.
- **Night window.** `deploy/measure/night.sh` reserves 60 s for this stop: the night budget ends
  65 s before the 05:00 JST cutoff, a start later than 04:59 JST is refused, and the final
  `dc stop -t 60 ingest` therefore finishes before the cutoff.

#### Starting: fast path and full path

A start opens `meta.redb` in one of two ways (decision D45):

- **Fast path (clean close proven).** All of: `state/meta-check.json` exists, parses, records no
  failure and names this very file (inode); the file is a regular file with one link;
  `redb::ReadOnlyDatabase::open` accepts it (it writes nothing and refuses a file that was not
  closed cleanly); the real open, with repair disabled, succeeds; the store identity and journal
  continuity match. Then there is no copy and no full check, and the log says
  `meta_validate_skipped` with `reason":"clean_close"`.
- **Full path (everything else).** An unclean close (kill, crash, power loss, `shutdown_timeout`),
  a clean flag that cannot be read, an odd file (symlink, several links, not a regular file), a
  missing, unreadable or failed record, a replaced file, `--restore-meta`, `--accept-meta-loss`, or
  any error on the fast path: copy the file, run the full integrity check on the copy, and only
  then open the real file, repairing it if needed. The log says `meta_validate_fallback` with a
  fixed reason (`state_missing`, `state_invalid`, `state_unreadable`, `check_failed`,
  `file_replaced`, `unusual_file`, `unclean_close`, `clean_flag_unreadable`, `open_failed`,
  `pending_check_failed`) and then the phases below. Corruption is found here and ends in safe mode
  (`SAFE_MODE`); the original is never repaired in place before the copy passed. A passed full path
  records a successful check, so the start after it takes the fast path.
- **What the fast path does not read.** It does not read every page. A cleanly closed file with one
  damaged data page opens on the fast path. That is what the stopped-store check is for (the weekly step and `just meta-check` below); if it
  finds the damage it marks the file as failed, which sends the next start to the full path.
- **First start after this upgrade** has no record: it takes the full path once, then the fast path.

`state/ingest.prom` is written only after the open, so follow the container log:

```sh
docker compose logs -f ingest | jq -c 'select(.fields.phase | startswith("meta_") or . == "writer_ready")'
```

| phase | meaning |
| --- | --- |
| `meta_open_started` | `file_bytes` of `meta.redb`. |
| `meta_validate_skipped` | Fast path: `reason":"clean_close"`. No copy, no full check. |
| `meta_validate_fallback` | The fast path was not taken; `reason` is one of the fixed reasons above. |
| `meta_validate_started` / `meta_validate_finished` | Full path: copy of the file into `state/` (needs free space equal to `meta.redb`) and redb's full integrity check on the copy. `duration_ms`. |
| `meta_repair_started`, `meta_repair_progress` | The real open found the file not closed cleanly and is scanning it. `progress` is 0.0, 0.6 and 0.9 (redb reports only these stages). Never logged on the fast path. |
| `meta_open_progress` | Every 10 s while the open runs: `stage` (`validate` or `open`), `repair`, `elapsed_seconds`, `read_mib` (bytes read by the process so far). Disk reads that keep growing mean it is working. |
| `meta_open_finished` | `repaired`, `duration_ms`, `validate_ms`, `open_ms`. |
| `meta_open_failed` | The open failed (the existing safe-mode handling follows). |

Metrics (after the open): `argus_meta_open_seconds`, `argus_meta_validate_seconds`,
`argus_meta_repairs_total` (1 after a start that repaired). No key or value from the database is
logged. Timings for a database of realistic size are in `docs/shutdown-report.md`.

#### Moving meta.redb to schema 2 (once)

A release with metadata schema 2 (`docs/schema2.md`) keeps each kind 5 event as tombstones plus
its ID per source and no longer stores the event. It does not open a schema 1 `meta.redb`. It reads
the schema from the file header before anything is copied:

- ingest logs `{"phase":"meta_open_failed","stage":"schema","reason":"schema_one"}` and exits
  non-zero with "meta.redb has metadata schema 1: stop ingest and run `argus meta-migrate`";
- `argus meta-check` (and so `just meta-check` and the weekly step) of the new image exits non-zero
  with `{"phase":"meta_check_finished","result":"skipped","reason":"schema_one"}`; it checks
  nothing and leaves `state/meta-check.json` as it was. The image that wrote the file checks it.

That is not damage: no `SAFE_MODE`, no failed check record; do not follow "When the integrity
check fails" for it. (A schema 1 file that was not closed cleanly is told only after the copy:
`meta-check` then reports `"result":"failed","reason":"schema_one"` with a failed marker. Start
and stop the previous image once, then check again.) Choose one of two ways.

- **A store without posts** (for example a measurement store where only the kind 5 history was taken):
  start from a fresh data directory instead of migrating. Stop ingest (`-t 60`), move the whole
  `state/` aside (keep it until the new store has finished its kind 5 history), give the new
  release an empty data directory with the same denylist, backup mount and configuration, and
  start it in the night window. It creates a schema 2 file and takes the kind 5 history again
  from the relay; migrating would not save that time (an unfinished history is paged again).
- **A store with posts**: migrate it offline.

  ```sh
  just meta-check          # with the OLD (schema 1) image: stops ingest, full check, must exit 0
  ls -l state/meta.redb; df -h state                         # free space >= meta.redb
  cp "$(ls "$ARGUS_BACKUP_DIR"/meta-*.jsonl | tail -n 1)" /safe/place/    # last schema 1 export
  # swap ARGUS_IMAGE to the schema 2 release, then:
  docker compose -f deploy/compose.yaml run --rm --no-deps ingest meta-migrate
  ```

  `meta-migrate` reads the old file without redb's integrity check, so the first line is the check
  of the old file by the image that wrote it (`just meta-check` stops ingest first; confirm the
  stop ended with exit code 0 and `meta_close_finished`). If it fails, stop here and follow "When
  the integrity check fails" with the old image.

  `argus meta-migrate` takes the data directory lock (it refuses while ingest runs), refuses a
  file that was not closed cleanly or holds a pending journal batch (start and stop the previous
  release once, then retry), needs free space equal to `meta.redb`, writes the new file next to
  it from a read-only open of the old one, compares every row with the old file, then keeps the
  old file as `state/meta-schema1-<unix>.redb` and renames the new one over `meta.redb`, and
  finally runs the full `meta-check` on it (so the next start takes the fast path), all under the
  same lock: an ingest started before the command has exited is refused. It exits 0
  and logs `meta_migrate_finished` with `result":"migrated"`, `duration_ms` and the row counts
  (`deletions`, `kind5_rows`, `id_tombstones`, `address_tombstones`, `kind5_receipts_moved`,
  `histories_done`, `file_bytes`). On a schema 2 store it changes nothing and logs
  `result":"current"`. A failure before the rename exits non-zero and leaves `meta.redb` as it was
  (the staging directory `.meta-migrate-*` is removed). **A failure of the final `meta-check`
  comes after the rename**: the command exits non-zero with "meta.redb was migrated, but
  meta-check of it did not succeed", `meta.redb` is then already the schema 2 file and
  `state/meta-schema1-<unix>.redb` is the old one. Run `just meta-check` with the new image again;
  if it fails, the new file is suspect: move the kept file back (as in "Rollback" below) and
  report it, do not start the new image on it. Time and size: 91 s for a 2.1 GB file of 1,000,000
  deletions, which became 162 MB (`docs/schema2.md`, section 4); the time grows linearly with the
  file, so expect minutes, not hours, for a store of a few million deletions, plus the `meta-check` of the new file.

  Then start ingest as usual and watch the open phases above (`meta_validate_skipped`). The kind 5
  history state carries over: a finished history stays finished; an unfinished one starts again
  from the top and pages through what is already recorded at one lookup per event.

  **Rollback** is possible only until the new ingest has committed its first batch: stop ingest,
  move `state/meta-schema1-<unix>.redb` back to `state/meta.redb` and start the previous image (it
  takes the full path once, `file_replaced`). After the first new batch the index is ahead of the
  old file; then the way back is `--restore-meta` from a schema 1 export with the previous image.
  Remove the kept file when the new release has run through one weekly maintenance step.

#### The weekly maintenance step

D46: **the running ingest never runs the full integrity check.** A copy of a multi-GB file on the
writer's thread stalls commits for minutes, which breaks the live latency target (C8/C23). The
check runs only against a **stopped store**, in two places: before every ingest upgrade or restart
(`just meta-check`, above) and in a planned weekly step in the night window.

Ingest runs the step itself; there is no host timer and no script (the layout is in
[production.md](production.md) §6). With a `[weekly_meta_check]` section in `argus.toml`, the
long-running ingest, in order:

1. at the scheduled time records a request in `weekly-check.json` (in the data directory, so it
   survives a reboot) and logs `weekly_check_requested`;
2. stops the same way as on SIGTERM (a batch boundary, a clean close of `meta.redb`, the data
   directory lock released);
3. executes its own binary again in the same container (`weekly_check_restart`; the container
   does not stop and its RestartCount does not change);
4. before anything is opened, the new process finds the request and runs the same check as
   `argus meta-check` on the stopped store (lock, invalidate, copy, check, record;
   `weekly_check_started`, `meta_check_*`, `weekly_check_finished`);
5. opens the store as every start does, **always**, even after a failed check (the failed marker
   sends the start to the full path, which enters safe mode if the damage is real, the same as
   "When the integrity check fails" step 3). `writer_ready` ends the step.

A check cut short by the end of the process (`docker compose stop`, a kill, a lost host) is counted
as a failure (`reason: interrupted`) at the next start and not repeated; that start takes the full
path because of the failed marker. A SIGTERM or SIGINT always wins over the restart: a stop
requested while the step is stopping ingest ends the process.

**Schedule: in the same night window as the monthly reconcile, no extra window.** The window is
`monthly_night_utc` (17:00-20:00 UTC, 02:00-05:00 JST). The step may start from
`start_delay_seconds` (default 300) after the beginning of the window on `weekday_utc` and no
later than `margin_seconds` (default 5400, 90 minutes) before its end, so the restarted ingest
always has most of the window left. A configuration whose window is empty is refused at start.
At most one step runs per window. An ingest that was down for the whole window skips that week;
the missed alert below reports a long gap.

```toml
[weekly_meta_check]
weekday_utc = "sun"        # Monday 02:05 JST with the defaults below
start_delay_seconds = 300
margin_seconds = 5400
```

A first start without `weekly-check.json` starts the missed-step grace period (its "last success"
is that time). Install the section before the alert rules, or expect
`ArgusMaintenanceMetaCheckMissed` (which also fires when the series is absent, after a day of
grace) until ingest serves its metrics. A step outside the window is the manual `just meta-check`
(above).

**Order against a running monthly pass.** The step stops ingest with the ordinary graceful stop. A
monthly window that is being scanned is abandoned and reported *incomplete*, never complete; the
persisted monthly checkpoint and the source positions do not move past uncommitted data (e2e
`sigterm_during_a_monthly_window_keeps_the_checkpoint_and_resumes`, `monthly_night_cutoff_*`), so
the restarted ingest repeats only the window that was in flight and continues the pass in the same
night, which is why the step starts at the beginning of the window and keeps a 90 minute margin.

**What live search sees during the step.** The data below is for the current store; the step is
stop + check + start:

| part | at 3.25 GB (synthetic store, measured on a development machine) | how it scales |
| --- | --- | --- |
| graceful stop | seconds when idle, bound 45 s | independent of size |
| `argus meta-check` | 41 s (6.69 GiB read, 3.02 GiB written: about 3.06x the file) | about 3.06 x file size of sequential I/O, divided by the disk's throughput |
| start (fast path) | 0.08 s open, then process start and relay connect | seconds |
| **ingest down** | about 1 min | the stop and start plus 3.06 x file size / disk throughput; estimate it from the site's disk before scheduling |

New events are searchable that much later than usual; `serve` keeps answering from the last
published generation the whole time, so search itself does not go down, it just stops getting
fresher for those minutes. When ingest is up again its reconnect recovery fetches what the relays
received while it was down (the configured window, 30 days by default, counted by event timestamp),
the source positions did not move past uncommitted data, so the events inside that range are
fetched again; how long the catch-up takes was not measured for the step. The ingest-stopped, last-event and reader-age alerts
are held back for at most 30 minutes while the step is in progress (below).

- **Log.** `meta_check_started`, `meta_check_copied`, `meta_check_finished` with `result`
  (`success`, `failed`, `skipped`) and, for a failure or skip, a fixed `reason`: `integrity_failed`,
  `read_failed`, `copy_failed`, `state_unwritable`, `locked`, `lock_unavailable`, `in_use`,
  `open_failed`, `disk_space`. Never a key or a value.
- **Metrics of the step** (part of `GET /metrics` of ingest; the counters are kept in
  `weekly-check.json`): `argus_maintenance_meta_check_runs_total`,
  `argus_maintenance_meta_check_failures_total`,
  `argus_maintenance_meta_check_last_success_timestamp_seconds`,
  `argus_maintenance_meta_check_last_run_timestamp_seconds`,
  `argus_maintenance_meta_check_last_result` (1 passed, 0 failed),
  `argus_maintenance_meta_check_last_duration_seconds`, `argus_maintenance_ingest_down_seconds`,
  `argus_maintenance_meta_check_in_progress` and `..._started_timestamp_seconds`.
- **Metrics of the record** (written by any ingest at its next metrics write):
  `argus_meta_check_last_success_timestamp_seconds`, `argus_meta_check_failed` (1 from a failure,
  an interrupted check or a failed state write until a later success), `argus_meta_check_seconds`.
- **Alerts** (`deploy/alloy/alerts.yaml`, positive and negative promtool tests in
  `deploy/alloy/meta-check-alerts.test.yaml`): `ArgusMaintenanceMetaCheckFailed` (the last step
  failed, or the failure counter rose), `ArgusMaintenanceMetaCheckMissed` (no success for more than
  8 days, for 30 m), `ArgusMetaIntegrityCheckFailed` (the record's failed marker),
  `ArgusMetaIntegrityCheckStale` (the record's last success older than 8 days: weekly plus slack,
  for 30 m). `ArgusIngestStopped`, `ArgusLastEventOld` and `ArgusReaderOld` are held back while
  `argus_maintenance_meta_check_in_progress` is 1 and the step started less than 30 minutes ago,
  so a step that died and left the marker silences nothing for long.
- **A missed week is not a success.** When ingest is not running in the window, nothing happens
  and the success time does not move, so a long gap ends in the missed alert.
- **Damage between two checks.** A cleanly closed file with a damaged data page passes the fast
  start; the weekly step (or a manual `just meta-check`) finds it. That is the accepted window of
  D45/D46.

#### When the integrity check fails

1. Do not upgrade. `just meta-check` (or the alert) already tells you the file is suspect.
2. Stop ingest cleanly (`docker compose stop -t 60 ingest`). Do not delete `state/meta-check.json`:
   it holds the failure marker that keeps the next start on the full path.
3. Start it again (the weekly step does this itself). The full path repeats the check on a fresh copy. If the file really is damaged
   the start ends in safe mode; recover with the S2a procedure (`--restore-meta` from the latest
   daily export, §6 "安全モード、バックアップ、再構築"). If the second check passes, the failure was transient
   (for example a read error on the copy); the record is cleared by that success.

Metrics (after the open): the same as above.

#### Serve: restart and deploy

`serve` also stops gracefully (SIGTERM or SIGINT). `deploy/compose.yaml` and
`deploy/measure/compose.yaml` give the serve service `stop_grace_period: 30s`, longer than its own
bound `serve.shutdown_seconds` (default 20). In order:

1. Stop accepting: the 8080 HTTP and 8081 WebSocket listeners close at once. New connections are
   refused; behind Traefik that is a 502/503 for HTTP and a failed WS connect until the new
   container is up. The metrics listener stays up for a last scrape.
2. In-flight HTTP requests finish (a request is capped at 20 s in any case). A connection that has
   not sent a request is closed after 0.5 s.
3. Every WebSocket is closed with **close code 1001 and the reason `server shutting down`**, with
   no per-subscription `CLOSED`. This is the same handling as the D37 lifetime close, and clients
   treat it the same way: nostr-tools' `SimplePool` (with reconnect enabled) reconnects with backoff
   and **resends its REQ automatically**; the new serve answers it like any new subscription. A
   client that sees `CLOSED` would stop; they do not get one. `argus_serve_ws_shutdown_close_sent_total`
   counts closes that reached the socket and `argus_serve_ws_shutdown_close_failed_total` those that
   could not be flushed (a slow or gone peer), so a close is only counted once it was delivered.
4. Everything released, `{"phase":"shutdown_finished","active":0}`, exit 0. If the bound runs out,
   serve logs `{"phase":"shutdown_timeout","reason":"bound_exceeded","active":N}` and exits 1.
   Investigate `N` (a request stuck on a slow client or a search worker).

Deploy or restart:

```sh
docker compose stop -t 30 serve
docker inspect --format '{{.State.ExitCode}}' "$(docker compose ps -aq serve)"   # 0
docker compose logs --tail 20 serve | jq -c 'select(.fields.phase | startswith("shutdown_"))'
# swap ARGUS_IMAGE if upgrading, then
docker compose up -d serve
```

Watch `Argus serve listening` in the log and `argus_serve_reader_available 1`. The restart is a
short gap, not an outage that clients have to notice: live subscriptions resume with their
original filters; a client that was in a one-shot search retries it. `ingest` and `serve` do not
depend on each other's processes, only on the published snapshots, so they can be restarted in
either order.

### WebUI の経路（S5）

`deploy/traefik-http.public.yaml` は静的な WebUI を API と別のルーター `argus-static`（優先度 10015・`inFlightReq` 8）に置く。HTML の `GET /` は、Traefik では `Accept` に部分文字列 `nostr+json` を含まない要求が静的の側に入る（大文字小文字・q 値・リストは解釈しない）。サーバの判定（`nip11_accept`）は q 値と大文字小文字を解釈するので、`application/nostr+json;q=0, */*` のような要求は Traefik では API の側（16）に入り、サーバでは WebUI（静的のバケット）として扱われる。逆に Traefik が静的に分類しても、サーバが NIP-11 と判断すれば API のバケットで課金される。どちらでも公開範囲は変わらず、受ける枠が変わるだけ（`web_accept_header_decides_between_nip11_and_the_ui` が判定の表を固定している）。

静的の拒否は `argus_serve_*` の rate 系の `static_rate_limited`（IP ごとの 120/min・burst 40）と `static_busy`（同時 32）の理由で、API の拒否と区別して数える。

## 4. 公開と巻き戻し

運用担当は読み取りだけで、共有 Traefik の `traefik version`、イメージ digest、
実 entryPoint、file provider の directory と watch、既存の証明書・TLS options を確認する。
`deploy/traefik-static.example.yaml` の `websecure.address` は参照値で、実際の待受アドレスと
ポートは共有側の設定を読む。公開ルーターと拒否ルーターは既存 entryPoint の名前に合わせる。
公開ファイルは v3.7.1 と v3.8.0 で検証した。共有イメージは検証済みの digest での固定を
推奨する。共有イメージの固定・更新・差し戻しを実施するかはオーナーが判断する。

バージョンや digest が変わるときは、候補イメージを `docker run --rm "$TRAEFIK_IMAGE" version`
で確認し、ローカルの隔離した file provider に公開・拒否ファイルと別 Host の対照を置く。
公開ファイルを置いた冷起動と、稼働中の撤去・再配置を試す。Traefik のログにファイルの
読込エラーがなく、公開時の検索と NIP-11 が 200、閉鎖時は 418、他 Host は 200 になる
ことを確認する。検査に失敗した公開ファイルは監視対象外に置く。

稼働中の HTTP/TCP ルーターは、管理 API が有効なら内部の `/api/http/routers`、
`/api/tcp/routers`、`/api/rawdata` で読み取る。使えなければ静的・動的設定と Docker ラベルを読む。
対象 Host に一致する HTTP のルール、明示優先度（未指定はルール文字列長）、TLS options と
TCP の HostSNI を記録する。TCP ルーターが先行する場合や優先度 10000 以上の競合は
設定変更の承認を得て解消する。共有側の公開 HTTP listener も対象 Host を拒否するか
HTTPS へリダイレクトする。既存 Host の TLS と経路を対照する。

共有側の file provider に `traefik-dynamic.yaml`（backend と transport）および
`traefik-closed.yaml`（対象 Host の 418）を常設する。公開時だけ
`traefik-http.public.yaml` を `argus-public.yaml` として入れる。
公開ファイルと拒否ファイルの entryPoint・TLS options を稼働中の設定に合わせ、
`search.yabu.me` をカバーする既存証明書を確認する。WS 10020、HTTP 10010、拒否 10000 の順に一致する。
HTTP の親で同時 16。リクエストと応答は buffering middleware なしで転送する。
API の本文上限 16 KiB、HTTP ヘッダー・本文・応答送信の各 5 秒と HTTP 接続全体の
20 秒は serve が担う。共有 entryPoint の静的な期限は既存のまま。serve の期限は
Traefik から backend に届いた接続を対象とする。
WS Upgrade の応答ヘッダーには backend transport の 15 秒を適用する。
Upgrade 後のフレーム送出は Argus の 5 秒の期限で扱う。
共有 entryPoint やサービスの既存 middleware による buffering が Argus に掛からない
ことも確認する。
HTTP 用の `argus-public-http` は backend 8080、WS 用の `argus-public-ws` は 8081 に
接続する。公開前に Argus 専用の `traefik-dynamic.yaml` を先に採用させる（serve の作り直しは
要らない）。公開前の確認で 8080 への Upgrade は
400、8081 への通常 HTTP は 426、HTTPS の検索・NIP-11・API と WSS は正常応答になることを確認する。

公開設定は `http_connections = 512` と `ws_connections = 4096`、IP ごと各 64 本。
`live:true` の購読は全体 4,096、IP ごと 512、1 接続あたり 8。NIP-11 と
`argus_serve_max_total_subscriptions`、`argus_serve_reserved_live_subscriptions` を確認する。
使用数の内訳は `argus_serve_open_subscriptions`（版の枠）と
`argus_serve_live_replacement_credits`（置換の継承枠）で確認する。
接続数・IP 単位の枠、接続ごとの購読数、IP ごとの購読メモリ、WS 寿命の実効設定は
NIP-11 の `limitation` から読む。Alloy の現行監視で実効上限を追うゲージは購読総数用。
配備・設定変更の確認では §1 の NIP-11 の応答を保存し、次の項目を期待値と比較する。

```sh
serve_curl -fsS \
  -H 'Accept: application/nostr+json' "http://${ARGUS_SERVE_BACKEND_IP:-10.88.0.3}:8080/" |
  jq '.limitation | {http_connections,http_connections_per_ip,ws_connections,ws_connections_per_ip,
    max_total_subscriptions,max_subscriptions_per_ip,max_subscriptions,subscription_memory_per_ip,ws_max_lifetime}'
```

`serve_curl` は §1 の関数。
これらの実効設定を定期監視する場合は NIP-11 の JSON を比較する probe を使う。
信頼済み proxy のヘッダー待ちは各受け口の内数で、XFF の検査後に利用者 IP へ計上する。
WS 側が満杯なら有界な応答枠で 503 を返す。両方の受け口でヘッダー待ちを作り、
片方を埋めても反対側が受付可能なことを非公開環境で確認する。

公開前の直接確認は §1 と同じく serve の network namespace で行う。8080 の Upgrade が 400、
8081 の NIP-11 が 426 になることを確かめる。

```sh
backend=${ARGUS_SERVE_BACKEND_IP:-10.88.0.3}
serve_curl -sS -i --http1.1 \
  -H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' \
  -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==' "http://$backend:8080/"
serve_curl -sS -i \
  -H 'Accept: application/nostr+json' "http://$backend:8081/"
```

隔離環境で Traefik 経由の HTTPS / WSS、公開ファイル撤去時の 418、緊急閉鎖をまとめて
確かめるには `python3 tests/traefik-listeners.py` を使う。
実リスナーで片側のヘッダー待ちが満杯でも反対側が入場できることは、次の回帰試験で確認する。

```sh
cargo test --locked -p argus-serve s3r_split_listeners_ -- --nocapture
```

serve の `nofile` は soft/hard とも 16,384。HTTP 512・WS 4,096・購読 1,024（この確認をした当時の上限。いまの上限は 4,096）を使い、
受信を遅らせた WS の出力と reader の切替、過去カーソル、HTTP 16 並列を重ねる。
fd ピーク 8,192 以下、cgroup ピーク 7 GiB 以下、OOM・OOM kill の差分と swap・再起動が
いずれも 0 であることを非公開で確認する。`memory.stat` の anon/file/sock/kernel を記録する。

S3R ゲート第 2 部の C10 は、`measure.sh fanout … once` の各条件・各試行について、
HTTP と一度きりの検索の登録が同時に実行中だった採用の件数を、全採用の件数と並べて記録する。
採用時の `http_in_flight_at_adoption` と `registration_in_flight_at_adoption` が
両方とも正の採用を数える。全採用が両方と重なり、一度きりの検索が完了したこと
（`onceCompleted > 0`）を確認する。採用から最後の enqueue まで各 500 ms 以内、
配送の欠けと欠測は 0 とする。

共有 Traefik の予定同時接続での fd、TLS、backlog、TIME_WAIT、conntrack、4xx/5xx と
別 Host の対照について、運用担当と事前に合格値を決める。共有設定の引き上げを前提にしない。
`ArgusSubscriptionCapacityFull` または `ArgusSubscriptionCapacityRejected` が発報したら、
版と継承予約を含む全体の使用数、実効上限、`argus_serve_rate_limited_total` の
`subscription_limit_global` を確認し、増枠は再計測して判断する。

WS の接続ごとの入力枠は毎分 600 コマンド、burst 64 で固定。
この枠は利用者 IP の `requests_per_minute`・`request_burst` の設定から独立している。
一度きりの検索が既定なので、同じ接続で連続検索を送るクライアントではこの枠も確認する。
超過すると理由欄が空の Close 1008（ポリシー違反）を返す。利用者 IP の入力上限などでも
同じコードを返すため、該当接続の送信頻度とサーバーの入力制限の記録を照合する。

`ws_max_lifetime = 3600` は Upgrade 完了からの上限秒数。期限は接続ごとに
3,240〜3,600 秒に分散する。Ping/Pong を含む受信アイドル 300 秒とは別に満了する。
寿命で切断するときは Close 1001（`connection lifetime reached`）だけを送る。
nostr-tools の SimplePool（`enableReconnect: true`）と rx-nostr は、再接続したときに
保持中の `live:true` の REQ を再送する。
寿命による再接続と REQ の再送、新しい投稿の配送、枠の返却を公開前に確認する。
再接続までの空白は、再送の初回結果や、最後に受信した時刻を使う REQ、通常の検索で補える。
rx-nostr は元のフィルタを再送する。`since` を省略した REQ は約 1 時間ごとの寿命切断後も
`since` なしで再送され、既出の投稿が再び届くことがある。
クライアントのイベント ID による重複排除を確認する。

一度きりの検索では EOSE 後の `CLOSED` の理由 `live updates require live:true` を正常完了として扱う。
nostr-tools では `oneose` の直後に `onclose`、rx-nostr では EOSE と `CLOSED` を確認する。
`error:` や `invalid:` で始まる `CLOSED` は理由に応じて失敗として扱う。
`CLOSED` で終了した購読は自動再送の対象から外れる。正常完了した一度きりの検索は再送不要で、
購読枠超過などの場合は理由に応じてクライアントが REQ を張り直す。

再接続の REQ が重なる場合は、受付済みの REQ を受信から worker の実行開始まで最大 10 秒待たせる。
期限超過で Close 1001 が続く場合は、`argus_serve_rate_limited_total` の
`rate_limited`・`initial_wait_exceeded`・`busy` と同時刻の入場・購読数を照合する。
`argus_serve_ws_upgrade_rejected_total` と `argus_serve_ws_lifetime_closed_total` で入場拒否と寿命終了を確認できる。

共有の file provider が監視するディレクトリを `TRAEFIK_DYNAMIC`、
その監視対象外にある同一マウント上のディレクトリを `TRAEFIK_STAGED` とする。
レビュー・承認済みの公開ファイルを Traefik が読めるモードで
`"$TRAEFIK_STAGED/argus-public.yaml"` に用意する。公開時は次を実行する。

```sh
(
  set -e
  : "${TRAEFIK_DYNAMIC:?Set the file provider directory}"
  : "${TRAEFIK_STAGED:?Set the approved staging directory}"
  dynamic_mount=$(findmnt -n -o ID -T "$TRAEFIK_DYNAMIC")
  staged_mount=$(findmnt -n -o ID -T "$TRAEFIK_STAGED")
  test "$dynamic_mount" = "$staged_mount"
  tmp=$(mktemp "$TRAEFIK_STAGED/.argus-public.XXXXXX")
  trap 'rm -f -- "$tmp"' EXIT
  cp --preserve=mode -- "$TRAEFIK_STAGED/argus-public.yaml" "$tmp"
  mv -T -- "$tmp" "$TRAEFIK_DYNAMIC/argus-public.yaml"
)
```

共有 Traefik の採用を確認し、公開 HTTPS/WSS、NIP-11 と OPTIONS の CORS、検索、本文の上限、
XFF、metrics 非公開、5xx、p95、他 Host の応答を確認する。
本文・検索語・鍵・パスを含む検証用データで Argus と Traefik のログと Loki を走査し、
Mimir に利用者ラベルが入らないことを確かめる。

### 緊急の入口閉鎖

最初に共有 Traefik の Argus 公開ファイルを監視対象外へ移す。対象 Host の拒否ファイルを残す。

```sh
mv -T -- "$TRAEFIK_DYNAMIC/argus-public.yaml" "$TRAEFIK_STAGED/argus-public.yaml"
```

Traefik がファイルの撤去を反映すると、新規の検索・NIP-11・WS Upgrade は 418
になる。ローカルの QA で撤去から 418 まで約 0.6 秒だった。
既存 WS は serve の停止まで生きる。外部から 418 を確かめ、すぐ
`docker compose stop -t 0 serve` で既存 WS を切り、origin がまだ送っていない応答を打ち切る。
公開撤去の反映を確認できないときも、serve を停止して応答を止めた状態で原因を調べる。
共有 Traefik は稼働を続ける。他 Host が応答することを確認する。
閉鎖訓練では保持中の WS と、読み取りを止めた先行の大きな HTTP 応答を同時に置き、
切断して origin に残っていた応答が届かないことを確かめる。送信済みのデータは
取り消せない。ローカルでは、origin が停止前に全量を送った 12 MiB の応答を、
クライアントが停止後に読み出せた。
serve の再起動と採用確認は公開ファイルを外したまま行う。

### 共有 Traefik と旧経路の差し戻し

切り替え前に共有 Traefik の Compose、静的設定、動的ファイル、起動引数、証明書の参照先、
ネットワークを版付きで控える。既存 Host ごとの応答・証明書、ログと metrics の
受信先、デフォルト経路も控える。今回の差し戻しは公開ファイルを撤去し、共有 Traefik
を稼働させたまま行う。別途承認された共有 Traefik の変更を戻す場合は、候補版と
公開ファイルの事前検査を行い、復元後に他 Host の応答、証明書、ログ、metrics、
デフォルト経路を記録と照合する。
旧経路が必要な場合は保存済みの旧 Compose とルーター定義を手元に戻し、非公開で
新しい除外が適用済みかを確認する。確認とオーナーの了承を得てから、対象 Host の deny と
旧ルーターを切り替える。確認に失敗したら deny を残す。

プロセスを前のイメージに戻す場合は、書式互換を確認して ingest を止めてから切り替える。
版付き `state/reconcile-schedule` を未対応の旧バイナリで使う場合は、退避して
旧形式の期日を次の許可時刻の Unix 秒にする。他系列の snapshots に切り替えるときは
serve を再起動する。カーソルは再起動で失効する。

## 5. 拒否リスト・墓標・管理者削除

緊急時は運用担当が **先に Argus の公開ルーターを撤去し、続いて serve を止める**。
前節の閉鎖と外部確認を行う。
denylist は同じディレクトリに正しい JSON を
新規作成し、`root:23101`、`0640` にしてから atomic rename で差し替える。
ingest の `denylist_reloaded`、削除処理、CURRENT の更新を順に確認する。
拒否リストの照合周期は 60 秒。除外が複数バッチに分かれる場合、最初の世代が
出た時点で再開しない。kind 5 の場合は上流で削除要求を受理したことを確認する。

公開ファイルを外したまま `docker compose up -d --no-deps serve` を実行する。
非公開の serve で HTTP の返却世代 `generation.store_id` と `generation.batch` を
対象の CURRENT と突き合わせ、対象の ID・作者・検索条件の対照で全対象が消えていることを
確認する。WSS に相当する内部テストでも再購読から対象が返らないことを確かめる。
reader の採用時点で初めて検索・購読で除外される。確認に失敗したら閉鎖を続ける。
採用と除外を確認した後で §4 の公開コマンドでファイルを戻し、検索と WSS を再確認する。

strfry の管理者削除は kind 5 と別。 `req_limit=500` のもと、直近 1 日の
毎時照合で不在が確定し、反映世代を reader が採用した時点で消える。
直近 1 日外は日次（30 日）または月次（全履歴）の対象になる。
ingest 起動時の `initial` 照合も過去 30 日を対象とする。不完全な照合や保留は
次の照合・承認を待つため、緊急時は毎時照合の時刻に頼らず上の閉鎖手順を使う。

### exact-ID の保証確認と安全側への切り替え

公開前と、relay の版・設定・認証・proxy・経路が変わったときに運用担当が実施する。
ingest の `[[sources]]` と実行中の strfry の設定を読み、同じ relay 網・名前解決・
認証条件から設定済みの URL に接続する。確認窓は公開対象 kind の短い両端包含範囲を使う。
独立した在庫で現在存在すると確認済みの、重複のない 500 個の完全な ID を用意する。
そのうち 1 件と、全 500 件についてそれぞれ
`["REQ","req-limit-check",{"ids":[…],"limit":<ID 数>}]` を送る。500 件の対照では
`limit:500` とする。購読 ID が一致する `EVENT` の ID 集合が要求と完全に一致し、
同じ購読の `EOSE` までに全件届くことを確認する。重複、余分な ID、早過ぎる EOSE、
`CLOSED`、切断、タイムアウトがあれば保証を確認できた扱いにしない。確認後は `CLOSE` を送る。

同じ経路で、実行中の COUNT の走査上限・返る `limited` / `approximate` の扱いと
NEG の `maxSyncEvents`・フレーム上限を確認する。同じ kind と窓で `COUNT` と
Negentropy クライアントの `NEG-OPEN` を試し、既知の小さい窓の件数と照合集合が揃うことを確かめる。
上限での応答と分割は同じ設定の隔離された fixture で確認する。
本番の確認では既存の照合レートと時間窓を守り、全履歴の一括 COUNT・NEG や LMDB の export を行わない。
版、経路、実効上限、要求件数、EOSE 前の返却件数、COUNT・NEG の結果を記録する。

確認できない場合、または運用中に欠落を観測した場合は `docker compose stop ingest` を実行する。
対象ソースの `req_limit` 行を外し、§3 のマウントと bootstrap 条件を確認してから
`docker compose up -d --no-deps --force-recreate ingest` を実行する。設定を外した間は REQ の
未返却から不在を確定せず、出どころの削除を保留する。strfry の管理者削除はその間反映されない
（計画 §10.6）。緊急の除外には上の公開閉鎖手順を使う。
保証を失っていた期間に確定した削除が疑わしい場合は、再公開前に対象の世代と現在の上流を再照合する。

設定を戻すのは、経路の原因を解消して上記の 1 件・500 件の EOSE までの完全性と
COUNT・NEG の上限を再確認した後とする。`req_limit = 500` を復元して同じ手順で ingest を作り直し、
対象ソースの照合完了と、必要な出どころの変更を含む世代の採用を確認する。

### 消去の上限の承認

1 窓の候補が `max(10, ceil(窓の件数 × 1%))` を超えると保留される。
`removal_deferred` の run、ソース、窓と `state/reconcile-pending/` の JSON を照合し、
上流の運用者に削除の意図と strfry の完全性を確認する。確認済みの 1 窓分の
`run/source/since/until/ids` をそのまま `state/reconcile-approvals/<run>.json` に
atomic rename で置く。期限切れや拒否のときは新しい pending を確認する。
照合済みの pending のパスを `APPROVED_JSON` に指定し、内容は書き換えない。
`RUN` はファイル名の数値を拾わず、JSON の `.run` を使う。

```sh
RUN=$(jq -er '.run | select(type == "number" and . >= 0 and . == floor)' "$APPROVED_JSON") ||
  exit 1
dir=state/reconcile-approvals
install -d -o 23101 -g 23101 -m 0700 "$dir"
temp=$(mktemp "$dir/.approval.XXXXXX")
if install -o 23101 -g 23101 -m 0600 "$APPROVED_JSON" "$temp"; then
  mv -T -- "$temp" "$dir/$RUN.json"
else
  rm -f -- "$temp"
  exit 1
fi
```

取り込み側がファイルを読んで unlink できるよう親ディレクトリも ingest 所有とする。
同じ run の次の窓は `approval_applied` と採用世代を確認してから配置する。
再起動後は新しい照合で作られた候補を使う。上流への再出現や更新が再確認された項目は保持される。

## 6. 安全モード、バックアップ、再構築

- **redb の喪失・破損**。入口を閉じ、`SAFE_MODE` と `argus_ingest_safe_mode 1` を
  確認する。serve が直前の世代を出せる場合でも復旧確認までは閉鎖を続ける。
  ingest を止めてデータとバックアップを退避する。復元に使う世代を新しい順に確認する。
  manifest（`meta-<日番号>-<hash>.manifest.json`）があるものだけが完全な世代である。

  - `jq . "$ARGUS_BACKUP_DIR/$MANIFEST"` で `store_id` が作業索引の値と一致し、`batch` が
    作業索引の batch 以下であることを確かめる。索引側の値は
    `jq '.payload | fromjson | {store_id, batch}' state/index/meta.json` で確認する。
  - `batch` が 0 で `rows` がすべて 0 の初期の書き出しなら、復元点に墓標の履歴がない。
    kind 5 の再取得と、上流に残っていない削除記録の照合を公開再開前に行う。
  - 大きさ、sha256、スキーマ版、行数の照合は復元コマンドが行い、合わなければ理由を出して
    復元を拒否する（作業中の `meta.redb` は書き換えない）。手で先に確かめる場合は次を使う。

    ```sh
    cd "$ARGUS_BACKUP_DIR" &&
      echo "$(jq -r .sha256 "$MANIFEST")  $(jq -r .file "$MANIFEST")" | sha256sum --check
    ```

  検証を通った最新の世代の manifest の `file` の値を `META_EXPORT` に設定し、以下を実行する。

  ```sh
  docker compose stop ingest
  docker compose run --rm -T --no-deps ingest ingest --once \
    --restore-meta "/var/backups/argus/$META_EXPORT"
  ```

  以前の版が書いた非圧縮の `meta-<日番号>.jsonl`（版 1・版 2）も同じコマンドで復元できる。
  manifest はない。版 3 の中身を手で展開したものと、manifest のない `.zst` は拒否される。
  非圧縮のものを使う場合は、先頭行の `version`・`store_id`・`batch` と、末尾行の `rows` が
  先頭と末尾を除いた行数に一致することを確かめる（`head -n 1 "$file" | jq '{version, store_id, batch}'`、
  `tail -n 1 "$file" | jq .rows`、`awk 'END {print NR-2}' "$file"`。中間行は表示しない）。
  復元に読んだ世代は、その回の ingest では保持の規則で削除されない。

  復元後の常時 ingest は、kind 5 の再取得に備えて §3 の夜間枠で再開する。
  復旧ログ、安全モード解除、kind 5 の再照合、復元点以降の削除、CURRENT と
  私用の検索対照を確認する。バックアップがない場合はオーナーの判断を記録した上で
  `--accept-meta-loss` を `--restore-meta …` の代わりに使う。
  上流から消えた kind 5 の墓標は再取得できないため、保全した削除記録を照合する。
- **索引の喪失**。入口を閉じ、ingest と serve を止め、redb・残存 snapshots・export を
  退避する。CURRENT が指す完全な同系列のスナップショットが残る場合は、
  破損した `state/index` も退避し、次のように世代の内容を独立した作業索引に複製する。
  `cp -l`、`cp -al` などのハードリンクは使わない。ingest の書き込みが
  スナップショットにも波及するため。

  ```sh
  (
    set -e
    test ! -e state/index && test ! -L state/index || exit 1
    generation=$(cat state/snapshots/CURRENT)
    case "$generation" in ''|*[!0-9]*) exit 1 ;; esac
    snapshot="state/snapshots/$generation"
    test -f "$snapshot/meta.json"
    work=$(mktemp -d state/.index-rebuild.XXXXXX)
    cp -R -- "$snapshot/." "$work/"
    chown -R 23101:23101 "$work"
    chmod -R u+rwX "$work"
    chmod 0755 "$work"
    mv -T -- "$work" state/index
  )
  ```

  §3 の条件で ingest を再開し、`writer_ready`、安全モード解除、ジャーナルの再生を
  確かめる。閉鎖中に serve を起動し、採用世代と除外を確認する。
  作業索引と全スナップショットを同時に失った場合は、空のデータ領域を別に用意し、
  初回と同様に kind 5 全履歴を先に取り直して、strfry の全件 backfill を流す。
  当時の版 には旧系列の redb または export の墓標を空の新系列へ移植する入口がない。
  上流に残っていない削除記録がある場合は、保持した墓標の引き継ぎ方法を確定するまで
  公開を止める。実測の再構築時間と復旧した世代、除外の対照を記録する。
- **Unicode 表の更新**。`unicode-normalization`・`unicode-segmentation`・`unicode-script` の固定版と
  `rust-toolchain.toml` の Rust（`char::to_lowercase`）が正規化・分割・引用の畳み込みを決める。
  どれかを上げて `argus-text` の `unicode_tables_are_pinned` が落ちたら、`argus_index::SCHEMA_VERSION`
  を上げて索引を作り直す（上の「索引の喪失」の全件 backfill）。古い世代のままだと、表が変わった字を含む
  引用と語が既存の文書を取りこぼす。
- **serve のみ喪失**。read-only の snapshots を整合したディレクトリ単位で別環境へ写し、
  同じ retention と配備設定で起動する。ネットワーク上には索引や redb を公開しない。
- **バックアップ**。`ARGUS_BACKUP_DIR` には圧縮した日次の書き出しと manifest が残る
  （下の「日次の書き出し」）。ここを索引とは別のマウントに置き、`findmnt -T` で両者のデバイスを
  照合する。マウントがない場合は媒体内の bind 元が存在せず、起動前検査と Compose が起動を拒否する。
  ディレクトリだけ残った場合も、ingest の起動時に媒体の marker を読めなければ終了する。
  再起動後はマウント元と marker を確認してから ingest を起動する。
  最新の manifest の `created_at`・`store_id`・`batch`・行数と、R2 の複製を確認する。
  記録には公開鍵などが含まれるためログ収集や公開領域へ送らない。

### 日次の書き出し

ingest は UTC の 1 日に 1 回（起動時と日付の変わり目）、`meta.redb` の読み取りスナップショットを
取り、投入を続けながら別のスレッドで書き出す（設計と計測は `docs/meta-export.md`）。
`--once` の実行は終了前にその場で書き出す。

| ファイル | 内容 |
| --- | --- |
| `meta-<UNIX 日番号 10 桁>-<sha256 の先頭 12 桁>.jsonl.zst` | zstd（level 1）で圧縮した版 3 の書き出し |
| 同じ名前の `.manifest.json` | `format_version`、`schema_version`、`file`、`sha256`、`size`（どちらも圧縮後のファイル）、`rows`（種類ごとの行数）、`created_at`、`generation_kind`（`daily`／`weekly`）、`store_id`、`batch` |

- **取り出してよい条件（ready for upload）**: manifest があること。manifest はデータの fsync と
  rename の後に、一時ファイルから原子的に最後に置く。manifest のないデータと `.export-*.tmp` は
  未完成で、次の書き出しが消す。媒体の外へ写すジョブは manifest のある世代だけを扱う。
- **保持**: 新しい順に 7 世代と、それより古い `weekly` を 4 世代（約 11 世代、5 週間ぶん）。
  `weekly` はその ISO 週（月曜始まり、UTC）に最初に作れた書き出し。月曜に動いていなければ
  火曜以降の最初の 1 本がその週の `weekly` になる。同じ日に取り直した場合は新しい方だけを残す。
  古い世代は、新しい世代が manifest まで完成した後にだけ削除する。削除の対象は書き出しの名前を持つ
  通常ファイルだけで、`.argus-backup-volume`、退避ディレクトリ（`v4.5-aside` など）、
  サブディレクトリ、他の名前のファイルには触れない。
- **以前の形式**: `meta-<日番号>.jsonl` も世代として同じ規則で数えて削除する。以前は最大 30 本
  残っていたので、導入後の最初の書き出しで古いものが消える。残したい場合は先に別の場所へ写す。
  以前の版が中断して残した `.tmpXXXXXX` は自動では消さないので、手で確認して消す。
- **容量**: 削除 100 万件あたり 1 世代が約 0.18 GB（合成ストアでの測定。書き出しと復元は数分以内）。作成中の 1 本を含めて 12 本ぶん
  （1 世代の大きさ × 12）に余裕を足して確保する。
- **失敗**: 容量不足や I/O エラーでは投入を止めない。作りかけを消し、以前の世代を残し、
  `{"level":"WARN","phase":"backup_failed","reason":...}` を出して
  `argus_backup_failed_total{reason}` を増やす（`no_space`、`io`、`metadata`、`retention`）。
  `argus_backup_last_failure_timestamp_seconds` に失敗の時刻を入れる。`no_space` と `io` は
  同じ日に 1 時間おきに 3 回まで再試行し（試行ごとに数える）、それでもだめなら翌日の書き出しを待つ。
  `metadata` と `retention` は再試行しない。媒体を直した後すぐ取り直すには ingest を再起動する。
- **停止**: SIGTERM では書き出しを中断して作りかけを消す（`backup_stopped`）。次の起動で、
  その日の世代がなければ取り直す。
- **ログと指標**: `backup_started`（`pause_us` はライターがスナップショットを取った時間）、
  `backup_finished`（`day`、`batch`、`duration_ms`、`bytes`、`rows`、`generation_kind`）、
  `argus_backup_last_success_timestamp_seconds`（最新の完全な世代の時刻）。時計が進んでいた間に
  作った世代（`created_at` が現在より 1 時間以上先）はこの値と R2 ジョブの最新の時刻に数えず、
  `backup_future_dated` を出す。世代は保持の規則どおりに残るので、不要なら時計を直した後に
  手で消す。
- **アラート**（`deploy/alloy/alerts.yaml`、試験は `meta-export-alerts.test.yaml`）:
  `ArgusMetaExportFailed`（失敗の後に成功がない間。再起動すると失敗の時刻は 0 に戻るが、
  その日の世代がなければ起動時に取り直すので、失敗が続けば再び発報する）、`ArgusMetaExportStale`（最新の世代が 36 時間より古い）、
  `ArgusR2MetaExportStale`（R2 の最新が 48 時間より古い、またはジョブの指標が 1 日ない）。

### 日次の書き出しを R2 に写す

D49: R2 への複製は Argus の外のジョブが行う（担当は運用担当）。**Argus は R2 の資格情報を持たず、
R2 と通信しない**。資格情報はジョブの rclone 設定だけに置き、このリポジトリや Argus の `.env` には
書かない。`deploy/maintenance/r2-meta-export.sh` はジョブの本体の例で、環境に合わせて調整してよい
（`tests/r2-meta-export.sh` が `just check` の中で動きを確かめる）。`rclone`、`jq`、`flock` が必要。

**本番には未導入。** 本番はホストの timer を使わない（[production.md](production.md) §6）ので、入れる
ときは rclone と資格情報だけを持つコンテナとして Compose に加え、書き出しのディレクトリを読み取り専用で
渡す。起動の周期と指標の受け渡し（`argus_r2_meta_export_newest_timestamp_seconds` を Alloy に届ける
方法）はそのときに決める。それまで `ArgusR2MetaExportStale` は取り込まない。

| 変数 | 既定値 | 意味 |
| --- | --- | --- |
| `ARGUS_BACKUP_DIR` | なし（必須） | 書き出しのディレクトリ |
| `ARGUS_R2_REMOTE` | `r2:argus-backup/argus/meta-export`（例。`<remote>:<bucket>/...` を環境に合わせて設定する） | 複製先 |
| `ARGUS_METRICS_DIR` | `/run/argus-metrics` | `argus-r2-meta-export.prom` の出力先 |
| `ARGUS_R2_LOCK` | `/run/lock/argus-r2-meta-export.lock` | 二重起動を防ぐロック |

ジョブはローカルと同じ数と順序の規則を使うが、Argus が規則の外で残す 2 つの例外（`--restore-meta` で
読んだ世代と、時計が戻った後に作った世代）は知らない。それらを R2 にも置きたい場合は手で写す。

ジョブがすること:

1. marker を確認し、manifest のある世代だけを対象にする。
2. R2 にある世代と、まだ R2 にないローカルの世代を合わせて、ローカルと同じ保持（7 + 4）を計算する。
3. 残る世代のうち R2 にないものを写す。手元のデータと manifest の sha256 を照合し、データを
   送って読み戻した sha256 を比べ、一致してから manifest を送る。R2 でも manifest のある世代が
   完全な世代になる。
4. すべての送信に成功した後で、保持から外れた世代を消す（manifest が先）。ローカルにないことだけを
   理由には消さないので、空の媒体や作り直した媒体で実行しても R2 は消えない。
5. `argus_r2_meta_export_newest_timestamp_seconds` を書く。

書き出しは `0600`（UID 23101）なので、ジョブは UID 23101 で実行し、書き出しのディレクトリは読み取り専用で
渡す。`ARGUS_METRICS_DIR` と `ARGUS_R2_LOCK` はジョブのコンテナの中で書ける場所を指す。

新しい世代がない回は何も送らない（manifest を読むだけ）。終了コードは 0（完了）、1（失敗。送信に失敗した
回は何も消さない）、75（別の実行が動作中）。

指標は成功した回の終わりにだけ書く。書き先が再起動で消える場所なら、次に成功するまで指標はない。
`ArgusR2MetaExportStale` は指標がない状態が 1 日続いても発報する（一度も成功していない場合を含む）。
ジョブを入れて最初の実行が成功してからアラート規則を取り込むか、取り込んで 1 日以内に成功させる。

#### R2 から復元する

ローカルの媒体を失った場合は、R2 から 1 世代（データと manifest の 2 ファイル）を取り出す。
ingest が読めるように `ARGUS_BACKUP_DIR` の下のサブディレクトリに置く。保持の規則は
サブディレクトリに触れない。

```sh
remote=<remote>:<bucket>/argus/meta-export
rclone lsf --files-only "$remote/" | grep manifest | sort | tail -n 5   # 新しい世代の名前
name=meta-<日番号>-<hash>                                                # 使う世代
install -d -o 23101 -g 23101 -m 0750 "$ARGUS_BACKUP_DIR/restore"
rclone copyto "$remote/$name.manifest.json" "$ARGUS_BACKUP_DIR/restore/$name.manifest.json"
rclone copyto "$remote/$name.jsonl.zst" "$ARGUS_BACKUP_DIR/restore/$name.jsonl.zst"
chown 23101:23101 "$ARGUS_BACKUP_DIR/restore/$name".*
(cd "$ARGUS_BACKUP_DIR/restore" &&
  echo "$(jq -r .sha256 "$name.manifest.json")  $name.jsonl.zst" | sha256sum --check)
docker compose stop ingest
docker compose run --rm -T --no-deps ingest ingest --once \
  --restore-meta "/var/backups/argus/restore/$name.jsonl.zst"
```

媒体を作り直した場合は、先に §1 の手順で marker を置く。以降の確認は上の
「redb の喪失・破損」と同じ。復元と公開再開を確かめた後で `restore/` を消す。

## 7. 観測と旧資産

平時は `docker compose ps`、`docker compose logs --since 20m ingest serve`、
Alloy の scrape 状態を確認する。Docker の healthcheck の失敗はアラートで運用者に
知らせる。安全モードを自動再起動で解除しない。
詳細は [監視の設定案](../deploy/alloy/README.md)。reader の古さ単独では
障害と決めず、CURRENT、reload failure、reader availability と一緒に判断する。
公開予定中は外部の NIP-11 と検索の検証を有効にする。計画閉鎖は監視担当に連絡して
該当する公開アラートの設定を揃える。

- `ArgusLiveDeliveryParked` / `ArgusPublicLiveDeliveryParked` は最古のライブ購読の待機が 300 秒に達したことを示す。`argus_serve_live_park_oldest_seconds` と `live_reader_parked` ログの batch・位置・購読数を確認し、CURRENT と該当のスナップショットの読み取りを調べる。復旧した索引世代が採用され、待機が解けることを確認する。
- `ArgusLiveDeliveryInterrupted` / `ArgusPublicLiveDeliveryInterrupted` は 5 分間に `argus_serve_live_park_expired_total` が増えたことを示す。`live_park_expired` ログと同時刻の世代を照合する。影響した WS は 1001 で切断され、クライアントは再接続して購読を張り直す。終了原因が O1 の接続数は `argus_serve_ws_live_park_closed_total` で確認する。再送は空白区間の配送を保証しないので、再接続通知を起点に既知の最後の時刻以降を、初回結果と、必要なら通常検索のページで補う。対象は同じ WS の健全な購読も含む。HTTP の reader が開いている間も両アラートを監視する。
- `ArgusInitialWorkerUnhealthy` / `ArgusPublicInitialWorkerUnhealthy` は初回検索 worker が取消猶予後も止まらず、プロセス内で異常扱いになったことを示す。`worker_stuck` のログと HTTP 検索・ライブの状態を確認する。健全な購読は維持される。新規の WS 初回検索は理由付き CLOSED になるため、原因確認後に serve を再起動して gauge が 0 に戻ることを確かめる。

公開後 1〜2 週間、5xx・p95・同期と巻き戻し要否を運用担当とオーナーで確認する。
旧検索サービスがあれば、その実サービス名、現在の利用元、復旧用イメージとデータ、
timer や再起動設定を読み取る。アクセス元がなく巻き戻し不要なら、取り込み側から順に停止する。
実際の旧サービスが停止し上流と Argus の
観測に変化がないことを確認する。ボリューム削除や設定削除は別の判断として扱う。

### 不正な上流イベント（`malformed`）

上流の relay が、Argus の厳格な復号が受け付けない形（例: `"content": null`、型の違い、
ID・署名の形式違い）のイベントを配送しても、そのイベント 1 件だけを隔離する。窓、backfill、
ライブ接続は止まらない。不正なイベントは索引・削除・不在判定のどれにも使わず、出どころの
削除の理由にもならない。

- `argus_relay_malformed_events_total{source,stage}` は隔離した件数。`stage=reconcile` は
  照合の exact-ID 取得で要求した ID が不正だった件数、`stage=live` はライブと起動の購読で捨てた
  フレーム数（永続の記録は書かない。`id` が読めたものはメモリ上のヒントに残す。下記）。系列は初回の隔離で現れ、無ければ 0 件。少数の増加は上流のデータの問題で、
  対応は不要。件数が窓ごとの要求数に近い規模で増え続けるなら、relay の版・変換・経路を疑う。
- 照合の隔離は `(ID, 取り込み元)` を理由 `malformed` で 7 日間（無効な ID・署名と同じ期限）
  拒否として記録する。期限内は再取得せず、`argus_sync_excluded{reason="malformed"}` と
  `argus_reconcile_excluded` に入る。期限が切れると再取得し、まだ不正なら再び記録する。
- ライブ・起動の復号失敗は、捨てて数えるだけ。7 日間の記録は書かず、除外にも使わない
  （正常な kind 5 の削除が exact ID では読める場合に、削除を落とさないため）。読めた `id` は
  ソースごとのメモリ上のヒント（1,024 件まで、期限 26 時間、再起動で消える）にだけ残し、毎時照合と
  最新イベントの確認が、その ID を理由に毎時再接続するのを止める。ヒントのある ID も掃引で exact ID
  取得される。正常なら取り込み、不正ならその取得が記録を書く。
  上限（1,024 件）を超えると新しい ID はヒントに入らず、その ID は通常の取りこぼしとして毎時の
  再接続を 1 回起こす。次の掃引の取得で不正と分かれば記録が書かれ、以後は除外される。
  壊れたフレームが大量に続くときは `live_stalled` の増加と `argus_relay_malformed_events_total{stage="live"}`
  を併せて見る。
- ログの `malformed_event_isolated`（`source`、`stage`、`count` のみ。本文・ID は出さない）。
  backfill は `argus backfill` の完了ログ `backfill spool published` の `malformed` と、
  `stage=backfill` の同ログで確認する。
- 隔離は exact-ID の取得で要求した ID だけ。`id` が読めない、要求していない ID、別購読のフレーム、
  不在確認での不正な応答は従来どおり `ids_protocol`（`wire_decode`）で窓を不完全にする。
  この系の `window_incomplete` が出るのは、relay が壊れた応答を返しているか、悪意がある場合なので、
  `ids_stage` と `ids_detail` を確認して relay の応答を調べる。
- `malformed` の記録は削除の判定に使わない。不在確認が来ない ID を消さず、記録済みでも原本は残る。

### ID・署名の検査に落ちた写し（`Invalid`）

判定（Minos）が ID か署名の検査で拒否した写しは `argus_ingest_events_total{result="rejected_sig"}` に数える。
`(ID, 取り込み元)` の 7 日間の記録（以後の照合がその ID を取得しない）を書くのは、**照合や履歴の取得で
ID を指定して取り寄せた写し（exact-ID の応答）が、その ID にハッシュが一致したうえで署名が不正だった
ときだけ**（`argus_sync_excluded{reason="invalid_signature"}`）。設計は `docs/invalid-rule.md`。

- ライブ・起動の購読・staging・spool で届いた写しは、ID・署名のどちらで落ちても記録を書かない。
  途中で書き換わった写しで、relay の保存している正しいイベント（kind 5 の削除を含む）を 7 日間隠さないため。
  名乗った ID はメモリ上のヒント（上の `malformed` と同じもの。1,024 件、26 時間、再起動で消える）に残し、
  毎時照合と最新イベントの確認がその ID を理由に再接続しないようにする。次の照合が ID 指定で取り寄せ、
  その応答で決まる（正しければ取り込み、署名が不正なら記録）。
- 内容がハッシュに一致しない写し（ID 不一致）は、どの経路でも、名乗った ID にも計算したハッシュにも
  記録を書かない。そのため `argus_sync_excluded{reason="invalid_id"}` は常に 0 になる。
- relay の保存している写し自体の内容が ID に一致しない場合（relay のストアの破損）は、その窓を照合する
  たびに ID 指定の要求が 1 回増え、拒否され、窓は完了する。止まらない。ヒントは拒否のたびに 26 時間に
  延び、毎日の照合（24 時間ごと）が更新するので、通常は再接続もしない（再起動の直後や、照合が 2 時間以上
  遅れたときは、最新イベントの確認が 1 回再接続することがある）。`rejected_sig` が
  照合のたびに同じ数だけ増え続けるときはこれを疑い、relay の運用者に確認する（ログには ID を出さない）。
- 旧版が書いた記録: 理由 `id` の行はこの版からは読まれず、起動直後の最初の保守（`prune_expired`）で
  消える。理由 `signature` の行はどの経路で書かれたか区別できないため、そのまま期限（最長 7 日）で消える。
  運用者の操作は不要。新しく作った schema 2 のストアには無い。

- [Docker Compose の gw_priority](https://docs.docker.com/reference/compose-file/container-spec/#gw_priority)
- [Traefik の backend 応答ヘッダー期限](https://doc.traefik.io/traefik/v3.8/reference/routing-configuration/http/load-balancing/serverstransport/)
- [Traefik v3.7 のルーター優先度](https://doc.traefik.io/traefik/v3.7/reference/routing-configuration/http/routing/rules-and-priority/)
- [Traefik v3.7 の buffering](https://doc.traefik.io/traefik/v3.7/reference/routing-configuration/http/middlewares/buffering/)
