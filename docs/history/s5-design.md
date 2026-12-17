# S5 WebUI 設計と試験の一覧

状態: 事前レビュー（CHANGES_REQUIRED）への対応を反映した版。**本文と §10（確定した仕様）が食い違う場合は §10 が優先する**。末尾 §11 に指摘ごとの対応表。根拠は `docs/plan.md`（§2 C9・§4 S5 と関門・§10.9〜§10.11）、`docs/api.md`、`docs/query-grammar.md`（v2）、`tests/query-vectors.json`（grammar_version 2）、`docs/s3r-live-optin-design.md` の S5 の節、`crates/argus-serve/src/{web,http}.rs`、S4 の `docs/api.md`（argus-s4 の worktree を読むだけ）。計画と食い違えば計画（§10）が優先する。

## 0. オーナー向けの要点

- **フレームワーク**: Svelte 5（SvelteKit は使わない）＋ Vite ＋ TypeScript の単一ページ。実行時の依存は 0。理由は §2。
- **画面**: 1 つの URL `/` に、検索欄・チップ・詳細検索・結果・詳細・保存した検索を載せる。検索式は URL の `#` の後ろに置く（サーバのログに検索語が出ない）。構成は §3。
- **リアルタイム**: 「リアルタイム」のスイッチを入れたときだけ、式に `live:true` を付けて WebSocket を購読する。結果の取得とページ送りは HTTP。 v3 で変更: 新しい順の検索は REQ 1 本で初回結果と新着を受け取り、スイッチは「EOSE で止めるか」だけを決める（既定は受け取る）。関連度順も v3 §5 から一度きりの REQ（[v3-ui-design.md](v3-ui-design.md) §2・§5）。
- **埋め込み**: `web/` を Node でビルドし、圧縮済みのファイルと一覧を `crates/argus-serve` が `include_bytes!` で取り込む。`cargo build` に Node は要らない（Node が無ければ「UI 未ビルド」の代替ページが入る。公開用の Docker のビルドと CI は本物の UI を入れ、入っていなければ失敗させる）。構成は §6。
- **公開の経路**: Traefik に「`/assets/` の GET」と「`/favicon.svg`」の 2 つの経路を足す。Argus 用のファイルだけを変える。
- **意味検索（S4）**: つまみ・mode・似た投稿・プロフィール検索は、部品と契約の型だけ作り、「まだ使えない」の表示に固定する。有効にする条件は §1.2。

## 1. 範囲と入れないもの

### 1.1 入れるもの（C9）

検索、演算子のチップ、詳細検索フォーム（検索式と往復できる）、結果の一覧、ページ送り（C24）、詳細、リアルタイム（`live:true`）、保存した検索（localStorage）、書き出し（JSON・CSV）、スマートフォン幅、日本語の表示、キーボード操作と a11y、エラーの表示（400/409/422/429/503・partial・WS の各 CLOSED）。バイナリへの埋め込みと配信（`web.rs`）、Traefik の経路、`web/` の試験（Vitest と Playwright）。

### 1.2 入れないもの・差し込み口だけのもの

| 項目 | S5 の扱い | 有効にするとき |
| --- | --- | --- |
| 意味のつまみ（`weight` 0〜100） | スライダー部品と `weight?: number` の型だけ。無効で「準備中（意味検索は公開後）」の表示。HTTP の本文に `weight` を載せない | S4 が main に入った後。NIP-11 か `/api/similar` の 404/422 の有無で出し分けず、**ビルド時のフラグ `FEATURE_SEMANTIC`**（既定 false）で切る。理由: 実行時の自動判定は S3 のサーバが `mode:semantic` を 422 で返すので誤検出しやすい |
| mode の切り替え（keyword/hybrid/semantic） | 分割ボタン。keyword のみ有効で、残りは無効＋説明 | 同上 |
| 似た投稿 | 詳細の中のボタン（無効）。`POST /api/similar {id,q?,limit?,cursor?}` の型だけ | 同上。422 `unavailable_seed` の表示も同時に |
| プロフィールの検索 | タブ「投稿｜プロフィール」のうちプロフィールは無効。`POST /api/profiles` は呼ばない | 同上 |
| ranking・partial・coverage | 型と表示部品は作る（応答に含まれていれば出す。S3 では出ないので試験は fixture の応答で行う） | 同上 |
| Search API の変更・サーバの検索ロジック | 触らない。`web.rs`・`http.rs` の asset 配信まわりの最小の変更だけ（§6.3） | — |
| 署名の検証、プロフィール（kind 0）の自動取得、リプライの木、返信・投稿 | 入れない（読み取り専用のリレー） | — |
| 外部のフォント・分析 | 入れない（CSP で禁止、§7）。画像だけは例外で、アイコン・バナー・本文の画像のプレビューを https で読み込む（§7.2、設定で止められる） | — |

契約は S4 の `docs/api.md`（`/api/similar`・`/api/profiles`、応答の `ranking`/`partial`/`coverage`、body の `weight`）に合わせて型を書く。S4 の入った main へ rebase するときは `just check` と画面試験をやり直す（計画 §4 S5）。

## 2. フレームワークの提案

### 2.1 提案: Svelte 5 + Vite + TypeScript（SvelteKit なし）

- **状態の三方向の同期**（検索式の文字列 ↔ チップ ↔ フォーム）が中心の画面。Svelte 5 の `$state`／`$derived` で「文字列を唯一の元にして、AST・チップ・フォームを派生させる」形が素直に書ける。
- **注入に強い**: テンプレートの `{x}` は常に text として入る。危険な `{@html}` を ESLint（`svelte/no-at-html-tags`）で禁止し、CI で `innerHTML` の grep も行う（§5.6）。
- CSS は Vite がファイルに抽出する。インラインの `<style>`・`style=""` 属性が要らず、CSP を `style-src 'self'` にできる。動的な値は `style:` ディレクティブ（CSSOM 経由で CSP の対象外）か CSS の変数・class で扱う。
- ルーターは不要（`#` の中の状態だけ）。SvelteKit は SSR・ルーティングが不要で、依存と生成物が増えるので使わない。

比較: Preact（約 4 KB gz のランタイム）は小さいが、三方向の同期を `useEffect` で書くと更新の順序の不具合を作りやすい。バンドルの予算（下記）を Svelte で超えたら Preact＋signals に切り替える。切り替えが効くよう、`web/src/lib/`（文法・API・WS・bech32・保存）は**フレームワークに依存しない純粋な TS** にして、画面は薄く保つ。

### 2.2 大きさの目安と予算

数字は経験則による**未測定の見積もり**。最初の足場（空の画面＋検索だけ）で測り、このファイルに実測を追記してから進める。

| 項目 | 見積もり | 予算（CI で強制） |
| --- | --- | --- |
| Svelte の実行時 | 約 10〜15 KB gz | — |
| 自前の TS（文法の直列化・API・WS・bech32・保存・CSV） | 約 20〜30 KB gz | — |
| 画面とチップ・フォーム | 約 15〜25 KB gz | — |
| **JS の合計（初期読み込み）** | 約 50〜70 KB gz | **≤ 90 KB gz** |
| CSS | 約 6〜10 KB gz | ≤ 15 KB gz |
| 埋め込みの合計（identity＋gz＋br の 3 本を含む） | 約 0.5 MB | ≤ 1.5 MB（バイナリの増分） |

予算の超過は `web/scripts/budget.mjs` が失敗させる。重い部品（CSV・書き出し・保存した検索の管理）は動的 import で分割し、初期の JS に入れない。

### 2.3 依存の数・ライセンス・再現性

- **実行時の依存は 0**（バンドルに入る外部のコードは Svelte の実行時だけ）。nostr のライブラリは使わない。理由: CLOSED の意味づけ（§5.3）を自分で持ちたく、必要な機能（REQ・CLOSE・EVENT/EOSE/CLOSED/NOTICE の読み取り、bech32 の npub/note/nevent）が小さい。bech32 は自前の約 60 行で、NIP-19 の公開ベクトルで試験する。
- **開発時の依存**: `svelte`、`vite`、`@sveltejs/vite-plugin-svelte`、`typescript`、`svelte-check`、`vitest`、`@playwright/test`、`eslint` と `eslint-plugin-svelte`、`typescript-eslint`。直接 9〜10 個、推移的に百数十個の見込み（実測して追記）。**すべて開発時のみ**で、出力に入るのは自前のコードと Svelte の実行時だけ。
- **ライセンス**: 全て MIT／Apache-2.0／ISC／BSD の見込み。`web/scripts/licenses.mjs`（`package-lock.json` を読む）で許可リスト（Rust の `deny.toml` と同じ方針: MIT・Apache-2.0・BSD-2/3・ISC・0BSD・BlueOak・MPL-2.0・CC0・Unlicense・Zlib）に入るかを CI で確かめる。実行時にバンドルされる分の NOTICE は `web/dist/THIRD_PARTY.txt` に出し、`/THIRD_PARTY.txt` で配信する。
- **再現性**:
  - `package-lock.json` をコミットし、`npm ci --ignore-scripts` だけを使う。`engines` と `.node-version`（mise の `mise.toml` にも書く）で Node の版を固定。Docker は `node:<版>-bookworm-slim@sha256:…` のダイジェスト固定。
  - Vite は内容ハッシュのファイル名で、`build.rollupOptions.output` の名前を固定する。同じ入力で 2 回ビルドして `dist/manifest.json`（パスと sha256）が一致することを CI で確かめる（`web-reproducible`）。
  - **オフライン**: CI は `npm ci --offline --prefer-offline` を、事前に `npm ci` で温めた npm のキャッシュ（`~/.npm/_cacache`）に対して行う。Playwright のブラウザは `PLAYWRIGHT_BROWSERS_PATH` に固定して持つ。ネットワークの無いビルドは「キャッシュに無ければ失敗」とし、黙って取りに行かない。
  - `npm audit signatures` と `npm audit --omit=dev`（実行時の依存 0 を確かめる意味もある）を CI の警告として実行する。

## 3. 画面の構成

### 3.1 全体（デスクトップ）

```
┌──────────────────────────────────────────────────────────────────────┐
│ Argus   [検索式 ─────────────────────────────  ] [検索] [詳細検索]  │
│         ( ) 投稿 ( ) プロフィール(準備中)   ◻ リアルタイム  [保存]   │
│ チップ: [語 猫 ×] [OR (犬 | 鳥) ×] [投稿者 npub1abc… ×] [kind 1 ×]    │
│         [since 今週 ×] [ー除外 spam ×]   ⚠ 無視: language:ja         │
├──────────────────────────────┬───────────────────────────────────────┤
│ 結果 20 件 （世代 3） [書き出し▾] │ 詳細                                 │
│ ┌──────────────────────────┐ │ npub1abc… ・ 2026-12-06 09:12 JST       │
│ │ npub1abc… 12/06 09:12 kind1│ │ 本文（テキストのみ、URL はリンク）       │
│ │ 本文の先頭 3 行…   score  │ │ タグ: #猫 #写真                         │
│ ├──────────────────────────┤ │ [投稿者で絞る] [タグで絞る] [JSON]      │
│ │ …                         │ │ [似た投稿(準備中)] [nevent をコピー]    │
│ └──────────────────────────┘ │                                       │
│ [もっと見る]  深さ 20/200      │                                       │
└──────────────────────────────┴───────────────────────────────────────┘
 保存した検索 ▸（ドロワー）    接続: リアルタイム 受信中 / 再接続中 / 停止
```

### 3.2 スマートフォン（幅 320〜600）

```
┌──────────────────────┐
│ Argus        [☰保存] │
│ [検索式 ─────────  ] │
│ [検索] [詳細] ◻ ライブ│
│ ←[語 猫×][kind 1×]→  │  チップは横に流し、はみ出しは折り返し
├──────────────────────┤
│ 結果 20 件           │
│ ▢ npub1… 09:12       │
│   本文…              │
│ ▢ …                  │
│ [もっと見る]         │
└──────────────────────┘
 詳細・詳細検索フォーム・保存した検索は全画面のシート（<dialog>）
```

幅 900px 未満で 1 カラムにして、詳細はシートに切り替える。タッチの対象は 44px 以上。横スクロールを作らない（長い URL や文字列は `overflow-wrap:anywhere`）。

### 3.3 部品

