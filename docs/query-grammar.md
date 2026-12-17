# Argus 検索文法 v3

NIP-50 の `search`、HTTP の検索 API、WebUI が共有する検索文の文法。ここでの「OpenSearch バックエンド」が本番の動き（[構成](architecture.md)）。

v3（2026-12-17）は v2 から日本語の相対日付（`今日`・`昨日`・`N日前`・`今週`・`先週`）を除いた。`since:`・`until:` は `YYYY-MM-DD` だけを受け付け、相対日付は `invalid_date` になる。WebUI は相対日付の指定を送信の前に JST の日付へ直す（[v3 の設計の記録](history/v3-ui-design.md#3-相対日付の廃止文法-v3)）。それ以外の式の意味と正規形は v2 と同じ。


### 字句と構文

```ebnf
query      = disjunction, EOF ;
disjunction= conjunction, { OR, conjunction } ;
conjunction= unary, { unary } ;
unary      = MINUS, primary | primary ;
primary    = group | field | quoted | word ;
group      = LPAREN, disjunction, RPAREN ;
field      = live-field | ordinary-field ;
live-field = "live", COLON, ("true" | "false") ;
ordinary-field = ORDINARY_KEY, COLON, (quoted | value) ;
quoted     = DQUOTE, { quoted-char | escape }, DQUOTE ;
word       = word-char, { word-char } ;
value      = value-char, { value-char } ;
escape     = BACKSLASH, (DQUOTE | BACKSLASH) ;
```

- 空白は Unicode の White_Space。引用外では空白を区切りとして扱い、その他の制御文字を拒否する。非引用の `word-char` と `value-char` はこの空白と制御文字、ASCII の括弧と二重引用符を除く。値はコロン直後から読み、内部のコロンは許す。
- `quoted-char` は制御文字・二重引用符・バックスラッシュを除く Unicode scalar。空白をフィールドのコロン直後に置かない。
- 括弧、否定、暗黙 AND、OR の順。暗黙 AND と OR の前後には空白が必要。括弧とその内側の式、単項否定とその直後の項、キーと値の境目は下表に従う。
- 空のグループ、ぶら下がる OR、連続する OR、引用符の閉じ忘れはエラー。
- 構文記号は ASCII。字句認識の前に NFKC をかけない。未知のキーに続くコロンは語の一部。`12:30`、`Re:ゼロ`、`https://example.org/a`、`:smile:` は普通の語。
- キーは表の ASCII 小文字のみ。大文字を含む綴りは普通の語。引用符の内部は字句解釈を停止する。空または空白だけの引用と値、未知のエスケープはエラー。
- 評価の q21 ``(´・ω・`)`` は括弧内の一語として解析する。記号を残す解析器でこの顔文字を引く。括弧そのものを含めたい場合は引用する。

| 読取り位置 | 字句の境界と優先順位 | 正・負のベクトル |
| --- | --- | --- |
| 項の先頭 | 表の既知 ASCII キーに直結する最初のコロンを field 優先で切る。値の中ではキー・否定・OR を再認識しない。 | `kind:1` → kind、`t:OR` → タグ値、`i:外部` → 語、`kind:` / `kind: 1` → 不正。 |
| OR の字句 | ASCII の独立した `OR`。両側が空白、入力端、または括弧なら予約字句。中置演算子として有効なのは前後が空白で有効な項がある場合。 | `foo OR bar` → OR、`foo OR: or` → 3 語の AND、`(OR)` / `foo OR(bar)` → 不正。 |
| `-` の字句 | 項の開始位置で一つだけ直結。語中の `-` は普通の文字。 | `foo -bar` と `foo -(bar OR baz)` → 否定、`foo-bar` → 語、`foo - bar` / `--foo` → 不正。 |
| 連接と引用 | 括弧の内側、否定の後、キーの値の開始位置は空白不要。二つの項の間の空白は必須。引用が閉じたら値も終了。 | `(foo) bar` と `t:"x" OR bar` → 有効、`foo"bar"` / `(foo)bar` / `t:"x"OR bar` / `t:"x"y` → 不正。 |
| 普通の語 | 原表記を AST に残す。全角記号、URL、未知キーはここで分割・正規化しない。 | `12:30 Re:ゼロ https://example.org/a :smile: ＯＲ －foo OR:` → 7 語。引用した `"OR"` と `"-foo"` は raw プリミティブ。 |

### 値と照合先

| キー・項 | 値と意味 |
| --- | --- |
| 普通の語 | 正規化した語を解析器へ渡す（tantivy バックエンドの解析は[旧方式の索引設計](history/s3-design.md#4-索引と順位)）。解析で得た語が空なら理由つきのエラー。OpenSearch バックエンドでは引用と同じ照合（次行）で、両方の解析で語が空なら同じエラー。 |
| `"..."` | 語のつながり（フレーズ）。OpenSearch バックエンドでは引用の中身を普通の語と同じ二つの解析にかけ、両方で同じ並びの連続を要求する。一つは本文を NFKC_Casefold、カタカナをひらがなに寄せ、記号を区切り、ICU の語分割と CJK の 2 文字組にしたもの、もう一つは記号の並びだけを取り出したもの（どちらかで語が得られない側は条件にしない）。大文字・小文字、全角・半角、ひらがな・カタカナ、空白の種類と数は区別しない。`"Nostr"` は `nostr`・`NOSTR`・`ＮＯＳＴＲ`、`"ｶﾞ"` は `ガ`、`"ﬁ"` は `fi`、`"ずんだもん"` は `ズンダモン`・`ｽﾞﾝﾀﾞﾓﾝ`、`"今日は 寒い"` は改行や全角空白をはさんだ `今日は`・`寒い` に一致する。語の単位で比べるので、ラテン文字の語の一部（`"Rust"` と `Rustacean`）には一致しない。CJK の連なりが 1 字だけの部分を含む語・引用（`2024年`、`iPhoneの`、`第3回`）と CJK 1 字だけの語は、2 文字組ではなく CJK を 1 字ずつに分けた解析で同じ並びを比べる。この場合は CJK の連なりの間の空白を区別しない（`"猫 犬"` は `猫犬` にも一致する）。CJK 1 字だけで、どの解析でも語が得られない字（単独の `々` など）は空の語のエラー。異体字セレクタ（U+FE0E/FE0F）は引用と本文の両方から除いて比べる（`"❤️"` は `❤` に、`"❤"` は `❤️` に一致する）。`ς` と `σ` は NFKC_Casefold で同じ字になる。普通の語と同じ規則なので、普通の語の `nip50` と `nip-50` の特例も持たない（`NIP-50` は `nip` `50` の並び）。tantivy バックエンド（旧方式、[API §8](api.md#8-tantivy-バックエンド旧方式)）は raw 本文の連続部分文字列を比べる。引用の中の改行・タブなどの制御文字、空白だけの引用は構文エラー。 |
| `from:` | 64 桁 hex、`npub`、または `name@domain`（`_@domain` 可）。厳密な `Pubkey` を作り作者欄を照合する。nip05 は [NIP-05 の規則](history/s3-design.md#10-nip-05-の解決) で解決（serve が TCP 443 で `/.well-known/nostr.json` を取得する）。 |
| `to:`、`mention:` | 同義。hex 公開鍵・`npub`、または `note`／`nevent`、明示の `e:<id>`・`a:<kind>:<pubkey>:<d>`・`i:<外部参照>`。S1 `mention` の `p:`・`e:` 等の派生キーを照合する。裸の hex は公開鍵。所定の kind で派生しない参照は一致なし。 |
| `reply:` | hex イベント ID、`note`、`nevent`、明示の `e:`・`a:`・`i:`。S1 の `reply_to` を照合。NIP-10 の root のみ、NIP-22 の小文字の親と大文字のルート、kind 42 のチャンネル root と親は `thread_tags` の契約に従う。 |
| `kind:` | 一つの十進 u16。複数は `(kind:1 OR kind:42)`。索引外の種別は一致なし。負数・桁あふれ・CSV はエラー。 |
| `t:` | 生の小文字 `t` タグ、第 2 要素の文字列。たとえば `t:"猫 写真"`。大文字・幅・かなを区別する。 |
| `since:`、`until:` | ISO `YYYY-MM-DD` の JST の日付。作成時刻の下限・上限を含む。wire の timestamp と AND。存在しない日付・日付以外の値（相対日付を含む）は `invalid_date`。 |
| `has:` | `image`、`video`、`url` を一つ指定。`extract_features` と同じ本文 URL、拡張子、`imeta` URL/MIME の規則。`has:zap` は受領 zap の kind 9735 の照合が必要なため D7 により未対応。ほかの値は不正値。 |
| `site:` | ASCII/IDNA のドメインを小文字・末尾ドットなしにする。本文の HTTP(S) URL のホストと、S1 が格納したラベル境界の親。URL、ポート、IP、ワイルドカード、単一ラベルは不正値。 |
| `include:`、`language:`、`nsfw:`、`sentiment:`、`domain:` | 既知の無視する拡張。値の形は空でない字句のみ。AST に残して警告コードを返す。NIP-50 の `domain:` は検証済み NIP-05 ドメインの指定。 |
| `live:` | NIP-50 REQ の配送指定。裸の小文字 `true` または `false`。式全体に一つまで。どこに書いても式全体に効く（[修飾子の位置](#修飾子の位置)）。否定の下、OR の枝そのもの、重複は `invalid_live_placement`。空値と引用値は `invalid_live_value`。省略と false は一度きり。 |
| `mode:` | `keyword` は既定を明示。`hybrid`、`semantic` は S4 のため未対応を返す。モード指定は式全体に一つまで（位置は `live:` と同じ規則、誤りは `invalid_mode_placement`）。 |
| `sort:` | 結果の順序。`newest`（既定、作成時刻の新しい順、同時刻は ID 昇順）または `relevance`（スコア順、同点は新しい順・ID 昇順）。式全体に一つまで（位置は `live:` と同じ規則）。否定の下、OR の枝そのもの、重複は `invalid_sort_placement`、他の値は `invalid_value`。検索木から取り除き、正規形には残す。キーとしての解析と誤りはどちらのバックエンドでも同じで、順序に使うのは OpenSearch バックエンドだけ（tantivy は受け付けて無視し、常にスコア順）。HTTP の `sort` 指定と異なる場合は 400。 |
| `offset:` | 一度きりの REQ のページ位置。先頭から飛ばす件数で、10 進の数字だけ（先頭の 0 は可）、0〜999（`MAX_DEPTH` 1,000 未満）。他の値は `invalid_value`。式全体に一つまで（位置は `live:` と同じ規則）。否定の下、OR の枝そのもの、重複は `invalid_offset_placement`。検索木から取り除き、正規形には数値で残す（`offset:020` → `offset:20`）。演算子の数に含めない。`live:true` と一緒には使えず、HTTP 検索では使えない（[API §4.1](api.md#41-検索の-reqnip-50)）。 |

NIP-19 の relay hints は使用しない。アドレスは `Address` の現行の正規形を使う。
空の d、コロン入りの d、大小を区別する raw の `i:` 値、`Address` の正規化を正負ベクトルに含める。
元のタグと派生キーの意味は独立しており、NIP-01 の `#x` は生タグの欄を使う。
[NIP-50](https://github.com/nostr-protocol/nips/blob/master/50.md)

### 日付と評価

- `since` はその日の 00:00:00 JST、`until` はその日の 23:59:59 JST。うるう年、日付と UNIX 秒への変換範囲を検査する。
- 日付は参照時刻に依存しない。同じ式は時刻によらず同じ範囲を表し、ライブも同じ範囲で判定する。
- 無視する拡張と `mode:keyword`、`sort:`、`offset:`、`live:` は検索木から枝ごと取り除く。AND・OR の残った枝を使い、NOT の子が全部取り除かれれば NOT も取り除く。たとえば `猫 OR domain:example.org` は猫の条件のみ。
- 空白だけ、無視する拡張だけ、負条件だけの式は理由つきで拒否する。式を満たす各 OR 経路に一つ以上の肯定の語・引用・属性条件を要求する。純粋な属性式は可。
- 制限の検査では否定の極性を伝播し、否定下では AND と OR の役割を反転する。肯定条件の保証は AND でいずれかの子、OR ですべての子に必要。論理積の分配展開はしない。

### 修飾子の位置

`live:`・`sort:`・`mode:`・`offset:`（修飾子）は照合に使わず、式全体の扱いを決める。AND は OR より強く結び付くので、`猫 OR 犬 live:true` は木の上では `猫 OR (犬 live:true)` になるが、修飾子は書いた枝ではなく式全体に効く（`(猫 OR 犬) live:true` と同じ）。正規形は書いた位置を保つ。

- 置ける: 式の直下、括弧の中、AND の項（OR の枝の中の AND を含む）。
- 置けない: 否定の下（`-live:true`、`-(猫 live:true)`）、OR の枝そのもの（`猫 OR live:true`、`猫 (sort:newest OR 犬)`、修飾子だけの枝 `猫 OR (live:true sort:newest)`）、同じ修飾子の重複。
- v2 の初版は「式直下の平坦な AND 項」に限っていた。広げたのは 2026-12-17（v3-ui、文法 v3 に含む）。以前に有効だった式の意味と正規形は変わらない。

### 上限と正規形

| 対象 | 数え方 |
| --- | --- |
| 256 文字、最大 1,024 UTF-8 bytes | JSON デコード後、空白・引用・エスケープを含む原入力の Unicode scalar。正規化後の増加は別に検査する。 |
| 演算子 5 個 | キー付きの各項（`offset:` を除く）、`OR` ごと、単項否定ごと、括弧一組ごと。`live:`、無視する拡張や重複も原入力の出現回数で数える。暗黙 AND と引用符自体はこの数に含めない。 |
| AST の深さ 8・項 32 | 括弧と否定の深さを構築中に検査。展開前の葉の出現を数える。AND/OR の連鎖は平たい子配列。 |
| コンパイル後の葉 128 | 別名と欄の分岐を含め、発行する term・phrase の要素・属性条件・raw 述語の各出現を数える。超過を起こした元の葉の span で返す。 |
| 値の上限 | NIP-05 は filter 当たり異なる識別子 2 個、REQ 当たり 4 個。正規形のシリアライズは同一上限内に収まる入力だけを受理。 |

`live:` は `ORDINARY_KEY` から除き、コロンの次の値全体を検査する。
`"live:true"` は従来の raw 本文条件。`Live:true` と `live：true` は普通の語。
`live:` は正規形に指定の位置と真偽を維持し、コンパイル後の葉と肯定条件には数えない。
値のエラーは元入力の UTF-8 byte 範囲を使い、空値はコロン直後のゼロ長範囲。

AST は括弧ノードを持たず、同じ結合子を平坦化する。順序は保持し、型の同義語を一つにする。
hex は小文字、数値は先行ゼロなし、日付はゼロ埋め。
普通の語、raw の引用、タグ値は意図を保持する。
必要な括弧だけを付け、項を半角空白、OR を ` OR ` で連結し、引用の `"` と `\` をエスケープする。NOT の直下の NOT は括弧で囲う。
普通の語は原表記のまま書く。`OR` や先頭の ASCII `-` を持つ文字列を普通の語として生成できない。語を NFKC で変換してから書いたり、引用で別の原文検索に変えたりしない。
キー付きの値は field の値と同じ字句になる場合だけ裸で書く。正規形を再度パースして同じ意味の AST・同じ正規形を得る。
ソース範囲と原入力のカウントは往復の比較対象から除く。構文エラー位置は原入力の UTF-8 byte 範囲を使う。
正規形への変換で増える文字数の境界もパース時に検査する。UI は spans を JavaScript の位置に変換する。


AST の JSON は `type` を識別子に使う。結合は `and` / `or` と `children`、否定は `not` と `child`、葉は `predicate` と型付きの `predicate` オブジェクトで表す。入出力の例は [共有ベクトル](../tests/query-vectors.json)。
