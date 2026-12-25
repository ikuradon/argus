# Argus

Nostr リレーの全文検索。上流のリレーの投稿を写し取り、日本語の全文検索を NIP-50 の REQ、
NIP-45 の COUNT、HTTP の API、WebUI で提供する。

- **ingest** が上流のリレーと同期し（ライブ、COUNT と Negentropy による照合、kind 5 の削除依頼と上流の
  削除の反映、消去のブレーキ）、イベントを `events.redb` に書き、その確定を **OpenSearch**（Sudachi・ICU の
  解析）に写す（ingest の中の mirror）。
- **serve** が検索・COUNT・リアルタイム検索（OpenSearch の percolator）・WebUI を出し、検索以外の文を
  背後のリレーへ中継する入口にもなる。
- 配備は Docker Compose だけ。日次のバックアップと週次のストアの検査は ingest の中で動く。

## 文書

| 文書 | 内容 |
| --- | --- |
| [docs/architecture.md](docs/architecture.md) | 構成とデータの流れ、crate の一覧 |
| [docs/query-grammar.md](docs/query-grammar.md) | 検索文法 v10 |
| [docs/api.md](docs/api.md) | API: HTTP、WebSocket（NIP-50・NIP-45・live）、入口、WebUI の配信、NIP-11 |
| [docs/operations.md](docs/operations.md) | 運用ガイド: 配備、更新、戻し、バックアップと復元、監視、障害の対応 |
| [docs/configuration.md](docs/configuration.md) | 設定の一覧: `argus.toml` のすべてのキー、環境変数、`.env` |
| [docs/webui-text.md](docs/webui-text.md) | WebUI の文言と表示言語: 文言・言語の足し方 |
| [docs/formatting.md](docs/formatting.md) | Rust・WebUI 以外の整形とチェックの入口 |
| [docs/history/](docs/history/README.md) | 計画・設計・報告の履歴（索引つき） |
| [deploy/alloy/README.md](deploy/alloy/README.md) | 監視（Alloy、アラート）の設定例 |

## 開発

### 道具

- Rust（`rust-toolchain.toml` の版）、[just](https://github.com/casey/just)、Docker。
- `just check` の整形の検査に shfmt・Ruff・Taplo（版は `.mise.toml`。`mise install shfmt ruff taplo`）。
- `cargo deny`（`just check` の最後）。
- WebUI（`web/`）とその検査だけに Node.js 24。`just check` は Node を使わない。

### よく使うコマンド

```sh
just check                 # 整形、fmt、clippy、全テスト、cargo deny、配備の静的な検査
mise exec -- just check    # 道具を mise で入れた場合
just web-install           # WebUI の依存（Node 24）
just web-build             # web/dist を作る（serve が埋め込む）
just check-all             # check に WebUI の検査・試験・ブラウザの e2e を足したもの
just e2e                   # Docker の e2e（strfry を使う）
```

`just check` と `just check-all` の違い、整形のルールは [docs/formatting.md](docs/formatting.md)。

### 手元で動かす

```sh
cargo build --locked -p argus
./target/debug/argus --config <設定> ingest      # data_dir の events.redb に書き、OpenSearch に写す
./target/debug/argus --config <設定> serve       # 既定は 127.0.0.1:8080（HTTP）と 8081（WebSocket）
```

設定は [`deploy/argus.toml`](deploy/argus.toml) を元に、`data_dir`、`[[sources]]`（手元のリレー）、
`[serve]` の待ち受けをループバックに変える（[設定の一覧](docs/configuration.md)）。serve は OpenSearch
だけで検索するので、`deploy/opensearch/` のイメージを起動し（手元だけなら `DISABLE_SECURITY_PLUGIN=true` でアカウントなし）、ingest と serve に `ARGUS_OPENSEARCH_URL` を
渡す（ingest の mirror は URL を明示したときに動く）。OpenSearch を使う試験は `ARGUS_OS_URL` に
使い捨ての OpenSearch を渡す（`cargo test --release -p argus-serve os_container -- --ignored`）。

## ライセンス

次のいずれかを選んで利用できる。

- Apache License 2.0（[LICENSE-APACHE](LICENSE-APACHE)）
- MIT License（[LICENSE-MIT](LICENSE-MIT)）

特に明記しない限り、このプロジェクトへの貢献は、Apache-2.0 の定義に従って、
追加の条件なしに上記のデュアルライセンスで提供されたものとする。

### 第三者のもの

次のものはこのリポジトリに含まれず、イメージのビルドのときに利用者が用意するか、ビルドが取得する。
それぞれの配布元のライセンスに従う。ビルドしたイメージをほかの人に配るときは、それぞれの表示も添える。

- 採点係と意味検索のモデル: [Laya](https://huggingface.co/convaiinnovations/laya)（Apache-2.0）、
  [ruri-v3-130m](https://huggingface.co/cl-nagoya/ruri-v3-130m)（Apache-2.0）
- [ONNX Runtime](https://github.com/microsoft/onnxruntime)（MIT。`argus` に静的にリンクする）
- OpenSearch と OpenSearch Dashboards、Sudachi のプラグインと辞書（`deploy/opensearch/Dockerfile`、
  `deploy/dashboards/Dockerfile`）
- Rust の crate（ライセンスの許可の一覧は `deny.toml`）。WebUI に入る npm のパッケージの表示は、
  ビルドが `THIRD_PARTY.txt` に書き、serve が配る
