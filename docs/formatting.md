# Rust・WebUI 以外の整形

インデントは空白 2 個。Rust は既存の `cargo fmt`、`web/` は既存の
`just web-fmt` と WebUI の設定を使う。

| 対象 | 道具と固定版 | ルール |
| --- | --- | --- |
| Bash | shfmt 3.12.0（`.mise.toml`） | `.editorconfig` で Bash、空白 2 個。既存の書き方に多い case の字下げとリダイレクト後の空白を指定。簡約は無効 |
| Python | Ruff 0.15.10（`.mise.toml`） | `ruff.toml` で空白 2 個、120 桁。format と既定の lint を実行 |
| TOML | Taplo 0.10.0（`.mise.toml`） | `taplo.toml` で空白 2 個。キー順と配列の改行を保ち、整形差と TOML の構文・重複キーを検査 |
| JavaScript・YAML | oxfmt 0.81.0、oxlint 1.96.0（`web/package-lock.json`） | ルートの設定で空白 2 個。JS は WebUI と同様の引用符・折り返し、正当性の lint。YAML は oxfmt の YAML 対応を使用 |
| C・Dockerfile・justfile | 手整形 | C のブロックと継続、Dockerfile の継続、just のレシピとその中の字下げを空白 2 個でそろえる |

Ruff の既存コードの例外は、使い捨ての計測スクリプトの `docs/history/requirements-v2-bench/**/*.py` だけ
（`ruff.toml`）。`spike/` の 3 ファイルの例外は、`spike/` を 2026-12-17 に削除したときに外した。

## チェックの入口

リポジトリのルートから Git 管理下のファイルを対象にする。拡張子のない
`tools/prepare-s3-measurements` と `tools/run-s3-local-load` は Bash、
`tools/loadtest` は Python に含める。チェッカーは Bash 4.4 以降を使う。

```sh
mise install shfmt ruff taplo
mise exec -- just check
mise exec node@24.22.3 -- just web-install
mise exec node@24.22.3 -- just check-all
```

- `just check-format` は shfmt、Ruff、Taplo の入口で、`just check` の最初に実行する。
  Node は不要。道具が PATH に無い場合はインストール方法を表示して失敗する。
  整形差、構文エラー、Ruff の指摘で失敗する。Taplo の検査はスキーマ取得を行わない。
- `just check-node-format` はルートの oxfmt・oxlint の入口で、`just check-all` に入る。
  Node 24 と `just web-install` で導入したロック済み依存を使う。
  整形差と oxlint の警告でも失敗する。`just web-check` は WebUI 用の入口。
- リポジトリに CI サービスの設定ファイルはない。CI からも Node なしのジョブは
  `just check`、WebUI を含むジョブは `just check-all` を実行する。同じ失敗条件が適用される。

## 整形の対象外

- `web/`、Rust のソースと `rustfmt.toml`。Markdown のハード改行は保持する。
- `tests/query-vectors.json`、`tests/nip50/wire.json`、`tests/` の JSONL、
  評価入力 `eval/queries.yaml`。
- ロックファイル、生成物（`target/`、`node_modules/`、`data/` など）。
- Makefile は既定のレシピ区切りのタブを保つ。here-doc、文字列や設定内の空白は
  データとして保つ。

2026-12-06 の導入の記録（整形だけのコミット、計測用の束の確認、検証）は
[history/formatting-migration.md](history/formatting-migration.md)。
