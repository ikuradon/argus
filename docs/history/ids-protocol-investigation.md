# kind 5 起動時の `ids_protocol` 調査

本番規模の計測で報告されたログの型と、照合経路のコードを確認した。

`ids_protocol` の窓が完了せずに再試行される仕組みはコードで確認できた。この時点では個別の原因の確度は低かった（原因は下の「原因の確定と修正」で確定した）。
このラベルだけでは、取得・不在確認の wire エラーと、取得済みイベントの窓整合性のエラーを区別できない。
解析できないイベントが実際に保存されていたかは未確認。異常入力を保存して起動停止を誘発する再現試験は対象外とした。

## 観測

- 起動照合で、古い期間の kind 5 の窓のいくつかに `window_incomplete reason=ids_protocol` が出た。
- 次の起動でも、それらを含むより広い kind 5 の窓で同じ理由が出た。窓の分割や応答が前回と同じだったかは不明で、
  同じレコードの再発や、当該窓の永久停止がログで確認された段階ではなかった。

## 理由が発生する経路

| 段階 | 呼び出し元と条件 |
| --- | --- |
| 正の取得での照会エラー | `Sweep::negotiate` が `needed` を `fetch_positive` に渡し、`QueryError::Protocol` を `ids_reason` で `ids_protocol` にする。設定に応じて行う単一 ID の再取得も `fetch` → `query` を共有する。 |
| 余剰 ID の不在確認での照会エラー | `confirm_before` が `fetch` で受けた同じエラーを伝播し、`Sweep::negotiate` で同じ理由になる。ここに失敗すると不在の集合を返さず、出どころの削除には進まない。 |
| 正の取得での窓の不一致 | `fetch_positive` が返したイベントの kind、または `created_at` が照合の kind と閉区間 `since..=until` に合わないと `Pass::Incomplete("ids_protocol")`。 |
| 既知の原本の窓の不一致 | `resolve_before(..., true, ...)` が Panoptes から返した原本にも同じ検査がある。リレーの応答が解析できる場合も、この経路は残る。 |

上の照会エラーは [relay.rs](../../crates/argus-artemis/src/relay.rs)、照合側は
[reconcile.rs](../../crates/argus-ingest/src/relay/reconcile.rs) の `ids_reason`、`confirm_before`、
`Sweep::negotiate` を参照。

- `Connection::read` は、テキストと扱う制御フレーム以外の受信形式をプロトコル異常として返す。
  テキストについてはサイズを仕分けるための JSON 復号と、
  `RelayMessage::from_wire` に失敗した際のフォールバックに `Protocol` の出口がある。
  フォールバックで認識した fork の NEG 件数上限とプロトコル通知は、別の `Incoming` になる。
  正常な形式の別購読の通知は `query` が照合するが、復号エラーはその照合より手前で返る。
- `query` には、応答の購読 ID が一致した EVENT を `Filter::matches` で確認する出口もある。
  `fetch` のフィルタは exact ID と結果上限を持つ。kind と時刻窓は照合側の追加検査。
  重複や応答件数上限は `ids_limit` に分類される。
- `request_before` の未対応コマンドはコード上の別の `Protocol` だが、ここでの `fetch` は
  サポート済みの `REQ` だけを渡す。COUNT と NEG の段階で生じたプロトコル異常は、
  それぞれ `count_failed`、`neg_protocol` の系統に入る。
- 正常に復号した EVENT の暗号学的な ID・署名検査は
  [Minos の Authenticity](../../crates/argus-minos/src/lib.rs) で後から行う。
  この検査の拒否は `ids_protocol` ではなく、既存の
  [(ID, 取り込み元) の期限付き拒否](../../crates/argus-rules/src/lib.rs) に入る。
  wire 上のフィールド形式の検査は別段階。WebSocket のサイズ制限に達した応答は通常
  `Capacity` → `ids_limit` になるため、サイズだけでもログの理由を特定できない。

