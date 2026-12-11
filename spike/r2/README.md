# Argus R2 計測束

Ubuntu 22.04 x86-64 の本番ホストで使用する。Bash、Docker、Python 3、curl、jq、timeout が必要。ビルド済みの musl バイナリを同梱している。rclone は Docker の `rclone/rclone:latest`（1.72.1 以上）を使う。Docker イメージが取得済みなら実 R2 での所要時間の目安は **1〜3 分**。

`r2-bench-bundle.tar.gz` と `r2-bench-bundle.tar.gz.sha256` の両方を本番ホストの同じディレクトリに置く。Docker と `/root/.config/rclone` にアクセスできる root シェルから実行する。

```sh
sha256sum -c r2-bench-bundle.tar.gz.sha256 &&
  tar -xzf r2-bench-bundle.tar.gz &&
  bash ./r2-bench-bundle/bench-r2.sh > argus-r2.json
```

rclone の設定ディレクトリを読み取り専用でマウントする。ゲートウェイとメトリクスのホスト側待ち受けは 127.0.0.1。実験では `r2:argus-backup/argus-spike/range-<乱数>` に合成索引を置き、計測後にその接頭辞だけを削除する。終了処理はコンテナと専用ネットワークを削除する。強制停止や接続障害で削除が失敗して接頭辞が表示された場合は、その接頭辞を照合して残存物を確認する。

## 開発機での再作成

リポジトリのルートで `bash spike/r2/build-bundle.sh [出力 tar.gz]`。Docker の `rust:1.100.0-alpine` で `x86_64-unknown-linux-musl` のリリースを作り、開発機の `readelf` で ELF にインタープリタと共有ライブラリ依存が無いことを検査する。GNU tar、sha256sum が必要。

MinIO で検証する場合は `bash spike/r2/test-bundle-minio.sh <tar.gz>`。Docker 内に同名 remote と試験バケットを作り、束を別ディレクトリに展開して実行する。開発機では rclone 1.76.0 を使い、計測スクリプトの開始から削除まで **約6秒**だった。実 R2 での所要時間は未測定。
