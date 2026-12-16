# OpenSearch 検索の配備・切り替え・戻し方

検索の中身を OpenSearch に移すための手順。基本の配備・運用は [runbook.md](runbook.md) のまま。
本番への反映はオーナーの了承を得てから行う。
このページのホスト側コマンドは、runbook.md と同じく root で実行する（`state/` は uid 23101 の
所有でモード 0750 のため、一般ユーザーでは読めない）。

## 0. 構成

| 要素 | 役割 |
|---|---|
| ingest | 変更なし。OpenSearch を知らない。 |
| `argus-mirror` | 公開済みスナップショット（読み取り専用）を OpenSearch に写す。 |
| `opensearch` | 単一ノード。内部ネットワーク `search` だけに参加し、ポートは公開しない。 |
| serve | `ARGUS_SEARCH_BACKEND` が `tantivy`（既定）か `opensearch` かで検索先が変わる。 |

`opensearch` と `argus-mirror` は Compose のプロファイル `search` に入っているので、
`--profile search` を付けなければ起動しない。このページの Compose コマンドは、配備ディレクトリ
（`compose.yaml`・`argus.toml`・`.env`・`opensearch/` を置いた場所）で実行する。

一つの OpenSearch に向ける serve は一つだけにする。serve は live 用の percolator 索引 `argus-live`
を起動ごとに作り直すので、検証用の serve やテストを本番の OpenSearch に向けると、互いに作り直し続けて
live の配信が止まりがちになる（欠落はしないが、待機と再登録を繰り返す）。

検索先を切り替えるまで、利用者から見た動きは変わらない。戻すときは `.env` の 1 行を直して
serve を作り直すだけでよい（§7）。

## 1. 事前の確認

```sh
docker version --format '{{.Server.Version}}'   # 28.0 以上（isolated ネットワーク）
docker compose version                          # 2.33.1 以上
sysctl vm.max_map_count                         # 262144 以上
free -h                                         # 空きの目安は下記
df -h "$(docker info --format '{{.DockerRootDir}}')"
df -h state && du -sh state/snapshots           # Argus の状態ディスク
ip route                                        # 10.88.2.0/24 と重ならないこと
```

- メモリ: 上限は OpenSearch が 2.5 GiB（ヒープ 1 GiB）、`argus-mirror` が 2 GiB。既存の
  コンテナの使用量に足して収まることを確認する。
- 実測（本番データのコピー、約 1,000 万件、ヒープ 1 GiB、問い合わせを流した後）: OpenSearch の
  コンテナの使用は約 2.0 GiB（うち anon 1.4 GiB）。温まった状態でページキャッシュに載る索引は
  約 1.7 GiB。
- ディスク: 索引は Docker のボリュームに置く。空きが 10 GB を切ると OpenSearch の索引が
  読み取り専用になる（`opensearch/opensearch.yml`）。作り直し（§9）の間は索引が 2 つになる。
  索引 1 つは実測で 100 万件あたり約 0.5 GB（backfill の直後はその 1 割ほど大きく、背景マージの後に縮む）。
- Argus の状態ディスクにも余裕が要る。`argus-mirror` は OpenSearch に書けない間も読みかけの
  世代を開いたままにするので、ingest のマージで消えるはずのセグメントが残り、最大で索引
  1 つ分ほど余計に使う。失敗が 30 分続くと `argus-mirror` はその世代を手放し
  （`argus_mirror_held_dropped_total`）、つながり直したときに ID の突き合わせをやり直す。
- `vm.max_map_count` が足りない場合は、ホストの設定変更になるので別途了承を得る。
- サブネットが重なる場合は `.env` の `ARGUS_SEARCH_SUBNET`・`ARGUS_SEARCH_IP_RANGE`・
  `ARGUS_OPENSEARCH_IP` の 3 つをまとめて変える。

## 2. イメージの用意

必要なイメージは 2 つ。

1. `mirror` サブコマンドを含む新しい Argus イメージ（承認済みの digest）。
2. OpenSearch イメージ。ベースは digest で固定し、Sudachi プラグインと辞書は sha256 を
   照合する。ビルドには GitHub・SudachiDict の配布元・OpenSearch の配布元への接続が必要。

```sh
docker compose --profile search build opensearch
docker image inspect --format '{{.Id}}' argus-opensearch:3.5.0-sudachi
```

別の計算機でビルドする場合は `docker save` と `docker load` で運ぶ。

`.env` に追記する。

