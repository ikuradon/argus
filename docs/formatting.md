# Rust・WebUI 以外の整形

インデントは空白 2 個。Rust は既存の `cargo fmt`、`web/` は既存の
`just web-fmt` と WebUI の設定を使う。今回の移行の基点は 当時の版。

| 対象 | 道具と固定版 | ルール |
| --- | --- | --- |
| Bash | shfmt 3.12.0（`.mise.toml`） | `.editorconfig` で Bash、空白 2 個。既存の書き方に多い case の字下げとリダイレクト後の空白を指定。簡約は無効 |
| Python | Ruff 0.15.10（`.mise.toml`） | `ruff.toml` で空白 2 個、120 桁。format と既定の lint を実行 |
| TOML | Taplo 0.10.0（`.mise.toml`） | `taplo.toml` で空白 2 個。キー順と配列の改行を保ち、整形差と TOML の構文・重複キーを検査 |
| JavaScript・YAML | oxfmt 0.81.0、oxlint 1.96.0（`web/package-lock.json`） | ルートの設定で空白 2 個。JS は WebUI と同様の引用符・折り返し、正当性の lint。YAML は oxfmt の YAML 対応を使用 |
| C・Dockerfile・justfile | 手整形 | C のブロックと継続、Dockerfile の継続、just のレシピとその中の字下げを空白 2 個でそろえる |

Ruff の既存コードの例外は 3 ファイルだけ。QA の `qa-embedding-ann.py` に
`E401/E741`、`qa-embedding-pool.py` に `E741`、spike の
`s0b/image/bench.py` に `F401` を設定した。今回は既存の import と変数名を保つ。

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
- ロックファイル、生成物（`target/`、`node_modules/`、`data/` など）、
  spike の測定結果。
- Makefile は既定のレシピ区切りのタブを保つ。here-doc、文字列や設定内の空白は
  データとして保つ。

## 整形だけのコミット

| 対象 | コミット | ファイル | 追加行 | 削除行 |
| --- | --- | ---: | ---: | ---: |
| Bash | 当時の版 | 24 | 705 | 618 |
| Python | 当時の版 | 28 | 2,753 | 2,358 |
| TOML | 当時の版 | 3 | 51 | 51 |
| JavaScript | 当時の版 | 6 | 917 | 752 |
| YAML | 当時の版 | 6 | 84 | 84 |
| C・Dockerfile・justfile | 当時の版 | 5 | 84 | 84 |
| 合計 | | 72 | 4,594 | 3,947 |

道具の設定は 当時の版、チェックへの組み込みは 当時の版。

## 計測用の束

`night.sh`、`measure.sh`、`capacity.sh`、`observe.sh` は
`bash -n` と位置・コメントを除いた構文木で確認した。`collect.py`、
`capacity.py`、`fixture.py`、`tools/loadtest` は Python の構文木が一致した。
`fixture.py` は時計と乱数を固定し、通常と 1,024 バイトのイベント各 10 件の
署名済み出力も比較した。`measure.sh search 20` は Docker の代わりにローカルの
スタブを使い、16 並列・各 20 回の引数、設定の選択、出力が一致した。
`fanout.mjs` は構文木で比較した。括弧と論理演算の結合の整形は評価順を保つ。
公開・計測・容量計測の Compose は同じ入力で解決後の JSON が一致した。

整形でファイルのバイトが変わるため、次に束を作成するときは `SHA256SUMS` と
アーカイブの SHA-256 を再生成する。本番ホストの現行の束はそのまま使う。

## 検証

- Bash 26 本の `bash -n` と shfmt の構文木比較、Python 28 本のコンパイルと
  `ast` 比較、コーパス収集の unittest 2 件が成功。JavaScript 6 本の構文木、
  変更した TOML 3 件の値と YAML 6 件のタグ・値も比較した。
  C・Dockerfile・justfile の整形コミットは空白を除いた差分が 0。
- `just check-format` と `just check-node-format` が成功。
  一時リポジトリで、Shell・YAML の整形差、Python の未定義名、TOML の重複キー、
  JS の `debugger` で失敗することも確認した。道具の無い PATH では案内を出して失敗した。
  `just --dry-run check-all` で両方の整形確認と WebUI の確認が呼ばれることを確かめた。
- `just check` は Node がない PATH で直列・4 並列とも終了 0。
  最初の並列実行では既存の `ids_protocol_details_are_counted_and_logs_use_only_fixed_fields`
  が期待ログ 10 件に対して 0 件で失敗した。同じ Rust テストバイナリを
  2 並列で 30 回実行すると 2 回再現した。Rust のソースと試験は基点と同一。
- `just check-s3r` は Rust 50 件・Node 8 件、`just check-data` は実コーパス
  20 万件の検証、`just check-strfry` は fork との往復が終了 0。
- `just web-check` は終了 0。ローカルの Traefik 3.8.0 でルート試験、
  promtool でアラートの試験 2 ファイルも終了 0。
- `just e2e` はローカルの Docker で 1 回実行し、115 件合格、失敗・ignore 0。
  20 万件の spool と並行するライブ公開の p95 は 0.511 秒（上限 5 秒）。