`scan` はこの理由を `Pass::Incomplete` として残す。`Pass::Split` の自動分割は適用されない。
[起動時の履歴照合](../../crates/argus-ingest/src/relay/mod.rs) は残り窓を 250 ms 後に再試行し、
残りが空になって flush に成功したときに `kind5_bootstrap_finished` を記録する。
[起動の引き継ぎ](../../crates/argus-ingest/src/relay/startup.rs) は履歴完了を待つ。
同じ窓で、取得または不在確認の応答・ローカル原本に起因する同じ不整合が再発する限り、
ほかの窓が完了しても当該窓は残る。単発のログから次の試行の成否は判断できない。

## 手元で確認した範囲

- 既存の正常対照 `just check-strfry` はローカルの fork `4cd3cf6` で終了 0。正規のイベントを
  保存し、exact ID で取り直して Argus で復号できた。
- 既存の 独立レビューで、正の取得がフィルタに合わない対照は `ids_protocol` となり、
  既存文書を保持して不在確認に進まなかったと報告されている。この調査では対照を再実行していない。
- 下記の集計器を同じ版の `argus-nostr` でビルドし、既存の正常なローカルコーパス 16 件で
  `total=16, shape_rejected=0, over_local_cap=0` を確認した。fork に保存された特定レコードと
  wire の原因との対応は未確定。

## 推奨する修正の順序

1. 先に正の取得と不在確認を分け、`wire_decode`、`response_filter`、`local_window`、
   `fetched_window` を固定の分類で数える。既存の `ids_protocol` 集計は継続する。
   ログには `run`、設定済みの取り込み元、窓、kind、段階、固定理由、件数を出す。
   本文、pubkey、npub、応答本文、serde の生の診断、イベント ID をログやラベルに載せない。
   `window_incomplete` が続く窓の回数を、窓をラベルにせず集計する。
2. 正の取得だけで、束の出力を独立に検証する診断用の取り直しを有界に検討する。
   既存の exact-ID、要求レート、期限を保ち、照会数と経過時間に上限を設ける。
   未照会、帰属不明、上限、切断、正常 EOSE 未確認は未解決に残す。
   信頼できる原本の証拠が採れたら、形式の互換性の問題と、既存規則で拒否すべきデータを分ける。
3. 有効な kind 5 の形式の違いが原因なら、互換性の修正を優先する。既存のサイズ・時間の予算内で
   ID・署名・削除の対象を検証し、C5(c) の作者の照合を通る分だけ通常の取り込みに渡す。
   正規の根拠で拒否を確定できる場合は、取り込み元単位・理由・判定版・再確認期限つきで
   Panoptes に記録して耐久化する。ID・署名不正は既存の 7 日の扱いを維持し、別の取り込み元を妨げない。
   照会名や応答の申告 ID だけから特定のイベントを拒否として確定しない。
   理由を確定できない場合は保留し、起動フェンスを維持する。
4. 不在確認は正の取得の拒否処理から分離する。拒否、保留、照会の失敗は不在集合に入れない。
   C16 の正常 NEG、保証された exact-ID の正常 EOSE、反映直前の基準世代・受信位置の確認、
   消去上限は維持する。不完全な応答や拒否の記録から出どころを外したり墓標を作ったりしない。
   起動完了は有効データと確定した拒否の記録を耐久化した後に判定する。

実装の目安は、分類と監視を 0.5〜1 時間、原因を再確認できた後の限定修正と回帰を 2〜4 時間。
同じ窓で再計測する時間と束の作成・搬入は別。公開設定の `requests_per_second = 2` では、
500 件を直列の個別照会に変えると約 250 秒分の要求枠を使う。候補単位の確認は上限内に限定し、
タイムアウトや多数の異常を含む窓は保留にする。原因が特定できなければ、分類の追加を先に出し、
起動の安全条件は維持する。

## 運用担当向けの読み取り専用の確認

まず、既に取得した ingest ログから、本文を含まない出力で run と窓の再発を確認する。
`kind5_bootstrap_finished` の前後も同じログで照合する。