```dotenv
ARGUS_IMAGE=argus@sha256:<approved-digest>
ARGUS_OPENSEARCH_IMAGE=argus-opensearch:3.5.0-sudachi
ARGUS_SEARCH_BACKEND=tantivy
ARGUS_OPENSEARCH_HEAP=1g
ARGUS_OPENSEARCH_MEM_LIMIT=2560m
```

- **`argus.toml` には OpenSearch の設定を書かない。** 戻し先の `argus:<前の版>` は知らないキーが
  あると起動に失敗する。設定は環境変数だけで渡す。
- 変更前の `ARGUS_IMAGE` の値を控える。
- ingest は作り直さなくてよい（取り込み側の動きは変えていない）。次に ingest を作り直すと
  新しいイメージになるので、そのときは runbook.md の停止・更新手順に従う。

```sh
docker compose config -q
docker compose --profile search config -q
```

**新しい `compose.yaml` を置いた後は、サービス名を付けない `docker compose up -d` を実行しない。**
serve の定義（環境変数・`extra_hosts`・`search` ネットワーク）が変わるので serve が作り直され、
ライブ購読が切れて、発行済みのカーソルが使えなくなる（検索先は `tantivy` のまま）。
`ARGUS_IMAGE` を書き換えた後は ingest も作り直される。このページのコマンドは対象のサービス名を
指定している。serve の作り直しは §6.1 で、利用の少ない時間帯に行う。

## 3. 変更前の基準値を取る（切り替えの前日まで）

`opensearch/watch.sh` は読み取りだけのスクリプトで、1 分ごとに次の値を 1 行ずつ出す:
メモリ PSI（full avg60）、iowait、ページキャッシュ、リレーのデータがあるデバイスの読み出し
MB/s と読み出し 1 回あたりの平均時間（await）。

```sh
findmnt -no SOURCE --target <リレーのデータのディレクトリ>   # /dev/<名前> の <名前> がデバイス名
RELAY_DEVICE=<デバイス名> nohup ./opensearch/watch.sh >> watch-before.log &
```

切り替えを予定している時間帯を含めて 24 時間取り、await の中央値を基準値にする。

```sh
awk '$1 ~ /^20/ && $6 != "-" { print $6 }' watch-before.log | sort -n |
  awk '{ a[NR] = $1 } END { print a[int((NR + 1) / 2)] }'
```

デバイス単位の値には他のプロセス（OpenSearch を含む）の読み出しも混ざる。リレーだけの
読み出し量は、リレーのコンテナの cgroup から取る（2 回読んで `rbytes` の差を取る）。

```sh
pid=$(docker inspect --format '{{.State.Pid}}' <リレーのコンテナ>)
cat "/sys/fs/cgroup$(cut -d: -f3 "/proc/$pid/cgroup")/io.stat"
```

あわせて、公開側の検索 p95（Traefik の指標、`ArgusSearchP95`）も控える。

## 4. 起動と索引の作成（backfill）

backfill はディスクと CPU を使うので、利用の少ない時間帯に始め、最初は控えめな速さにする。
`.env` で次の値を指定できる（10 進の整数。無い場合と空の場合は既定値）。

| 変数 | 既定値 | 意味 | 初回の提案値 |
|---|---|---|---|
| `ARGUS_MIRROR_BULK_CONCURRENCY` | 8 | 同時に送る bulk の数（1 以上） | 2 |
| `ARGUS_MIRROR_BUILDERS` | 4 | 文書を組み立てるスレッド数（1 以上） | 2 |
| `ARGUS_MIRROR_BULK_BYTES` | 6291456 | bulk 1 回の大きさ（65536 以上） | 指定しない |
| `ARGUS_MIRROR_MAX_DOCS_PER_SEC` | 0（無制限） | 毎秒の文書数の上限 | 2000 |

かかる時間の目安は「文書数（§5 の Argus 側の件数）÷ 毎秒の件数」。実測では、約 1,000 万件の
backfill が既定値のままで 1 時間弱（毎秒約 3,000 件。計測用ホスト、OpenSearch は 4 CPU・
ヒープ 1 GiB、上限 2.5 GiB。拒否された文書、breaker の作動、old GC はいずれも 0）。初回の提案値（毎秒 2,000 件まで）では
80 分以上かかる。提案値は控えめな値なので、§8 の基準に余裕があれば少しずつ上げる。この指定は
backfill、作り直し（§9）、突き合わせ後の修復の書き込みに効く。

§8 の watch.sh を先に動かしてから始める。