1. **検索入力**: 通常の `<input type="search">`（contenteditable は使わない）。文字列が**唯一の元**。Enter で検索（IME の変換中は無視: `isComposing` と keyCode 229 を見る）。入力の 250 ms 後に `POST /api/query/parse` でチップを更新するだけで、検索は実行しない。パースの競合は連番で古い応答を捨てる。
2. **チップ**（演算子の見える化、§4.2）: 読み取りの派生表示＋操作（外す・編集）。構文エラー時は直前の有効なチップを薄く残し、エラー位置（span を UTF-16 の位置に変換）を入力欄の下に出す。
3. **詳細検索フォーム**（`<dialog>`）: 語（すべて）、いずれかの語（OR）、除外する語、フレーズ、投稿者（`from:` npub／hex／`name@domain`）、宛先・言及（`to:`）、返信先（`reply:`）、kind（複数）、タグ `t:`、期間（`since:`／`until:`。日付入力と「今日・昨日・N日前・今週・先週」）、含む（`has:` image/video/url）、サイト（`site:`）。「適用」で検索式を書き換える。式から表せない部分は「その他の式」の欄に原文のまま残す（§4.4）。`mode` は keyword 固定の表示（S4 の差し込み口）。
4. **リアルタイムの切り替え**: ヘッダのスイッチ。入れると式の `live:` を生成（§4.5）し、新着の購読を開く（§5.3）。NIP-11 の `search_live_opt_in` が false か `search_live_access` が `anyone` でないときは無効で理由を表示する。
5. **結果の一覧**: 1 件 = 投稿者の npub（短縮、全文は title と詳細）、日時（JST）、kind、本文の先頭 3 行（折りたたみ）、`t` タグ、スコア（既定は非表示。設定で表示）。`<ol>` ＋各項目はボタン（Enter で詳細）。
6. **ページ送り（C24）**: 「もっと見る」のボタン（無限スクロールにしない。a11y と、カーソルの 120 秒の期限を意識しやすくするため）。`next_cursor` が null で終了。取得の深さは 200 件で、到達したら「ここまで（取得の上限 200 件）」と表示。カーソルはメモリにだけ置き、URL・localStorage に出さない。
7. **詳細**: 本文の全文（text のみ）、タグ一覧、イベント ID（note と hex）、作成日時、生の JSON の折りたたみ（コピー）、操作（投稿者で絞る＝`from:<npub>` を式に足す、タグで絞る、nevent をコピー、似た投稿は無効）。kind 0 は `name`・`display_name`・`about` の文字列だけを長さを切って表示する。
8. **保存した検索**: localStorage（§7.3）。名前・式・保存日時。一覧から選ぶと式に入れて検索。名前の変更・削除・書き出し（JSON）・取り込み（JSON を検証して）。上限 100 件。
9. **書き出し**: 結果の JSON（`[{event,score}]`、サーバが返した署名済みの元イベントのまま）と CSV。対象は「読み込み済みの分」で、「残りも読み込んでから書き出す」ボタン（深さ 200 まで。カーソルの期限内に連続で取る。429 は待つ）を付ける。CSV の列: `id,pubkey,npub,created_at_iso_jst,created_at,kind,score,t_tags,content`。本文は引用して改行を保つ。**CSV 注入の対策**として、セルの先頭が `= + - @ タブ CR` のときは先頭に `'` を足す（JSON は対象外）。文字コードは UTF-8 と BOM あり（日本語の Excel 向け）で、BOM は設定で外せる。生成はブラウザの中だけ（Blob）。
10. **状態の表示**（§3.4）、**ヘルプ**（`?` でショートカットと演算子の早見表。演算子は検索文法の表から静的に作る）。

### 3.4 空・エラー・混雑・部分成功の表示

| 状況 | 表示 | 操作 |
| --- | --- | --- |
| 初期（式が空） | 例文（クリックで入力）と演算子の早見表 | — |
| 0 件 | 「該当する投稿がありません」と、式を緩めるヒント（OR の追加・期間の拡大）。理由（拒否・削除・失効のどれか）は出さない | 条件のチップを外す |
| 読み込み中 | スケルトン。`aria-busy`。100 ms 未満の読み込みでは出さない（ちらつき防止） | キャンセル（`AbortController`） |
| 400 `syntax` ほか構文 | 入力欄の該当位置に下線と説明（span）。検索は実行しない | 修正 |
| 400 `invalid_cursor`／409 `cursor_expired` | 「続きの有効期限（約 120 秒）が切れました」。表示済みの結果は残す | 「最初から検索し直す」（同じ式で 1 ページ目） |
| 409（再開できない世代） | 同上（理由つきで最初から） | 同上 |
| 413・415 | 通常は出ない（式の上限の検査で防ぐ）。出たら「式が長すぎます」か内部エラーとして | — |
| 422（`unsupported_*`・`live_requires_websocket`・費用超過・NIP-05 の解決不能・`result_too_large`） | `code` を日本語の固定文に写す。例: nip05 → 「この ID は解決できませんでした」。`live_requires_websocket` は UI のバグとして「技術詳細」に出す（§4.5 で防ぐので通常は出ない） | 式を直す |
| 429 | 「サーバの指定により、送信を一時停止しています。あと N 秒」（`Retry-After` の終了時刻まで毎秒減るカウントダウン。180 秒でも正しく減る）。自動の再試行は 30 秒以下の待ちだけで合計 2 回まで。それ以外は手動 | 「再試行」（待つ間も押せるが、送信は元の期限まで待つ） |
| 503（`busy`・reader の不調） | 「混み合っています。少し待ってから再試行してください」。指数バックオフの自動再試行は最大 2 回（1 s・3 s、ジッタつき）。以降は手動 | 「再試行」 |
| 408 | 「応答が間に合いませんでした」 | 「再試行」 |
| ネットワーク失敗・JSON でない応答 | 「接続できませんでした」。技術詳細に HTTP の状態 | 「再試行」 |
| **部分成功 `partial:true`**（S4 の応答。S3 では出ない） | 結果の上に「一部の結果です（意味検索を使えなかったため、キーワードの結果を表示しています）」。`reason` は固定語の写しで表す（`semantic_busy` など）。`coverage` があれば「意味検索の対象 x％」 | 続きのページ送りは同じ順位で続く |
| ライブの接続の問題 | ヘッダに「リアルタイム: 再接続中／停止（理由）」。結果の一覧は消さない | 手動の「再接続」 |

文言はすべて `web/src/lib/messages.ts` の 1 か所（日本語）にまとめる。サーバの `message` は「技術詳細」の折りたたみにだけ出す（text として）。拒否リスト・内部の状態・世代の細部（store_id）は出さない。`generation` の `batch` だけ、デバッグ用に詳細の末尾に小さく出す。

### 3.5 キーボードと a11y

- ランドマーク（`header`・`search`・`main`・`aside`）、先頭に「本文へ移動」のリンク。ページの言語は `lang="ja"`。
- ショートカット（入力欄・ダイアログ内では無効）: `/` 検索欄へ、`j`/`k` 結果の移動、`Enter` 詳細、`Esc` 詳細・ダイアログを閉じる、`l` リアルタイムの切り替え、`?` ヘルプ。`Ctrl/⌘+Enter` は検索欄で検索（IME の確定とは別）。
- チップの並びは roving tabindex（←→で移動、Delete/Backspace で外す、Enter で編集）。入力欄が空で Backspace を押したら最後のチップを**外さずに**選択（誤操作防止）、もう一度で外す。
- `<dialog>`（`showModal`）でフォーカスの閉じ込めと復帰。検索後は結果の見出しにフォーカスを移さず、`aria-live="polite"` の領域に「20 件を表示（続きあり）」を出す。エラーは `role="alert"`。ライブの新着は**一覧を勝手に動かさない**: 「新着 N 件」のボタンを出し、押したときに先頭へ差し込む（読んでいる最中に項目がずれない）。N の読み上げは 10 件ごとなど間引く。
- コントラストは WCAG AA、色だけで状態を示さない、`prefers-reduced-motion`・`prefers-color-scheme`（ライト・ダーク）に従う。ダイアログとシートはスマートフォンでも閉じるボタンを必ず出す。
- 日本語: システムのフォントのみ（`system-ui, "Hiragino Sans", "Noto Sans CJK JP", "Yu Gothic UI", sans-serif`）。Web フォントは読まない。`line-break: strict`、禁則と折り返し（`overflow-wrap:anywhere`）。日時は `Intl.DateTimeFormat('ja-JP',{timeZone:'Asia/Tokyo'})` で JST に固定（相対日付が JST 基準のため）。相対日付のチップには「今週 = 2026-12-07〜12-13（JST）」を補助の表示で出す（権威はサーバで、表示は目安）。

## 4. 検索式 ↔ チップ ↔ フォームの往復

### 4.1 原則

- **唯一の元は検索式の文字列**。サーバだけがパースする（`docs/api.md`）。TS は文法を**パースしない**。持つのは AST の型、AST → 文字列の直列化（正規形）、AST の編集（チップの追加・削除、フォームの適用、live の生成）、上限の事前検査だけ。
- 流れ: 文字列 → `POST /api/query/parse` → `{ast, canonical, warnings}` → チップ・フォームの表示。編集は「AST を変える → TS が直列化 → 文字列を差し替える → 再度 parse で確認」。直列化の結果がサーバの正規形と違うことが（表示で）ばれないように、**差し替えた文字列を必ず parse に通し、その応答の `canonical` を採用**する（TS の直列化は暫定。ずれは試験で検出）。

### 4.2 チップの対応

AST の型（`and`/`or` の `children`、`not` の `child`、`predicate`）の最上位の AND の子をチップにする。

| AST | チップ | 備考 |
| --- | --- | --- |
| `word`／引用（raw） | 「語 猫」／「フレーズ "猫 写真"」 | 原表記を保つ（NFKC をかけない） |
| `or` | 入れ子のグループ「いずれか: 犬｜鳥」 | 枝は個別に外せる。枝が 1 つになれば自動でグループを解く |
| `not` | 「除外: …」（子のチップに ー を付ける） | NOT の NOT は読み取り専用の「式」チップ |
| `from`／`to`・`mention`／`reply` | 「投稿者」「宛先」「返信先」 | `to` と `mention` は同義（正規形は `to:`）。値は npub なら短縮して title に全文 |
| `kind`、`t`、`has`、`site` | 各ラベル | `kind:01` → `kind:1` のように正規形で表示 |
| `since`／`until` | 「期間 …」 | 相対日付は相対のまま（v3 で変更: 文法 v3 で相対日付を廃止。画面が実行時に JST の日付へ直す。[v3-ui-design.md](v3-ui-design.md) §3） |
| `live` | 「リアルタイム」（トグルと連動） | チップを外す = スイッチを切る |
| `mode` | 「mode: keyword」 | keyword 以外は S4 まで警告 |
| 無視する拡張（`include:`・`language:`・`nsfw:`・`sentiment:`・`domain:`） | 灰色の「無視されます: language:ja」 | `warnings` の写し |

深い入れ子や、フォームで表せない形は 1 つの「式」チップ（読み取り専用）にして、「式として編集」を出す。

### 4.3 正規形と直列化

