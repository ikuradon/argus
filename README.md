# Argus

やぶみ（yabu.me）の全文検索・意味検索・NIP-50 リレー。

## 上流リレーの収集設定

`[[sources]]` の `req_limit` は、その取り込み元に対して使うすべての
公開経路で保証される正の最小応答上限以下に設定する。設定した値以下の件数を
REQ で要求し、EOSE までに返らない ID を不在確認に使う。正の下限を保証
できないときは省略する。この場合、取得は続けるが、返らない ID の出どころの
削除を保留する。

`absolute_input_bytes` はイベント本文の受信上限に使う。
`[size_limits]`（本文・タグの数・イベント全体の上限）は kind 5（削除依頼）には
適用しない。削除依頼の大きさは `absolute_input_bytes` だけで制限し、受信できた
削除はすべて反映する。
`neg_control_bytes` は NEG 制御フレームの受信上限に使い、既定は 2 MiB、
最小は 128 バイト。容量を超える応答は時間窓の分割で再照合する。

## 開発時のチェック

整形ツールの導入、`just check` と `just check-all` の違いは
[整形とチェックの手順](docs/formatting.md)を参照。

## ライセンス

次のいずれかを選んで利用できる。

- Apache License 2.0（[LICENSE-APACHE](LICENSE-APACHE)）
- MIT License（[LICENSE-MIT](LICENSE-MIT)）

特に明記しない限り、このプロジェクトへの貢献は、Apache-2.0 の定義に従って、
追加の条件なしに上記のデュアルライセンスで提供されたものとする。