```sh
docker compose --profile search up -d opensearch
docker compose --profile search ps opensearch        # healthy になるまで待つ
docker compose --profile search up -d argus-mirror
docker compose --profile search logs -f argus-mirror
```

`argus-mirror` は索引が無ければ自分で作り、現行のスナップショット全体を流し込む。
操作は要らない。進み具合は `indexing`（`done`/`total`）、終わりは `backfill complete` または
`mirror: alias swapped to <索引名>` のログで分かる。

### 止め方と再開

§8 の基準を超えたら止める（検索先はまだ `tantivy` なので利用者への影響はない）。

```sh
docker compose --profile search stop argus-mirror              # 書き込みを止める
docker compose --profile search stop argus-mirror opensearch   # 負荷が残るなら OpenSearch も
```

再開は起動し直すだけでよい（`--backfill` などの指定は不要）。
再開すると `mirror: resuming fill of <索引名> from seq <番号>` が出る。
流し込みの進み具合は 50,000 件ごとに記録するので、再開すると最大 50,000 件を送り直す（最初の
50,000 件より前に止めた場合は `from seq 0` で最初から）。
§7.3 でイメージを戻した後に再開する場合は、先に `.env` の `ARGUS_IMAGE` を新しいイメージに戻す
（§7.3）。

```sh
docker compose --profile search up -d opensearch argus-mirror
```

止めていた間に公開が進み、mirror が最後に写した世代がもう残っていない場合は、`catching up` の後に
ID の突き合わせ（`ids reconciled`）が走る。100 万件あたり 30 秒ほど（実測）。
OpenSearch に書けない状態が 30 分続いて mirror が世代を手放した後（§1）の突き合わせでは、先に
`mirror: reconcile after outage` が出る。

速さを変えるときは `.env` を直して `up -d argus-mirror`（作り直されて続きから再開する。
`restart` では `.env` の変更が反映されない）。

監視は `alloy/scrape.alloy` の `argus-mirror`（中継は `alloy/README.md`）。アラート
`alloy/opensearch-alerts.yaml` は backfill が終わってから有効にする。

## 5. 完了の確認（件数を Argus と突き合わせる）

```sh
# Argus 側: 公開中の世代の文書数（種類ごとの合計）
awk '/^argus_index_docs/ { s += $2 } END { print s }' state/ingest.prom
# OpenSearch 側
docker compose --profile search exec opensearch \
  curl -s 'http://127.0.0.1:9200/argus-events/_count'
# mirror が写し終えた世代と、Argus の現行世代
docker compose --profile search exec opensearch \
  curl -s 'http://127.0.0.1:9200/argus-mirror-state/_doc/state'
cat state/snapshots/CURRENT
# mirror の指標
docker compose --profile search exec argus-mirror bash -c \
  'exec 3<>/dev/tcp/127.0.0.1/19191; printf "GET /metrics HTTP/1.0\r\n\r\n" >&3; grep ^argus_mirror <&3'
```

合格の条件:

- `argus_mirror_lag_seconds` が 5 以下で安定している。
- `argus_mirror_rejected_total` が 0。
- 件数の差が、取り込み中の分（直近の数世代）で説明できる。何度か測り、差が広がり続けたり
  固定で残ったりする場合は切り替えない。

## 6. 切り替え

条件: §5 に合格し、backfill の後も §8 の値が基準内。2 段階に分け、どちらも利用の少ない
時間帯に行う。

### 6.1 serve を新しいイメージで作り直す（tantivy のまま）

```sh
grep '^ARGUS_SEARCH_BACKEND=' .env    # tantivy であること
docker compose config -q && docker compose up -d --no-deps serve
docker compose ps serve
```

ライブ購読が一度切れ、発行済みのカーソルは使えなくなる。検索先は変わらない。
runbook.md の公開確認（検索と NIP-50 の REQ）を行い、半日ほど様子を見る。

### 6.2 検索先を OpenSearch にする

```sh
sed -i 's/^ARGUS_SEARCH_BACKEND=.*/ARGUS_SEARCH_BACKEND=opensearch/' .env
docker compose config -q && docker compose up -d --no-deps serve
docker compose ps serve
```

- serve の再起動なので、ライブ購読は一度切れる。切り替え前のカーソルは使えなくなる。
- serve の固定 IP は変わらないので、firewall の適用し直しは要らない。`search` ネットワークは
  ホスト側のアドレスを持たない（`isolated`）。
