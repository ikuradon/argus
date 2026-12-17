# S5 WebUI 実装報告

対象: S5 の作業ブランチ。設計は `docs/s5-design.md`（事前レビューを反映済み。§10 が優先、§11 が指摘の対応表、§12 が実装との差分）。S4（意味検索）は取り込んでいない。

## 1. 作ったもの

| 領域 | 内容 |
| --- | --- |
| `web/`（Svelte 5＋Vite 8＋TypeScript 6、npm と `package-lock.json`） | 1 ページの SPA。`src/lib/`（フレームワークに依存しない純 TS: 文法の直列化・AST の位置指定の編集・フォーム・`live:` の生成・上限の検査・bech32・WS クライアント・検索コントローラ・`RateGate`・保存・CSV・表示の安全）と `src/components/`（検索欄・チップ・詳細検索・結果・詳細・保存した検索）。実行時の依存は Svelte の実行時だけ。 |
| `crates/argus-serve/build.rs` | `web/dist`（`manifest.tsv`＋各ファイルの `.br`・`.gz`）を `include_bytes!` の表にする。Node 不要。`dist` が無ければスタブ、`ARGUS_REQUIRE_WEB=1` では失敗、壊れた `dist` は常に失敗。 |
| `crates/argus-serve/src/web.rs` | 配信（`Accept-Encoding` の q 値・`*`・複数ヘッダ・`identity;q=0`→406、表現ごとの強い ETag と 304、`Vary`、キャッシュ、CSP ほかのヘッダ）と `public_origin` の検証と WS origin の組み立て。 |
| `crates/argus-serve/src/http.rs`・`resources.rs`（D39 の最小の変更） | 要求の分類（静的／API）を IP のレートの課金の**前**に行い、静的は別バケット（IP ごと毎分 120・burst 40）と同時 32 で課金。`/` の NIP-11・API・WS の優先順位と、API・NIP-11・エラーの `no-store` は変えていない。 |
| `crates/argus-proto`（`ServeConfig`） | 任意の `public_origin`。起動時に検証し、不正なら起動を失敗させる。 |
| `deploy/traefik-http.public.yaml` | 独立のルーター `argus-static`（優先度 10015・専用の `inFlightReq` 8）。HTML の `GET /` と `/assets/`・`/favicon.svg`・`/THIRD_PARTY.txt` だけ。NIP-11・OPTIONS・POST の API は従来の `argus-http`（16）。HEAD・他のメソッド・未公開のパスは閉鎖経路。`deploy/argus.toml` に `public_origin` の例をコメントで追加（有効化は S6）。 |
| `tests/traefik-listeners.py` | 静的の経路・閉鎖・予算の独立（静的 8 が埋まっても API の 16 は残る／逆向き）を、実際の Traefik で検査（`ARGUS_TRAEFIK_IMAGE` で版を差し替え可）。 |
| `tests/web-embed.sh` | `build.rs` の失敗条件の歩き（T26）。 |
| `justfile` | `web-install`・`web-build`・`web-fmt`・`web-test`・`web-check`・`web-repro`・`web-audit`・`web-e2e`・`web-screens`・`web-embed-check`・`web-traefik`・`check-all`。`just check` は Node 不要のまま。 |
| `Dockerfile` | Node のステージ（`node:24.22.3-bookworm-slim@sha256:873f586f…`、`npm ci --ignore-scripts`）→ Rust のステージで `ARGUS_REQUIRE_WEB=1`。`.dockerignore` に `web/node_modules`・`web/dist` ほか。 |
| `docs/api.md` | 「WebUI の配信（S5）」の節を追記。 |
| `docs/s5-screens/` | 画面写し 12 枚。 |

## 2. 検証の結果

| 項目 | 結果 |
| --- | --- |
| `just check` ×3（Node なし・`web/dist` なし＝スタブ。fmt・clippy `-D warnings`・`cargo test --workspace`・`cargo deny`） | 3 回とも成功 |
| `just web-check`（oxfmt・prettier・oxlint・eslint・svelte-check `--fail-on-warnings`・safety・licenses・budget） | 成功 |
| `just web-test`（Vitest） | 7 ファイル・150 件成功 |
| `just web-e2e`（実バイナリ＋Chromium、`retries: 0`） | **2 回とも 58 件成功**（実行は約 37 秒） |
| `just web-embed-check`（`build.rs` の失敗条件の歩き） | 成功 |
| `just web-repro`（別の作業パスで 2 回ビルド、圧縮済みを含む全 17 ファイルの sha256 が一致） | 成功。さらに Docker の `web` ステージ（Node 24.22.3）と手元のビルドで `manifest.tsv` と圧縮済みバイト列が**同一**（`docker build --target web`） |
| `tests/traefik-listeners.py`（Traefik v3.8.0、ローカルのイメージ） | 成功（指定の v3.7.1 はこの環境に無く、`traefik:v3` で実施） |
| `ARGUS_REQUIRE_WEB=1 cargo build --locked --release -p argus` | 成功。release バイナリ 224,875,464 bytes（そのうち UI の埋め込みは 200,531 bytes） |
| `promtool check rules deploy/alloy/{alerts,public-alerts}.yaml`（`prom/prometheus` の promtool 3.16.0） | 成功 |
| `just e2e`（Docker） | 3 回目の全体の実行で **108 件成功**（約 17 分）。経緯は §10 |
| `cargo test -p argus-serve web_`＋`web::tests` | Rust 側の配信・レート・`public_origin` の試験 10 件が `just check` の中で成功 |

