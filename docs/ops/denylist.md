# Argus の拒否リスト

配置先は `data/denylist.json`。設定の `denylist` または環境変数 `ARGUS_DENYLIST` で変更できる。JSON は空でない文字列の `source` と、32 バイトの公開鍵を示す 64 桁小文字の hex 文字列の配列 `pubkeys` を持つ。重複する鍵は読み込み時にまとめる。全件解除を意図する場合は空配列にする。

## write policy から作成する

1. 手元の write policy の作業コピーで `lib/config.mjs` を開き、`pubkeyDenyList` の公開鍵だけを 1 行に 1 件ずつ、アクセス権を絞ったローカルファイルへ転記する。コメントや引用符を含めず、対象の版を確認する。
2. 下記の `keys_file` と `write_policy_revision` にそのファイルのパスとレビューした版を設定し、Argus のデータディレクトリを指定して実行する。作業コピーのモジュールは評価しない。
3. 元の鍵リストと件数を手元で照合し、一時的な鍵ファイルを削除する。拒否リストを変更したときは同じ手順でファイルを生成する。

```bash
set -euo pipefail
umask 077
dest="${ARGUS_DATA_DIR:-data}/denylist.json"
mkdir -p "$(dirname "$dest")"
out=$(mktemp "${dest}.XXXXXX")
trap 'rm -f "$out"' EXIT
jq -e -n --arg source "writepolicy@${write_policy_revision:?}" \
  --rawfile keys "${keys_file:?}" '
  ($keys | split("\n") | map(select(length > 0))) as $pubkeys
  | if all($pubkeys[]; test("^[0-9a-f]{64}$")) then
      {source: $source, pubkeys: ($pubkeys | sort | unique)}
    else error("invalid denylist key format") end
  ' > "$out"
mv "$out" "$dest"
```

`argus ingest` と `argus backfill` は、ファイルが無い場合や JSON が壊れている場合に起動エラーを返す。Minos はこのリストを判定の列の版に含め、kind 5 はリストに関係なく認証・未来日・大きさを検査する。既存文書の削除と、拒否リストから外れた作者のイベントの再取得は S2 の取り込み処理で接続する。