```sh
jq -c '(.fields // .)
  | select((.phase == "window_incomplete" and .kind == 5 and .reason == "ids_protocol")
           or .phase == "kind5_bootstrap_finished")
  | {phase,run,source,kind,since,until,reason,generation}' "$INGEST_JSON_LOG"
```

strfry のデータを調べる場合は、運用担当が承認した既存の整合したオフラインコピーを使う。
`scan` は fork の `cmd_scan.cpp` で読み取りトランザクションを開く。実稼働 DB を長時間
読み取ると LMDB のページ再利用に影響するため、計画 C11 に従って実稼働 DB に向けない。
ログの Unix 秒をそのまま `SINCE` と `UNTIL` に使い、まず件数だけ確認する。

```sh
set -euo pipefail
filter=$(jq -cn --argjson since "$SINCE" --argjson until "$UNTIL"   '{kinds:[5],since:$since,until:$until}')
timeout -k 5s 30s strfry --config "$SNAPSHOT_CONFIG" scan --count "$filter" 2>/dev/null
```

形の計測では、同じ Argus 版を指す `argus-nostr` を依存にした一時 Cargo プロジェクト
（edition 2024）で次を Rust 1.100.0 でビルドし、`SHAPE_COUNTER` に実行ファイルを指定する。
実効の `absolute_input_bytes` を `INPUT_BYTES` に使う。標準出力は集計値だけ。

```rust
use argus_nostr::{Event, read_jsonl};
use std::io;

fn main() -> io::Result<()> {
  let cap = std::env::args().nth(1)
    .and_then(|value| value.parse::<usize>().ok())
    .filter(|value| *value > 0)
    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid byte cap"))?;
  let mut reader = io::stdin().lock();
  let (mut total, mut shape_rejected, mut over_local_cap) = (0u64, 0u64, 0u64);
  while let Some(record) = read_jsonl(&mut reader, cap)? {
    total += 1;
    match record {
      Ok(bytes) => {
        if Event::from_json(&bytes, cap).is_err() {
          shape_rejected += 1;
        }
      }
      Err(_) => over_local_cap += 1,
    }
  }
  println!(
    "{{\"total\":{total},\"shape_rejected\":{shape_rejected},\"over_local_cap\":{over_local_cap}}}"
  );
  Ok(())
}
```

```sh
set -euo pipefail
summary=$(
  timeout -k 5s 30s strfry --config "$SNAPSHOT_CONFIG" scan "$filter" 2>/dev/null |
    timeout -k 5s 35s "$SHAPE_COUNTER" "$INPUT_BYTES"
)
printf '%s\n' "$summary"
```

元データはファイルやターミナルに出さず、本文を含む生出力を保存しない。
制限時間やパイプの失敗で終了した回は集計に採用しない。`total` は同じ固定コピーの
`scan --count` と照合する。`shape_rejected` は Argus のイベント本体のパーサーによる件数。
署名、WebSocket のエンベロープ、購読・フィルタ・プロキシ経路、不在確認の正常性は
この集計と別に確認する。ゼロでも実際の wire 応答での原因は残る。

## 分類の実装

既存の `argus_sync_incomplete_total{source,reason="ids_protocol"}` と窓の終了判定を維持し、
その内訳を `argus_sync_ids_protocol_total{source,stage,reason}` に追加した。

| 項目 | 固定値と意味 |
| --- | --- |
| 段階 | `positive_fetch` は不足の取得と既知の原本の照合、`absence_confirmation` は余剰候補の不在確認。 |
| 詳細 | `wire_type` は受信形式、`wire_decode` は受信の復号、`response_filter` は取得フィルタの不一致、`local_window` と `fetched_window` は原本と取得結果それぞれの窓との不一致。`protocol_other` は既存のその他のプロトコル異常。 |
| ログ | `window_incomplete` に `ids_stage`、`ids_detail`、`consecutive_failures` を追加。既存の run・取り込み元・窓・kind・理由と固定の分類だけを使う。 |
| 再試行 | `argus_sync_incomplete_retries_total{source}` はプロセス内で同じ取り込み元・照合の種別・kind・窓が 2 回目以降も不完全だった試行を加算する。未着手の打ち切りは加算しない。完了した窓と分割済みの親の履歴を解除し、取り込み元あたり 4,096 窓に制限する。 |