`cargo deny` はこの環境の PATH に無く、S1 の道具（ローカルの一時ディレクトリ）を PATH に足して実行した。

## 3. バンドルの大きさとライセンス

`web/scripts/budget.mjs`（予算は設計 §2.2・§10.7 の分解）:

| 項目 | 実測 | 予算 |
| --- | --- | --- |
| 入口の JS（gzip） | 40,771 B | 92,160 B |
| 起動時に読む総量（JS＋CSS、gzip） | 42,631 B | 107,520 B |
| JS 全体（gzip） | 40,771 B | 122,880 B |
| CSS（gzip） | 1,860 B | 15,360 B |
| 全アセット（gzip） | 43,890 B | 143,360 B |
| 埋め込みの合計（identity＋br＋gz、全ファイル） | **200,531 B** | **1,572,864 B（1.5 MB）** |

遅延 chunk は無い（1 本）。バイナリの増分は `include_bytes!` の 200,531 bytes ＋ 表の分で、予算 1.5 MB の約 13%。（スタブ版と本物の release を別々にビルドしての差分の実測はしていない。）

ライセンス（`package-lock.json` の 244 パッケージ、すべて開発時のみ。許可リスト内）: MIT 190・Apache-2.0 21・MPL-2.0 14（`lightningcss` の各プラットフォームと `axe-core`、`@axe-core/playwright`）・BSD-2-Clause 8・ISC 7・BSD-3-Clause 2・BlueOak-1.0.0 2（`minimatch`、`@isaacs/nonrecursive-glob-match`）。**配信物に入る外部のコードは Svelte の実行時だけ（MIT）**で、`/THIRD_PARTY.txt` に版とライセンス本文が出る（Vite のプラグインがバンドルに入った `node_modules` のモジュールから生成）。

## 4. lint と整形（オーナーの追加の指示）

使った道具と版: Node 24.22.3／npm 11.19.1、`oxlint` 1.96.0、`oxfmt` 0.81.0、`eslint` 10.16.0、`eslint-plugin-svelte` 3.24.1、`svelte-eslint-parser` 1.13.0、`typescript-eslint` 8.74.0、`prettier` 3.10.2、`prettier-plugin-svelte` 4.2.0、`svelte-check` 4.7.9。すべて `package-lock.json` に固定。インデントはスペース 2 つ（`.oxfmtrc.json`・`.prettierrc.json`）。

最初に確かめた oxlint／oxfmt の .svelte への効き方（`/var/tmp` の試験ファイルで確認）:

| 道具 | `<script>` | テンプレート | `<style>` |
| --- | --- | --- | --- |
| oxlint | 効く（`eqeqeq` などを検出。トップレベルの未使用変数はテンプレートで使われうるので報告しない） | 効かない | 効かない |
| oxfmt | .svelte を**扱えない**（「対象ファイルなし」になる）。`.ts/.mjs/.css/.json` は効く | — | — |

担当の分け方（同じファイルを 2 つの道具で整形しない）:

| 対象 | 整形 | lint |
| --- | --- | --- |
| `.ts` `.mjs` `.css` `.json` | oxfmt | oxlint |
| `.svelte`（script・テンプレート・style） | prettier＋prettier-plugin-svelte | script は oxlint、テンプレートは ESLint＋eslint-plugin-svelte、a11y と未使用 CSS は `svelte-check --fail-on-warnings` |

`.prettierignore` は `.svelte` 以外をすべて除外し、oxfmt は `.oxfmtrc.json` で `**/*.svelte` を除外する（oxfmt はカレントの `.prettierignore` を既定で読むので `--ignore-path=../.gitignore` を指定）。`just web-check` は `fmt:check`・`lint`・`svelte-check`・safety・licenses・budget のどれかが落ちれば失敗し、`just check-all` はそれを含む。

ルールの一覧（設計書の決まりを lint にしたもの）:

