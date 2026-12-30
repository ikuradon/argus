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
 │       events.redb（イベントの正本）       │      │ OpenSearch で検索・percolate     │
 │   mirror（events.redb の確定を写す）──────┼──┐   │ （ヒットは _source.event）       │
 │   日次の書き出し・events.redb の写し      │  │   └──────────────┬──────────────────┘
 └──────────────────────────────────────────┘  │                  │
        ▲ spool（JSONL）                       ▼                  ▼
   backfill（一回限り）                       OpenSearch（argus-events・argus-live
                                                         ・argus-mirror-state）
```

| サービス（Compose） | コマンド | 役割 |
| --- | --- | --- |
| `ingest` | `argus ingest` | 取り込み元との同期、判定、書き込み、OpenSearch への写し（mirror）、日次の書き出しと events.redb の写し、週次の検査 |
| `serve` | `argus serve` | HTTP・WebSocket の窓口。検索、COUNT、live 配信、WebUI、入口、NIP-05 の解決 |
| `opensearch` | OpenSearch 3.10.1 + Sudachi・ICU・k-NN | 検索の索引と live の percolator。内部ネットワークだけ |
| `scorer` | `argus scorer` | 採点係。OpenSearch から未採点の投稿を選び、Laya で spam・NSFW を付けて score spool に書く（events.redb は開かず、OpenSearch にも書かない。[運用 §5.8](operations.md#58-採点係scorer)） |
| `backfill` | `argus backfill` | 一回限りの取り寄せ（期間を指定して取り込み元から、または JSONL から spool へ） |

ほかのサブコマンド: `argus meta-check`（停止したストアの検査）、`argus meta-migrate`（メタデータの
schema の移行）、`argus mirror --rebuild|--reconcile|--drop-previous`（mirror への作り直し・ID の突き合わせ・残した古い索引の削除の要求）、`argus mirror --rollback`（ingest を止めて、別名を作り直しの前の索引へ戻す。付け替えの前なら作り直しをやめる）。`serve` と `ingest` には別名 `pythia`・`panoptes` がある。

## 2. ingest: 取り込みと同期

ingest は一つのプロセスで、データディレクトリ（`data_dir`、コンテナでは `/var/lib/argus`）を
ロック（`.ingest.lock`）して一人で書く。

### 2.1 三つの段

- **Artemis（収集）**: `[[sources]]` の取り込み元ごとに WebSocket で購読し、取り込み対象の kind
  （0、1、3、20、42、1111、30000、30023、31890、39089 のうち設定したもの。3 はフォローの一覧で `following:` にだけ、30000 と 39089 は人のリストで `in:` にだけ、31890 はフィードの定義で主に
  `feed:` に使う）と kind 5（削除依頼）を受ける。受信は
  `absolute_input_bytes` で制限する。要求の数と受けるイベントの数はソースごとのレートで抑える。
  spool（`backfill` が書く JSONL）も入力の一つ。
- **Minos（判定）**: 署名と ID（authenticity）、未来の時刻、大きさ（`[size_limits]`。kind 5 には
  適用しない）、kind、拒否リスト（denylist）の順に判定する。判定の列の版は記録に残る。
- **Panoptes（書き手）**: 判定を通ったイベントをバッチ（`batch_events` 件か `batch_millis`）で
  `meta.redb` のジャーナルに書いてから `events.redb` に反映する（一つのバッチが一つの確定）。

### 2.2 保存するもの

| 場所（`data_dir` の下） | 中身 |
| --- | --- |
| `meta.redb` | メタデータ（schema 2）: 出どころ（どのソースが持っているか）、kind 5 の墓標（対象の ID・アドレスごと）とソースごとの kind 5 の ID、消去要求に従った公開鍵と時刻（`vanished`）、拒否の記録、照合の状態、ジャーナル |
| `events.redb` | イベントの正本: 原本と属性、`seq` の順、作者・期限・出どころごとの引き、kind ごとの件数、削除の記録（`gone`）、採点係の点数（`ml`）と埋め込みの版・ベクトル（`vector`、schema 2）、反応の数（`react_*`・`reply_by`、schema 3）。mirror はここから写す |
| `journal-archive/` | 確定したジャーナルの記録の保管。events.redb の写しから戻すときに再生する |
| `spool/` | backfill が置く JSONL と消化位置 |
| `score-spool/` | 採点係が置く点数の JSONL（`[scorer] spool_dir` を設定したとき）。消化位置は events.redb の見出し |
| `ingest.prom` | ingest の指標（`/metrics` で答える） |
| `meta-check.json`・`weekly-check.json` | 停止したストアの検査の記録、週次の検査の状態 |
| `reconcile-pending/`・`reconcile-approvals/` | 消去の上限で保留した窓と、その承認 |

### 2.3 確定と events.redb

Panoptes はバッチをまず `meta.redb` のジャーナルに記録し、それを `events.redb` に一つの確定として
反映し、記録を `journal-archive/` に追記してから `meta.redb` から消す。途中で止まっても、次の起動が
ジャーナルを再生して同じ確定に戻る。確定の位置は `{store_id, batch, max_seq}` で表し、`store_id` は
ストアの系列（作り直すと変わる）、`seq` は文書ごとの通し番号。mirror はこの位置を追う。serve は
events.redb を読まない。

ingest は UTC の 1 日に 1 回、events.redb の写しをバックアップ用ボリュームの `events/` に取り（新しい 2 つを
残す）、それより古い記録を保管から消す。events.redb を失ったら、写しに保管を足して戻す
（`ingest --restore-events`、[運用ガイド §6.6](operations.md#66-eventsredb-を失ったとき)）。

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
- **消去要求（NIP-62、kind 62）**: 別の短い接続で定期的に読み、`ALL_RELAYS`・Argus・取り込み元のどれかを
  名指しした要求に従う（`[vanish]`、[運用ガイド §7.5](operations.md#75-消去要求nip-62)）。公開鍵と時刻を
  `meta.redb` に記録し、それまでのイベントを消し、以後どこから届いても入れない。
- **反応の数（kind 6・7・16・9735 と返信）**: 有効なら（`[reactions]`）別の短い接続で読む。新しいものは 1 分ごと、過去は
  新しい順に 1 秒 1 ページで最後まで。イベントは保存せず、投稿 1 つと種類ごとに、反応した人の公開鍵の鍵付き
  ハッシュ（HMAC-SHA256 の先頭 8 バイト）と日付だけを `events.redb` の専用の表に置く。鍵は設定のファイルにあり、
  ストアにもバックアップにも入らない。表は書き手だけが読む。数が段（1・2・3・5・10…）を超えた投稿だけを
  mirror が写し直し、索引にあるのは段の値だけ。([運用ガイド §7.6](operations.md#76-反応の数))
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

## 3. mirror: OpenSearch への写し

mirror は ingest の中のスレッドで、events.redb を読み取りだけで読み、OpenSearch の索引を同じ内容に保つ。
書き手は mirror を待たない（OpenSearch が止まっても取り込みは続く）。mirror が落ちると ingest が
30 秒後に作り直す。`[opensearch] mirror`（既定 `auto`: URL を明示したときだけ）で切り替える。

| OpenSearch の索引 | 中身 |
| --- | --- |
| `argus-events-v<N>`（別名 `argus-events`） | イベントの文書。本文は二つの解析にかける: 照合用の `gram`（NFKC_Casefold、カタカナをひらがなに、記号で区切り、ICU の語分割と CJK の 2 文字組）と、スコア用の Sudachi（モード A）。`_source` には解析しない欄だけを持つ: 原本（署名済みのイベント）、`seq`・`origin_seq`、出どころ（ソースの名前）、判定の注記と版。非同期の判定の点数の欄 `spam`・`nsfw`（0〜100、無ければ未判定）と `ml`（点数を付けたモデルの版）もある（score spool の点数を ingest が events.redb に書き、mirror が写す。無ければ未採点） |
| `argus-mirror-state` | 文書 `state`: mirror がどの `store_id` のどの位置（`max_seq`）まで写したか、と更新時刻。文書 `source`: ingest が確定した最新の位置（`source_max_seq`。確定のたびに秒 1 回まで書く）。二つの差が写しの遅れになる |
| `argus-live` | serve が live の照合に使う percolator（serve が起動ごとに作る） |

- **流し込み**: 索引が無ければ作り、events.redb の全体を流し込む。途中で止めても続きから。
- **追従**: 確定の差分（`seq` の順の追加と `gone` の削除）を写す。OpenSearch に書けない間は待ち、
  つながったら続ける。止まっていた間に削除の記録（`gone_retention_days` を過ぎたもの）が掃除されて
  いれば、ID の突き合わせをやり直す。
- **作り直し**: ストアが入れ替わった（`store_id` の変化）、過去に戻った、mapping の版が変わった
  ときは、次の版の索引を作り、追いついてから別名を付け替える。同じストアの続きを書ける間は、検索中の
  古い索引にも確定を写し続ける（検索も新しい投稿も止まらない）。どちらの索引も自分の順序で `seq` を
  外部の版として書くので、消した文書は戻らない。古い索引は付け替えの位置とともに 1 つだけ残し、
  `argus mirror --rollback` で戻せる（残した索引へも削除だけは写す。文書 `previous`。作りかけの位置は文書 `fill`）。

## 4. serve: 検索と配信

serve は状態を持たない。OpenSearch だけを読む: events の alias（mapping 4 以上）と mirror の状態
（`argus-mirror-state` の `state` と `source`）。mapping が 4 より古い索引では検索を 503 `search_unavailable`
で断り、ログに `phase="search_index_too_old"` を出す。mapping 7 の欄を使う演算子は、索引がまだ 6 以前なら 422
`unsupported_operator` で断る（欄の無い索引は何にも一致せず、正しい 0 件に見えるため）。
反応を数えていない間の `likes:` などと `sort:top`・`sort:hot` も同じように断る。

- **検索**: 検索文を解析し（[検索文法](query-grammar.md)）、引用しない語に同義語を加え、OpenSearch で探す。各ヒットの元のイベントは
  索引の `_source.event` にあり、serve は期限（NIP-40）、kind、wire のフィルタを確かめて返す。検索の範囲は
  mirror が写し終えた位置 P（`_doc/state` の `max_seq`）まで（`origin_seq <= P`）。削除は mirror が索引から
  消した時点で検索から消える。順序は既定が新しい順、`sort:relevance` でスコア順、`sort:top`・`sort:hot` で反応の数による順。
- **live**: 新しい順の REQ は、初回の検索の後も CLOSE まで新しい投稿を照合して配る（`live:` の指定は
  廃止）。P が進むたびに、前の位置から P までの文書を `origin_seq` の順に索引から読み、語と引用の照合は
  OpenSearch の percolator（`argus-live`）に任せ、否定・OR・属性・wire のフィルタは serve が評価する。
  時計で動く範囲（`until:-1h`）は、5 秒ごとに、その間に境目を越えた投稿をまとめて索引から読んで配る。
  索引が遅れているとき（ストアが P より先にいて、差が `mirror_lag_limit_seq` を超えるか state が古い）や
  live の枠が満ちているときは一度きりで答える。
- **COUNT**（NIP-45）: 検索の条件に一致する件数の目安を OpenSearch で数える（P まで）。
- **入口**: 検索の無い REQ・COUNT、EVENT、AUTH、NEG などを背後のリレーへ中継する（`upstream_url`）。
- **WebUI**: 組み込みの単一ページ（Svelte 5）。検索は WebSocket の REQ と COUNT だけ（rx-nostr）。
  表示は日本語と英語（文言の足し方は [webui-text.md](webui-text.md)）。
- **NIP-05**: `from:name@domain` の解決だけが外への通信（TCP 443）。宛先は公開のアドレスに限る。

一つの OpenSearch を使う serve は一つだけにする（`argus-live` を起動ごとに作り直すため）。

## 5. ネットワークと監視

Compose は 6 つのネットワークを使う（詳細は [運用ガイド §2](operations.md#2-構成)。運用者だけの
[OpenSearch Dashboards](operations.md#10-opensearch-dashboards運用者だけ) を足すとほかに 3 つ）。OpenSearch は使う側ごとの
アカウントで要求を確かめ、それぞれの仕事に要ることだけを許す（[運用ガイド §11](operations.md#11-opensearch-のアカウント)）。

| ネットワーク | 参加するもの | 用途 |
| --- | --- | --- |
| relay（外部） | ingest、backfill、取り込み元のリレー | 取り込み |
| backend（外部、internal） | 前段のリバースプロキシ、serve | 公開の HTTP と WebSocket |
| edge（外部） | serve | NIP-05 の外向き通信 |
| search（internal） | serve、OpenSearch、ingest | 検索と写し |
| metrics（internal） | ingest、serve | 指標の scrape |
| upstream（internal） | serve、入口の背後のリレー | 入口の中継 |

指標（Prometheus 形式）は metrics ネットワークの各サービスのアドレスでだけ答える。監視の設定例は
[deploy/alloy/README.md](../deploy/alloy/README.md)。

## 6. crate の一覧

| crate | 役割 |
| --- | --- |
| `argus` | 実行ファイル（サブコマンド） |
| `argus-artemis` | 取り込み元との通信（WebSocket、REQ・COUNT・NEG、レート）と spool の読み取り |
| `argus-minos` | 判定（署名、時刻、大きさ、kind、拒否リスト） |
| `argus-panoptes` | 書き手、events.redb、ジャーナルの保管と写し、復旧、書き出し、検査、移行 |
| `argus-ingest` | ingest の本体（照合、起動の kind 5 の履歴、ライブ） |
| `argus-backfill` | backfill |
| `argus-meta` | `meta.redb` の表と schema |
| `argus-rules` | 取り込みと削除の規則（墓標、出どころ、拒否の記録）、返信と言及のタグの読み方 |
| `argus-text` | 文字の正規化、キーワードの値（ハッシュタグ・URL など）、リンクの取り出し |
| `argus-query` | 検索文の解析と正規形 |
| `argus-nostr` | Nostr のイベント、フィルタ、wire、NIP-19、Negentropy |
| `argus-os` | OpenSearch の mapping、文書、問い合わせへの変換、クライアント |
| `argus-mirror` | ingest の中の mirror（events.redb から OpenSearch へ） |
| `argus-serve` | serve の本体と WebUI の組み込み |
| `argus-obs` | 設定の読み込み、ログ、指標、停止の扱い |
| `argus-proto` | プロセス間で共有する型（serve の設定など） |

`web/` は WebUI（Svelte 5 + Vite + TypeScript）。ビルドした `web/dist` を `argus-serve` が埋め込む。