- 直列化の規則は `docs/query-grammar.md` の「上限と正規形」のとおり: 括弧ノードなし・同じ結合子を平坦化・必要な括弧だけ・項は半角空白・OR は ` OR `・引用の `"` と `\` をエスケープ・普通の語は原表記のまま（NFKC なし）・hex は小文字・数値は先行ゼロなし・日付はゼロ埋め・`0日前`→`今日`、`1日前`→`昨日`・同義語は `to:`。
- 生成できないものは生成しない: 普通の語として `OR` や先頭の `-` を持つ文字列は書けないので、フォーム・チップの入力でそのような語が来たら**自動で引用に変えず**（意味が変わるため）、「この語は引用で検索する意味になります。引用にしますか」と確認する。
- キー付きの値は、field の値と同じ字句になる場合だけ裸で書き、そうでなければ引用する。

### 4.4 往復の契約（試験の元）

`tests/query-vectors.json`（当時は `grammar_version: 2`。v3 §3 で 3。`valid` 25 件、`invalid` 39 件）を、Vitest が実際のサーバなしで読む（サーバとの照合は実バイナリの試験、§8）。

1. **直列化**: すべての `valid[i]` で `serialize(ast) === canonical`（この AST は `{type:"and"|"or"|"not"|"predicate"}` の JSON）。
2. **安定**: `serialize` の結果を実バイナリの `/api/query/parse` に通すと、同じ `ast`・同じ `canonical` が返る（冪等）。
3. **往復**: `valid[i].q` → parse → AST → チップへの分解 → チップを元に AST を組み直し → `serialize` が `canonical` と等しい（チップの分解で情報が落ちない）。
4. **フォーム**: AST → フォームのモデル → AST が等しい。**フォームで表せない部分は「その他の式」に原文のまま**保持し、適用しても意味が変わらない（不変条件: フォームを開いて何も変えず「適用」しても canonical が変わらない）。
5. **無効の式**: `invalid[i]` はチップを作らず、`code` と `span`（UTF-8 の byte）を UTF-16 の位置に変換して正しい文字に下線を引く（日本語・絵文字・結合文字を含む式で試験）。コードは 8 種（`syntax`・`invalid_live_placement`・`invalid_live_value`・`invalid_mode_placement`・`invalid_value`・`positive_required`・`unsupported_has_zap`・`unsupported_mode`）すべてに日本語の文言を持つ。未知の `code` は汎用の文言に落とす。
6. 追加の**性質試験**（fast-check は依存を増やすので使わず、乱数の種を固定した自前の生成器）: 語・フレーズ・OR・NOT・各キーの組み合わせを数千件生成し、(a) `serialize` の冪等、(b) 実バイナリの parse で `canonical` と一致、をまとめて検査する（後者は実バイナリの試験の中）。
7. 文法の版: `grammar_version` が TS の想定（当時 2、v3 §3 で 3）と違えば、チップを出さず「サーバの文法の版が合いません」で止める。ベクトルの `grammar_version` を TS の定数と比べる試験もある。

### 4.5 `live:` の生成の規則

申し送り（`s3r-live-optin-design.md` の S5）に従う。AST に対する純粋関数 `withLive(ast, on)` と `forHttp(ast)`。

- **付ける**: 既存の `live` の葉を**すべて除いて**から、根が `or` なら `and[ or, live:true ]`（直列化で `(a OR b) live:true`）、根が `and` なら子の末尾に足す、それ以外（単一の項）は `and[x, live:true]`。**文字列の単純な追記はしない**（`foo OR bar live:true` は OR の枝になり `invalid_live_placement`）。 v3 で変更: 修飾子は OR の枝の AND 項にも置け、式全体に効く（`foo OR bar live:true` は有効）。REQ には実行した式の末尾に ` live:true` を足す（[v3-ui-design.md](v3-ui-design.md) §2）。
- **置き換える**: 既存の `live:false` は `live:true` に置き換える（重複させない）。OFF にするときは `live` の葉を除く（`live:false` は書かない。HTTP に送らないためと、正規形を短くするため）。
- **入れ子**: `(foo (bar live:true))` のような括弧の中の live は平坦化されて最上位の AND の項になる。OR の枝・否定の下の live は元からエラー（サーバが返す）。UI は生成せず、入力で見つけたら「リアルタイムの指定は OR の枝や否定の中に置けません」と出す。
- **HTTP に送る式**: `forHttp(ast)` は live の葉をすべて除いて直列化する（HTTP は `live:true` も `live:false` も 422）。ほかの項は触らない。`"live:true"`（引用）は raw 本文の検索なので**除かない**。除いた結果が空（`live:true` だけ）なら検索を実行せず「検索語を入れてください」を出す。
- **WS に送る式**: `search` に `withLive(ast,true)` の直列化。全 filter が同じ式で、1 つの REQ に 1 filter だけ（複数 filter で true と false を混ぜると REQ 全体が `CLOSED invalid: inconsistent live setting`）。
- **上限の検査**: 生成の後に、事前検査（TS）→ 確定検査（`/api/query/parse`）の二段で行う。
  - TS の事前検査: 原入力 256 文字・1,024 UTF-8 bytes、演算子 5 個（キー付き各項・`OR`・単項の否定・括弧の組・**`live:`**）。`withLive` で括弧が 1 つ増え、live が 1 つ増えるので、元が 4〜5 個ならあふれる。
  - あふれるなら**スイッチを入れられず**、「リアルタイムを付けると演算子の上限（5 個）を超えます」を理由つきで出す（式は黙って変えない）。
  - TS の数え方は文法の表（上限の表）の写し。ずれたときのために、最終判定は常に parse API の応答（`invalid_value` など）。TS が通して parse が落とす場合は parse の結果を出し、TS が落として parse が通る場合は試験の失敗にする。
- **保存した検索の移行**: 保存データは `{v:2, q, g:2}`（文法の版）。`g` が無い・1 のものは、読み込み時に parse して、`live:true` を**普通の語**として含む場合に確認を出す（「旧版では live:true は語でした。語として残す（引用に変更）／リアルタイムとして使う」）。自動で opt-in に変えない。確認前の式は検索に使わない。

## 5. API の使い方

同一 origin のみ（CORS を使わない）。基準の URL は `location.origin`。WS は `wss://`（`http:` のときは `ws://`）。

### 5.1 HTTP