- `{@html}` の禁止（`svelte/no-at-html-tags`）。`innerHTML`／`outerHTML` への代入、`insertAdjacentHTML`、`document.write`（`no-restricted-syntax`、`src` と `.svelte`）。`eval`・`new Function`・`no-implied-eval`・`no-console`（検索語・本文を `console` に出さない）。
- 試験での固定の sleep の禁止: `waitForTimeout` と `setTimeout` を e2e の spec で禁止（`no-restricted-syntax`）。時間は `page.clock`、待ちは状態（`expect`／`expect.poll`）。この規則で、最初に書いた 13 か所の固定待ちをすべて書き直した。
- `svelte/no-target-blank`、`svelte/require-each-key`、`svelte/button-has-type`、`svelte/no-unused-svelte-ignore`、`eqeqeq`、`prefer-const`、`no-var`、`typescript/no-explicit-any`、`typescript/no-non-null-assertion`、`no-unused-vars`、oxlint の correctness 全般。
- `scripts/safety.mjs`（ソースと配信物）: 外部のオリジンのリテラル、`localStorage`／`sessionStorage`／`indexedDB`（`src/lib/storage.ts` 以外）、ソースマップ、`dist` のインラインのスクリプト・スタイル・`style=""`、バンドル内の動的コード。
- ソースに不可視の文字（bidi・ゼロ幅・U+3000 など）を残さない（数値の範囲か `String.fromCodePoint` で書く）。

Rust の整形（`tab_spaces = 2`）は指示どおり S5 では行っていない。S5 の Rust の変更は 4 スペースのまま（`cargo fmt --check` は S5 の設定で成功）。S5 の後に main の整形を取り込むときに、`build.rs`・`web.rs`・`http.rs`・`resources.rs`・`test_fixture.rs`・`serve_config.rs` を整形する必要がある。

## 5. 成功条件 ↔ 試験名

試験の層: **V**＝Vitest（`web/test/`）、**P**＝Playwright（`web/e2e/`、実バイナリ `argus serve` と、Traefik の役の小さな proxy を通す）、**R**＝Rust（`crates/argus-serve`）、**S**＝スクリプト。

| 成功条件 | 試験 |
| --- | --- |
| **C9** 検索・チップ・詳細検索（式と往復） | P `search.spec.ts`: a search shows results and the chips／chips can be removed and edited／the advanced form round-trips and keeps what it cannot represent／zero results show the empty state／a syntax error shows the position |
| C9 モバイルの幅・a11y・日本語 | P `ui.spec.ts`: layout at 320/375/768/1280px、axe finds no violations（ライト・ダーク、結果・詳細・詳細検索・保存・ヘルプ）、keyboard only、IME、long Japanese text… |
| C9 保存した検索・書き出し | P `ui.spec.ts`: save, reuse, rename, delete／broken, oversized and duplicate stored data／importing／JSON and CSV export（CSV の式の無害化）／the share link／remaining pages then export。V `storage.test.ts`・`text.test.ts`（CSV の全セルの無害化: 全角・ゼロ幅・先頭の空白・改行・タブ） |
| C9 リアルタイム（`live:true`）・S4 の差し込み口 | P `live.spec.ts`（実サーバ 5 件＋偽の WS 7 件）、`errors.spec.ts`: S4 slots are disabled and nothing semantic is ever sent／partial results |
| **C24（UI）** ページ送り | P `search.spec.ts`: continues with the cursor without duplicates and ends cleanly（70 件・重複なし・終端の表示）、changing the expression starts again from the first page。`errors.spec.ts`: cursor_expired / cursor_generation_unavailable / invalid_cursor。V `controller.test.ts`: paging（期限切れで表示を残す・200 未満でも `next_cursor:null` で完了・二重の「もっと見る」は無視） |
| **検索式 ↔ チップ ↔ フォームの往復** | V `vectors.test.ts`: `valid` 全件で `serialize(ast)===canonical`、チップの分解と組み直し、何も変えないフォームの適用が不変、`invalid` の span の UTF-16 変換。V `form.test.ts`: OR・NOT・無視する拡張の片側編集、根が OR の式の包み方、引用の明示。**P `vectors.spec.ts`: 全ベクトルを実際のパーサに通し AST と canonical が一致、`serialize(ast)` の再パースが同一、`invalid` の code と span が一致、種を固定した 400 件のランダムな式で `serialize(server ast)===server canonical`** |
| `live:` の生成と上限（設計 T5・T6） | V `vectors.test.ts`: live generation／grammar limits（4 演算子＋live＝5 は通り根 OR の括弧込みで 6 は不可、補助平面の 256／257 scalar）。V `controller.test.ts`: refuses to turn live on when…（5 演算子の式）。P `live.spec.ts`: the switch sends (root OR in parentheses) live:true…／too many operators |
| 配信・埋め込み・CSP・キャッシュ・圧縮・404（T20〜T24） | P `serve.spec.ts`（6 件）、R `test_fixture::web_*`（5 件）と `web::tests`（4 件）。CSP の違反ゼロと外部の通信ゼロ（HTTP と WS の接続先）は P の「a full session…」。静的の別枠は R `web_static_requests_do_not_spend_the_api_rate` と S `traefik-listeners.py` |
| スタブと必須（T26） | R `web_required_mode_embeds_the_real_ui`、S `tests/web-embed.sh`（スタブ→必須で欠落は失敗→作成→変更・ソースマップ・圧縮ファイルの欠落・dist 外のパス・参照先の欠落・manifest なしはすべて失敗→削除でスタブに戻る） |
| 一度きりの検索の完了（T40） | V `relay.test.ts`: searchOnce（EVENT*→EOSE→CLOSED が成功、0 件も、EOSE 前の CLOSED は失敗）、CLOSED classification |
| live の再接続・CLOSED の分類・1008（T33〜T36） | V `relay.test.ts` の LiveClient（9 件）、P `live.spec.ts` の scripted relay（1001 後の再購読 limit=50・CLOSED＋1001 の二重予約なし・枠の超過は再試行なし・一度きりの理由が live で来たら不整合・1008 の休止と 65 秒後の再開・失敗した upgrade・非表示のタブ） |
| live の開始・復旧の空白（T30b・T34） | V `controller.test.ts`: after EOSE page 1 fills the gap／on recovery a second page made only of unknown ids flags a possible gap |
| 検索の版（T8b）・再試行の予算（T42・T43） | V `controller.test.ts`、P `errors.spec.ts`: an older slow search never replaces the newer one／429 retries once／persistent 429 and 503 stop after two automatic retries／a long Retry-After is not retried／real-server rate limit |
| エラーの表示（T41） | P `errors.spec.ts`: server texts are never shown／network failure |
| タブを閉じた後の枠の解放（T38） | P `live.spec.ts`: closing the tab releases the subscription on the server（`argus_serve_open_subscriptions` の 0 を確認） |
| 共有レート（T39） | V `storage.test.ts` RateGate、P `ui.spec.ts`: continuous typing makes at most a couple of parse calls |
| 表示の安全（T25・T47） | V `text.test.ts`（bidi・リンクのスキーム・ユーザ情報・過大な URL）、P `search.spec.ts`／`ui.spec.ts`（`<img onerror>`・`<script>`・`javascript:` を含む投稿が text のまま、`window.__pwned` が立たない） |
| NIP-19（bech32） | V `bech32.test.ts`（NIP-19 の公開ベクトルと不正入力） |