正の取得と不在確認のエラーは、それぞれ既存どおり窓を不完全にする。通常の期限と夜間の打ち切りの
優先順、出どころの削除条件、C5(c) の署名と作者の照合、起動のフェンスを維持した。

指摘を受け、上端の変更を取り下げた。起動履歴は `0..=u64::MAX`、新規の月次全履歴は
`0..=now`（サイクル開始時点）。起動開始時に上端を固定すると、起動中に入場可能になった既存の
kind 5 が履歴から漏れ、墓標がないまま spool を処理する可能性がある。共有していた時刻の算出を外し、
起動の履歴完了条件を全範囲に戻した。

当時の版からの `crates/argus-ingest/src/relay/mod.rs` と `monthly.rs` の差分
で照合の上端に差分がないことを確認した。`mod.rs` の差分は再試行の計数状態の import、フィールド、
初期化の 3 箇所のみ。`monthly.rs`、上端の変更に合わせていた `tests/e2e/recovery.rs`、
`tests/e2e/s2b.rs`、`tests/e2e/s2c.rs` は比較元と一致する。

`ids_protocol_details_are_counted_and_logs_use_only_fixed_fields` は、型付きの結果から両段階と固定理由を
数え、シリアライズした JSON ログのフィールドを許可一覧と照合する。
`window_retries_are_counted_without_window_labels` は 1 回目・再試行・未着手・完了での解除と
メトリクスのラベルを確認する。追加の以下の 2 件は、ローカルの exact-ID 照会を通し、
受信からログ・メトリクスまで `response_filter` が伝わることを確認する。

| E2E | 確認内容 |
| --- | --- |
| `exact_id_positive_fetch_reports_filter_mismatch_and_defers_absence` | `positive_fetch`、既存と詳細のカウンター各 1、窓は不完全。不在確認に進まず既存文書を保持し、次の正常照会で照合を完了する。 |
| `exact_id_absence_confirmation_reports_filter_mismatch_and_retains_source` | `absence_confirmation`、既存と詳細のカウンター各 1、窓は不完全。既存の出どころを保持し、次の正常照会の不在確認後に外す。 |

### 検証

exact-ID の追加対照 2 件は、ローカルの fork で成功した。

- `just check` は 3 回とも終了 0。依存監査にはローカルの advisory DB を使用した。
- `just check-data` は終了 0。評価コーパスに検証失敗はなかった。
- `just check-strfry` は終了 0。ローカル fork の正規イベントの往復に成功した。
- `just e2e` は終了 0。失敗・ignore は 0。
  通常の試験プロファイルと release の serve で実行した。試験コンテナと一時ファイルを片付けた。

## 原因の確定と修正

### 原因

読み取り専用の確認で原因が確定した。残った窓は `ids_stage=positive_fetch`、
`ids_detail=wire_decode` の 2 つだけで、strfry の `scan` を `RelayMessage::from_wire` に
通した集計では、拒否された全イベントが `"content": null` だった（大きな窓の中のごく少数。本文は出力・保存していない）。
NIP-01 の `content` は文字列なので、Argus の拒否は正しい。strfry はこれらを保存していて、
exact ID で取り直すと EVENT フレームの復号に失敗し、`query()` 全体が
`QueryError::Protocol(WireDecode)` になっていた。1 件でも混ざると、その窓は何度でも
同じ理由で不完全になり、起動のフェンスが開かなかった。ピン留めの strfry（`4cd3cf6`）は
`content` が文字列でないイベントを取り込み時に拒否するため、当時の古い版が保存したものと
みられる。ローカルの fork に保存して再現することはできない。e2e は保存済みイベントの配送時に
`"content": null` へ書き換える proxy（`Proxy::corrupt`）で再現する。

### 修正

不正なイベントは「そのイベント 1 件」に隔離する。署名・ID・窓の検査、C5(c) と C16 の契約は変えない。