- 確認: runbook.md の公開確認（検索と NIP-50 の REQ）、serve の指標
  `argus_serve_search_backend_info{backend="opensearch"}`、`argus_serve_os_errors_total` が
  増えないこと。

## 7. 戻し方

### 7.1 検索先を tantivy に戻す（まずこれ）

```sh
sed -i 's/^ARGUS_SEARCH_BACKEND=.*/ARGUS_SEARCH_BACKEND=tantivy/' .env
docker compose config -q && docker compose up -d --no-deps serve
```

検索を 1 回実行して結果が返ることを確認する。tantivy の索引は ingest が作り続けているので、
追いつき待ちはない。

### 7.2 OpenSearch と mirror を止める（ホストの負荷が原因のとき）

先に 7.1 を済ませる。`opensearch-alerts.yaml` を ruler から外してから止める。

```sh
docker compose --profile search stop argus-mirror opensearch
```

`ARGUS_SEARCH_BACKEND=tantivy` の serve は OpenSearch に接続しない。ボリュームは調査のために
残す。再開は §4（backfill の途中で止めた場合は続きから、完了後なら差分を写す）。§7.3 で
イメージを戻した後は、§7.3 の末尾のとおり `ARGUS_IMAGE` を新しいイメージにしてから再開する。

### 7.3 イメージごと戻す（serve 自体に問題があるとき）

7.2 の後、`.env` の `ARGUS_IMAGE` を変更前の値（`argus:<前の版>` の digest）にする。

```sh
docker compose config -q && docker compose up -d --no-deps serve
```

ingest も新しいイメージで作り直していた場合は、runbook.md の停止手順で止めてから作り直す。
`argus.toml` はそのままでよく、追加した環境変数は古いイメージでは無視される。

`argus-mirror` も `ARGUS_IMAGE` を使うが、古いイメージには `mirror` サブコマンドがない。mirror の
再開（§4）や索引の作り直し（§9）をする前に、`.env` の `ARGUS_IMAGE` を新しいイメージの digest に
戻す。動いている serve と ingest は、作り直すまで古いイメージのまま。`ARGUS_IMAGE` を新しい値に
している間は `up -d` に serve と ingest を指定せず、§7.1 のコマンドも（§9 の手順の中のものを
含めて）実行しない。実行すると serve が新しいイメージになる（検索先はすでに `tantivy`）。

## 8. 切り替え後 24 時間の監視

```sh
RELAY_DEVICE=<デバイス名> BASELINE_AWAIT_MS=<§3 の中央値> \
  OPENSEARCH_CONTAINER=$(docker compose --profile search ps -q opensearch) \
  nohup ./opensearch/watch.sh >> watch-after.log &
tail -f watch-after.log
```

| 項目 | 見る場所 | 注意の目安 |
|---|---|---|
| メモリ PSI（some/full） | `cat /proc/pressure/memory`、watch.sh | full が出続ける |
| ページキャッシュ | watch.sh の `cached_MB`、`free -h` | 基準より大きく減る |
| リレーの読み出し MB/s と await | watch.sh、§3 の `io.stat` | 基準の 2 倍 |
| iowait | watch.sh、`vmstat 10` | 40% 超 |
| OpenSearch のヒープと GC | 下のコマンド | 85% 超が続く、old GC が増え続ける、breaker が作動 |
| OpenSearch のメモリ | `docker stats --no-stream` | 上限に張り付く |
| mirror の遅れ | `argus_mirror_lag_seconds`、`ArgusMirrorLag` | 60 秒超 |
| OpenSearch が受け付けない文書 | `argus_mirror_rejected_total`（§5 の指標） | 0 より大きい（下記） |
| 検索の p95 と失敗 | `ArgusSearchP95`、`ArgusSearchBackendErrors` | p95 300 ms 超、503 |

```sh
docker compose --profile search exec opensearch curl -s \
  'http://127.0.0.1:9200/_nodes/stats/jvm,breaker?filter_path=nodes.*.jvm.mem.heap_used_percent,nodes.*.jvm.gc.collectors.old,nodes.*.breakers.parent.tripped'
```

`argus_mirror_rejected_total` が 0 より大きい場合は、OpenSearch が受け付けない文書がある（その
文書は OpenSearch の検索に出ない）。`docker compose --profile search logs argus-mirror` で
`document skipped` の行（文書の ID と理由）を確認して報告する。指標は `argus-mirror` を起動し
直すと 0 に戻るが、文書が受け付けられたわけではない（次の ID の突き合わせで再送され、また
数えられる）。

### 戻す条件（どれか 1 つで §7 を実行）