## 6. 設計からのずれと、実装中に見つかったこと

1. 詳細は 2 ペインでなく、デスクトップ・モバイルとも `<dialog>` のシート。
2. **CSP の試験が実際の違反を見つけた**: テンプレートの `style=""` 属性 6 か所が `style-src 'self'` に違反した（`securitypolicyviolation` の検出）。すべてクラスにした。`scripts/safety.mjs` が `dist` の `style=""` を禁止する。
3. **画面写しが UI の不具合を見つけた**: 検索中は「検索」ボタンを無効にしていたため、Enter も止まり、遅い検索を新しい検索で置き換えられなかった。無効化をやめた（`errors.spec.ts` の応答の逆転の試験が守る）。
4. リアルタイムのスイッチをエラー（演算子の上限など）で拒否したときに、画面のチェックが残る不具合を試験が見つけ、状態を元に戻すようにした。
5. 詳細の「この投稿者で絞る」は、閉じるダイアログが開いた元へフォーカスを戻すのを待ってから検索欄にフォーカスする。
6. 429 の待ちは秒のカウントダウンでなく、自動の再試行中の「N 秒後に再試行します（1/2）」と手動の「再試行」。`Retry-After` が 30 秒を超えるときは自動で再試行しない。
7. **`FEATURE_SEMANTIC`（ビルド時のフラグ）は入れていない**。S4 の部分は無効の部品（つまみ・mode・似た投稿）と、型（`SearchRequest.weight`・`SimilarRequest`・`coverage`・`ranking`）、「準備中」の表示まで。HTTP の本文に意味の指定は出ない（試験で確認）。
8. 複数タブでの 429 の休止の共有（`BroadcastChannel`）は `RateGate` の単体試験だけで、2 タブの画面試験は入れていない。
9. 実サーバでのカーソルの期限切れ（再起動の 409）と、実サーバでの 503 は、画面試験に入れていない（偽のサーバの 409・429・503 の応答と、既存の Rust の試験に委ねた）。
10. Firefox・WebKit は未実施（この環境の Playwright は Chromium のみ）。公開条件は Chromium。
11. チップ: `猫 OR 犬 -spam kind:1` は文法どおり `猫 OR (犬 -spam kind:1)` になり、OR の枝の中の AND は 1 つの「式」チップ（読み取り専用）で表す。個別の編集は式の欄で行う。
12. Traefik の試験は、指定の v3.7.1 ではなく `traefik:v3`（3.8.0）で実施（`ARGUS_TRAEFIK_IMAGE` で切り替え）。
13. `cargo deny` は PATH に無く S1 の道具を借りた。
14. 画面試験の proxy は `*.localhost` の Host から試験ごとの `X-Forwarded-For` を作り、試験どうしでレートのバケットを共有しない（`web/e2e/stack.mjs`）。