- `POST /api/query/parse`: `{q}` → `{grammar_version, ast, canonical, warnings}`。`Content-Type: application/json`（charset は付けない、付けるなら `utf-8` を 1 回）。入力は 16 KiB まで（式の上限で超えない）。
- （v3 §5 で変更: 画面の検索は WS の REQ だけになり、`/api/search` を使わない。[v3-ui-design.md](v3-ui-design.md#5-画面は-ws-の-req-と-count-だけhttp-は-nip-01-のフィルタも)）`POST /api/search`: `{q, limit?, cursor?}`。`q` は `forHttp(ast)` の結果。`limit` は NIP-11 の `default_limit`・`max_limit` と 100 の小さい方の範囲で、既定は 20（設定で 20/50/100）。応答 `{hits:[{event,score}], next_cursor, generation}`。S4 後は `ranking`・`partial`・`coverage`・`reason` を読む（あれば表示）。
- カーソル: 続きは同じ `q`（`forHttp` の結果が同一）に `cursor` を付けて送る。**式を変えたらカーソルを捨てて 1 ページ目から**。カーソルは 2,048 bytes 以下の opaque な文字列で、中身を解釈しない。120 秒の期限は表示用に 1 ページ目の確定から数えて「あと N 秒で続きが切れます」を出す（権威はサーバの 409）。
- 同時に走らせる HTTP は 1 本（新しい検索で前の `AbortController` を中止）。HTTP は 1 要求ごとに接続を閉じるので、キープアライブを前提にしない。
- 429 は `Retry-After`（秒）に従う。URL や body の検索語をログ・エラーメッセージに出さない。

### 5.2 NIP-11

起動時に `GET /`（`Accept: application/nostr+json`）を 1 回読み、メモリに持つ（保存しない）。使うのは `limitation` の `max_limit`・`default_limit`・`max_subscriptions`・`max_subid_length`・`max_message_length`・`search_live_opt_in`・`search_live_access`・`ws_max_lifetime`・`max_total_subscriptions`・`max_subscriptions_per_ip`。取れない・値が不正なときは安全な既定値（limit 20/100、live は無効）で動き、帯の上に非ブロックの注意を出す。**ページの `Accept` の振り分け**（NIP-11／WebUI）はサーバ側で、UI は `Accept: application/nostr+json` を明示して読む。

### 5.3 WebSocket（NIP-50）

UI の通常の検索・ページ送りは HTTP。WS は**リアルタイムの購読だけ**に使う（購読枠が 1,024 と小さいので、live を入れた人だけが枠を使う）。 v3 で変更: 新しい順の検索とその「もっと見る」は REQ、WS クライアントは rx-nostr（[v3-ui-design.md](v3-ui-design.md) §2）。WS クライアントは `web/src/lib/relay.ts` に自前で書く（REQ・CLOSE・受信の `EVENT`/`EOSE`/`CLOSED`/`NOTICE`）。

**REQ**: `["REQ", subId, {"search": withLive(ast,true の直列化), "limit": L}]`。`subId` は `argus-<乱数>`（`max_subid_length` 以内）。最初の接続のときの `L`: すでに HTTP で 1 ページ目を持っているので **`limit:0`**（初回の EVENT を省く。新着だけ受ける）。再接続のときの `L` は §5.3.2。

#### 5.3.1 CLOSED と閉じ方の写し

| 受信 | 分類 | 動作 |
| --- | --- | --- |
| `EVENT` | 新着 | `id` で重複を除き、バッファへ（上限 500。超えたら古い方を捨て「取りこぼしの可能性」を表示）。署名は検証しない（読み取り専用の表示）。構造（`id` 64 hex・`pubkey`・`kind` 数値・`created_at`・`content` 文字列・`tags` 配列）を検査し、不正は捨てて数える |
| `EOSE` | 購読の確立 | 状態を「受信中」に |
| `CLOSED` `live updates require live:true` | **一度きりの検索の正常完了** | 失敗にしない。**再送しない**。（UI の live 購読は常に `live:true` なので通常は来ない。`relay.ts` は一度きりの REQ も扱え、この理由は成功として返す） |
| `CLOSED` `error: connection lifetime reached; please reconnect`（S4 の契約。S3 は CLOSED を送らず 1001 のみ） | 計画された寿命 | 待たずに再接続（ジッタ 0〜2 秒） |
| `CLOSED` `error: live delivery interrupted; please re-subscribe` | O1 の待機超過（S4 の契約の形） | 再購読（§5.3.2）。ジッタつき |
| `CLOSED` `error: subscription limit`／`client subscription limit`／`connection subscription limit`／`subscription memory limit`／`subscription output limit` | 枠・メモリ・出力の超過 | **自動で再試行しない**。「リアルタイムの枠がいっぱいです」を出し、30 秒後から手動の再試行を許す |
| `CLOSED` `error: initial search worker unavailable` | サーバの一時的な異常 | バックオフで最大 3 回 |
| `CLOSED` `invalid: …`（`inconsistent live setting` など）・`unsupported: …` | UI の不具合か未対応 | 失敗の表示（技術詳細に理由）。再試行しない |
| `CLOSED` その他 | 未知 | `error:` は一時扱い（バックオフ 3 回）、それ以外は失敗表示 |
| `NOTICE` | 情報 | 技術詳細のログ（画面には出さない） |
| Close 1001 | 寿命・無通信 300 秒・過負荷の受付超過・O1 | 再接続（§5.3.2）。理由の文字列は S3 と S4 で違う（`connection lifetime reached`、`live delivery interrupted; please reconnect`）ので、**理由に依らず同じ扱い** |
| Close 1008 | レート（理由欄は空） | 自動の再接続を 60 秒止める。「操作が速すぎます」 |
| Upgrade の 503 `busy`／426／400 | 接続枠・設定 | バックオフ。400/426 は設定不良として停止 |
| 接続の失敗・不意の切断 | ネットワーク | バックオフ |

#### 5.3.2 再接続と再購読

- バックオフ: 1 s → 2 s → 4 s … 最大 30 s、全体に 50〜100% のジッタ。**10 分に 8 回を超えたら自動を止め**、手動のボタンにする（再接続の嵐を作らない。サーバ側は IP ごとのレートがある）。成功して 60 秒続いたら回数を戻す。
- 寿命の 1001 は約 1 時間ごとの通常事象で、接続ごとの期限は `ws_max_lifetime` の 90〜100% に散る。UI は購読を保持していた REQ を**新しい接続で送り直す**。
- 再購読の `limit` は、切断前の最新の `created_at`（`lastSeen`）を覚えておき、**`limit` に NIP-11 の `max_limit` 以内の小さな値（既定 50）**を付けて送る（`limit:0` では空白を補えない）。初回結果は `id` で重複を除く。受信した初回結果が**すべて `lastSeen` より新しく**、かつ `limit` 件に達したら、空白が履歴を超えた可能性がある。このときは「取りこぼしの可能性があります」を出し、「通常の検索で確かめる」（同じ式を HTTP で 1 ページ目から取り直す）を提示する（`api.md` の「通常の HTTP 検索で補う」）。
- 複数のタブでそれぞれ接続すると IP ごとの購読枠（512）・接続枠を食うので、`BroadcastChannel` で**リーダーを 1 タブにして共有する案は入れない**（複雑。後で必要なら）。代わりに、タブが非表示（`visibilitychange`）になって 60 秒たったら購読を閉じ、表示に戻ったら再購読する（枠の節約。再購読の初回結果が空白を補う）。この動作は設定で切れる。
- 親の画面（検索・フィルタ）が変わったとき、リアルタイムを切ったとき、ページを離れる（`pagehide`）ときは `CLOSE` を送ってから閉じる。式を変えた場合は古い購読を**先に閉じてから**新しい REQ を送る（同時に 2 本持たない。接続あたり 8 本の枠と、置き換え時の予約の扱いを避ける）。
- WS のコマンドは接続ごとに毎分 600・burst 64 で、超えると 1008。UI は式の変更ごとの REQ を 400 ms にまとめる（debounce）。

#### 5.3.3 新着の表示

新着は「新着 N 件」のバッファに溜め、ボタンで先頭に差し込む（§3.5）。差し込んだ後、HTTP のページの `hits`（スコア順）と `created_at` の降順の新着が混ざるので、**新着は一覧の先頭に別の見出し（「新着」）のグループとして**置く。スコア順の並びに混ぜない。上限 200 件。

### 5.4 本文・npub の表示の安全（HTML の注入を防ぐ）

- 本文・タグ・プロフィールの文字列は**常にテキストとして**描画する。`{@html}`・`innerHTML`・`outerHTML`・`insertAdjacentHTML`・`document.write`・`eval`・`new Function` を禁止（ESLint と CI の grep。`web/src` と生成物の両方）。
- リンク化: 本文から `https?://` の URL だけを検出し、`new URL()` で解析して `http:`／`https:` のみ許可。`<a href rel="noopener noreferrer nofollow ugc" target="_blank">` で、表示は元の文字列（ホスト名を偽装する Unicode は Punycode を併記する）。`javascript:`・`data:`・`nostr:` はリンクにしない（テキスト）。画像は https の URL だけをサムネイルとして表示する（`loading=lazy`・`referrerpolicy=no-referrer`・固定の枠。http は https に読み替え、読み込みに失敗したらリンクだけを残す。NIP-92 の `imeta` の `m`・`dim`・`alt` を使い、NIP-36 の `content-warning` があればぼかす）。動画はリンクのまま。画像サーバには閲覧者の IP が伝わるため、設定「画像とアイコンを表示」で止められる（CSP は `img-src 'self' data: https:`）。
- 制御用の双方向文字（U+202A〜202E、U+2066〜2069）、ゼロ幅、制御文字は、表示のときに可視の記号に置き換える（本文の見た目での偽装を防ぐ）。1 つの本文の表示長に上限（詳細は全文だが 200 KB を超えたら切る）。
- npub・note・nevent は自前の bech32 でエンコードし、`textContent` で出す。`from:` の値にする際は検索式の字句に使える形だけ（npub か 64 hex）。検索式に入れる文字列は常にサーバの正規化に任せ、TS で NFKC をかけない。
- kind 0 の JSON は `JSON.parse` の例外を捕まえ、文字列の項目だけ使い長さを制限する。`picture`・`banner` は https の画像としてだけ読み込み（http は https に読み替え、ローカルのホストや私用のアドレスは使わない）、`website` はリンクにする（表示はホストを省略せず、パスだけ短くする）。
- URL の `#` から読む式は、検索欄に text として入れるだけで、実行は利用者の操作（または初回の読み込み時の 1 回の自動検索）。 v3 で変更: 共有リンクを開くと読み込み時に 1 回実行する（[v3-ui-design.md](v3-ui-design.md) §1）。

## 6. バイナリへの埋め込み

### 6.1 方針と手順（Node を cargo に要求しない形）

```
web/                 Svelte のソース、package.json、package-lock.json
web/scripts/pack.mjs vite build の後に br・gz を作り、manifest を書く（Node の zlib だけ）
web/dist/            出力（git 管理しない）
crates/argus-serve/build.rs  web/dist があれば取り込み表を生成（Rust のみ）
crates/argus-serve/src/web.rs 配信
```

1. `just web-build`: `cd web && npm ci --ignore-scripts && npm run build`（`vite build` → `scripts/pack.mjs`）。出力は `web/dist/`（`index.html`、`assets/<name>.<hash>.js|css`、`favicon.svg`、`THIRD_PARTY.txt`、`manifest.json`）。各ファイルに `.br`（Brotli 品質 11）と `.gz`（gzip 9）を並べる。
2. `crates/argus-serve/build.rs`（新しい依存なし）が `web/dist/manifest.json` を読み、`$OUT_DIR/web_assets.rs` に `static ASSETS: &[Asset]`（パス・Content-Type・ETag・3 種のバイト列を `include_bytes!` した）を生成する。`cargo:rerun-if-changed=../../web/dist`。
3. `web/dist` が無い場合: 「UI がビルドされていません」の 1 枚の HTML を代わりに入れて、`cfg(argus_web_stub)` を立てる。これで **`cargo build`/`cargo test`/`just check` は Node なしで通る**。環境変数 `ARGUS_REQUIRE_WEB=1` のときは `web/dist` が無ければ build.rs が失敗する。公開用の Docker のビルドと CI のリリース相当のジョブは常にこれを立てる（スタブの本番混入を防ぐ）。
4. `Dockerfile` に Node のステージを足す: `FROM node:<固定>@sha256:… AS web` → `npm ci --ignore-scripts` → `npm run build` → 次の Rust のステージへ `COPY --from=web /web/dist web/dist`。`ARGUS_REQUIRE_WEB=1`。
5. 代替案と不採用の理由: (a) `build.rs` から `npm` を呼ぶ → Node を cargo に強いる・ネットワークを引く・再現性が悪い。(b) `web/dist` を git に入れる → 差分がバイナリで膨らみ、レビューできない（採用しない。ただし判断を求める → §9）。(c) `rust-embed`/`include_dir` → 新しい依存と機能の重複（build.rs で足りる）。
6. バイナリの増分は圧縮 3 本を含め ≤ 1.5 MB の予算（§2.2）。`just check` のスタブ・本番の両方の経路を試験する（§8）。

### 6.2 配信の規則（`web.rs`）

| 項目 | 規則 |
| --- | --- |
| パスと対象 | `GET /`（NIP-11 の `Accept`・WebSocket の Upgrade でないとき）→ `index.html`。`GET /assets/<hash つきの名前>` と `GET /favicon.svg`、`GET /apple-touch-icon.png`、`GET /og.jpg`、`GET /THIRD_PARTY.txt`。それ以外は 404。**SPA の戻り先は `/` だけ**: 検索式は `#` の中なので、深いパスの戻り先（`/anything` → index.html）は**作らない**（API・NIP-11 と曖昧になり、`/api/` の未提供パスが HTML になるのを防ぐ） |
| Content-Type | `text/html; charset=utf-8`、`text/javascript; charset=utf-8`、`text/css; charset=utf-8`、`image/svg+xml`、`text/plain; charset=utf-8`。`X-Content-Type-Options: nosniff` |
| 圧縮 | `Accept-Encoding` の `br` → `gzip` → identity の順で選ぶ（q 値と `identity;q=0` を解釈）。`Content-Encoding` と `Vary: Accept-Encoding` を付ける。`Content-Length` を付ける。圧縮はビルド時のみで、実行時に圧縮しない（CPU を使わない） |
| キャッシュ | `/assets/…`: `Cache-Control: public, max-age=31536000, immutable`。`index.html`・`favicon.svg`・`apple-touch-icon.png`・`og.jpg`・`THIRD_PARTY.txt`: `no-cache`（`ETag`＝内容の sha256 の先頭、`If-None-Match` で 304）。**API・NIP-11・エラーは今のまま `no-store`** |
| ハッシュ | ファイル名のハッシュは内容から。`index.html` が参照する `/assets/…` が存在することをビルド時（`pack.mjs`）と起動時の試験で確かめる |
| セキュリティの見出し | `index.html` と全アセットに §7.1 の CSP ほかを付ける（`index.html` で効く。アセットにも付けて害はない） |
| メソッド | GET のみ。HEAD は 405 のまま（今の挙動を変えない）か、GET と同じ見出しで本文なし（判断を求める、§9）。`OPTIONS /` は現状どおり CORS の 204 |
| 404 | `Cache-Control: no-store`、本文なしか短い text。HTML の戻りを返さない |
| メトリクス | 既存の HTTP のメトリクスの枠に収める。配信のアクセスはパスをラベルに入れない（ハッシュ付きの名前の濃度爆発を避ける） |

### 6.3 コード上の変更点（実装のとき）

- `web.rs`: `asset(path, headers) -> Option<WebAsset>`（media・body・`Content-Encoding`・`Cache-Control`・`ETag`・`Vary`）。生成された表（`include!(concat!(env!("OUT_DIR"), "/web_assets.rs"))`）を引く。
- `http.rs` の `asset()`（`http.rs:583`）と `response()`（常に `no-store` の固定。`http.rs:736`）: 静的アセットのときだけ見出しを上書きできる最小の分岐を足す。**`/` の NIP-11 と WS の優先順位、および API・エラーの `no-store` は変えない**。変更は asset 配信の呼び出しまわりに限る（範囲が `web/` と `web.rs` だけという計画の約束との差分なので、レビューで確認する、§9）。
- `GET /` のうち `Upgrade` なしで NIP-11 の `Accept` でないものだけを UI にする（現状の振り分けを保つ）。ブラウザの通常のナビゲーションの `Accept: text/html,…` は UI になる。

### 6.4 Traefik の経路（`deploy/traefik-http.public.yaml`、Argus 用だけ）

静的な配信は API の経路と **middleware も上限も別**にする（D39）。詳細は §10.1。

- 新しい独立のルーター `argus-static`（`parentRefs` なし、`priority: 10015`）: `Host(search.yabu.me) && Method(GET) && (PathPrefix(/assets/) || Path(/favicon.svg) || Path(/apple-touch-icon.png) || Path(/og.jpg) || Path(/THIRD_PARTY.txt) || (Path(/) && !HeaderRegexp(Accept, nostr\+json) && !HeaderRegexp(Upgrade, (?i)^websocket$)))`。middleware は専用の `argus-static-inflight`（`inFlightReq` 8）。サービスは既存の `argus-public-http`。`accessLogs: false`・`tracing: false`。
- NIP-11（`Accept: application/nostr+json` の `GET /`）・`OPTIONS /`・2 つの POST API は従来の `argus-http`（`argus-http-inflight` 16）のまま。HTML の `GET /` だけが静的の側に移る。
- HEAD・その他のメソッド・公開していないパス・別の Host は、どのルーターにも合わず従来の閉鎖経路（`traefik-closed.yaml`）に落ちる。**HEAD の 405 は、サーバに直接つないだときの応答**（`/` は 405、未提供のパスは 404）で、公開経路は HEAD を通さない。HEAD の経路は足さない。
- 共有の Traefik の他のホストに触れない。公開の適用は S6／運用担当。

### 6.5 ビルドと CI

- `justfile` に `web-install`・`web-build`・`web-test`（Vitest）・`web-e2e`（Playwright）・`web-check`（svelte-check・ESLint・予算・ライセンス・再現性）を足す。`just check` は従来どおり Node 不要（スタブで通る）。`just check-all`（または `just check` の後ろの別の入り口）が `web-check` と `web-e2e` を含む。
- CI のジョブ（分ける）: (1) `rust`（Node なし。スタブで `cargo test`）、(2) `web`（Node 固定、`npm ci --offline`、Vitest、予算、ライセンス、2 回ビルドの同一性）、(3) `e2e`（`ARGUS_REQUIRE_WEB=1` で実バイナリをビルド → Playwright で実バイナリに対して画面試験。`tests/e2e/run.sh`・`fixture.rs` の既存の流れに合わせる）。
- 成果物の版: `manifest.json` の sha256 の連結をビルドの識別子としてバイナリに埋め込み（`/THIRD_PARTY.txt` の隣、あるいは起動ログ）、デプロイ後に「配信中の UI が意図したビルドか」を確かめられるようにする。

## 7. 安全

### 7.1 CSP とヘッダ

`index.html`（と全アセット）に:

```
Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self';
  img-src 'self' data: https:; font-src 'none'; connect-src 'self' wss://search.yabu.me;
  base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none';
  manifest-src 'none'; worker-src 'none'; upgrade-insecure-requests
Referrer-Policy: no-referrer
X-Content-Type-Options: nosniff
Cross-Origin-Opener-Policy: same-origin
Cross-Origin-Resource-Policy: same-origin
Permissions-Policy: camera=(), microphone=(), geolocation=(), interest-cohort=()
```

- `connect-src 'self'` だけでは古い Safari・Firefox で同一 origin の `wss:` を許さない実装がある。公開のホスト名を **`[serve].public_origin`（新しい任意の設定）から組み立て**て CSP に入れる案を推す（ビルド済みのバイナリにホスト名を固定しない）。設定が無いときは `'self'` のみ。S3R の設定の追加に当たるので承認を求める（§9）。ローカル（Playwright）は `ws://127.0.0.1:…` を許す設定で試験する。
- `script-src 'self'` のみ（`unsafe-inline`・`unsafe-eval` なし）。`index.html` にインラインのスクリプト・スタイルを書かない（Vite の preload の polyfill も無効にする。対象ブラウザは近年の evergreen）。`frame-ancestors 'none'` で埋め込みを拒む。`data:` は画像（`img-src`）だけで、保存用の SVG のアイコンなどに限る。`https:` も画像だけで、アイコン・バナー・本文の画像のプレビューに使う。
- `target="_blank"` のリンクは外部サイトを開くだけで、Argus からの参照元（`Referer`）は `no-referrer` で消える。

### 7.2 外部への通信

ページの読み込みと実行中に**外部のホストへ通信しない**（フォント・分析・CDN・ソースマップの外部参照なし）。例外は画像だけ: 設定「画像とアイコンを表示」（既定で有効）が有効なとき、kind 0 の picture・banner と本文の画像を、投稿者が指定した画像サーバから https で直接読み込む（`referrerpolicy=no-referrer`・遅延読み込み。画像サーバには閲覧者の IP が伝わる。画像のプロキシは無い）。設定を切れば外部へは何も送らない。CSP の違反は Playwright で検出する（`securitypolicyviolation` と、リクエストの先を監視して `self` 以外があれば失敗）。

### 7.3 localStorage に置くもの

| キー | 中身 | 備考 |
| --- | --- | --- |
| `argus.v2.saved` | 保存した検索 `[{id,name,q,g,createdAt}]`（≤100 件、各 `q` ≤ 1,024 bytes） | 利用者が明示した操作のときだけ書く。`g`＝文法の版 |
| `argus.v2.prefs` | 件数（20/50/100）、スコアの表示、BOM、非表示のタブでの購読の停止、テーマ | 値は列挙・数値のみ |

**置かないもの**: 検索の履歴（自動では残さない。「履歴を残す」は別の明示の設定で、既定オフ。まず入れない案）、取得した投稿・プロフィール・npub、カーソル、NIP-11 の写し、エラーの内容。読み出した値はスキーマで検査し（型・長さ・件数）、壊れていたら捨てて空にする（例外を投げて画面を壊さない）。シークレット・プライベートモードなどで localStorage が使えないときは、メモリだけで動き、保存系の操作に理由を表示する。「全データの削除」ボタンを設定に置く。`sessionStorage`・IndexedDB・Cookie・Service Worker は使わない。

### 7.4 拒否リスト・非公開の情報・ログ

- 検索結果から文書が除かれた理由（削除・失効・拒否・墓標・ブロック）を UI は**推測も表示もしない**。0 件の文言は理由に触れない。エラー文はサーバが返す固定の `code` から決まる日本語に写し、サーバの内部の状態・世代の `store_id`・reader の状態は出さない。
- ブラウザの `console` に検索語・式・投稿の本文・npub・カーソルを出さない（本番ビルドでは `console.*` を除去、または固定のラベルだけ）。例外の報告の送信・テレメトリは無い。URL の `#` はサーバに届かない。API は POST で検索語が URL に出ない（`docs/api.md`）。Traefik は `accessLogs: false`。
- テスト・fixture の鍵・ID に実在の利用者のものを使わない（`tests/e2e/fixture.rs` と同じ合成データ）。本番・yabu.me には接続しない。

## 8. 試験の一覧

凡例: 層 = U（Vitest の単体）、P（Playwright、ブラウザ）、B（実バイナリ＝`argus serve` を fixture の索引で起動して配信・API・WS を通す）、R（Rust の試験）。「必須」は関門に出す。

### 8.1 成功条件（C9・C24・往復）

| # | 試験 | 層 | 内容・合格 | 必須 |
| --- | --- | --- | --- | --- |
| T1 | `vectors_serialize` | U | `valid` の全件で `serialize(ast)===canonical`（§4.4-1） | ○ |
| T2 | `vectors_roundtrip_chips` | U | 分解→組み直し→直列化が canonical と等しい（§4.4-3）。フォームも同様（-4）。「その他の式」の保持 | ○ |
| T3 | `vectors_server_stable` | B | 直列化した式を実バイナリの parse に通し、同じ `ast`・`canonical`（冪等、§4.4-2）。`invalid` の全件で code・span が一致 | ○ |
| T4 | `span_utf16` | U | byte の span を UTF-16 位置に（日本語・絵文字・結合文字・サロゲートペア）。下線の位置が正しい | ○ |
| T5 | `live_generation` | U | §4.5 の全部: 根が OR で `(a OR b) live:true`、`live:false` の置換、OFF で除去、括弧内の live の平坦化、OR の枝・否定の live は生成しない、`"live:true"` の引用は触らない、`forHttp` が live を除き空なら検索しない | ○ |
| T6 | `live_limits` | U＋B | §10.4 の境界: 4 演算子の AND ＋ live ＝ 5 で通る／根 OR の括弧を含めて 6 になれば不可、補助平面の 256／257 scalar、正規形の増加、葉数・深さ。TS と parse API の一致 | ○ |
| T7 | `search_basic` | P＋B | 式を入れて Enter で結果が出る。チップが出る。0 件・初期・読み込み中の表示 | ○ |
| T8 | `pagination_c24` | P＋B | 「もっと見る」で続き（重複なし・順序・同点の ID 昇順）、200 件で終了表示、`next_cursor:null`、式を変えると 1 ページ目から | ○ |
| T9 | `cursor_expired` | P＋B | 120 秒の経過（サーバの時計を進められる試験設定か、別の再起動で 409 `cursor_expired`）で「最初から検索し直す」の導線。表示済みの結果は残る | ○ |
| T10 | `form_roundtrip` | P | フォームで条件を作る → 式が更新 → 式の編集 → フォームに戻る。何も変えず適用で canonical が変わらない | ○ |
| T11 | `chips_edit` | P | チップを外す・編集・グループの枝の削除・OR グループの自動解除、キーボードで同じ操作 | ○ |
| T12 | `saved_searches` | P＋U | 保存・一覧・名前の変更・削除・上限 100・壊れたデータの無視・localStorage 不可。v1（`g` なし）で `live:true` の語の確認 | ○ |
| T13 | `export_json_csv` | P＋U | ダウンロードの内容、CSV の引用・改行・BOM、**CSV 注入**（`=cmd`・`+`・`-`・`@`・タブ）、JSON はサーバの元イベントのまま、「残りも読み込む」 | ○ |
| T14 | `detail_dialog` | P | 詳細のフォーカスと戻り、「投稿者で絞る」で式に `from:` が入る、kind 0 の表示 | ○ |
| T15 | `ime_input` | P | 変換中の Enter で検索しない、確定で検索（`compositionstart/end` の再現） | |
| T16 | `a11y` | P | `@axe-core/playwright` の違反ゼロ（dev 依存。追加の可否を §9 に）、キーボードだけで検索〜詳細〜書き出し、フォーカスの順序、`aria-live` | ○ |
| T17 | `mobile_layout` | P | 320・375・768・1280px のスクリーンショットで横スクロールなし、シートの開閉、タッチ対象 44px 以上 | ○ |
| T18 | `ja_rendering` | P | 長い日本語・長い URL・絵文字・RTL 制御文字の本文でレイアウトが崩れない、日時が JST | |

### 8.2 実バイナリでの配信・CSP・キャッシュ

| # | 試験 | 層 | 内容・合格 | 必須 |
| --- | --- | --- | --- | --- |
| T20 | `serve_index_and_assets` | B/R | `GET /`（`Accept: text/html`）→ 200 の `index.html`・CSP・`nosniff`・`no-cache`＋ETag。`/assets/<hash>.js` → `immutable`、正しい Content-Type。`If-None-Match` で 304 | ○ |
| T21 | `serve_dispatch_priority` | R/B | `Accept: application/nostr+json` → NIP-11、Upgrade → WS（8081）か 400（8080）、それ以外 → UI。**既存の NIP-11・WS・API の応答と `no-store` が変わっていない**（回帰） | ○ |
| T22 | `serve_encoding` | B | `Accept-Encoding: br`/`gzip`/`identity`/`identity;q=0`/`br;q=0`/未指定で期待の `Content-Encoding`・`Vary`・本文（展開して identity と一致） | ○ |
| T23 | `serve_404_no_spa` | B | `/nope`・`/assets/none.js`・`/api/unknown`・`/index.html` は 404（HTML を返さない）。`POST /` は 405 | ○ |
| T24 | `csp_no_violation` | P＋B | 通常の操作（検索・フォーム・書き出し・ライブ）の最中に CSP の違反ゼロ、インラインのスクリプト・スタイルゼロ。設定「画像とアイコンを表示」が無効なら外部ホストへのリクエストゼロ。有効なら外部への通信は https の画像（アイコン・バナー・本文の画像。`referrerpolicy=no-referrer`・遅延読み込み・ローカルのホストは読まない）だけ | ○ |
| T25 | `csp_blocks_injection` | P | 本文に `<img src=x onerror=…>`・`<script>`・`javascript:` のリンク・`"><svg onload>` を含む投稿（fixture）を表示してもスクリプトが走らない、DOM に要素が増えない、リンクは許可したスキームだけ | ○ |
| T26 | `embedded_present` | R | `ARGUS_REQUIRE_WEB=1` のビルドでスタブが入っていない。スタブのビルドでは「未ビルド」の 1 枚を返し、`just check` が Node なしで通る | ○ |
| T27 | `build_reproducible` | CI | 2 回の `web-build` で `manifest.json` が同一、ロックファイルの差分なし、予算（JS ≤90 KB gz・CSS ≤15 KB gz・バイナリの増分 ≤1.5 MB）、ライセンスの許可リスト | ○ |
| T28 | `traefik_routes` | `tests/traefik-listeners.py` | ローカルの Traefik v3 で `/assets/…`・`/favicon.svg`・`/apple-touch-icon.png`・`/og.jpg`・`/` が届き、他のパスや POST の `/assets/` は届かない。既存の API・WS の経路が不変 | ○ |

### 8.3 リアルタイム（`live:true`）

| # | 試験 | 層 | 内容・合格 | 必須 |
| --- | --- | --- | --- | --- |
| T30 | `live_on_off` | P＋B | スイッチ ON で WS に `search:"… live:true"` の REQ（`limit:0`）が出る、EOSE で「受信中」。新着が「新着 N 件」に溜まり一覧は動かない。OFF で CLOSE が出てメッセージが止まる | ○ |
| T31 | `live_expression_shape` | B | 根が OR の式（`猫 OR 犬`）で `(猫 OR 犬) live:true` が WS に出て受理される（`invalid_live_placement` にならない）。HTTP には `live:` が出ない（`live_requires_websocket` が 0 件） | ○ |
| T32 | `live_query_change` | P＋B | 式を変えると古い購読を先に CLOSE してから新しい REQ。同時に 2 本持たない。debounce | ○ |
| T33 | `live_close_taxonomy` | U（偽の WS）＋B | §5.3.1 の表の各行: 一度きりの `live updates require live:true` は成功扱いで再送なし、枠の超過は自動再試行なし、`invalid:`/`unsupported:` は失敗表示、未知の理由 | ○ |
| T34 | `live_reconnect_1001` | U（偽の WS）＋B | 寿命の 1001（`ws_max_lifetime` を短くした設定の実バイナリ）で再接続→再購読（`limit` つき）。重複なし、取りこぼしの表示条件（§5.3.2）、バックオフ・ジッタ・10 分 8 回の上限 | ○ |
| T35 | `live_o1_1001` | B/R | O1（待機超過）で 1001 `live delivery interrupted; please reconnect`、S4 の形の CLOSED `…please re-subscribe` の両方の扱い。再購読後に新着が来る | ○ |
| T36 | `live_limits_ui` | B | NIP-11 の `search_live_opt_in:false`/`search_live_access` が `anyone` 以外でスイッチ無効。購読枠の超過 CLOSED の表示。1008 で自動再接続が止まる | ○ |
| T37 | `live_tab_visibility` | P | 非表示 60 秒（時計を進める）で CLOSE、復帰で再購読。設定でオフにできる | |
| T38 | `live_no_leak` | P | ページ遷移・リロード・タブを閉じるときに CLOSE が出る。リアルタイムを切った後に WS の購読が残らない（サーバのメトリクスの購読数で確認） | ○ |

### 8.4 一度きりの検索の完了と、エラー・混雑・部分成功

| # | 試験 | 層 | 内容・合格 | 必須 |
| --- | --- | --- | --- | --- |
| T40 | `ws_once_complete` | U＋B | `relay.ts` の一度きりの REQ（`live` なし）で EVENT×n → EOSE → `CLOSED live updates require live:true` を**成功として**返す。再送しない、失敗の表示なし、0 件でも同じ | ○ |
| T41 | `http_error_mapping` | U＋P（偽のサーバ） | 400/408/409/413/415/422（各 `code`）/429/503 の固定の日本語・技術詳細の折りたたみ・サーバの `message` が text で出る（HTML 注入なし） | ○ |
| T42 | `rate_limit_429` | P（偽のサーバ）＋B | `Retry-After` のカウントダウン、待つ間はボタン無効、自動の再試行は 1 回だけ、`Retry-After` が不正・巨大でも上限（例 120 秒）で丸める | ○ |
| T43 | `busy_503` | P（偽のサーバ）＋B | 503 の自動再試行は最大 2 回（バックオフ）、以降は手動。実バイナリで `http_connections` を 1 にして混雑を作る | ○ |
| T44 | `partial_display` | P（fixture の応答） | `partial:true`＋`reason`＋`coverage`（null を含む）の表示。S3 の応答（フィールドなし）で崩れない | ○ |
| T45 | `s4_slots_disabled` | P | つまみ・mode・似た投稿・プロフィールが無効で「準備中」、HTTP の本文に `weight`・`mode:semantic` が出ない。`FEATURE_SEMANTIC` を true にした試験ビルドでは本文に `weight` が付く（有効化の前提の確認。S4 の後の rebase 試験の下地） | ○ |
| T46 | `no_secret_leak` | P | `console` に検索語・本文・npub・カーソルが出ない、localStorage に履歴・投稿が無い、ネットワークに外部のホストが無い（画像の設定が有効なときの https の画像を除く。無効なら 1 件も無い。「保存データをすべて削除」でも画像の設定は変わらない）、0 件の文言が理由に触れない | ○ |
| T47 | `bidi_and_links` | U＋P | 双方向制御文字の置換、`javascript:`・`data:`・巨大な URL・`＠`・IDN のリンク化、`rel`/`target` | ○ |
| T48 | `nip11_fallback` | U＋P | NIP-11 が取れない・壊れているときの既定値、`max_limit` を超える `limit` を送らない | |

### 8.5 不安定さの対策（Playwright）

- **実時間に頼らない**: 時間に依存する動作（debounce・バックオフ・カウントダウン・120 秒のカーソル・非表示の 60 秒）は `page.clock`（fake timers）で進める。固定の `sleep`・`waitForTimeout` を禁止（ESLint のルール）。
- **待つのは状態**: ロケーターの `expect(...).toBeVisible()` など自動待機と、`aria-live` の文言、`data-state="connected|reconnecting|stopped"` の属性（試験用の安定した属性。本番に残してよい名前だけ）。
- **WS の試験**: 画面試験の大半は Playwright の `routeWebSocket` で**偽の WS サーバ**（寿命・CLOSED・1008 を任意に再現）に向け、決定的にする。実バイナリは B 層の少数の通し試験（T30・T31・T34・T35）に限る。
- **データ**: B 層は `tests/e2e/fixture.rs` の合成データから作る固定の索引（時刻・鍵・ID・並びが決定的）で、ポートは 0 を指定して動的に割り当て、並行実行しても衝突しない。各テストはストレージ（localStorage）をコンテキストごとに分離する。
- **再試行の方針**: CI で `retries: 1` までに限り、**再試行で通ったものは「不安定」として別に記録**して失敗扱いの一覧に出す（隠さない）。`trace: 'retain-on-failure'`、スクリーンショット・動画は失敗時のみ。Chromium だけを必須とし、Firefox・WebKit は 1 周の煙試験（T7・T24・T25）をベストエフォートで（`ws://` の CSP の挙動差、§7.1）。
- **スクリーンショット比較は使わない**（フォントとアンチエイリアスの差）。レイアウトは寸法・はみ出しの検査（`scrollWidth<=clientWidth`、要素の矩形）で見る。T17 のスクリーンショットは成果物として保存するだけで、合否に使わない。
- **ネットワークの封じ**: 画面試験は `page.route('**/*')` で `self` 以外の通信を失敗させ、発生を数える（T24）。
- **遅い機械**: タイムアウトは CI で 2 倍の倍率（`expect.timeout`）、ワーカー数を固定（2）。

## 9. 決めておきたいことと、リードに確かめたいこと

1. **フレームワーク**: Svelte 5（推奨）でよいか。予算を超えたときの Preact への切り替えを許してよいか。
2. **`web/dist` の扱い**: 提案は「git に入れず、Docker／CI で Node を使って作り、cargo は Node 不要（スタブ）」。別案は「圧縮済みの `dist` を git に入れて、どの環境でも本物の UI が入る」（差分はバイナリになる）。どちらにするか。
3. **`http.rs` の最小の変更**: 範囲は `web/` と `web.rs` だけとされているが、asset のときだけ `Cache-Control`・`Content-Encoding`・ETag・304 を返すために `http.rs` の `asset()`／`response()` に小さな分岐が要る。許可してよいか。
4. **`[serve].public_origin`（新しい任意の設定）**: CSP の `connect-src` に WSS の origin を入れる案。S3R の設定の追加になるが、`'self'` だけに任せるか（古い Safari・Firefox で WS が通らないおそれ）。
5. **Traefik**: `/assets/`・`/favicon.svg`・`/THIRD_PARTY.txt` の 3 経路を足す案でよいか。静的アセットを `inFlightReq`（16）から外す別の middleware を作るか。適用は S6／運用担当で、S5 はファイルと試験まで、でよいか。
6. **HEAD**: 今は 405。UI の配信に HEAD を足すか（キャッシュの検証・リンクチェッカーのため）。
7. **リアルタイムの再購読の `limit`（既定 50）と、非表示のタブの購読の停止（60 秒）**: サーバの枠（1,024）の保護として妥当か。既定をオンにしてよいか。
8. **検索履歴**: 自動の履歴は入れない案（プライバシー）。保存は明示のときだけ、でよいか。
9. **S4 の取り込み**: `FEATURE_SEMANTIC`（ビルド時のフラグ）で有効にする案でよいか。S4 が main に入ったら別のタスクで有効化し、`weight`・mode・似た投稿・プロフィール・partial の実バイナリの試験を足す、でよいか。S3 と S4 で WS の寿命の CLOSED の有無（`connection lifetime reached` の CLOSED）が違うので、UI は両方を受ける（§5.3.1）。
10. **試験の依存**: `@axe-core/playwright`（MIT）の追加を許してよいか。許さないなら a11y は Playwright の ARIA のスナップショットと手で書いたルールの検査にする。
11. **実バイナリの試験用の索引**: `tests/e2e/fixture.rs` から Playwright が使う固定の索引と起動の手順（`tests/e2e/run.sh` 相当）を `web-e2e` が呼ぶ形でよいか。fixture を CLI から作る入り口が無ければ、小さな補助のバイナリ（テスト用）を足してよいか（範囲外のコードなので確認）。
12. **文法 v2 の保存の移行**: S5 の初公開のときに v1 の保存データは存在しないはずだが、`g` の無い取り込み（JSON の取り込み）で確認を出す仕様でよいか。
13. **パッケージマネージャ**: npm（Node 同梱、`package-lock.json`）を推す。pnpm（手元にもある）にするか。
14. **公開ホスト名のコード内の固定**: 設計書の CSP の例は `search.yabu.me` を使うが、バイナリには固定せず設定から（4 を参照）。UI のコードにホスト名を書かない。

## 10. 確定した仕様（事前レビューの反映。本文と食い違えばこちらが優先）

### 10.1 静的な配信の枠（重要 1）

サーバ（8080）の枠の順序と、静的配信の課金:

1. TCP 受付の接続枠（全体・IP ごと・信頼済み proxy のヘッダー待ち）は 8080 の**共有**で、経路を見る前に課金される。これは変えない。Traefik 側の静的の同時数 8 と API の 16 の合計（24）は 8080 の接続枠（公開 512）に収まる。
2. `http.rs` の `route()` は XFF から IP を決めた直後に、**要求の分類**（静的／API）を行ってから IP のレートを課金する。静的 = `GET` で `Upgrade` なし、かつ `/api*`・`/metrics` でなく、`/` なら NIP-11 の `Accept` でないもの。
3. 静的は新しい `Limits::static_request(ip)`（IP ごとの別の Tokens、**毎分 120・burst 40**、固定値）で課金し、API・NIP-11・WS の REQ が使う `request`（既定 120/min・burst 30）には課金しない。静的は固定のバイト列で、検索 worker・JSON 出力枠・`http_requests`（36）を使わない。別に静的専用の同時数 `static_http`（32、応答の送信完了まで保持）を置く。超過は 503 `busy`、レート超過は 429。
4. 見積もり: 初回の読み込みは 4 本（HTML・JS・CSS・favicon）、再訪は HTML の 304 の 1 本（アセットは immutable）。burst 40 は約 10 回の初回読み込みで、同じ IP の検索の枠（burst 30）を食わない。静的の帯域は圧縮後で約 0.1〜0.2 MB／初回で、サーバの出力枠（`http_output_bytes`）には計上されない固定の小さな応答。
5. Traefik の静的の `inFlightReq` を 8 にすることで、遅い静的の応答が並んでも API の 16 は残る。逆向き（API が詰まっても静的は別枠）も同様。T28 に含める。
6. `GET /` の振り分け: HTML は静的の枠、NIP-11 は API の枠（NIP-11 は `Accept` で決まり、Traefik と `nip11_accept` の判定が食い違っても、受ける枠が変わるだけで公開範囲は変わらない）。

### 10.2 検索の版（重要 2）

- 状態は 2 つに分ける: **下書き**（入力欄の文字列・チップ・フォーム）と**実行済みの式**（`executed`: 検索を開始した式の正規形と `forHttp` の式）。ページ送り・書き出し・再試行・ライブは `executed` だけを見る。
- `SearchSession`（`version`・`AbortController`・タイマーの集合・再試行の予算）を 1 つだけ持つ。**新しい検索・式の変更によるライブの再購読・「最初から」・ページの離脱**のたびに `version` を進め、旧版の fetch を中止、タイマーを解除、WS の旧 `subId` を `CLOSE` する。非同期の応答・タイマー・WS のフレームは、受けた時点で自分の `version`（WS は `subId` に版を埋め込む: `argus-<version>-<乱数>`）が現行かを照合し、違えば捨てる。
- 「もっと見る」・残件の書き出し・再試行は**同時に 1 つ**（操作ロック）。二重の押下は無視。
- **再試行の予算は操作の単位**: 1 つの操作（検索 1 回・ページ 1 回）につき、自動の再試行は合計 2 回まで。429・503・408 が交互に来ても合計で数える。`Retry-After` が 30 秒を超えるときは自動で再試行せず、手動に切り替えて秒数を表示する。待つ間は最短でも `Retry-After` に従い、早めない。
- カーソル: `400 invalid_cursor`・`409 cursor_expired`・`409 cursor_generation_unavailable` を区別して表示する（いずれも「最初から検索し直す」。表示済みの結果は残す）。120 秒は初回確定から数える**目安**で、残りが 5 秒を切る、または再試行の待ちが期限を越えるなら、再試行せず「最初から」を案内する。
- 200 件は**消費した順位**であり表示件数ではない。削除・失効で表示が 200 未満でも `next_cursor:null` で完了する。文言は「これ以上の結果はありません」とし、「200 件」と言わない。
- 実サーバのカーソルの期限は `page.clock` では進まない。期限の試験は (a) 偽サーバで 409 を返す、(b) 実バイナリの再起動（起動識別子の違い → 409 `cursor_expired`）で行う。503 は `http_connections=1` では保証されないので、(a) 偽サーバ、(b) 実バイナリでは `http_requests` の枠を埋める並行 POST（36 本）の対照で取る。

### 10.3 live の空白・観測・共有レート（重要 3）

**開始**（順序の固定）: ① WS を開き `REQ(limit:0, search: withLive)`、② `EOSE` を受けたら（購読が登録された）、③ HTTP で 1 ページ目（20 件）を取り、すでに表示している・バッファにある ID を除いた分を**新着**に入れる。すでに HTTP の結果を表示してからスイッチを入れた場合も同じ（②の後の取り直しが、元の検索から購読までの空白を重ねて埋める）。購読が登録された後の分は WS が運ぶ。

**復旧**（1001 などの後）: 新しい接続で `REQ(limit: min(max_limit, 50))`。初回結果は関連度順で件数が限られ、遅れて採用された古い `created_at` もあるので、「全件が lastSeen より新しい」ことは欠けの判定に**使わない**。代わりに、EOSE の後に (a) 初回結果、(b) HTTP の 1 ページ目と、カーソルで 2 ページ目（計 40 件。120 秒の範囲）を取り、**ID で重複を除いて**新着に重ねる。2 ページ目の全件が未知の ID なら、空白が重ねた範囲を超えた可能性があるので「取りこぼしの可能性があります」を出し、「通常の検索で確認」（`executed` の式で新しい版の検索を 1 回実行）を案内する。切断が 5 秒以内の短いものでも (b) は行う。

**ブラウザの観測**: WebSocket API が見せるのは `open`・`error`・`close(code,reason)` と受信メッセージだけ。**失敗した Upgrade の 400・426・503 は区別できない**（`error` と code 1006）ので、設計から分類を外す。状態:

```
idle → connecting → open(EOSE 待ち) → live
connecting →(error/1006)→ backoff        open/live →(close 1001)→ backoff ←(CLOSED 再購読系)
open/live →(close 1008)→ paused(60 秒)    live →(CLOSED 枠の超過)→ stopped(手動)
live →(CLOSED invalid:/unsupported:)→ failed(表示)   連続 3 回の接続失敗 → NIP-11 の GET で到達性を確認して文言を分ける
```

- 再接続の予約は 1 つ（`scheduleReconnect` は冪等）。`CLOSED` の後に同じ接続の 1001 が来ても、予約は二重にならない。
- `CLOSED live updates require live:true` は**EOSE 済みの一度きり REQ**だけを成功とする。live の REQ で受けたら、不整合（UI の不具合）として失敗表示。
- 1008 は入力のポリシー（WS コマンド・バイトのレート）。60 秒の休止とし、自動の再接続の回数に数えない。REQ の `CLOSED rate-limited` とは別の状態。

**共有レート**（公開の IP の共有枠は HTTP と REQ で 120/min・burst 30）: 画面は 1 つの `RateGate`（クライアント側のトークン、容量 10・毎秒 1 回補充＝持続 60/min 以下）を HTTP の全要求（parse・検索・ページ・空白の確認）に使う。**利用者が明示した操作（Enter・もっと見る）を優先**し、parse と空白の確認は待たせる。parse の debounce は 400 ms（IME 変換中は送らない）、式の変更による REQ の再送は 1 秒に 1 回まで。429 を受けたら `Retry-After`（なければ 10 秒）の間、背景の要求（parse・空白の確認）を止め、`BroadcastChannel('argus-rate')` で同じブラウザの他のタブにも休止を伝える。複数タブでは、非表示のタブは 60 秒で購読を閉じる（§5.3.2）。試験: 継続入力 10 秒・再接続の連続・2 タブで 429 を出さない（T30/T33/T34/T36/T38）。

タブを閉じたときの `CLOSE` の到達は**必須にしない**。サーバは接続の切断で購読を解放する。T38 は `page.close()` の後に購読数のメトリクスが落ちることを見る。

### 10.4 往復と非編集の保持（重要 4）

- parse の AST は source span を持たない。**原文の部分文字列には頼らず**、parse が返した AST を「文書」として持ち、ノードを**位置（根からの添字の列）**で指す。チップの編集・削除・フォームの適用は、対象のノードだけを新しいノードに差し替える（または除く）。ほかのノードは同じ位置・同じ AND/OR・同じ否定のまま。
- フォームは根の AND の子を 2 種に分ける: **フォームが所有する原子**（語・フレーズ・`from`/`to`/`reply`・`kind`・`t`・`since`/`until`・`has`・`site`、語の否定、語だけの OR）と**非対応**（それ以外: 入れ子の OR・否定の下の複合・無視する拡張・`mode`・`live` など）。適用では、所有する原子の古い位置に新しい原子を順に入れ、足りない分は最後の所有位置の後に足し、余る分は除く。**非対応は触らず同じ位置に残す**。根が AND でない（`foo OR bar baz` のように根が OR）場合は、全体が非対応で、フォームで足した条件は `(元の式) 新しい条件` の形で AND に包む。何も変えずに適用しても canonical は変わらない。
- 差し替えの結果は直列化して parse に通し、**応答の canonical を採用**する。parse の応答は検索版（§10.2）の入力版と照合し、逆転した古い応答は捨てる。
- v1 の `live:true`: v2 の parse は `live:true` を語として返さない（有効な指定か `invalid_live_*`）。保存・取り込み・ハッシュから見つけた式は、**有効な AST が得られる前に実行しない**。版（`g`）が 2 でない、または無いものは、「旧版では `live:true` は普通の語でした」の確認を出し、(a)「語として検索」（`"live:true"` の引用に直す。raw 本文の検索に意味が変わると明示）、(b)「リアルタイムの指定として使う」、(c) 取り消し、を選ぶ。
- **自動実行の境界を 1 つに決める**（v3 で変更: ハッシュは開いたときに 1 回実行し、式に `live:true` があれば購読も開く。保存した検索・取り込みは従来どおり入れるだけ。[v3-ui-design.md](v3-ui-design.md) §1）: ハッシュ・保存した検索・取り込みは**検索欄に入れるだけ**で、検索（HTTP）は利用者が Enter／検索ボタン／保存した検索の項目を押したときだけ実行する。WS を開くのは、リアルタイムのスイッチを**このページの利用者の操作で**入れたときだけ（スイッチの状態は保存・ハッシュから復元しない。式に `live:true` が書かれていても、検索ボタンの押下で式を実行するときに「リアルタイムで購読しますか」の確認なしに開くことはせず、スイッチを入れた状態に更新して利用者に見せたうえで、検索の押下＝同意として開く）。ハッシュのデコード失敗・2 KiB 超は無視して注意を出す。
- 上限の試験（T6）: 演算子は「キー付きの各項・`OR`・単項の否定・括弧一組・`live:`」。`a b c d`（キー付きなら 4 演算子）＋ live = 5 で通る／`a OR b OR c OR d` は OR が 3、根 OR の括弧 1、live 1 の計 5 で通り、`a OR b OR c OR d OR e` は括弧と live を足して 6 で不可。文字数は 256 Unicode scalar（補助平面 256 個は通り 257 個で不可。UTF-8 では 1,024 bytes に収まる）、正規形の増加は TS で知れないので parse の応答を最終判定とし、TS が通して parse が落とす場合は parse の結果を出す。葉数（128）と深さ（8）の境界は parse の応答を出す。

### 10.5 ビルドと配信の失敗条件（重要 5）

- `build.rs`: `cargo:rerun-if-env-changed=ARGUS_REQUIRE_WEB`、`rerun-if-changed=../../web/dist`（ディレクトリ全体）。
- **manifest は JSON でなく固定形式の `manifest.tsv`**（1 行 = `パス⇥MIME⇥sha256⇥バイト数`）。build.rs は新しい parser の依存を持たず、検証のために既存の workspace 依存 `sha2` を build-dependency に登録する。
- 検証（不合格はビルドの失敗）: パスは `^(index\.html|favicon\.svg|apple-touch-icon\.png|og\.jpg|THIRD_PARTY\.txt|assets/[A-Za-z0-9._-]+\.(js|css))$` かつ `..`・絶対パスなし、MIME は拡張子から固定（manifest の値と一致）、`p`・`p.br`・`p.gz` が存在し、実体が `dist` の外に出ない（`canonicalize` して `starts_with`）、sha256 とサイズが一致、`index.html` が参照する `/assets/…` がすべて manifest にある、`*.map` が dist にあれば失敗（source map は作らない）、manifest にない公開外のファイル（圧縮元・manifest 自身）は表に入れない。
- `dist` が**無い**かつ `ARGUS_REQUIRE_WEB` が 1 でない → スタブ。`dist` が**ある**なら、必須でなくても検証し、壊れていれば失敗（黙ってスタブにしない）。`ARGUS_REQUIRE_WEB=1` で無ければ失敗。T26: 同じ target で スタブ → 必須 → dist 作成 → 変更 → 削除 を順に（`cargo build` を繰り返し、再ビルドされることを確認）。
- Docker: Node は固定の版・digest・`npm ci --ignore-scripts`、`ARGUS_REQUIRE_WEB=1`。実バイナリに埋め込まれたことを、起動したバイナリの `GET /` がスタブでない（`<title>Argus` と `/assets/` の参照）ことで検査する。
- 配信: `Accept-Encoding` は複数ヘッダを連結し、q 値・`*`・`identity;q=0` を解釈。`br`>`gzip`>identity の優先で、受け入れ可能なものが 1 つもなければ 406（`no-store`）。`ETag` は**表現ごと**（identity・br・gz それぞれのバイト列の sha256 の先頭 16 hex の強い ETag）。`If-None-Match` は一覧・`*`・`W/` を解釈し、選んだ表現の ETag と一致すれば 304（`ETag`・`Cache-Control`・`Vary` を付ける）。別の圧縮の ETag が来ても、選んだ表現と違えば 200。`/` は NIP-11 と同じ URL なので `Vary: Accept, Accept-Encoding`、アセットは `Vary: Accept-Encoding`。API・NIP-11・エラーは今のまま `no-store`。T20〜T23 に反映。

### 10.6 `public_origin`・CSP・書き出しの境界（重要 6）

- `[serve].public_origin`（任意、`argus-proto` の `ServeConfig`）。起動時に `url::Url` で検証する: scheme は `http`/`https`、host あり、ユーザ情報なし、パスは空か `/` のみ、クエリ・フラグメントなし。違えば**起動を失敗させる**。ここから WS の origin（`https`→`wss`、`http`→`ws`、port はそのまま）を作り、CSP の `connect-src 'self' <ws origin>` を組み立てる。リクエストの `Host` や未検証の文字列は CSP に入れない。未設定なら `connect-src 'self'` のみ。
- 公開は HTTPS と WSS が同じ origin（Traefik が Upgrade で 8081 へ）。ローカルの試験は**実ルーティングを模した小さな proxy**（Upgrade → 8081、それ以外 → 8080、`X-Forwarded-For` を付ける）を `web/e2e/proxy.mjs` に置き、ブラウザはその 1 つの origin（`http://127.0.0.1:<port>`、`public_origin` に同じ値）へつなぐ。`ws:`（ローカル）と `wss:`（公開）の組み立ては、サーバ側の単体試験で両方を確かめる。
- ブラウザ試験は HTTP だけでなく WS の接続先も検査する（`page.on('websocket')` で URL が `public_origin` の WS origin だけ）。
- ハッシュは HTTP の URL・Traefik のログには出ないが、**ブラウザの履歴・画面共有・コピーには残る**ので、ヘルプにその旨を書く。~~ハッシュに式を書くのは利用者が「共有リンクをコピー」を押したときだけ（検索のたびに自動で書かない）。~~ v3 で変更: 検索のたびにハッシュを書き、共有リンクを開くと検索を実行する（[v3-ui-design.md](v3-ui-design.md) §1）。
- 保存・取り込み: 取り込みのファイルは 256 KiB まで（読む前にサイズを検査）、1 件の名前 80 文字・式 1,024 bytes、100 件、`id` は重複なら振り直し、版の検証、破損は項目ごとに捨てて件数を表示、localStorage が不可なら保存系の操作に理由を表示（メモリのみで動作）。
- CSV: **すべての文字列セル**が対象。先頭の空白・制御文字・ゼロ幅（LF・CR・TAB・NBSP・U+200B 等）を読み飛ばした最初の文字が `= + - @ | %` および全角の `＝ ＋ － ＠` のとき、セルの先頭に `'` を足す。引用は常に行う。JSON は別。
- メモリの予算: 読み込み済みの結果は 200 件（深さの上限）、ライブの新着バッファは 500 件、書き出しの Blob は 8 MiB まで。超える・途中で取得できなくなったときは、書き出しに**含まれた範囲**（件数・どこまで）を表示する。

### 10.7 軽微の対応

- **S4 の型**: 検索・プロフィールは `{q,limit?,cursor?,weight?}`、similar は `{id,q?,limit?,cursor?}` と**別の型**。応答の `coverage`（オブジェクトまたは null、`ratio:null`）・`ranking`（`keyword_fill`/`rrf`/`semantic`/`keyword`）・`partial`・`reason` を fixture に入れる。`weight` の**省略と 0 は別の意味**（省略 = 既定の融合、0 = キーワードのみ）で、型は `number | undefined` を保つ。mode は AST 上で式直下の AND 項に置き、根が OR なら括弧で保持する（live と同じ規則）。カーソルの同一性は経路・seed・mode・weight を含む（UI はカーソルを解釈しない）。NIP-50 に HTTP の `weight` は持ち込まない。意味 live を有効にするときは、再送の `limit` が τ を変える条件と、D36 の opt-in／1001 統合後の契約を再確認する（S4 の取り込みの申し送り）。S4 の旧い `CLOSED`＋後続の 1001 を受ける互換は偽の WS で試験する。
- **リンクと識別子**: リンクはパース後のホストを基準に表示し、ユーザ情報・制御文字・2,048 文字超を拒否。npub・nevent に使う鍵と ID は 64 桁 hex を確認し、NIP-19 の公開ベクトルと不正入力の対照を単体試験に置く。サーバの未知のエラー本文や `NOTICE` は画面に出さず、固定の `code` と写しの文言だけを出す（技術詳細は `code` と HTTP の状態のみ）。
- **ショートカット**: 単一文字のものは、入力欄・ダイアログの外で、結果の一覧か本体にフォーカスがあるときだけ有効。設定で無効にできる。ダイアログ復帰・ズーム・モバイル・IME・フォーカスは axe と別に試験する。
- **ブラウザの条件**: 公開条件は **Chromium**（必須）。Firefox・WebKit は T7・T24・T25 の煙試験を行える環境でのみ実施し、この環境で実行できなければ「未実施」と報告する。**再試行は 0**（`retries: 0`）。不安定は失敗として扱い、再試行で通った集計は作らない。
- **依存・予算**: 実行時の依存は 0 でも、バンドルされる Svelte と推移依存の**ライセンス本文**を `THIRD_PARTY.txt` に出す（Vite のプラグインが、バンドルに入った node_modules のモジュールからパッケージを集め、`LICENSE` を対応付ける）。`@axe-core/playwright`・`@noble/curves`・`@noble/hashes`（フィクスチャの署名）は開発依存で、出力に入らない。予算は、入口の JS、起動時に読む総量（import・preload）、遅延 chunk を含む全アセットの gz、埋め込みの合計、実バイナリの増分を**それぞれ**測る。再現性は圧縮済みを含む全バイトの sha256 を、別の作業パスで 2 回ビルドして比べる。オフラインの試験（`npm ci --offline`）とネットワークを使う監査（`npm audit`）を分ける。T3 の数千件の parse は、公開レートの設定とは別のレート上限を上げた試験用の設定（`requests_per_minute=100000`）で行う。

## 11. 事前レビューの対応表

| 指摘 | 対応 | 試験名 |
| --- | --- | --- |
| 重要 1 静的な経路の分離 | §6.4 の別ルーター・専用 inFlight 8、サーバの静的の別バケット（120/min・burst 40）と同時数 32、HTML と NIP-11 の分担、HEAD は直結 405・公開では閉鎖（§10.1） | T28 `traefik_routes`（3 静的パス・HTML の `/`・遅い静的の裏で API 16 が残る・逆向き・公開ファイルを外すと閉鎖・別 Host・HEAD）、T21b `static_class_does_not_spend_api_rate`、T23 |
| 重要 2 検索の版 | 下書きと実行済みの分離、版の照合、タイマー・fetch の中止、操作ロック、再試行の総数、カーソル 3 種の区別、200 は消費順位（§10.2） | T8 `pagination_c24`（表示 200 未満の終端）、T8b `search_version_discards_stale`（応答の逆転・検索の変更・遅い書き出し）、T9 `cursor_expired`（偽サーバと再起動）、T42 `rate_limit_429`、T43 `busy_503`（429/503 の交互・Retry-After が長い） |
| 重要 3 live の空白と共有レート | 開始と復旧の重ね方・ID の重複除去・HTTP での確認、状態図、1008 の分離、`RateGate`、タブ間の休止（§10.3） | T30 `live_on_off`、T30b `live_start_overlap`、T33 `live_close_taxonomy`、T34 `live_reconnect_1001`（遅れて採用された古い日時）、T36 `live_limits_ui`、T38 `live_no_leak`、T39 `shared_rate_budget` |
| 重要 4 往復 | AST の位置指定の編集、所有する原子と非対応の分離、v1 の確認、自動実行の境界、T6 の境界の訂正（§10.4） | T2 `vectors_roundtrip_chips`、T10 `form_roundtrip`（OR・NOT・無視する拡張の片側編集、応答逆転）、T6 `live_limits`、T12 `saved_searches`（v1 の確認） |
| 重要 5 ビルドと HTTP キャッシュ | `manifest.tsv`、検証の一覧、`rerun-if-env-changed`、表現ごとの強い ETag、406、`Vary`、304（§10.5） | T26 `embedded_present`（スタブ→必須→作成→変更→削除）、T20 `serve_index_and_assets`、T22 `serve_encoding`、T23 `serve_404_no_spa`、T21 `serve_dispatch_priority` |
| 重要 6 入力・接続先・書き出し | `public_origin` の検証と WS origin、proxy を通す試験、WS の接続先の検査、ハッシュの扱い、保存・取り込みの上限、CSV の全セル、メモリの予算（§10.6） | T24 `csp_no_violation`、T24b `public_origin_validation`（Rust）、T13 `export_json_csv`、T12 `saved_searches` |
| 軽微: S4 の差し込み口 | 型の分離・`weight` の省略と 0・coverage/ranking の fixture（§10.7） | T45 `s4_slots_disabled`、T44 `partial_display` |
| 軽微: 表示と a11y | リンク・ID の検査・固定コードのみ・ショートカットの条件・Chromium を公開条件・retries 0（§10.7） | T25 `csp_blocks_injection`、T47 `bidi_and_links`、T16 `a11y` |
| 軽微: 依存・再現性 | ライセンス本文の対応付け・予算の分解・全バイトの hash・オフラインと監査の分離（§10.7） | T27 `build_reproducible`、`web-check` |

## 12. 実装との差分（S5 の実装後に追記）

詳細は `docs/s5-report.md`。設計から変えた点・まだ入れていない点:

- 詳細は 2 ペインでなく、デスクトップ・モバイルとも `<dialog>` のシート。
- リスト・フォームなど `style=""` を使う箇所は CSP（`style-src 'self'`）の違反として実バイナリの試験が見つけたため、すべてクラスに置き換えた。
- 検索ボタンは検索中も無効にしない（無効だと Enter も止まり、遅い検索を新しい検索で置き換えられないことを画面写しで発見）。
- （§13 で更新）429 の待ちは §13 のカウントダウンで表示する。`Retry-After` が 30 秒を超えるときは自動で再試行しない。
- `FEATURE_SEMANTIC`（ビルド時のフラグ）は入れていない。S4 の部分は無効の部品と型（`SearchRequest.weight`・`SimilarRequest`・`coverage`・`ranking`）だけで、HTTP の本文に意味の指定は出ない。S4 の取り込みで有効にする。
- 複数タブでの 429 の休止の共有（`BroadcastChannel`）は単体試験（`RateGate`）のみ。2 タブの画面試験は入れていない。
- 実サーバでのカーソルの期限切れ（再起動で 409）と、実サーバでの 503 は画面試験に入れず、偽のサーバの応答（409・429・503）と Rust 側の既存の試験で確かめた。
- Firefox・WebKit は未実施（この環境の Playwright は Chromium のみ）。公開条件は Chromium。
- 静的の配信の枠は `static_request`（IP ごと毎分 120・burst 40）と `static_http`（同時 32）、Traefik は `argus-static-inflight` 8。HEAD は直結で 405、公開の経路では閉鎖。
- lint と整形: oxlint（.ts/.mjs と .svelte の `<script>`）、ESLint＋eslint-plugin-svelte（.svelte のテンプレートと独自の禁止）、oxfmt（.ts/.mjs/.css/.json）、prettier＋prettier-plugin-svelte（.svelte）。インデントはスペース 2 つ。

## 13. 差し戻し 1 の仕様変更（レビューへの対応）

- **検索の版の変更は 1 か所**（`bumpVersion`）: 中止（`AbortController`）・再試行の待ちの取消・ページ送りのロックと「もっと見る」の解放・`loading` の解除を一体で行う。`search`・live の切り替え・破棄はすべてこれを通る。書き出し（残りを読む）は開始時の版を持ち、版が変わったら `stale` で中止してその時点の別の結果を書き出さない（結果は `loadAll()` が返す版の分だけ）。
- **カーソルの期限は初回の確定から 120 秒の 1 つ**。継続のページでは延ばさない。送信の直前にも検査する。新しい検索の開始時に古いカーソルと `httpQ` を捨て、失敗してもそれを引き継がない。「最初から」と手動の再試行は、入力欄の下書きでなく表示中の検索（`executedQuery`）を使う。
- **429/503 の待ちは Retry-After 以上**（ジッタは足すだけ）。`RateGate` の休止は明示の操作も待たせる。REQ（WS）も同じ予算（`reqDelay`）から 1 トークンを使う。複数タブは `BroadcastChannel` で休止を共有（単体試験）。
- **live を始める判断は `startLive` の 1 か所**（検索の手書きの `live:true`・スイッチ・タブの復帰・手動の再接続）。NIP-11 の能力が無ければ HTTP だけにして理由を表示する。
- **ID の担当は検索版の内側で 1 つ**: HTTP の続きのページは live の一覧にある ID を表示しない。ライブの保持枠は件数 500 とバイト概算 16 MiB で、超えて捨てたときは `freshTruncated` と「取りこぼしの可能性」を表示する。始まりの重ね合わせでも、確認したページがすべて未知で続きがある場合は「確認不能」として同じ表示と、通常の検索への導線を出す。表示中の HTTP の結果は、1 件がサーバの上限（256 KiB）までで 200 件・約 50 MiB が上限（件数の上限のみで、バイトの枠は設けない。書き出しは別に 8 MiB）。
- **フォームとチップは解析のスナップショット**: 解析の結果は入力版（`parsedAt`）を持ち、フォームは開く時点の（入力版・AST）を保持する。`applyForm` は、その入力版が現在の解析と一致しなければ何も書かず、開き直しを求める。チップは解析が入力に追いつくまで操作できない。詳細検索を開くときは先に今の下書きの解析を待つ。v1 の `live:true` の語への変換は、引用・括弧・否定を区別するトークン走査（`quoteV1Live`）。
- **圧縮した表現の検証**: `manifest.tsv` は 8 項目（identity・br・gz それぞれの sha256 と長さ）。パック時に br・gz を戻して元と一致を確認し、`build.rs` は 3 表現すべてを照合する。`index.html`・`favicon.svg`・`THIRD_PARTY.txt` は必須。
- **`public_origin`**: 単一の正規の origin のみ（https は DNS 名、http はループバックの開発用だけ）。ワイルドカード・パス・区切り・CSP の語・非正規の表記は起動の失敗。
- **書き出しの 8 MiB は実際の UTF-8 のバイト数**（区切りの CRLF・BOM・JSON の整形を含む）。
- **共有リンクの上限**: 式 1,024 byte のパーセントエンコードが収まる 3,200 文字。ヘルプに、式は解析のために POST の本文で送られることを明記。
- **`safety.mjs`** は文字列・テンプレート・コメント・正規表現を区別する走査で URL のリテラルを検出（許可は `localhost`・`127.0.0.1`・`www.w3.org` のみ）。**ライセンスの判定**は SPDX の AND/OR/WITH を評価する。固定 sleep の lint は `test/` にも適用。`web-check` は `web-build` に依存する。

## 14. 3 回目の修正（再レビューの残り）

- **Retry-After**: サーバが指定した待ち（上限は 1 日の安全弁だけ）と、表示・自動の再試行の上限（自動は 30 秒まで）を分けた。長い値で自動の再試行を止めても、`RateGate` の休止は元の期限のまま。手動の再試行・WS の REQ・他のタブ（`BroadcastChannel`）は期限まで送らない。待っている間は、休止の終了時刻（絶対時刻。`RateGate.onPause` が表示だけに通知する）まで毎秒減る「あと N 秒」を表示する（長い値でも切り詰めない）。送信の可否は従来どおり `RateGate` だけが決め、カウントダウンは決定に使わない。aria-live の領域は毎秒でなく、開始（約 N 秒間の一時停止）・残り 10 秒以内・再開の 3 点だけを読み上げる。
- **live の空白**: 重ね合わせ（初回は HTTP 1 ページ、復旧は 2 ページ）は有界の関連度順の走査。最後に確認したページに続き（`next_cursor`）が残るなら、既知の ID があっても空白の完全性は示せないので、欠落を断定せず「未確認」（`gapUnverified`）と通常の検索への導線を出す。続きが無ければ完全で警告なし。非表示のタブから戻る経路は復旧として始め（`limit` 50 と 2 ページの重ね合わせ）、同じ判定を通る。
- **外部 URL の静的検査**: CSS は JS の字句走査でなく専用の走査（コメント除去後、絶対 URL と `url(`／`@import` の後ろのプロトコル相対 `//host`）。対象は `.css`、Svelte の `<style>`、生成物の CSS と HTML。

## 15. 表示だけの修正（QA F1・F2）

- **F1**: 429 の待ちの表示は、休止の終了時刻まで毎秒減るカウントダウン（§3.4・§13 に合わせた）。読み上げは開始・残り 10 秒以内・再開の 3 点だけ。
- **F2**: 全画面に視覚的に隠した h1（`Argus 検索`）を置き、空の画面の見出しは h2 にした。axe は `best-practice` を含めて違反 0。