| 経路 | 動作 |
| --- | --- |
| relay クライアント（`Connection::isolate_events`） | 隔離を指定した購読の EVENT フレームが厳格な復号に失敗したとき、フレームから `id` だけを読む（`argus_nostr::peek_event_frame`。配列・長さ・JSON の検査後、`content` などは複製も保持もしない）。`Incoming::Malformed` として返し、本文は残さずログにも出さない。他の購読 ID のフレームと EVENT 以外のフレームは従来どおり。 |
| 正の取得（`Relay::fetch_positive`） | 隔離は要求した ID だけ。`id` が読めない、16 進でない、要求していない ID、`["EVENT",購読,{..}]` 以外の形は従来どおり `Protocol(WireDecode)`（窓は不完全）。重複と件数超過は `Limit`。結果は `Fetched { events, malformed }`。 |
| 不在確認（`Relay::fetch`） | 隔離しない。不正な応答は存在でも不在でもなく、従来どおり `absence_confirmation` の `wire_decode` で窓が不完全になり、原本は残る。 |
| 照合（`Sweep::negotiate`） | 不正な ID を `needed` から外して解決済みにする。`(ID, 取り込み元)` の拒否として永続化する（理由は固定の `malformed`、期限と再確認は無効な ID・署名と同じ `INVALID_TTL`＝7 日）。期限内は取得しない。不在とは扱わず、削除として適用せず、原本の削除理由にもしない。 |
| backfill | 該当 ID を飛ばして `malformed` に数える。実行は失敗にせず、`written` にも数えない。 |
| ライブ・起動の購読 | そのフレームを捨てて数え、接続は切らず再接続もしない。取り込みはしない。永続の記録は書かず、何も除外しない（rework 1 で変更。下の節）。`id` が読めれば、メモリ上の有界・期限付きのヒントとして残す。 |

`ids_protocol` の分類（当時の版）は維持した。隔離できなかったものは従来どおり `wire_decode`、
隔離したものは別の固定理由 `malformed` で、窓は完了する。

永続の理由は `Rejection::Other` に `Rejection::MALFORMED` の名前を付けて使う。新しい列挙値を足すと、
この版が書いたメタデータを旧版が読めず、巻き戻しで失敗するため。`Other` は判定側が無効記録として
保存しない値なので、記録の意味は一意に決まる。旧版は `invalid_signature` と表示するだけで動作する。

### 観測

- `argus_relay_malformed_events_total{source,stage}`。`stage` は `reconcile`、`live` の 2 値。
  backfill は別プロセスのため、`argus backfill` の完了ログ（`backfill spool published`）の
  `malformed` と、警告 `malformed_event_isolated`（`stage=backfill`）で確認する。
- 既存の `argus_sync_excluded{reason}` と `argus_reconcile_excluded` に、記録済みの ID が
  `reason="malformed"` で入る。
- ログ `malformed_event_isolated` は固定フィールド（`source`、`stage`、`count`）のみ。

### 残る前提と限界

- 悪意のある relay は、要求された ID を「不正」と返して、その ID の取得を 7 日間見送らせられる。
  取得を拒む点は従来の「何も返さない」と同じだが、従来は窓が完了せず、今は完了する。
  影響は要求した ID に限られ、他の ID・削除・不在判定は動かない。件数は固定ラベルで見える。
- 期限切れ後は再取得され、まだ不正なら再び記録・計数する。件数は窓ごとの要求数（最大 500）が上限。

### 試験

`tests/e2e/malformed.rs` と `crates/argus-artemis/tests/malformed.rs`、
`crates/argus-nostr/tests/protocol.rs`（`peek_event_frame`）。試験は実装の前に追加し、
当時の版 での結果を記録した。

