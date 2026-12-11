# Argus S0b CPU 計測束

配備先と同じ種類のホストで ruri-v3 の 30m／310m を測る。Docker と Python 3.10 以上、Bash、lscpu、tar、sha256sum が必要。**ホストの CPU を最大 8 論理 CPU、全体で最大 45 分使う。** ホストの負荷が低い時間に実行する。PSI 待ちと再試行がなければ開発機の計測から 10〜20 分が目安。配備先での所要時間は機械による。モデル・入力・開発機の参照ベクトル・固定済み Docker イメージを同梱し、計測コンテナはネットワークを無効にする。

`s0b-bench-bundle.tar.gz` と `s0b-bench-bundle.tar.gz.sha256` を同じディレクトリに置き、Docker を操作できるシェルから実行する。展開用に約 3 GB の空きを確保する。

```sh
export ARGUS_S0B_STARTED_AT=$(date +%s); sha256sum -c s0b-bench-bundle.tar.gz.sha256 &&
  (tmp=$(mktemp -d -p "$PWD"); trap 'rm -rf "$tmp"' EXIT; tar -xzf s0b-bench-bundle.tar.gz -C "$tmp" &&
  python3 "$tmp/s0b-bench-bundle/run.py") > argus-s0b.json
```

標準出力は `argus-s0b.json` 1 件。報告には本文・pubkey・個々のベクトルを含めない。展開データには公開評価用の本文が入っている。実行したコンテナ、実行時にロードしたイメージ、生成した一時ファイルは終了時に削除する。イメージタグ `argus-s0b-bench:ort1.24.4` が既に存在する場合は衝突エラーになる。

- 30m／310m の FP32／int8、128 トークン、512 文書（バッチ 32）、40 問（1 問ずつ）を、論理 4 の HT 2 対、および 4 物理コアから 1 論理ずつで各 2 回測る。310m int8 は 4 HT 対の論理 8 でも 1 回測る。CPU は `lscpu -e` の socket/core で特定し、Docker cpuset・CPU 上限と taskset で固定する。
- ORT の intra-op は固定した論理 CPU 数、inter-op は 1。各回に CPU PSI some avg10 が 5 以下になるまで最大 10 分待つ。到達しなかった場合も開始値を残す。計測中に 2 秒おきに観測し、最大値が 15 を超えれば最大 3 回やり直す。試行ごとの PSI と採用した試行を JSON に残す。
- 310m の FP32／int8 のベクトルを、256 文書と 40 問についてそれぞれ比較する。同一入力の開発機 FP32／int8 との比較も含む。文書は固定した連続 32 件、問いは 1 件ずつで、トークン列のハッシュを照合する。
- 310m FP32 の 2 回目は最後に配置し、時間が足りない見込みなら省く。期限で打ち切ったときもそれまでに完了した試行を JSON に含める。PSI 待ちが連続した場合は主要な試行も未完になることがある。実 R2 やリレーへの通信は発生しない。

## 開発機での再作成・試走

リポジトリのルートで `bash spike/s0b/build-bundle.sh` を実行する。S0a の評価データとローカルの ONNX／tokenizer を読み、既知の SHA-256 と照合する。開発機で生成した比較用ベクトルを同梱する。Docker イメージの作成に限り PyPI の固定版を取得し、配布先へは `docker image save` で保存したイメージを渡す。

開発機で比較した転送サイズは、gzip 圧縮した完成イメージ 95.52 MB、圧縮したベースイメージと wheel の合計 96.67 MB。完成イメージを選んだ。

開発機の検証は別ディレクトリで展開した後に `python3 s0b-bench-bundle/run.py --smoke`。1 論理 CPU に固定し、性能計測は 4 文書・2 問、一致比較は 32 文書・2 問で全構成を通す。回数は本実行と同じで、PSI の待機・再試行を省く。開発機は HT 対を公開しておらず、この試走は配布と実行経路の検証に使う。
