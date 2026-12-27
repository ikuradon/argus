# WebUI の文言と表示言語

WebUI は日本語と英語で表示する。文言は言語ごとの辞書 `web/src/lib/i18n/dict/<言語>.ts` にだけ書き、
コンポーネントには書かない。ライブラリは使わず、型の付いた普通のオブジェクトにしている（引数のある文言は関数）。

## 文言の足し方（how to add UI text）

1. `dict/ja.ts` の合う節にキーを足す。この辞書の形が型 `Dict` になる。
2. `dict/en.ts` に同じキーを足す。無ければ `svelte-check`（`just web-check`）が失敗する。英語は直訳でなく、
   Nostr の利用者に自然な文と NIP の用語で書く。
3. 表示する場所で読む。

```svelte
<script lang="ts">
  import { t } from '../lib/i18n/index.svelte';
</script>

<button aria-label={t().common.close}>…</button>
<p>{t().results.fresh(count)}</p>
```

- `t()` は表示する場所（テンプレート、`$derived`、関数の中）で呼ぶ。モジュールの定数に取ると、辞書を読む前に
  呼んで失敗し、言語の切り替えにも付いてこない。
- 状態には文字列でなくキーか関数を持つ（`say = () => t().app.saveFailed`）。表示中の文言も切り替わる。
- 文の途中に演算子やキーがあるときは、文を分けずに `` `since:` `` と `[[Esc]]` を書き、`Rich.svelte` で表示する。
  値は `{name}` で受ける（`<Rich text={…} values={{ name }} />`。値は記法として読まない）。
- **サーバの誤り**は `code` から引く。`errors` に `code` と同じ名前のキーを足し、`lib/messages.ts` の `RETRY` に
  できること（再試行など）を足す。サーバの `message` は表示しない。画面だけの失敗は `page_` で始める。
- **演算子を足す**ときは、`lib/complete.ts` の `KEYS`、辞書の `complete.keys`・`complete.values`・`chips.labels`、
  要れば `form` と `help`、`docs/public-api.md` と `docs/public-api.en.md`（`web/src/` に同じ写し）。
- 数は `t().number(n)`、日付と相対時刻は `lib/text.ts`・`lib/aggregate.ts` を通す。日付は JST で、英語の文言には
  そう書く。英語の画面の日付ボタンは、日本語の語（`今日`）でなく JST の日付を式に入れる。
- 表示言語は検索式・共有リンク・API に入れない。

試験（`web/test/i18n.test.ts`）は、辞書のキーの過不足、演算子の説明の欠け、`src/` に直接書いた文言（テンプレートと
属性の文字、すべての日本語の文字列）を見つけて失敗する。`{条件 ? 'Text' : ''}` のような式の中の英語は見つけられない。

ほかの単体試験は日本語の辞書で動く（`web/test/setup.ts`）。

## 統計のページの文言

`/stats`（`web/src/stats/`）は検索画面と別にビルドし、辞書を読まない。文言は `web/src/lib/i18n/stats.ts` に 2 言語とも書く。
言語の選択（`argus.v2.lang`）は検索画面と同じものを使う。

## 言語の足し方

`dict/<ISO 639-1>.ts` を `const xx: Dict = {…}; export default xx;` で足す。言語の一覧と切り替えは
ファイルから作るので、ほかに変えるのは `lib/i18n/stats.ts`（統計のページ）だけ。API の説明は `apiDoc` で選ぶ（訳が無ければ `'.en'`）。

言語ごとの辞書は別のチャンクで、使う言語の 1 つだけを画面の前に読む。大きさの上限は `web/scripts/budget.mjs`。

## どの言語で表示するか

1. この端末で選んだ言語（`localStorage` の `argus.v2.lang`。設定の `argus.v2.prefs` とは別で、「保存データをすべて
   削除」で消える）
2. ブラウザの言語の一覧のうち、辞書のある最初の言語
3. 英語