| 試験 | 当時の版 | 修正後 |
| --- | --- | --- |
| `startup_kind5_history_with_a_null_content_event_finishes` | 失敗（`kind5_bootstrap_finished` が 90 秒出ない） | 成功 |
| `post_window_with_a_null_content_event_completes_and_is_not_refetched` | 失敗（窓が不完全） | 成功 |
| `relay_backfill_skips_a_null_content_event` | 失敗 | 成功 |
| `malformed_live_frame_does_not_drop_the_connection` | 失敗（切断・再接続） | 成功 |
| `malformed_live_event_does_not_cause_an_hourly_reconnect` | 中間版で確認。rework 1 で次の 2 件に置き換えた | （下の節） |
| `malformed_frame_for_an_unrequested_id_keeps_the_window_incomplete` | 成功 | 成功 |
| `malformed_frame_without_an_id_keeps_the_window_incomplete` | 成功 | 成功 |
| `malformed_frame_with_an_unreadable_id_keeps_the_window_incomplete` | 成功 | 成功 |
| `malformed_reply_during_absence_confirmation_keeps_the_local_original` | 成功 | 成功 |
| `malformed_frame_for_another_subscription_still_drops_the_connection` | 成功 | 成功 |

表の下 5 件は守るべき契約の回帰試験で、当時の版 でも通る。

## rework 1（レビューの指摘への対応）

ゲートの判定は CHANGES_REQUIRED。各項目を「指摘 → 試験 → 修正前（当時の版）の失敗 → 修正」で記録する。
試験は修正の前にコミットした（当時の版）。

### Important 1: ライブ・起動の復号失敗を永続の除外にしない

指摘: 当時の版 はライブ・起動の購読で復号に失敗したフレームの `id` を 7 日間の `MetaOp::Invalid`
として書いていた。その `id` が実は kind 5 の削除で、exact-ID の取得では正常に読める場合、
書き込みも掃引も記録を除外として扱うので、削除は取り込まれず、C5(c) の「起動と spool のフェンスが
開く前に履歴の削除を適用する」が崩れる。

修正:

- ライブ・起動の復号失敗は捨てて数えるだけにした（従来どおり `argus_relay_malformed_events_total{stage="live"}`）。
  永続の記録は書かず、書き込みも掃引もこの経路を除外に使わない。
- 読めた `id` は、ソースごとのメモリ上のヒント（`LiveHints`。上限 1,024 件、期限 1 日）にだけ残す。
  ヒントの役目は、毎時照合と最新イベントの確認（`watchdog`）が「relay に有って Argus に無い ID」を
  ライブの取りこぼしと見なして毎時再接続するのを止めることだけ。
- ヒントのある ID も、照合の掃引では exact ID で取得する。正常に読めれば取り込む（kind 5 の削除は
  起動と spool のフェンスが開く前に適用される）。不正なら、その取得だけが永続の記録を書き、ヒントは捨てる。
- 起動の購読は、各段階で開いている購読だけを隔離の対象にする（起動 → 起動とライブ → ライブ）。

| 試験 | 当時の版 | 修正後 |
| --- | --- | --- |
| `startup_lane_decode_failure_does_not_skip_the_history_deletion`（起動の kind 5 履歴の EVENT が復号失敗、exact ID では正常） | 失敗（`id_tombstone` が空。記録が削除を除外した） | 成功 |
| `live_malformed_hint_does_not_stop_the_exact_id_fetch`（ライブだけ壊す。毎時照合で再接続せず、取り込まれ、記録なし） | 失敗（`live drop wrote a record`） | 成功 |
| `exact_id_fetch_records_what_the_live_hint_only_suggested`（全経路を壊す。exact-ID の取得が記録を書く。期限は ingest の時計から 7 日） | 失敗（同上） | 成功 |
| `relay::hints::tests`（期限切れ、上限超過、消去） | なし（新規） | 成功 |

最初の修正後の実行で `latest` の `watchdog` も同じ再接続を起こすことが分かり（試験が検出）、
ヒントのある ID を取りこぼしの判定から外した。

### Important 2: 本文がオブジェクトでないフレームは隔離しない

指摘: `peek_event_frame` は 3 番目の要素がオブジェクトかを確かめずに `id` を読んだ。
`["EVENT","sub","<任意の文字列>"]` のように本文が非オブジェクトでも、読める `id` があれば隔離されうる。

