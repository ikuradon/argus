# Argus S3R 配備成果物

起点は当時の main。
公開判定は保留。運用担当による本番ホストの確認、D8 計測、公開ビルドの WS 要件が残る。
初版から 2 回目までは履歴として残す。現行の構成と再検証は
[3 回目の修正](#3-回目の修正)を参照。

## 成果物

- [Compose](../../deploy/compose.yaml) は非公開が既定。ingest 2 CPU / 4 GiB、serve 4 CPU /
  8 GiB、夜間の backfill 1 CPU / 1 GiB。rootfs は読み取り専用。serve は別
  UID/GID で snapshots のみ読み取り専用、ingest と backfill は spool の
  `0600` に合わせて UID/GID を共有する。
- 初版の `compose.public.yaml` は WS と backend サービスを登録した。
  [HTTP の Traefik 設定](../../deploy/traefik-http.public.yaml) は共有 in-flight と API
  専用本文制限を設定する。
  [静的設定例](../../deploy/traefik-static.example.yaml) と
  [backend transport](../../deploy/traefik-dynamic.yaml) も同梱。
- [Argus 設定例](../../deploy/argus.toml) は yabu.me の relay を `req_limit=500`、
  REQ 枠 2 回/秒で使用する。当時の firewall（`deploy/serve-firewall.sh`、のちに削除。今の構成は
  [運用ガイド](../operations.md)）は固定 IP の backend ACL と NIP-05 の egress 制限を追加した。
- [runbook](runbook.md) は非公開計測・夜間 backfill・緊急閉鎖・復旧・旧資産の
  停止まで。[Alloy 案](../../deploy/alloy/README.md) に scrape と Mimir の
  [アラート規則](../../deploy/alloy/alerts.yaml) を用意した。

## ゲート条件との対応

| 条件 | 成果物と残る確認 |
| --- | --- |
| S3 重要 4、D4。除外は reader 採用で発効 | runbook §4–5。serve の停止で既存 WS を切ってから両ルーターを閉じる。CURRENT、HTTP の世代と除外結果を照合してから再開する。ローカルで拒否リストを確認。 |
| S3 重要 5。XFF、backend ACL、DNS と egress | Compose の backend 固定 IP、TOML の /32、Traefik の `forwardedHeaders.insecure=false`、firewall と runbook §2。rootless Docker で公開経路を確認。firewall は別の隔離ルーターで実パケットを確認。本番ホストで同一 bridge の転送を含む総合確認が残る。 |
| WS と HTTP の分離、入口の上限、イベントの封筒 | HTTP 親ルーターの 16、API 本文 16 KiB、edge read 10 秒、backend 応答ヘッダー 15 秒。WS は別ルーター。当時の版 での絶対寿命・HTTP 予約、最大正規 EVENT の対照と実クライアントの確認は残る。 |
| C11、D8、メモリ | Compose でコンテナ上限を設定。runbook §1・3 に夜間窓、COUNT、REQ レート、PSI と RSS/cgroup の対象を記載。LMDB の対照結果は [S2b](s2b-report.md#c11-の-lmdb-比較)。全件と混合負荷でのメモリ・性能は非公開の本番ホスト計測で確定する。 |
| C12、アクセスログ | Argus と Traefik の metrics は内部のみ。Traefik の Argus ルーターで access log と tracing を無効にし、汎用ログの項目も制限する。ローカルの canary と promtool を実施。Alloy 経由で Mimir/Loki に届く実データは監視担当の確認が残る。 |
| C13、retention | serve は separate PID/IPC、UID/GID、snapshots:ro。共有 UDS を置かず毎秒の CURRENT 確認を使う。retention 600 秒。一式を複製した別コンテナで採用を確認。 |
| C21 | runbook §6。ローカルで redb 喪失から同系列 export の復元、残った世代を種にした作業索引の復元を確認。全 snapshots も失った場合の別系列への墓標移植と、本番規模の復旧時間は残る。 |
| D15、§10.6 | runbook §4–5・7。DNS は設定済み。毎時照合で管理者削除を反映する対象は直近 1 日。旧 indexer と meilisearch は公開 1〜2 週間後の停止案。 |

## ローカル検証

Docker 29.10.1 rootless、Compose v5.8.1、Traefik v3.6.2、
strfry fork `argus-e2e-strfry:4cd3cf6`。別プロジェクト名で起動し、
HTTPS はホストの一時ループバックポートに限定した。Argus は S3 の 当時の版 時点の
release を Debian bookworm-slim に包んだ。当時の版 と 当時の版 の
`crates/`、Cargo 設定、辞書 manifest、Dockerfile の差分は 0。
本番向けの Dockerfile の新規ビルドと証明書発行は検証範囲外。

| コマンド・対照 | 結果 |
| --- | --- |
| `docker compose config -q`（ベース、公開 overlay、night profile）、`up -d` | 終了 0。ingest/serve が healthy。inspect で UID/GID、CPU、メモリ、swap、private IPC、読み取り専用 rootfs を照合。 |
| ローカル fork への `strfry import`、`docker compose --profile night run --rm -T backfill backfill --source yabu-me --since … --until …` | 終了 0。1 年窓の異なる月に置いた署名済み 12 件を全件 spool に出し、reject 0。HTTPS 検索と WSS の REQ/EOSE で 12 件を確認。件数・データ分布・負荷は本番全件を代表しない。 |
| HTTPS 検索、parse、NIP-11、WSS、ルーターの拒否対照 | 検索/parse 200、NIP-11 200 と NIP-50 および候補上限を確認。WSS は 101 と EOSE。異なる Host と外部 `/metrics` は 404。edge の無関係なコンテナから backend は到達不可、共有 edge IP の 8080/9090 は接続拒否。 |
| Traefik の API 本文、in-flight、期限 | 16,385 bytes は 413。部分本文を送った 16 本を保持し、別の API 子ルーターへの次の要求が 429。部分ヘッダーと部分本文はともに約 10.0 秒で打ち切り。応答ヘッダー 15 秒は静的な設定確認。 |
| XFF の対照 | 同じ発信元から XFF を毎回変えた 32 WSS を保持し、次の 2 本は XFF の有無とも 429。HTTP でも異なる XFF の連続送信が同一レート枠に達し、XFF なしも 429。別の実クライアントの対照は S3 の既存試験と、運用担当の現地確認に残す。 |
| 閉鎖と拒否リスト | 保持中の WSS が `stop -t 0` で終了。閉鎖時は HTTPS 404。denylist 更新後に batch 5 → 6、非公開の検索が 0 件と batch 6 を返し、再開後も 0 件。最終の親子ルーター構成で HTTP 設定を外す閉鎖も再確認。 |
| NIP-05 と firewall | 専用のローカル DNS に A/AAAA の問い合わせが届き、返した RFC1918 の 443 に接続せず検索は 422 `nip05_unresolved`。serve の IPv6 無効を確認。別のネット接続なしのコンテナ内で veth とルーターを構成し、試験用の公開アドレスへの TCP/443 と管理 resolver の TCP/UDP 53 を許可、TCP/80、内部 IP、組織内除外 CIDR、ホスト、別 DNS を拒否。適用を 2 回行って同じルールになり、既存の試験規則が残ることも確認。隔離ホストでは `br_netfilter` のカーネル項目が存在せず、その前提確認だけを模擬した。同一 bridge 内を含む本番 ACL と公開 CA の NIP-05 成功は未実施。 |
| C12 と監視設定 | 検索語、本文、hex 公開鍵、npub、URL パスと query の canary を Argus/Traefik のログと metrics で走査。serve/ingest/Traefik の `promtool check metrics`、`promtool check rules`（9 規則）、仮の送出先を使った `alloy validate` が終了 0。親 HTTP と子 search の固定 router ラベルを確認。 |
| C21 の局所対照 | ローカル redb を退避して `argus_ingest_safe_mode 1`。同系列 export を `ingest --once --restore-meta` で復元し 0。コピーした snapshots だけを別の read-only serve に渡すと reader available 1。残存 snapshots を別ファイルとしてコピーした作業索引も `ingest --once` が終了 0。 |

最初の in-flight 案は Docker ラベルで 3 ルーターに同じ middleware を付けていた。
Traefik v3.6 の router ごとのインスタンスでは、API 間で共有の上限にならなかった。
HTTP の親子ルーターに変更し、上表の共有 16 件を確認した。
検証用のコンテナ、ネットワーク、イメージ、一時ディレクトリは削除した。
本番接続、push、`crates/` と計画の変更は行っていない。

## 運用担当の適用前の読み取り確認

1. 本番ホストの `docker version`、`docker compose version`、Traefik のバージョン、
   provider、実 entryPoint、Host の他ルーターと前段 LB、証明書の方式。
   DNS は D15 の実装状況を確認する。
2. `docker network inspect` で yabu-me の実ネットワーク名、edge の固定 IPAM、
   予約 IP、重複しない backend CIDR と bridge 名。strfry の req limit 500、COUNT と
   NEG 上限、名前解決とポートを確認する。
3. firewall backend、`iptables -S DOCKER-USER`、ホストの INPUT/OUTPUT 順序、
   `br_netfilter`、経路、DNAT/NAT64、管理 resolver と内部の public CIDR。
   ホスト起動時の ACL 復元、既存サービスへの影響、固定 IP の予約方法を確認する。
4. cgroup、実メモリ・既知の swap 枯渇、CPU PSI、ディスク、別バックアップのマウントと権限。
   保存データ、展開、再構築並行時の空き容量を見積もる。上限値は D8 の実測で判断する。
5. Alloy の既存 receiver と権限、Traefik の非公開 scrape の位置、Loki の処理、
   DNS のログ保持と転送先。D4 の denylist と既存 write policy の管理者を確認する。
6. 旧 search-frontend の停止、meilisearch と indexer の実サービス名、参照元、
   停止・再開可否。D8 非公開計測の了承と、公開の了承を別々に確認する。

## コード側に残る設定・運用の制約

- 当時の版 の WS は受信アイドル 300 秒で、Ping/Pong でも更新される。絶対寿命と
  独立した WS/HTTP の全体接続枠がない。公開ビルドで接続枠の予約と絶対寿命を確認する。
- 月次照合夜間の既定 02:00–05:00 UTC は本番の昼間。現行 TOML に変更項目がない。
  startup の照合も CLI backfill の timer とは独立して走る。上流負荷と許可枠を確かめる。
- metrics は serve のループバックと ingest のファイルが現行の境界。そのため
  ホスト内の scrape 用中継が要る。最終イベント age は最初のライブ受信前に 0 のため、
  起動直後は relay の接続と毎時照合の指標を併せて見る。
  `generation_seq` は batch ではなく max seq なので、緊急の採用確認には HTTP の
  `generation` と実際の除外結果を使う。
- backfill spool は所有者のみ読める。ingest と backfill を別 UID にするには
  権限を指定できる spool、または別の受け渡しが要る。
- 作業索引と全世代を失った場合に、旧 redb または export の墓標を新系列へ
  持ち込む入口がない。上流に残っていない削除は、失われたままの再公開を避ける。

## 差し戻し 1 回目の対応

レビューの対象は 当時の版。差し戻し後の公開構成は、共有 Traefik とは別の
プロセスと IPv4 で `search.yabu.me` の TLS を終端する。既存のワイルドカード DNS を
使って旧 IP に来る要求には、共有 Traefik 側の deny で応答する案だった。
専用 IP の割り当て、明示の A レコード、残存 AAAA、証明書と旧 IP の挙動は運用担当と
オーナーの判断が必要。専用 IP が確保されるまでベース Compose で非公開とする。

| 指摘 | 変更と確認 |
| --- | --- |
| 致命的 1。閉鎖後の先行応答 | 専用 ingress を先に SIGKILL してルーターと接続を撤去する。Traefik v3.8.0 で API の要求本文 16 KiB を保ち、応答の buffering を無効化した。HTTP 親の期限は 25 秒。合成 backend の対照は 12,582,912 bytes を受信。遅い読者を置いてから ingress を停止した試行は受信済みの 2,761,352 bytes で打ち切られ、完全な応答は届かなかった。別の対照では最初の 65,536 bytes の受信後に ingress を止め、origin に残りを生成させても追加受信は 0 bytes。両 backend は稼働を続け、既存 WSS は切断、新規 TLS は失敗した。 |
| 重要 1。CORS | HTTP 親と root 子が `OPTIONS /` を許可し、WS Upgrade は WS 専用ルーターへ通す。HTTPS の preflight は 204 と Allow-Origin、Allow-Methods、Allow-Headers の 3 項目。NIP-11 200、NIP-50 の広告、WSS 101 と EOSE を確認。 |
| 重要 2。競合ルーター | 専用側は WS 10020、HTTP 10010、対象 Host の deny 10000。優先度未指定の ``HostRegexp(`.+`)`` を加えても検索・OPTIONS・WSS が Argus に届き、対象 Host の未許可経路は 418、他 Host は wildcard の試験応答 302。別プロセスで共有側を模し、Argus 停止中も対象 Host は 418、他 Host は 302。runbook §4 に HTTP と TCP のルーター、entryPoint、TLS を読み取る手順を記載。 |
| 重要 3。ACL の入れ替え | 3 本の専用チェーンと所有印つき jump を一括更新。許可は既存の firewall に戻す。隔離コンテナの iptables で同じ内容の再適用、両 IP の変更後の旧 IP 消失、IP 設定なしの撤去を確認。撤去後の `iptables-save` は既存の DROP を含め元と一致。カーネルの bridge 前提だけを模擬し、本番ホストの bridge 上での転送は未確認。 |
| 重要 4。夜間の全履歴照合 | kind 5 の初回・復旧 bootstrap は承認済み夜間に開始し、時間内に完了しなければ停止する。daemon による昼間の自動起動を防いだ。月次窓 `monthly_night_utc` は release の設定に未公開で、既定は 02:00–05:00 UTC。夜間枠を指定して終端で停止できるビルド、または既定の昼間枠に対するオーナーの明示承認が必要。毎時・日次照合は稼働を続ける。 |
| 重要 5。バックアップのマウント | 媒体上の `exports/` を bind し `create_host_path: false`。ホストの `mountpoint` と媒体の marker を検査し、ingest 起動時も marker を検査する。ローカルで bind 元なしは Docker の起動エラー、空ディレクトリだけでは ingest の marker エラー、復元後は通常起動と `ingest --once` が成功。実機 daemon の再起動は未実施。 |
| 重要 6。公開ルーター消失の検知 | 外部 Alloy の NIP-11 と POST 検索に TLS・200・MIME・本文を確認する probe と、失敗・系列欠落の 2 規則を追加。ローカルで信頼した試験証明書を使い probe 2 種が稼働時 1、入口停止時 0。規則の評価試験で失敗・欠落時に発報、正常時に静穏を確認。 |
| 軽微 1・2 | 共有 Traefik の設定・bind・証明書・ログ等の保存と差し戻し、旧経路の除外確認を runbook §4 に記載。§5 に 23101 所有の 0700 承認ディレクトリ、0600 の一時ファイルと atomic rename の例を追加。 |

ローカルは Docker 29.10.1 rootless、Compose v5.8.1、Traefik v3.8.0 と strfry fork
`4cd3cf6`。Argus は初版と同じ release。base、night、公開 overlay の
`docker compose config -q`、実 compose の起動、`promtool check metrics` の
serve / ingest / ingress、`promtool check rules` の 9 + 2 規則、
`promtool test rules` と `alloy validate` は終了 0。
HTTP の本文 16,385 bytes は 413、16 件保持中に別の API へ送った要求は 429。
未完のヘッダーと本文はそれぞれ約 10 秒で打ち切った。同一元から XFF を変えた HTTP は
同じレート枠を消費し、偽装ヘッダーなしの対照も 429。ログと metrics の検索語の canary
は 0 件。ログでは本文と検証用の公開鍵の canary も 0 件。
共有網から backend 8080 と metrics 9090 へ直接到達できなかった。
遅延させた先行応答は 0.06 秒で先頭を届け、25.07 秒で中断した。
WS は HTTP の 25 秒を越えて REQ/EOSE が通った。WS の絶対寿命と HTTP の接続予約は
公開ビルドで別途確認する。
1 年窓に置いた署名済み 12 件の backfill は終了 0。実 Argus で batch 3 の検索に
12 件あることを確認し、専用 ingress の停止後に denylist を入れ替えた。
非公開検索が batch 4 で 0 件になった後に ingress を再開し、公開検索も同じ世代で 0 件を返した。
更に redb を退避して安全モード 1 を確認し、同系列の媒体 export を
`ingest --once --restore-meta` で戻すと安全モードは 0 になった。

運用担当は変更前に、専用 IP のためのアドレス・443 bind・NAT と旧宛先の復帰値、
証明書の更新方法、競合ルーター、承認済みの全履歴照合枠、媒体マウントを確認する。
本番のアドレスや DNS の操作、本番ホストへの接続、中央の監視基盤への送信は行っていない。
検証用コンテナ、ネットワーク、イメージ、一時ディレクトリは削除済み。

## 差し戻し 2 回目の対応（リードの判断）

共有 Traefik v3 と既存の `<edge-network>` を使用する。
別プロセスと別 IPv4 の Compose 案を撤去し、DNS の新規レコード追加を配備手順から外した。
公開ルーターと常設の 418 ルーターは共有の file provider に置く。
前者の撤去で新規の HTTP と WSS を拒否し、直後に serve を停止して受付済みの処理と
WS を切る。共有 Traefik のプロセスは稼働を続ける。

HTTP 親に 25 秒の送信を含む期限を掛け、API 子の入力 16 KiB の制限を維持したまま
応答 buffering を無効にした。HTTP root と WS には buffering を付けない。
WS Upgrade の応答ヘッダーは backend transport の 15 秒、フレーム送出は Argus の
5 秒の期限を使う。公開ビルドでの WS 最大寿命と HTTP の予約は別途確認する。

Traefik v3.8.0 の共有構成で確認。v3.6.2 は dynamic file の
`disableResponseBuffer` と `respondingTimeouts` をそれぞれ未知の項目として拒否した。
ルーター単位の期限は v3.8.0 で追加された。運用担当は本番ホストの実バージョン、image digest、
公開 entryPoint と file provider、既存 middleware・証明書、HTTP/TCP ルーターの優先度を
読み取って確認する。非対応の版なら配備は非公開のままとし、共有側の更新を調整する。
[Traefik の v3 移行情報](https://doc.traefik.io/traefik/v3.8/migrate/v3/)

`deploy/argus.toml` に `monthly_night_utc = [17, 20]`（翌日 02:00–05:00 JST）を
コードの公開待ちとしてコメントで記載した。現行 release でコメントを外すと設定として
拒否されることを確認した。対応版で窓の読み込みと終端を確認してから有効にする。
初回 kind 5 の夜間起動とバックアップのマウント検査は 1 回目の手順を維持した。

### ローカルの再検証

Docker 29.10.1 rootless、Compose v5.8.1、Traefik v3.8.0 と strfry fork `4cd3cf6`。
初版の Argus release と、別 Host および優先度未指定の wildcard を同じ Traefik に置いた。
公開前は対象 Host の検索が 418。公開すると HTTP 検索と NIP-11 は 200、CORS preflight
は 204 と 3 ヘッダー、WSS は 101 と EOSE。`/metrics` は 418、16,385 bytes は 413。
16 件を保持すると別の HTTP 子への追加が 429。異なる XFF での 48 件は 26 件が
200、22 件が 429 で、XFF なしも同じレート枠の 429 だった。

合成 backend は実 serve と同じ network/PID namespace に置き、検索子だけを
合成応答に切り替えた。12 MiB の対照は全量を受信。遅延を入れた応答は 0.06 秒で
先頭を読み出せ、25.07 秒で 65,536 bytes までで終了した。WS は 25 秒経過後も EOSE を返した。
公開ファイルを移した後、serve が稼働中に新規の検索・NIP-11・OPTIONS・WSS が 418。
既存 WSS はこの時点では EOSE を返し、`docker compose stop -t 0 serve` で終了した。
本文を途中で止めた応答は追加受信 0 bytes。送出を間引いた 12 MiB の応答は
2,621,440 bytes で中断した。同じ Traefik PID で別 Host の連続 15 件がすべて 200。

送出を間引かない比較では、クライアント側の読み出しを止めても閉鎖後に全 12 MiB を
読み出せた試行があった。追試では backend が停止操作の約 0.5 秒前に書き終えており、
クライアントは停止後に 10,379,848 bytes を読み出した。停止で切れるのは backend に
残った出力であり、共有 Traefik や通信経路にすでに渡ったデータは回収できない。
共有 Traefik での緊急手順をこの区別に合わせた。

1 年窓の backfill は署名済みイベント 12 件を publish し、拒否は 0 件。
実 Argus の batch 3 の検索が 12 件を返すことを確認し、入口閉鎖と serve 停止の後に
denylist を更新した。公開ファイルを外したまま serve を再起動し、batch 4 の採用と
0 件を確認してから再開。公開検索でも同じ世代で 0 件だった。外部経路の NIP-11 と
検索 probe は両方とも 1 → 0 → 1。共有網から backend と metrics への直接接続は
失敗し、ログと metrics に本文・検索語・検証用の公開鍵の canary はなかった。

ベースと night の `docker compose config -q`、3 系統の `promtool check metrics`、
通常 9 件と公開 2 件の `promtool check rules`、`bash -n`、`git diff --check` は終了 0。
バックアップは bind 元なしと marker なしの両方で起動を拒否。ACL の所有印つきチェーン、
承認ディレクトリ、共有設定の差し戻し手順を維持した。
検証用コンテナ、ネットワーク、イメージ、一時ディレクトリを撤去した。
本番ホストへの接続、本番の Traefik・DNS の変更、push は行っていない。

## 3 回目の修正

2 回目のレビューと運用担当の承認に沿い、共有の Traefik v3（3.7 系）で読める
公開ファイルにした。v3.8 で追加されたルーター単位の `respondingTimeouts` と、
応答の無効化に v3.8 専用のキーを使っていた buffering middleware を取り外した。
HTTP 親の同時 16 は維持した。API の 16 KiB、ヘッダー・本文・送信の各 5 秒、
HTTP 接続全体の 20 秒は serve が担う。これらの期限は Traefik と serve の間に適用される。
共有 entryPoint の期限を変える手順を外した。共有 Compose は変更対象に含めていない。
[Traefik の v3 移行情報](https://doc.traefik.io/traefik/v3.8/migrate/v3/)

バージョンや digest が変わる場合の事前検査を runbook §4 に記載した。候補イメージの
版を出力し、別 Host を同居させて公開ファイルの冷起動と hot reload を確認する。
検証済み digest の固定は推奨事項で、固定・更新・差し戻しの実施はオーナーが判断する。

| ローカルの対照 | v3.7.1 | v3.8.0 |
| --- | --- | --- |
| 公開ファイルを置いて共有 Traefik を冷起動 | 公開の検索と別 Host は 200 | 同左 |
| hot reload で公開ファイルを撤去、再配置 | 対象 Host は 418 → 200、別 Host は連続 200 | 同左 |
| origin が先頭 65,536 bytes だけ送って待機 | 0.070 秒で先頭を受信。撤去・418・serve 停止後の追加受信 0 bytes | 0.050 秒で先頭を受信。追加 0 bytes |
| 既存 WS と別 Host | 撤去後も既存 WS の EOSE を受信し、serve 停止で切断。別 Host 78 件連続 200、Traefik の PID は同一 | 同様に WSS を切断。別 Host 70 件連続 200、PID は同一 |
| 送信済みデータ | 停止前にクライアントに受信済みの全 12,582,912 bytes は停止後も読み出せた | 同左 |

Docker 29.10.1 rootless、Compose v5.8.1、既存の Argus release とローカルの strfry fork
で検証した。公開・拒否・transport のファイルは配備例を使用。試験用の TLS 証明書と、
優先度未指定の wildcard、および別 Host を同じ file provider に追加した。
合成の大応答だけは検索子を試験用 origin に切り替えた。この origin は serve と
同じ PID / network namespace に置き、serve 停止時に一緒に終了した。
両版とも、公開中は NIP-11 が 200、CORS preflight は 204、`/metrics` は 418。
Traefik のログに設定の読込エラーはなかった。版を確認したイメージは
v3.7.1 `sha256:6b9cbca6fac42ab0075f5437d8dc1685cfd188626d8d515839ea94f8b6271c42`、
v3.8.0 `sha256:00c9734983e74ae35a1fc18eaee9e9da13f3dde95c4e45b3b8c3b60e0dbd2d17`。

origin への直接対照で、不完全なヘッダーは約 5 秒で切断され、不完全な本文は約 5 秒で
408 を返した。Traefik 越しの 16 KiB の正当な本文は両版 200。
16,385 bytes の過大な本文は固定長・chunked とも 413 を観測した。
固定長の試行では v3.8.0 の Traefik が 502 を返す場合もあった。

runbook では、ファイル撤去の反映による新規要求の即時停止と、serve 停止による
既存 WS の切断・origin 未送出の打ち切りを定めた。先に送ったデータは取り消せない。
レビューの再現では、読み取りを止めていたクライアントが閉鎖後に送信済みの 12 MiB を
全量読み出した。今回の比較ではクライアント側に受信済みの同じ量を保持してから閉鎖した。

Compose base / night の `config -q` と `git diff --check` は終了 0。
試験用コンテナ・ネットワーク・一時ディレクトリ、試験ビルドと取得した v3.7.1 のタグを
削除した。本番ホストへの接続、本番の設定変更、push は行っていない。

## QA の F1〜F8 の対応

QA 報告の指摘を、main 当時の版 を取り込んだ作業ツリーで修正した。

| QA | 対応 |
| --- | --- |
| F1 | [runbook §1](runbook.md#1-初回の準備と非公開の計測配備) は serve のみ起動し、初回 ingest と媒体ガードを [§3](runbook.md#3-全件テキスト-backfill) の承認済み夜間へ移した。 |
| F2 | §1 に `.env` と Compose の実効値を照合して `resolver.conf` を作るコマンドを追加。Compose の bind mount の前提も注記した。 |
| F3 | [§4](runbook.md#4-公開と巻き戻し) に、承認済みファイルを監視範囲外で複製し、同一マウントを確かめて atomic rename するコマンドを追加。 |
| F4 | §1 に rootful Docker の root 実行を明記。rootless では `nsenter --user --preserve-credentials` を使う。 |
| F5 | [§6](runbook.md#6-安全モードバックアップ再構築) に CURRENT から作業索引を独立コピーする手順、UID/GID 23101 と 0755、ハードリンク禁止を記載。 |
| F6 | [消去の承認](runbook.md#消去の上限の承認) では pending JSON の `.run` を使い、承認した JSON をそのまま配置する。 |
| F7 | §6 に export の version・store ID・batch・末尾行数の照合と、初期 export の墓標に関する復元後の確認を記載。 |
| F8 | `traefik-static.example.yaml` の `websecure.address` に参照値 `:443` を置き、共有側の実アドレスと entryPoint 名を確認するよう記載。 |

§4 に QA の撤去から 418 までの実測（約 0.6 秒）と既存 WS が serve の停止まで残る点、
§5 に ingest 起動時の `initial` 照合の対象が過去 30 日である点を追記した。
非公開計測束の README は初回 ingest が既に夜間専用で、serve は隔離され、resolver と
Traefik の切り替えや復元は手順に含まれない。同じ誤りは無く、README の原本との一致と
束の `sha256sum -c SHA256SUMS` を確認した。

ローカルの Docker rootless / Compose v5.8.1、Traefik v3.7.1、strfry fork `4cd3cf6`、
当時の版 からビルドした Argus release で、runbook のコマンドを次の順に実行した。

| 確認 | 実測 |
| --- | --- |
| F1 | 初回は serve だけが起動し、ingest コンテナは 0、reader availability は 0、外部は 418。ローカルで §3 に進むと、別媒体の marker を読んで ingest が起動し、kind 5 bootstrap を完了。backfill は合成 3 件、拒否 0。 |
| F2 | ファイル欠落、shell の resolver 値と `.env` の不一致は各終了 1。正しい手順で作成・起動は終了 0。Compose の `HostConfig.Dns` とコンテナ内の `/etc/resolv.conf` が指定値に一致。 |
| F3 | 別マウントへの配置は終了 1。同一マウントで配置は終了 0、NIP-11 と検索は 200、CORS OPTIONS は 204、WSS は 101 と EOSE、metrics は 418。撤去後に約 1.8 秒で 418、再配置で 200。別 Host は各段階で 200、Traefik の PID は同じで読み込みエラーは 0。 |

夜間の待ち時間はローカル試験用に省略した。ホスト root の代わりに rootless 用の
`nsenter` とコンテナ内の root を使い、バックアップには `/dev/shm` 内の検証専用領域を使った。
索引を試験コピーで作り直し、所有権とモード、`meta.json` の一致と inode の分離を確認した。
承認用の `.run` は合成 JSON から抽出した。実際に生成した export は batch 0、rows 0、
作業索引は batch 2 で、書式と store ID が一致した。承認適用と redb 復元の再実施は QA の範囲。
Compose の night プロファイルの設定検査と `git diff --check` は終了 0。
検証用のコンテナ、ネットワーク、イメージタグ、一時領域を撤去した。本番の作業は行っていない。