## 7. 画面写し（`docs/s5-screens/`）

試験用の合成のデータだけ（鍵・名前・本文は `web/e2e/fixture.mjs` が作る）。デスクトップ（1100×760）とスマートフォン（390×780）の各 6 枚: `*-1-empty`（空）・`*-2-results`（結果）・`*-3-detail`（詳細）・`*-4-advanced`（詳細検索）・`*-5-live`（リアルタイム中。新着 1 件のボタン）・`*-6-error`（429・長い `Retry-After` で手動の再試行）。`just web-screens` で作り直せる。

## 8. S4 の取り込みのときの申し送り

1. S4 を main に取り込んだ後に rebase し、`just check`・`just check-all`・画面試験をやり直す（計画 §4 S5）。
2. 有効にするもの: つまみ（`weight`: 省略＝既定の融合、0＝キーワードのみ。型は `number | undefined` を保つ）・mode の切り替え（AST 上で式直下の AND 項に置き、根が OR なら括弧で保持。`live:` と同じ規則）・似た投稿（`POST /api/similar {id,q?,limit?,cursor?}`、422 `unavailable_seed` の表示）・プロフィール検索（`POST /api/profiles`）。応答の `ranking`・`partial`・`reason`・`coverage`（オブジェクトまたは null、`ratio:null`）は表示済み（`Results.svelte`）。HTTP の本文への `weight`・mode の追加と、カーソルの同一性（経路・seed・mode・weight）は S4 の契約に従う。UI はカーソルを解釈しない。
3. NIP-50 に HTTP の `weight` は持ち込まない。意味 live を有効にするときは、再送の `limit` が τ を変える条件（S4 の `api.md`）と D36 の opt-in／1001 統合後の契約を再確認する。
4. WS の寿命: S3 は CLOSED なしの 1001、S4 は `error: connection lifetime reached; please reconnect` の CLOSED の後に 1001。`relay.ts` は両方を受け、二重の再接続を予約しない（試験済み）。O1 も S4 の `error: live delivery interrupted; please re-subscribe` と S3 の 1001 の両方を再購読として扱う。
5. `unsupported_mode` の表示（「まだ使えません」）は、S4 が入ると `mode:semantic` が通るので、`messages.ts` と `errors.spec.ts` の該当の試験を更新する。

## 9. S6・main の整形に向けた申し送り

- 公開の前に、`deploy/argus.toml` の `public_origin`（コメントを外す）と Traefik の `argus-static` を適用する。`public_origin` が実際の origin と違うと、CSP の `connect-src` が WS を止める（`'self'` は残るので、同じ origin なら動く）。
- Traefik の静的の同時数 8 と、サーバの `static_http` 32・`static_request`（毎分 120・burst 40）は固定値。実際の負荷を見て調整する。
- `cargo deny`・`just e2e`（Docker）が前提の環境を確認する。

## 10. `just e2e` の結果

1. 1 回目: 107 件成功・1 件失敗。失敗は `search::s3_read_only_wire_and_cursor_use_real_ingest_and_serve_processes` で、`Accept: application/nostr+json;q=0, */*` の `GET /` が 404 であることを期待していた（WebUI が無かった時の期待）。S5 で `GET /` は WebUI を返すのが正しい挙動なので、期待を**厳しくした**: 200 で本文に `<html` を含み JSON として読めないこと、`/assets/missing.js` と `/index.html` は 404（`tests/e2e/search.rs`）。
2. 2 回目: 107 件成功・1 件失敗。失敗は S5 と無関係の `wire::catchup_fetches_full_id_batches_without_splitting`（`proxy.rs:234` の「timed out waiting for wire frame at proxy」、4 スレッドの並行の負荷下のタイムアウト）。同じ試験を単独で 2 回実行すると 12 秒で成功した。期待値は緩めていない。
3. 3 回目（全体）: **108 件成功**。コンテナの残りなし（`run.sh` の検査）。

## 11. レビューの差し戻し 1（当時の版）

先に再現の試験を書き、当時の版 の実装で失敗することを記録してから直した。Vitest の再現は `web/test/regressions.test.ts`（13 件）、そのほかは下の表。**修正前（当時の版）の失敗の記録**:

| # | 指摘 | 再現の試験 | 修正前の失敗 | 修正 |
| --- | --- | --- | --- | --- |
| 1 | live の切り替えで進行中のページ送りのロックが残る／初回検索の途中で `loading` が残る／書き出しが別の検索の結果を出す | `regressions.test.ts` 1.（3 件） | `busyMore` が true のまま（`expected true to be false`）、`status` が `loading` のまま、`loadAll()` に `stale` が無い（`expected undefined to be true`） | 版の変更を `bumpVersion` 1 か所に（中止・ロック・再試行の表示・`loading` を一体で解放）。`loadAll()` は版の分の `hits` と `stale` を返し、App は版が変わった書き出しを中止 |
| 2 | 継続のページが 120 秒の期限を延ばす／429 の待ちが Retry-After より短い／明示の操作が休止を見ない／失敗した新検索が古いカーソルを引き継ぐ | `regressions.test.ts` 2.（4 件） | 3 回目の要求が送られた（`expected 3 to be 2`）、999 ms 以内に 2 回目の要求（`expected 2 to be 1`）、`delay('user')` が 0、`nextCursor` が `'old'` のまま | 期限は初回の確定の 1 つ。送信前にも検査。ジッタは足すだけ。`RateGate` の休止は明示の操作も待たせる。検索開始時にカーソルを捨てる。「最初から」・手動の再試行は表示中の検索を使う |
| 3 | NIP-11 の禁止を `live:true` の手書きで迂回／後から来た HTTP のページが新着と重複／バッファの切り捨てが無言 | `regressions.test.ts` 3.（3 件） | Socket が 1 本作られた（`expected 1 to be +0`）、`[…(3)]` が `[…(2)]` と不一致（ID の重複）、`freshTruncated` が undefined | 開始の判断は `startLive` の 1 か所。ID の担当は検索版の内側で 1 つ。件数 500・16 MiB の枠と切り捨ての表示、確認不能（全件が未知で続きあり）の表示。REQ も共有予算（`reqDelay`）を使う。複数タブの休止の共有は `scripts.test.ts` |
| 4 | フォームが古い解析に書き込む／チップも／v1 の語の変換が括弧に接する形を扱えない | `regressions.test.ts` 4.（1 件）、`scripts.test.ts` v1 live words（10 件）、P `search.spec.ts` the form is built from the parse of the text in the box | `c.input` が `'猫'` でなく `'a'` に書き換わった（`expected 'a' to be '猫'`）。v1 の変換は新規の関数（修正前の正規表現は空白境界のみ。括弧・引用・否定の試験は修正後に追加） | 解析は入力版を持ち、フォームは（入力版・AST）のスナップショット。古い版は拒否して開き直しを促す。チップは解析が追いつくまで無効。`quoteV1Live` のトークン走査 |
| 5 | 圧縮した表現の検証が無い（`index.html.br` を壊しても `ARGUS_REQUIRE_WEB=1` が成功） | `tests/web-embed.sh` の 5 件（壊れた br・壊れた gz・別ファイルの圧縮・favicon／THIRD_PARTY が manifest に無い）、`scripts.test.ts` dist verification | `FAIL: build must fail: a corrupted brotli representation (non-empty garbage)`（ビルドが成功してしまった） | manifest は 3 表現それぞれの sha256 と長さ（8 項目）。パック時に br・gz を戻して一致を確認。`build.rs` が 3 表現を照合し、必須の 3 ファイルを要求。`verify-dist.mjs` を `web-check` に追加 |
| 6 | `public_origin = "https://*"` が CSP のワイルドカードになる／`safety.mjs` が文字列内の URL を見落とす／origin の検査が `endsWith` | R `web::tests::public_origin_accepts_only_a_single_canonical_origin`、`scripts.test.ts` safety scan（5 件）、P `serve.spec.ts` a full session… | R: 最初の不正な値（`https://*`）が受理されて panic。safety: `const LEAK = 'https://example.test/x'` を足しても `safety check passed`・終了 0。P の origin 検査は検査の強化（修正前も実装は正しく通る） | `ws_origin` は単一の正規の origin のみ（https は DNS 名、http はループバック）。`safety.mjs` は字句走査で URL のリテラルを検出（許可は 3 ホスト）。P は HTTP と WS の origin の完全一致 |
| 7 | 書き出しの 8 MiB が UTF-8 のバイト数でない | `regressions.test.ts` 7.（2 件） | CSV 9,620,643 B・JSON 9,635,832 B（`> 8,388,608`） | 区切り・BOM・JSON の整形まで UTF-8 のバイト数で数える（JSON は整形後の文字列と一致することを試験）。画面が保持する生イベントは件数の枠と、ライブの一覧のバイト概算の枠（設計 §13） |
| 軽微 | 静的の Accept 判定の差・静的の拒否の観測・ハッシュの上限・check-all の順序・license の AND/OR・固定 sleep の lint の対象・共有リンクの説明 | R `web_accept_header_decides_between_nip11_and_the_ui`、R `web_refusals_are_counted_apart_from_api_refusals`、`scripts.test.ts`（hash round-trip・licenseOk・JSON の完全一致）、`eslint.config.js` | 修正前の失敗は未記録（新しい試験・設定。ハッシュは旧上限 2,048 では 1,024 byte の式が往復できない） | 判定の表と runbook「WebUI の経路」、`static_rate_limited`／`static_busy` の理由、上限 3,200、`web-check` は `web-build` に依存、SPDX の評価、`test/` にも固定 sleep の禁止、ヘルプに POST の説明 |