修正: 3 番目の要素が `{` で始まるオブジェクトであることを要求してから `id` を読む。
重複した `id` の拒否は維持する。

| 試験 | 当時の版 | 修正後 |
| --- | --- | --- |
| `peek_event_frame_requires_an_object_body_and_decodes_an_escaped_verb` | 失敗 | 成功 |
| `a_non_object_event_body_with_a_parseable_id_is_not_isolated`（artemis） | 失敗 | 成功 |

### Minor: EVENT の動詞の扱いを厳格な復号と揃える

指摘: 厳格な復号は動詞を復号した文字列として比べるが、フォールバックは生の文字列で比べていた。
`"EV\u0045NT"` のようなエスケープを、厳格側は EVENT と読み、フォールバックは別物として扱う。

修正: フォールバックも動詞を復号した `String` として比べる。比較用の試験（エスケープなしの動詞）も残した。

| 試験 | 当時の版 | 修正後 |
| --- | --- | --- |
| `peek_event_frame_requires_an_object_body_and_decodes_an_escaped_verb`、`an_escaped_event_verb_is_isolated_like_a_plain_one`（artemis） | 失敗 | 成功 |

### 要求レートの切り替え（`bootstrap_requests_per_second`）はいったん外し、残高を分けて戻した

レビューの 2 回目で未解決だった 1 点（引き上げた要求と通常の要求が 1 つのトークン残高を
共有する）のため、この切り替えをいったん取り除いた。
オーナーが合計 4 リクエスト/秒を承認したので、
残高を分けた設計で戻した。

指摘（項目 4）: 履歴スキャンの要求が引き上げたレートで残高を補充すると、通常の要求がその
クレジットを使える。通常 2/s、引き上げ 4/s で、空のバケットに 750 ms 後に履歴の要求が入ると、残りの
2 トークンを通常の要求が使えてしまい、通常のレートを超える。

設計:

- ソースごとに 2 つのバケット。通常のバケット（`requests_per_second`。変更なし）と、引き上げの間だけ有効な
  総量のバケット（`bootstrap_requests_per_second`）。
- 引き上げの間、履歴スキャンの要求は総量のバケットだけから 1 つ取る。通常の要求は通常のバケットから
  1 つ取り、総量のバケットからも 1 つ取る（両方に残高があるときだけ入る）。通常の要求は自分のレートを
  超えず、履歴と通常の合計は総量を超えない。
- 引き上げの条件の外（フェンスが開いた後、夜間枠の外、設定なし）は、通常のバケットだけ。従来と同じ。
  総量のバケットは開始時に空から始まり、終了時に残りを捨てる。
- 引き上げの対象は、起動の kind 5 履歴スキャン（`bootstrap` の kind 5 の窓）だけ。承認の再確認など、
  他の段階は通常の要求。
- 設定は起動時に検証する: 正、`requests_per_second` 以上、上限 4 以下（`MAX_BOOTSTRAP_REQUESTS_PER_SECOND`）。
  既定の `requests_per_second`（10）は上限より大きいので、有効にするには 4 以下を明示する。

| 試験 | 共有残高（当時の版） | 分けた残高 |
| --- | --- | --- |
| `ordinary_requests_cannot_spend_credit_the_history_scan_earned`（artemis。レビューアの 750 ms の例を実時間で） | 失敗（2 つ目の通常の要求が待たされない） | 成功 |
| `request_budget_tests::history_credit_after_750_ms_is_not_spendable_by_ordinary_requests`（同じ例を合成時計で） | 内部の型が無いため組めない | 成功 |
| `request_budget_tests::interleaved_admission_stays_within_both_budgets`（通常と履歴が両順序で貪欲に要求。通常は毎秒 2 + 初期 2 以下、合計は毎秒 4 以下） | 同上 | 成功 |
| `request_budget_tests::history_requests_use_only_what_ordinary_traffic_leaves_of_the_total` | 同上 | 成功 |
| `request_budget_tests::outside_the_boost_only_the_ordinary_bucket_exists`（設定なし相当と判断が同一） | 同上 | 成功 |
| `request_budget_tests::the_boost_starts_empty_and_drops_its_credit_when_it_ends` | 同上 | 成功 |
| `interleaved_requests_keep_both_budgets`（artemis。3 スレッド 2 秒の実時間） | 成功（競合に依存） | 成功 |
| `bootstrap_requests_per_second_is_off_by_default_and_validated`（上限 4、既定 10 は不可を追加） | 上限が無く失敗 | 成功 |
| `bootstrap_rate::*`（フェンスと夜間枠の中だけ、どちらの終端でも戻る、未設定は不変） | 成功 | 成功（総量 4） |
| `bootstrap_rate::other_stages_keep_their_own_rate_while_the_history_scan_is_open`（手動の照合が `requests_per_second` を超えない） | — | 成功 |

