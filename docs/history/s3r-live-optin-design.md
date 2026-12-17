# S3R リアルタイム検索の opt-in と WS の復旧

対象は 当時の版 の S3R キーワード検索。計画 §10.10 の決定と寿命の再レビューを反映する。
本書は実装前の設計で、§10.10 の範囲では従来設計の記述を更新する。数値は公開候補の設定。
根拠は [計画 §10.10](plan.md#1010-リアルタイム検索は-opt-in2026-12-05オーナー決定)、
[接続の枠の設計](s3r-limits-design.md)、[S3R の設計](s3r-code-design.md)、
レビューの重要指摘 1・2 と O1 案への対応。

## 1. 初回検索の待機と worker の異常

- WS が完全な REQ メッセージを受信した単調時刻を記録する。フレームの受信期限は現行どおり独立に働く。
- 新しい版は同じ絶対時刻 `received_at + 10s` を、IP のレート、WS 接続ごとと全体の初回枠、
  解析と初回検索の worker のキュー・実行枠に渡す。途中で 10 秒を起算し直さない。
  実行枠を取れても blocking job が開始できない場合を含む。開始を記録する直前に期限と取消を確認する。
- 処理の既存 5 秒予算は解析 job が実際に開始した時刻から一度だけ起算し、解析・解決・初回の検索・初回出力の
  FIFO への引き渡しで共有する。解析後の worker の再待機は受付期限と処理期限の早い方まで。
  受付期限までに開始済みの処理には、処理期限の残りを使える。処理予算が先に尽きた場合は処理超過とする。
  フレームの送信期限は従来どおり別。
- `ws::initial_search` と `resources::Workers::run_initial` に受付時刻と処理期限を伝える型を渡す。
  初回の解析 worker は開始時刻と処理期限も返す。解決の待機や検索 worker に渡す予算はそこから決める。
  受信から開始までの待ちと開始からの処理は観測を分け、既存の受信から処理結果までの時間も維持する。

| WS 初回経路の結果 | 動作 |
| --- | --- |
| 一時的なレート・実行枠の混雑と受付期限の消費 | 枠と期限の範囲で待つ。期限までに始められなければ現行の再試行用 1001。レートや worker の混雑だけを理由とする購読 `CLOSED` は出さない。 |
| REQ 自身の条件や予算違反、取消に応じた処理の時間超過 | 版自身の従来の固定理由で `CLOSED`。通常の一度きり検索の完了理由と区別する。 |
| 取消猶予を越えた job、その後の不健全な worker プール | `WorkerUnhealthy` として対象版だけ `CLOSED`、理由は `error: initial search worker unavailable`。同じ WS の既存の健全な版を維持する。 |
| CLOSE、置換、接続の終了による取消 | 旧版の出力を破棄する。旧版の遅い結果・異常通知から現行版や接続を閉じない。プールの実際の異常は観測する。 |

`InitialWorkError` は `AdmissionBusy`、`AdmissionExpired`、`WorkerUnhealthy`、版固有の `Failure` を区別する。
WS の経路では HTTP やカーソルが使う汎用の `BUSY` から終了処理を決めない。
blocking pool のキューは受付待ちに含める。job の開始と、受付期限・親の取消による
未開始 job の取消は、同じ状態遷移で決める。取消が先なら受付結果を直ちに返し、
キューから取り出されても job 本体を実行しない。Tokio が closure を破棄するまでは、
closure の実行枠・受付枠・入力バイトを計上する。取消猶予の監視は開始済みの job に適用する。
実行中の job の期限が切れたら既存の取消を通知し、結果の確定は取消猶予までに行う。
猶予を越えた job は WS の要求タスクから独立した監視で検知し、プールの不健全状態を設定する。
枠を返そうとして job がまだ動く間はその job が持つ実行枠・受付枠・入力／作業のバイト予約を維持する。
接続終了で要求側が先に消えても監視する。監視の数は受け付けた job 数で抑える。
枠を待っている REQ は異常通知でも起き、枠を取れた場合も job を始める前に健全性を再確認する。
猶予の判定が進行中に受付期限に達した場合は既知の異常を先に確認し、判定が未確定なら受付失敗として扱う。
プールの不健全状態は現行と同じくプロセス内で保持する。調査・再起動は runbook に記載する。

観測案は `argus_serve_initial_worker_unhealthy`（0/1）と
`argus_serve_initial_worker_stuck_jobs`（開始済み job が猶予を越えた累積回数）。
固定の理由 `initial_worker_unhealthy` を REQ の拒否に使う。Alloy の両方の規則に gauge のアラートを置き、
同じ job の反復ログを抑える。通常の混雑や期限内の取消では発報しない。ログやラベルに購読 ID、IP、ユーザー値を含めない。

## 2. O1 待機上限での接続の終了

- 共有準備や reader の失敗で置いた位置、初回の待機時刻、`live_park_max`（公開既定 600 秒）、
  途中の投稿を飛ばさず修復世代から再開する契約は [O1 の現行設計](s3r-code-design.md) に従う。
  進捗のコミットが期限前に勝ったときだけ待機を解除する。Ping、lease、世代採用だけで期限を延ばさない。
- 期限になると `LiveHub` は対象の版を期限切れとして確定して一覧から外す。
  同じ live state のロック内で版番号・保存位置・最初の待機時刻を確認する。版の終了と接続への通知は
  live state・lease・出力のロックを抜けてから行う。CLOSE／置換が先に版を無効化した場合は通知しない。
  期限切れが先に確定した場合、後の CLOSE／置換で接続の終了予約を取り消せないようにする。
- 版の現在性と期限切れの確定は、live state 内で他のロックを取らず、版の原子的な状態遷移で判断する。
  CLOSE／置換も同じ状態で所有権を競う。期限を確定した側だけが後続の解除と通知を引き受ける。
  writer は reader と送信条件を確認した後、`start_send` の直前に原子的に一フレームの開始権を取る。
  期限側は同じ状態を退役に変え、取得済みの一フレームだけが書込み猶予内で完了できる。
  期限が先なら writer は開始権を取れない。live state 下では `sending` を取得しない。
  `Version::fail` と別に購読の `CLOSED` を出さない退役を設ける。その版が持つ件数、
  待機、C10、未送信出力の予約を既存の終端経路で返す。worker や書き出し中フレームが持つものは
  停止・完了まで保持する。期限後にその版の再開や enqueue を許可しない。
- 確定した版の `parked_since + live_park_max` を起点に、接続ごとの一様な乱数で 0〜5,000 ms を足す。
  一巡の期限切れを WS ごとにまとめ、確定した版のうち最も早い期限を基準にする。
  予約済みの接続では同じ乱数を使い、早い期限が見つかった場合だけ予約を前倒しする。
  予約時刻を過ぎていれば即座に終了処理を始める。各 WS にタイマーを一つだけ置く。
- 終了処理が始まると `ReadEnd::LiveDeliveryInterrupted`（仮称）で接続中の版を無効化し、
  未送信出力を破棄する。進行中の EVENT フレームには現行の書込み猶予を適用し、その後
  理由 `live delivery interrupted; please reconnect` 付きの 1001 を送る。
  0〜5 秒は expiry から終了処理開始までの設計上限。フレーム完了や close の書込みに使う猶予は別に有界。
- close の決定は接続一つにつき一度。既に切断処理に入った接続には追加の close を送らない。
  同時に満了した場合は絶対寿命を優先し、O1 の予約は接続の資源と共に破棄する。
  同じ WS にあった健全な live の版も終了し、クライアントが再接続して REQ を再送する。
  再送で開く版は新しい位置を使う。C8 の一致・順序は同じ版の継続中と修復世代からの再開に適用する。
  切断前後の空白の投稿は初回結果に含まれる範囲で回収する。履歴の上限や `limit:0` で外れた分は通常検索で補う。
  クライアントが使える切断・再接続の通知と回収手順を runbook と QA に含める。
  完了済みの一度きりの REQ は既に終了している。処理中の一度きりの REQ は再送されても一度きりとして扱う。
  O1 の影響範囲を超える WS や HTTP の検索には接続終了を伝えない。

| 観測 | 数え方と警報 |
| --- | --- |
| `argus_serve_live_park_expired_total` | 期限切れが確定した live 版につき 1。寿命・相手の切断が後の close の原因になった場合も数える。現行の増加アラートの解説を更新する。 |
| `argus_serve_live_park_oldest_seconds` | まだ待機中の live 版の最古の経過秒。現行の 300 秒のアラートを維持する。 |
| `argus_serve_ws_live_park_closed_total` | O1 が実際に接続の終了原因となった時に WS につき 1。送信の試行前後で二重計上しない。下位 transport で送信不能の場合も終了原因は同じ。 |
| 期限切れのログ | batch・位置・購読数で既存のまとまりごとに出す。理由の種類は固定。本文・検索語・作者・購読 ID は出さない。 |

監査では一つの WS で 3 版が期限切れなら版 3・接続 1 を確認する。寿命または相手の切断が予約に
勝った窓は版 3・O1 接続 0。通常の WS の寿命メトリクスは従来の終了原因だけを数える。

## 3. 文法と REQ の動作

公開時の既定は一度きりの検索。正常応答は、該当する `EVENT`（0 件以上）、`EOSE`、
`CLOSED`（固定文言 `live updates require live:true`）の順。正常な完了理由には `error:` を付けない。
`live:true` でだけ `EOSE` の後も購読を保持し、後続の `EVENT` を配送する。

### 3.1 字句、構文、正規形

`docs/query-grammar.md` の v2 の field の差分は以下。他の生成規則は維持する。

~~~ebnf
field          = live-field | ordinary-field ;
live-field     = "live", COLON, ( "true" | "false" ) ;
ordinary-field = ORDINARY_KEY, COLON, ( quoted | value ) ;
~~~

- `live` は予約キーの ASCII 小文字で、`ORDINARY_KEY` から除外する。ASCII の `:` に直結して認識し、
  値は裸の小文字 `true` または `false` だけ。whole-token で検査する。規格化や引用のデコードで真偽値に変換しない。
  `"live:true"` は raw 本文条件、`Live:true` や `live：true` は従来の語。損失のない字句状態をパーサーで残す。
- `mode:` と同じく、平坦化後の式の直下の AND 項に各 filter 一つまで。根の項を包む透過的な括弧は許す。
  OR の枝、否定下、重複は `invalid_live_placement`。値なし・引用値・真偽以外は `invalid_live_value`。
  エラー span は元入力の UTF-8 byte 範囲で、配置違反は当該の項、値違反は値を囲む引用符を含む範囲を示す。
  空値はコロン直後の長さゼロの範囲。閉じていない引用の既存の構文エラーは維持する。
- `Predicate::Live(bool)` を AST に持ち、検索木から除く。生の query では演算子 1・葉 1 として計上する。
  文字 256・UTF-8 1,024 bytes・演算子 5・葉 32・深さ 8 の上限を維持する。
  肯定条件の根拠にもコンパイル済みの葉 128 の計数にも含めない。`live:true` だけは `positive_required`。
- 正規形は AND 項順を保ち `live:true`／`live:false` と裸で書く。省略は省略のまま。
  `ParsedQuery` は指定の有無と値を保持する。AST の葉の表現は例えば
  `{"type":"predicate","predicate":{"type":"live","value":true}}`。正規形の再解析で意味・AST が戻る。
- `foo live:true mode:keyword`、`(foo OR bar) live:true` は有効。`foo OR bar live:true` は配置違反。
  `live:` の指定と検索のモードは独立。S3R の `mode:semantic`／`mode:hybrid` は従来どおり未対応。
- `tests/query-vectors.json` に有効・無効、AST、正規形、span、入力上限の境界を追加し、
  `GRAMMAR_VERSION` を 2 に上げる。S5 は文法バージョンと新しい AST の葉を一緒に取り込む。

### 3.2 WS と HTTP の適用点

- wire の filter の `search` 文字列内に指定する。filter の未知キー `"live"` は無視され、指定として効かない。一つの REQ の全 filter を解釈してから、版の種類を決める。
  全て true なら `Live`。全て省略または false なら `Once`。両方の種類が混じれば
  `CLOSED`（`invalid: inconsistent live setting`）。filter ごとに切り分けて部分的に受け付けない。
  各 filter の `limit` は初回結果だけに適用する。
- `/api/search` など結果を返す HTTP 検索では、true・false 共に明示した場合は 422
  `live_requires_websocket`。構文エラーを先に返し、値が有効なら外部の解決、検索、カーソル消費より前に返す。
  `/api/query/parse` は実行を伴わない文法検査なので受け付け、AST と正規形を返す。既存の `live:` を含まない
  クエリの照合・カーソルの同一性を維持する。`"live:true"` の HTTP 検索は raw 検索として通る。
- 設定は `[serve] live_access = "anyone"` を既定とし、当面サポートする値をこれ一つとする。
  `"authenticated"` を含む未対応値はリスナーを開く前に設定エラー。設定の評価を型にして購読の版の分類後、
  live 件数の予約前に呼ぶ。将来の NIP-42 の接続状態を差し込める境界とする。
  当面 NIP-42 は広告せず、ログ・メトリクスは決められた理由の値だけを記録する。

## 4. 版の状態と資源

| 型・状態 | 実装上の責務 |
| --- | --- |
| `PendingReq`（版の識別子、受信時刻、初回受付・バイト予約） | 受信時点で入力を有界に保持し、レートと worker を待つ。解析後に `Once`／`Live` に分類する。 |
| `SearchIntent`（`Once`／`Live`） | 一つの版で不変。検索条件・認証の判定・接続制限と区別する。 |
| `SubscriptionSlot` | live の予約だけを持つ。受付済み初回処理、通常の配送、O1 待機中に同じ版で保持し、終端で返す。 |
| `InitialFinish`（`Once`／`KeepLive`） | 初回バッチの終わりを writer が決める。live バッチの形式は維持する。 |
| `ConnectionEnd` と O1 予約 | 局所的な版の終了、過負荷の再接続、絶対寿命、O1 を分け、接続ごとに終了原因を一度決める。 |

- 版を保持する件数は初回用の別枠で受信時に予約する。提案値は全体 1,024／IP 512／WS 32。
  既存の公開候補の全体と IP の最大保持数を踏襲し、WS の 32 は設定で許される最大の live 接続枠を収める。
  予約は初回出力の送信完了・破棄まで保持する。初回受付枠の拒否は対象版だけに
  `rate-limited: initial request capacity`。待つ前に既存のバイト制限も適用する。
- 既存の初回処理の受付は全体 16／WS 4、共有 worker の実行は 4。カーソルの予約枠と HTTP の専用 worker を保つ。
  IP の共有レートは 120/分・burst 30。IP トークンを取る前も含め、初回を保持する状態は全件数と
  64 MiB／IP 8 MiB／版 4 MiB の購読資源枠で抑える。版名、解析・コンパイル結果、初回の出力、
  取消した job がまだ持つ作業領域は生存期間どおり計上する。WS の入力・版／接続／全体の出力と制御枠も維持する。
- live の全体 1,024／IP 512／WS 8 は分類後にだけ新規予約する。上限超過時の既存の固定理由を維持する。
  初回済みの live と O1 待機はこの枠を持つ。一度きりの検索は live が満杯でも初回枠の範囲で動ける。
  逆に初回用の枠を使い切る場合は live を含む新しい REQ も初回枠の制限を受ける。
- 同じ ID の置換では旧版を直ちに無効化する。従来どおり満杯でも live→live の枠を移せるよう、
  旧版由来の一枠を分類中だけ継承候補として確保する。分類して live なら現行版へ移し、once・無効・
  CLOSE・取消・期限ならすぐ返す。最初の live を無効にした時に候補へ単調時刻で一度だけ 10 秒期限を刻む。
  連続置換でこの期限を延ばさず、分類が始まらなくても元の期限で返す。O1 が旧版の退役で勝ったら継承しない。
  移管には現行の版番号、live の分類、認可、および元期限前であることを要求する。
  継承候補は旧 live の予約で、新しく受け取った一度きりの検索には live 枠を予約しない。
  C10 と LiveHub のアクティブな対象数に継承候補を入れない。件数枠と旧版が持つバイト枠の寿命は独立。
- `Once` の初回バッチは既存の可視性・削除・期限の再検査を経て、同じ FIFO の writer が
  EVENT、EOSE、完了の CLOSED を順に流す。EOSE 前に別の終了理由が確定した場合は正常な完了理由を送らない。
  完了フレームは版の送信フェンスを通し、CLOSE／置換後の古い制御フレームが新しい版に届かないようにする。
  正常な完了の CLOSED は初回バッチと同じ会計で、8 件の緊急制御枠は消費しない。
  最終フレームをコーデックに渡す時点で送信開始を確定し、完了後に初回の状態と予約を返す。
  解除時は版番号を照合してセッションの新版を消さない。
- `Live` は初回バッチが FIFO に入った時だけ、現行の方法で位置・コンパイル済みの問いとともに
  LiveHub に登録する。`Once` は登録、照合、O1、C10 のいずれにも入らない。
  `Once` のコンパイル済みの問いは初回 job の終了で破棄し、保留中の出力が使う予約は writer まで移す。
  有界の制御枠が尽きた接続の終了、進行中 EVENT の書込み猶予、受け口の分離、XFF の信頼境界を維持する。

## 5. 契約、文書、計測の更新

| 対象 | 実装時の更新 |
| --- | --- |
| C8 と C23 | C8 の通常検索との `limit` 適用前の一致集合・配送順・strfry への取り込みから配送までの p95 5 秒以内は opt-in 版で確認する。backfill 中の C23 も opt-in で観測する。初回の可視性や C6 は両方に適用する。 |
| C10 と O1 | 採用時点の実行対象は opt-in 版だけ。計測は採用から enqueue、欠測 0。途中の完了・取消・待機を成功サンプルに足さない。O1 は修復から配送、または明示的な 1001 による再購読。対象イベントは通常検索で取れる。 |
| 寿命と相互運用 | `ws_max_lifetime` の 90〜100% と上限 3,600 秒、無通信／Ping と独立、進行中フレーム保護と 1001 を維持。寿命は transport 全体に適用し、再購読させるための延命は opt-in だけ。未完了の検索はクライアントが再送する場合がある。 |
| NIP-11 | 既存の `max_subscriptions`、`max_total_subscriptions`、`max_subscriptions_per_ip` を live の上限として案内する。`limitation.search_live_opt_in: true` と `limitation.search_live_access: "anyone"` を追加する。`subscription_memory_per_ip` は初回と live の双方。 |
| API、文法、runbook | `docs/api.md` に順序、正常完了の理由、期限と再接続、HTTP 422、NIP-11 の意味。`docs/query-grammar.md` と共有ベクトルを v2 にする。runbook は O1 と worker アラート、通常検索による欠けの確認、復旧手順を更新する。 |
| S5 | 根が OR なら `(foo OR bar) live:true` の形を生成し、既存の false は置換する。生成後の演算子数と文字・バイト上限を検査する。HTTP に送る式から指定を除く。v1 保存検索の旧語 `live:true` は自動で opt-in に変換せず、移行時に確認を求める。親画面の終了・フィルタ変更は購読を閉じる。`EOSE` 後の一度きりの CLOSED は検索完了として扱う。 |
| S4 と S3X | D36 で main を取り込むときに意味・混合のライブも opt-in にする。埋め込み入力、スコア、τ から live 指定を除く。τ・ベクトル・意味の送信済み窓は S4 の別予算。分類と購読の版の識別子を引き継ぎ、S3X は live の集合だけを索引化できる形を保つ。 |

SimplePool（`enableReconnect`）と rx-nostr が `CLOSED` を購読の終端とすることは一度きりの検索に合う。
1001 後の再接続では保持していた `live:true` の REQ を送り直す。購読を維持したいクライアントには
`live:true` の指定が必要。正常完了の CLOSED 毎に再送するクライアントには、通常の IP レート・WS コマンド／
バイトのレート・初回枠が適用される。完了の理由に対する再送の優遇や別の再試行キューは設けない。

### 計測と S3R ゲート第 2 部

- S3 の Rust・実バイナリ E2E、Node の再接続試験、`deploy/measure/fanout.mjs`、
  `tools/run-s3-local-load`、`tools/load-s3-switch.mjs`、`measure.sh` の live シナリオは
  `live:true` を明示する。一度きりの対照を加え、HTTP の負荷を作る問いには付けない。
- ローカル 200 万件で、公開上限 1,024 live（例 512 本の WS × 2、同一 IP の上限も尊重）を
  EOSE と登録数で確認してから、同じ問い・違う問いそれぞれ 10 件・100 件の採用を複数回測る。
  §10.11 の合否では HTTP の検索 16 並列と一度きりの初回検索を重ねる。live の対象版の集合と enqueue を比較し、
  各採用 500 ms 以内・欠測 0 と到達順を確認する。準備、照合のキャッシュ hit/miss・コンパイル、版の往復、
  enqueue、HTTP 成功数と初回拒否理由を記録する。合否の時計は採用の時点から。
  強制した O1 停止の試験では欠測の判定を別に検査する。性能試験の成功集合に混ぜない。
- 再接続の対照の比較元は 以前の再接続試験の結果。当時の版 の独立検証では 1,024 本が復帰し欠け 0、
  C10 は通常の寿命の対照で 39.164 ms、時刻をそろえた対照で 45.749 ms。opt-in 後の合否は改めて測る。
- 第 2 部では修正後の測定束を版とチェックサムで固定する。D8(a) の本番ホスト全件・夜間・CPU 4 の
  測定で同じ opt-in と合否を使う。計測途中に NIP-11 の実効上限と WS の live 件数を確認する。
  計測束では search と fanout の設定を区別し、公開用の設定に計測の上書きを入れない。
  計測手順（公開版には含めない）と runbook の第 2 部を更新する。ローカルの値で全件の結果を代用する場合は
  D8(b) への判断を経て §2.2 の代替条件と全件未計測を記録する。

## 6. 試験の一覧

試験名は実装時の予定。期限・ロック競合の対照では単調時計・実行開始の同期点・疑似乱数の端点を使う。
実バイナリは loopback と隔離したコンテナで確認する。時間の根拠は受信、開始、世代採用、送信の対応づけで採る。

| 試験 | 成功条件と端のケース |
| --- | --- |
| `initial_wait_includes_worker_queue` | IP トークンで約 9 秒待ち、他の job が実行枠 4 を占有。受信後 10 秒で待機終了し 1001。枠を返しても当該 REQ の worker は未着手で EOSE なし。レビューの旧版は 10.501 秒で EOSE。 |
| `initial_processing_clock_starts_when_dispatched` | 期限の直前に開始した job は残る処理予算で完了できる。ちょうど期限で新規開始不可。解析後の worker 再待機や実行開始前の blocking キューで受付期限を伸ばさない。処理期限が先の対照は版だけを閉じる。 |
| `initial_worker_unhealthy_closes_only_affected_req` | 止まらない worker と正常な live を同じ WS に置く。猶予超過が確定した REQ・後続 REQ は固定理由の CLOSED、接続は存続し live 配送を受信する。 |
| `initial_worker_grace_and_cancellation` | 猶予内の取消・未着手はアラートなし。猶予超過では親の取消後も検出。旧 job のバイト・worker 枠は停止前に返らず、停止後に返る。 |
| `initial_wait_close_replace_disconnect` | レート、両セマフォ、worker、解決の各待機中の CLOSE・置換・切断。旧版の遅い失敗で新版やソケットを閉じず、予約を返す。 |
| `live_park_expiry_disconnects_owner_only` | 一つの WS の複数版を期限切れにし、CLOSED なしの 1001 が一回。健全な同接続版は再接続後に再開し、別の WS と HTTP は続く。 |
| `live_park_close_jitter_bounds` | 疑似乱数の最小・最大、遅れて動く監視、追加の満了を試す。通常は元の期限から 0〜5 秒で開始し、監視が時刻を過ぎて起きたら即時。多重予約や後ろ倒しなし。 |
| `live_park_finish_wins_before_deadline` | 修復世代から期限前に保存位置を越えて順番に配送し、終了予約なし。期限側が先なら遅い結果を破棄し、投稿は通常検索で取れる。 |
| `live_park_close_races_and_writer_drain` | 寿命・相手の close・CLOSE／同 ID 置換・出力待ちと競合。先に確定した終了原因だけを送る。期限の版数と接続数を別に検査し、送信中 EVENT を途中で切らない。 |
| `live_park_deadline_is_not_renewed` | Ping・lease 再開・同位置への再待機で延長なし。無効な旧版の満了は新版を終了予約しない。 |
| `query_vectors_live_v2` | true・false・省略・引用語・キーの大小／全角・値の引用／大小・重複・OR・NOT・括弧・mode・肯定条件。bytes と演算子／葉の上限ちょうどと 1 超過、UTF-8 span、正規形往復。 |
| `ws_search_intent_is_consistent_for_all_filters` | 1〜8 filter、全 true／省略と false／混在／個別に無効、wire の search 以外への指定。部分登録と構文エラー後の解決なし。 |
| `http_live_modifier_requires_ws` | 結果 API の明示 true／false は 422。文法検査 API は v2 の AST を返す。raw 引用・通常のページング・カーソル再開・NIP-11 に対照。 |
| `live_access_rejects_unsupported_config` | 省略と anyone で起動、将来の値・未知の値・型違いは起動失敗。通常の REQ と NIP-11 に実効値を反映。 |
| `once_completes_in_wire_order` | 0 件・複数件で EVENT → EOSE → 理由付き CLOSED。採用後の追送なし。live の対照は EOSE 後に配送。終了フレーム直前の CLOSE／置換で古いフレームを検査。 |
| `once_and_live_budgets_are_independent` | 全体・IP・WS の live 上限ちょうど／+1 でも一度きりは成功。初回保持枠・バイト枠の各境界は両方に効く。IP は独立した枠を使う設定で検査。 |
| `live_replacement_credit_is_returned` | 満杯で live→live の枠を保ち、live→once・無効・未着手の取消で返す。連続置換の古い worker・予約・完了フレームが新版に干渉しない。 |
| `ws_resend_of_completed_once_is_bounded` | CLOSED ごとに REQ する fixture を、IP／コマンド／decode／初回の枠で有界と確認。別 IP の HTTP と健全な live 配送、資源返却を確認。 |
| `simplepool_and_rx_nostr_once_and_replay` | 固定した実クライアント版で一度きりは初回の結果と EOSE を受けて終わり、正常完了した REQ は再送しない。寿命および O1 の 1001 後に opt-in が張り直され、新規投稿が届く。 |
| `ws_synchronized_replay_with_once_and_live` | 既存の同期再接続 fixture と実バイナリで、同 IP を含む EOSE 待ちなしの再送を検査。公開候補 1,024 本の再登録と配送の欠け 0、並行 HTTP の成功、拒否理由と C10 を確認。 |
| `s3r_live_optin_binary_e2e` | 本番相当の設定の別リスナー、NIP-11、HTTP の通常検索、初回と live、世代切替・削除、NIP-50 の構文エラーを確認。C6・C7・C24 と既存の実バイナリ試験を通す。 |
| `live_optin_c8_strfry_and_backfill` | strfry に書いた投稿を通常検索の `limit` 適用前の集合と比較し、live は採用順・p95 5 秒以内。テキスト backfill の間も opt-in だけ追送する。 |
| `live_optin_c10_at_public_cap` | 上限 1,024 の同じ／異なる問い、10／100 件、複数世代、HTTP 16 並列と一度きりの初回検索。O1 の欠測対照とは別に対象の版集合、段ごとの値、欠測 0 と各採用 500 ms 以内を確認。 |
| `promtool: initial worker and live park` | worker 異常と O1 の版の期限切れ・長期待機を陽性にする。猶予内取消、混雑、短期待機、通常の寿命は陰性。HTTP reader が開いたままの異常でも発報。 |

## 7. レビューで確かめたいこと

- HTTP は `live:false` も 422、parse API は v2 を受け付け、複数 filter の指定の混在は REQ 全体をエラーにする。
  NIP-11 の拡張名とともに S5 が取り込む契約として確定したい。
- 初回の保持枠を 1,024／512／32 とする。満杯での live→live 継承用に旧 live の予約を分類まで保持する方針と、
  NIP-11 には従来の live 向け上限を表示する案を確認したい。
- O1 の影響は同一 WS の健全な購読にも及ぶ。版の期限切れと実際の接続終了を観測で分けた上で、
  寿命などと同じ再接続時の条件で、購読が再確立することと空白投稿を通常検索で回収できることを確認する。
- C10 が上限本数で合格しなければ公開の合否を保留し、計測結果と採用ごとの内訳をリードに返す。
  S3X の前倒しや公開値の変更は別の判断とする。

## 8. 事前レビューの対応表

| 指摘 | 対応 | 試験名 |
| --- | --- | --- |
| 重要 1 共有メモリ | 件数の独立と共有バイト超過を区別する。両用途の拒否と解放後の回復を観測する。 | `once_and_live_budgets_are_independent`、`once_and_live_share_subscription_bytes` |
| 重要 2 置換の継承 | 旧 live の無効化で期限を固定する。現行版の分類と認可が揃ったら移し、O1 が勝てば返す。 | `live_replacement_credit_is_returned`、`live_replacement_credit_deadline_is_not_renewed` |
| 重要 3 O1 と writer | 期限確定と一フレームの開始権を同じ原子的な状態で競う。 | `live_park_close_races_and_writer_drain` |
| 重要 4 O1 の時刻 | WS ごとの最小の期限から 0〜5 秒。期限と版番号が逆の窓で後ろ倒しを検査する。 | `live_park_close_jitter_bounds` |
| 重要 5 空白 | 再購読と通常検索での空白回収を分け、C8 と runbook に反映する。 | `simplepool_and_rx_nostr_once_and_replay`、`live_park_replay_gap_is_searchable` |
| 文法・HTTP・未知キー | UTF-8 span と正規形と上限、HTTP 422 の順序、未知キーを固定する。 | `query_vectors_live_v2`、`http_live_modifier_requires_ws`、`ws_search_intent_is_consistent_for_all_filters` |
| S4・S5 | 生成時の括弧と上限、v1 の移行、意味入力からの除外を引き継ぐ。 | `query_vectors_live_v2`、S4／S5 の統合試験 |
| 完了の CLOSED と再送 | 通常完了を初回バッチで会計する。遅い writer と EOSE 後の CLOSE を検査し、レート試験では成功・429・CLOSED・1001 を別に数える。 | `once_completes_in_wire_order`、`ws_resend_of_completed_once_is_bounded` |
| C10 と計測束 | 登録版と採用版の集合を照合し、500 ms 超過と欠測の失格を対照で確かめる。 | `live_optin_c10_at_public_cap`、`tests/s3r/c10-runner.test.mjs` |