その他の確認:

- Firefox の煙の試験（`@smoke` 3 件: 検索・同一 origin の live で CSP の違反ゼロ・明示の `public_origin` の WS）が成功（`just web-e2e-firefox`、`ARGUS_FIREFOX=1`）。WebKit は未実施。
- `tests/traefik-listeners.py` は `traefik:v3.7.1`（digest `sha256:6b9cbca6fac42ab0075f5437d8dc1685cfd188626d8d515839ea94f8b6271c42`、`docs/s3r-deploy-report.md` と同じ）で成功。
- 検証の結果（最終）は下の「差し戻し 1 の検証」。

### 差し戻し 1 の検証

| 検証 | 結果 |
| --- | --- |
| `just check` ×3（Node なし・`web/dist` なし＝スタブ。PATH に Node を置かない） | 3 回とも成功 |
| `just web-check`（`web/dist` が無い状態から。`web-build` に依存するようにした）、`just web-test` | 成功。Vitest は 8 ファイル・183 件 |
| `just web-e2e` ×2（Chromium、`retries: 0`） | 2 回とも **63 件成功**（約 40 秒） |
| `just web-e2e-firefox`（`@smoke` 3 件） | 成功 |
| `just web-embed-check`（失敗条件 14 件）、`just web-repro`（全 17 ファイル一致） | 成功 |
| `ARGUS_REQUIRE_WEB=1 cargo build --locked --release -p argus` | 成功（224,865,512 B） |
| `tests/traefik-listeners.py`（`traefik:v3.7.1`） | 成功 |
| バンドル（gzip） | 入口 JS 41,958 B・CSS 1,860 B・全アセット 45,077 B、埋め込みの合計（3 表現）205,824 B / 予算 1.5 MB |

`just e2e`（Docker）は再実行していない（Rust の変更は `http.rs` の拒否の理由の分類と `web.rs`・`build.rs` だけで、`just check` の `cargo test --workspace` で確認）。WebKit は未実施（ホストに必要な共有ライブラリが無い）。

## 12. 3 回目（再レビューの残り 3 件、当時の版）

レビュアーの対照を再現の試験にし、当時の版 で失敗することを記録してから直した（`web/test/regressions.test.ts` の part 3 と `web/test/scripts.test.ts`）。

| # | 指摘 | 試験名 | 修正前（当時の版）の失敗 | 修正 |
| --- | --- | --- | --- | --- |
| 1 | 長い Retry-After を守らない（120 秒で切る） | 3.1 a manual retry sends nothing before the 180 s…／the live REQ also waits for the original deadline／another tab learns the full pause | 手動の再試行が 180 秒より前に 2 回目を送った（`expected 2 to be 1`）、REQ が休止中に送られた（`expected 1 to be +0`）、他のタブの休止が 119,041 ms（`expected 119041 to be greater than 170000`） | `api.ts`・`RateGate`・タブ共有の 120 秒の切り詰めをやめ（1 日の安全弁のみ）、表示と自動の再試行の上限（自動 30 秒）と次の送信の時刻を分けた。待ちの表示（`held`）を追加。境目は 120.001 秒に手動の再試行を要求して 178 秒まで送らず 180 秒の後に送る試験 |
| 2 | live の空白が確認不能でも警告されない／非表示から戻る経路が `limit:0` | 3.2 the first overlap page repeats a known id…／after a reconnect, mixed known and unknown ids…／coming back from a hidden tab…（対照: 範囲を完全に覆うページは警告なし）、P `live.spec.ts` a hidden tab…（REQ の limit が `[0, 50]`） | `gapUnverified` が undefined（`expected undefined to be true`、2 件）、復帰の REQ の limit が 0（`expected +0 to be 50`） | 最後に確認したページに続きが残れば「未確認」と通常の検索への導線。続きが無ければ警告なし。復帰は `start(…, recovery=true)` で復旧と同じ重ね合わせ |
| 3 | 外部 URL の静的検査が CSS を見落とす | 3.3 an unquoted url() in a .css file and in a Svelte <style>／quoted, protocol-relative, @import and font-face forms（許可: 相対・`data:`・コメント内） | 検査結果が空（`.css` の引用無し `url()` と Svelte の `<style>` の両方）。`expected [] to have a length of 1` | CSS 専用の走査（絶対 URL・`url(`／`@import` の後ろのプロトコル相対）を、`.css`・Svelte の `<style>`・生成物の CSS と HTML に適用 |