#### 指摘（項目 B）: 引き上げの条件の判定と受け付けが 1 つの区間ではなかった

条件（フェンスが未了、かつ夜間枠の中）の判定をロックの前で行い、切り替え（`follow`）と受け付け
（`admit`）がそれぞれ別にロックを取っていた。呼び出しが「オフ」を読んで止まっている間に、スケジューラが
引き上げを始めると、その呼び出しが古い読み取りで切り替えを上書きし（総量のバケットを無効にして
クレジットを捨てる）、通常のクレジットだけを使って総量を払わずに通る。夜間枠の終わりでは逆に、
古い「オン」が終了後に総量のバケットを再び有効にする。期限の確認もロックの外に出ていた（当時の版 では内側）。

修正: 時刻の取得、期限の確認、条件の判定、切り替え（総量のバケットの有効化・無効化とクレジットの
リセット）、補充と引き落としを、1 つのロックの中で行う（`RateLimits::follow_boost`、`acquire_request`）。
`changed` もロックの中で呼ぶので、切り替えの通知は切り替えの順になる（条件と通知の関数は
この制限を呼び返してはならない）。イベントの受け付けも、期限の確認を時刻と同じロックの内側に戻した。
runbook に、総量が先着順で、重なった通常の要求は引き上げの終わりまで待たされうることを 1 文で足した。

| 試験 | 当時の版 | 修正後 |
| --- | --- | --- |
| `a_stale_off_sample_does_not_switch_the_boost_off_again`（条件の読み取りで止めた呼び出しの間に、スケジューラが引き上げを開始） | 失敗（切り替えの通知が `[true, false]`。古い「オフ」が上書きした） | 成功（`[true]`） |
| `a_stale_on_sample_does_not_switch_the_boost_on_again`（夜間枠の終わり） | 失敗（`[true, false, true, false]`。古い「オン」が再有効化した） | 成功（`[true, false]`） |
| `request_budget_tests::*`（合成時計） | 成功 | 成功（そのまま） |

試験は条件の関数の呼び出しを一時停止させる。修正後は、その関数がロックの中で呼ばれるため、止まっている間
スケジューラの `observe` はロックを待つ。どちらの場合も結果は同じになるよう、待ち時間を置いて確認している。

最初の実装の試験は、共有残高で通ってしまうものが多かった（逐次のハンドルか、「何かしら待たされる」だけの
確認）。上の表の最初の行がレビューアの例で、共有残高では失敗する。

### Minor: ライブのヒントの上限と、上限を超えたときの影響

ヒントはソースごと・プロセスごとに 1,024 件、期限は 1 日（日次照合が exact ID で取得するまでの目安）。
上限に達して期限切れが無いとき、新しい ID はヒントに入らない。その ID は通常の取りこぼしと同じに
扱われ、毎時照合（と `watchdog`）が再接続する。ただし掃引は exact ID で取得するので、不正なら
そこで永続の記録が書かれ、次の毎時照合では除外される。つまり上限を超えた影響は、その ID ごとに
1 回余分な再接続になるだけ。壊れたフレームを大量に送る relay でも、ヒントのメモリは有界で、
ログは 2 の冪の回数だけ。

### 残る前提

- ヒントは再起動で消える。再起動後の最初の毎時照合が、同じ ID で 1 回だけ再接続する。