| 条件 | しきい値 |
|---|---|
| メモリ PSI | full（avg60）が 10% 超を 10 分 |
| iowait | 40% 超を 10 分 |
| リレーの読み出し遅延 | await の 1 分値が基準の中央値の 2 倍超を 10 分（5 ms 以下は数えない） |
| OpenSearch の OOM | コンテナが OOM で落ちた、再起動した、またはログに `OutOfMemoryError` |

watch.sh は条件に当たると `TRIGGER` の行を出す（ログの `OutOfMemoryError` は
`docker compose --profile search logs opensearch` で確認する）。しきい値は提案値なので、
基準値を見てから調整してよい。検索の 503 が 5 分以上続く場合も、まず 7.1 を実行する。

## 9. 索引の作り直し

§7.3 でイメージを戻している場合は、先に `.env` の `ARGUS_IMAGE` を新しいイメージに戻す（§7.3）。

### 9.1 自動で作り直す場合

次の場合、`argus-mirror` は操作なしで次の版の索引（`argus-events-vN`）を作り直す。

- Argus のストアが入れ替わった（store_id の変化）
- メタデータの書き出しからの復元などで、ストアが過去に戻った
- 新しいリリースで mapping の版が変わった

バックアップから Argus の状態を復元した場合は、自動の検知に頼らず §9.2 の `argus mirror --backfill` で強制的に作り直す。

作り直しと追いつきが終わるまで別名 `argus-events` は古い索引を指し、終わってから付け替えて
古い索引を消す。開始は `mirror: rebuild <理由> into <索引名>`、完了は
`mirror: alias swapped to <索引名>` のログ。途中で止めても、起動し直せば続きから再開する。

その間の影響（検索先が `opensearch` の場合）:

- 検索は古い索引の内容で答えるので、新しい投稿が出ない。ストアが入れ替わった場合は、結果が
  大きく欠けることがある。
- ライブ購読の REQ は、古い索引の遅れが `mirror_lag_limit_seq`（既定 10000）以内の間は受け付け、
  超えると `error: search index behind` で拒否する。ストアが入れ替わった場合は直ちに拒否する。
  `ArgusMirrorLag` が鳴る。
- ディスクには新旧 2 つの索引が載る。

対処:

1. `mirror: rebuild` のログが出て `alias swapped` がまだなら、§7.1 で `tantivy` に戻す。
2. 完了を待ち、§5 を確認して §6.2 で切り替え直す。

復元や mapping の版が変わるリリースは事前に分かるので、作業の前に §7.1 で `tantivy` に
戻しておく。作り直しの書き込みにも §4 の速さの指定が効く。

### 9.2 手で作り直す場合

件数が合わないときに使う。作り直しの間は古い索引が更新されないので、先に §7.1 で
`tantivy` に戻す。

```sh
docker compose --profile search stop argus-mirror
docker compose --profile search run --rm --no-deps argus-mirror mirror --backfill
# "mirror: alias swapped to" が出たら Ctrl-C
docker compose --profile search up -d argus-mirror
```

途中で止めた場合は `up -d argus-mirror` で続きから再開する。`--backfill` は一度きりの操作に
使い、`compose.yaml` の `command` には書かない（作り直しが終わった後の起動で、また最初から
作り直す）。§5 を確認してから §6.2 で切り替え直す。

索引を完全に消してやり直す場合は、`argus-mirror` と `opensearch` のコンテナと OpenSearch の
データのボリュームを消してから、§4 を実行する。`<project>` は Compose のプロジェクト名で、
実際の名前は `docker volume ls --filter name=opensearch-data` で確認する。

```sh
docker compose --profile search rm -sf argus-mirror opensearch
docker volume rm <project>_opensearch-data
```

## 10. ヒープの変更

| ヒープ（`ARGUS_OPENSEARCH_HEAP`） | 上限（`ARGUS_OPENSEARCH_MEM_LIMIT`） |
|---|---|
| `1g` | `2560m` |
| `2g` | `3584m` |
| `4g` | `5632m` |

上限はヒープ + 1.5 GiB。

1. §7.1 で `tantivy` に戻す。
2. `.env` の 2 つの値を表の組で書き換える。
3. `docker compose --profile search up -d --no-deps opensearch`（作り直される）。
4. healthy を待ち、`_nodes/stats/jvm` の `heap_max_in_bytes` と、mirror の遅れが 0 に戻ることを
   確認する。
5. §6.2 で切り替え直し、§8 を見直す。