### 検証

| 検証 | 結果 |
| --- | --- |
| `just check`（Node なし・スタブ） | 成功 |
| `just web-check`（dist なしから）、`just web-test` | 成功。Vitest は 193 件 |
| `just web-e2e` ×2（Chromium、`retries: 0`） | 2 回とも 63 件成功 |
| `ARGUS_REQUIRE_WEB=1 cargo build --locked --release -p argus` | 成功 |
| 埋め込みの合計（3 表現） | 207,558 B / 予算 1.5 MB |

### 12 の追記: 最後の再判定の残り 3 件（当時の版）

独立の対照を先に試験にし、当時の版 で失敗することを記録してから直した（`web/test/regressions.test.ts` の part 4、`web/test/scripts.test.ts`）。

| # | 指摘 | 試験名 | 修正前（当時の版）の失敗 | 修正 |
| --- | --- | --- | --- | --- |
| 1 | ちょうど 1 日の休止を別のタブが受け取らない | 4.1 exactly one day (same clock tick) is accepted by the receiving tab（対照: a notice beyond one day is ignored by the receiving tab） | 受信側の `delay('user')` が 0（`expected +0 to be 86400000`）。上限超過の対照は修正前も修正後も通る（上限超過を捨てる境目の確認） | 受信側の比較を `<=` にして送信側の安全弁（1 日を含む）と同じ境目に |
| 2 | 終端まで確認できても、全件が新着のページで警告が残る／続きがあると「未確認」が別の警告に隠れる | 4.2 page 2 is all new and is the end of the results…／page 2 is all new but results continue…（非表示からの復帰、limit 50、第 1 ページは既知＋新規、第 2 ページは新規のみ）。既存の `controller.test.ts` の同じ場面の期待も、旧判定の `gapUncertain` から「警告なし」に更新 | どちらも `gapUncertain` が true（`expected true to be false`） | 関連度順の ID の既知／未知を空白の根拠から外し、最後のカーソルだけで「未確認」を判定（終端なら警告なし）。`Results.svelte` の未確認の表示は他の警告に隠れない。取得失敗とバッファ切り捨ての `gapUncertain` は維持 |
| 3 | 生成 HTML のプロトコル相対の外部 URL が safety を通る | `scripts.test.ts` part 4.3（`//host` を src・href・srcset・poster・Svelte のマークアップで検出。陰性: 相対パス・`#`・`?`・許可ホスト・コメント・本文の `//`） | `<link href="//example.test/a.css">` 等の検査結果が空（`expected [] to have a length of 1`） | HTML のリソース属性（srcset は分割）を取り出し、`//host` も host の判定へ。生成物の HTML と Svelte のマークアップに適用 |

直した後のチェック: `just check`（Node なし・スタブ）成功／`just web-check`（dist なしから）成功／`just web-test` 199 件成功／`just web-e2e` ×2 とも 63 件成功／`ARGUS_REQUIRE_WEB=1` の release ビルド成功。埋め込みの合計 207,359 B。

## 13. QA の軽微 2 件（F1・F2、当時の版）

| # | 内容 | 試験 | 結果 |
| --- | --- | --- | --- |
| F1 | 429 の待ちの表示を、休止の終了時刻まで毎秒減るカウントダウンにした（`RateGate.onPause` が表示だけに通知。送信の可否は変えていない）。aria-live は開始・残り 10 秒以内・再開の 3 点だけ。設計 §3.4・§13・§15 を更新 | P `errors.spec.ts` 429 countdown: a long Retry-After counts down second by second…（180 秒: 約 180→120→90→10 以内→再開、読み上げは途中で変わらない）／a manual retry still waits for the original deadline（40 秒）。V `scripts.test.ts` RateGate tells the display about pauses | 成功 |
| F2 | 全画面に視覚的に隠した h1 を置き、空の画面の見出しは h2 にした | P `ui.spec.ts` axe の検査に `best-practice` を追加（結果・詳細・詳細検索・保存・ヘルプ、ライト・ダーク） | 修正前は `page-has-heading-one`、修正後は違反 0 |

チェック: `just check`（Node なし・スタブ）成功／`just web-check`（dist なしから）成功／`just web-test` 200 件成功／`just web-e2e` ×2 とも 65 件成功／`ARGUS_REQUIRE_WEB=1` の release ビルド成功。埋め込みの合計 209,002 B。
