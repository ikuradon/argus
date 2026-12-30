# Argus 検索文法 v10

NIP-50 の `search`、HTTP の検索 API、WebUI が共有する検索文の文法。照合は serve が OpenSearch で行う（[構成](architecture.md)）。

v3（2026-12-17）は v2 から日本語の相対日付（`今日`・`昨日`・`N日前`・`今週`・`先週`）を除いた。`since:`・`until:` は `YYYY-MM-DD` だけを受け付け、相対日付は `invalid_date` になる。WebUI は相対日付の指定を送信の前に JST の日付へ直す（[v3 の設計の記録](history/v3-ui-design.md#3-相対日付の廃止文法-v3)）。それ以外の式の意味と正規形は v2 と同じ。

v4（2026-12-18）はキー `language:`（別名 `lang:`）・`following:` を加え、`include:spam`・`nsfw:` を修飾子にした。修飾子（`sort:`・`mode:`・`offset:`・`live:`・`include:spam`・`nsfw:`）は演算子の数に含めない。v3 で有効だった式の意味は、次の場合を除いて変わらない（修飾子を数えなくなったので、v3 で演算子が 6 個以上で不正だった式の一部が有効になる）。`include:spam`・`nsfw:` は `sort:` と同じ位置の規則に従うので、否定の下や OR の枝そのものに置いた v3 の式は `invalid_include_placement`・`invalid_nsfw_placement` になる。v3 で普通の語だった `lang:xx`・`following:xx` はキーになり、無視していた `language:`・`nsfw:` の値は検査する（`language:` は小文字 2 字、`nsfw:` は `true` か `false`、ほかは `invalid_value`）。

v5（2026-12-20）は `is:reply`・`thread:`・近接 `"A B"~N`、`since:`・`until:` の時刻（`2026-12-20T10:00+09:00`）と今からの時間（`-30m`・`-3h`・`-7d`・`-2w`）、`to:`・`mention:` の NIP-05、ドメインだけの NIP-05（`from:example.org` は `_@example.org`）を加えた。v4 で有効だった式の意味は変わらない。v4 で `invalid_value` だった大文字を含む NIP-05 の値は小文字にそろえて受け付ける。`is:`・`thread:` と近接の引用はそれぞれ演算子 1 個と数える。

v5 の追補（2026-12-20、版は 5 のまま）はキーの別名（[別名](#別名)）、Gmail 風の書き方（`|`・`AND`・`{a b}`・`A AROUND n B`・`+語`・`newer_than:`・`older_than:`）と、知らないキーの警告（[知らないキーの警告](#知らないキーの警告)）を加えた。どれも解析の時に v5 の正規形へ直すので、AST・正規形・API の形は変わらず、版 5 の WebUI や保存した検索はそのまま使える。v5 で普通の語だった次の書き方は意味が変わる: 別名のキーと大文字を含むキー（`author:x`・`From:x`。値が不正なら `invalid_value`）、既知のキーの後の全角コロン（`from：x`）、独立した `|` と `AND`、`{` で始まる項、`AROUND n`、`+` で始まる項。ただし別名・大文字を含むキー・全角コロンの後に値が無い項（`By: 名前`、`After:`）は今までどおり語（v5 以前からの小文字のキーと `lang:` に ASCII のコロンなら今までどおり誤り）。`AROUND n`（数字の後が空白・括弧・入力端）は項の先頭では予約語で、直前に項が無いと `invalid_around`（`AROUND 3 x`、`a AND AROUND 3 b`、`(AROUND 3 x)`）。

v6（2026-12-20、アドオン D）は近接の形（`A AROUND n B` の両側に OR の組、`A BEFORE B`・`A BEFORE n B`、近くに無いことの `A -AROUND n B`）、語の前方一致 `nost*`、ハッシュタグの前方一致 `t:nos*`、似た投稿 `similar:` を加え、`t:` を大文字・小文字を区別しない照合にし、`"A B"~N` の語の順を問わないようにした。演算子の上限を 5 個から 8 個にした。v5 で有効だった式は v6 でも有効で、正規形は変わらない。意味が変わるもの: `"A B"~N` は逆の順にも一致する（順が違っても間の語の数だけを数える。引用の中の空白で区切った部分は、それぞれが続いた並びとして一致する）。`t:` は `t:Nostr` が `nostr`・`NOSTR` のタグにも一致する（第 2 要素の文字列を比べるのは変わらない。大文字の `T` タグは索引に入らないので対象外）。v5 で普通の語だった、英数字 3 字以上に `*` を一つ付けた語（`nost*`）、`t:` の値の末尾の `*`、独立した大文字の `BEFORE`、`similar:` と `Similar:` の項は新しい形として読む（英数字 1〜2 字の `ab*`、漢字・かななどを含む `東京*`、`t:` の 1〜2 字の `t:ab*` は `invalid_prefix`。v5 では語として探した）。独立した大文字の `BEFORE` は項の先頭では予約語で、語として探すには引用する（`"BEFORE"`）。

v6 の追補（2026-12-20、版は 6 のまま）は `is:bot`（別名 `is:bots`）を加えた。v6 で `invalid_value` だった値が有効になるだけで、v6 で有効だった式の意味と正規形は変わらない。`is:reply` と同じく演算子 1 個と数える（否定・OR の下にも置ける。修飾子ではない: 投稿の集合を絞る条件で、ほかの `is:` と同じ数え方を保つ）。

v7（2026-12-22、索引の版 7）は次を加えた。

- 演算子: `len:`・`pow:`・`images:`（数と範囲）、`title:`（別名 `subject:`）、`quote:`、`emoji:`、`client:`、`via:`、`label:`、`geo:`、`url:`。`is:quote`・`is:bridged`、`has:audio`・`has:cw`・`has:emoji`・`has:hashtag`。どれも演算子 1 個と数え、否定・OR の下にも置ける。
- 修飾子 `per_author:N`。
- `t:` は、本文に書いた `#タグ` にも一致し、全角・半角を区別しなくなった（`t` タグとしては今までどおり。NIP-01 の `#t` のフィルタはタグの完全一致のまま）。
- 語・引用・近接・前方一致は、本文のほかにタイトル（`title`・`subject` タグ）、`summary`・`alt` タグ、`imeta` の `alt` も探す（プロフィールを除く。それぞれ別の文として比べ、語の並びは文をまたがない）。

v6 で有効だった式の正規形は変わらない。意味が変わるもの: 上の 2 つ（結果が増える。`-t:x` と `-語` は減る）と、v6 で普通の語だった新しいキーの項（`title:x`・`Subject:x`・`url:x` など。値の形が違えば `invalid_value`。例えば `len:abc` のような語は引用する。`title: x` のようにコロンの後が空白なら、今までどおり 2 つの語）。
索引の版が 7 より前の間（作り直しの途中、前の索引へ戻したとき）、新しい演算子を含む検索は 422 `unsupported_operator`（NIP-50 は `CLOSED` `unsupported: the search index does not have this operator yet`）になる。`per_author:` は使える。`t:` と語は古い索引の範囲で探し、その間の live だけが本文の `#タグ` などにも一致する。

v8（2026-12-22）は反応の数を加えた。演算子 `likes:`・`reposts:`・`zaps:`・`replies:`（`>=N` か `<N`。N は決まった段だけ）と、並び `sort:top`・`sort:hot`。どれも v7 では語（警告 `unknown_operator`、`planned`）か `invalid_value` だった。v7 で有効だったほかの式の意味と正規形は変わらない。`replies:hello` のような語は `invalid_step` になるので引用する。索引は版 7 のままで、作り直しは要らない。サーバが反応を数えていない間（`[reactions]` が無効。NIP-11 の `limitation.reaction_counts` が `false`）は、演算子も並びも 422 `unsupported_operator` になる。

v8 の追補（2026-12-22、版は 8 のまま）は[同義語](#同義語)を加えた。文法・AST・正規形は変わらない。引用しない語のうち、辞書にあるものの結果が増える。

v9（2026-12-24）は名前付きフィード `feed:` と、修飾子 `me:`、値 `me`（`from:me`・`to:me`・`mention:me`・`following:me`）を加えた。`me` は v8 で `invalid_value` だった。v8 で有効だったほかの式の意味と正規形は変わらない。`feed:x`・`me:x` のような語はキーになるので引用する。256 文字の上限は `feed:` と `me:` の値を除いて数える。[フィードと me](#フィードと-me) を参照。サーバの設定 `[serve] feeds` が無効の間、`feed:` は 422 `unsupported_operator` になる（`me:` は使える）。

v10（2026-12-24）は人のリスト `in:` と、フィードの `list` を加えた。v9 で有効だったほかの式の意味と正規形は変わらない。`in:x` のような語はキーになるので引用する。256 文字の上限は `in:` の値も除いて数える。[人のリスト](#人のリスト) を参照。サーバの設定 `[serve] lists` が無効の間、`in:` は 422 `unsupported_operator` になる。

### 字句と構文

```ebnf
query      = disjunction, EOF ;
disjunction= conjunction, { OR, conjunction } ;
OR         = "OR" | "|" ;                (* v5 追補: 独立した | も OR *)
conjunction= unary, { [ "AND" ], unary | relation } ;   (* v5 追補: 独立した大文字の AND は読み捨てる *)
relation   = ( "AROUND", gap | "-AROUND", gap | "BEFORE", [ gap ] ), side ;   (* v6: 直前の項（side）と合わせて近接 *)
side       = quoted | word | LPAREN, side-term, { OR, side-term }, RPAREN | braces ;   (* v6: 語・引用か、それらの OR の組 *)
gap        = digit, { digit } ;          (* 1〜10、先頭の 0 なし。ほかは invalid_proximity *)
prefix     = alnum, alnum, alnum, { alnum }, "*" ;   (* v6: 英数字 3 字以上の語の前方一致。式に 1 つまで *)
unary      = MINUS, primary | primary ;
primary    = group | braces | field | near | plus | quoted | prefix | word ;
near       = quoted, "~", { digit } ;   (* v5。値は 1〜10 で先頭の 0 なし。ほか（数字なしを含む）は invalid_proximity *)
group      = LPAREN, disjunction, RPAREN ;
braces     = LBRACE, unary, { [ OR ], unary }, RBRACE ;   (* v5 追補: Gmail の {a b} は (a OR b) *)
plus       = "+", (quoted | word) ;     (* v5 追補: +語 は "語" *)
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
- 構文記号は ASCII。字句認識の前に NFKC をかけない。未知のキーに続くコロンは語の一部。`12:30`、`Re:ゼロ`、`https://example.org/a`、`:smile:` は普通の語（`Re:ゼロ` には [知らないキーの警告](#知らないキーの警告) が付く）。
- キーは表のキーと [別名](#別名) で、ASCII の大文字・小文字を区別しない（v5 追補。以前は小文字だけ）。既知のキーの直後の全角コロン `：` は `:` と読む。引用符の内部は字句解釈を停止する。空または空白だけの引用と値、未知のエスケープはエラー。
- 評価の q21 ``(´・ω・`)`` は括弧内の一語として解析する。記号を残す解析器でこの顔文字を引く。括弧そのものを含めたい場合は引用する。

| 読取り位置 | 字句の境界と優先順位 | 正・負のベクトル |
| --- | --- | --- |
| 項の先頭 | 表の既知 ASCII キーに直結する最初のコロンを field 優先で切る。値の中ではキー・否定・OR を再認識しない。 | `kind:1` → kind、`t:OR` → タグ値、`i:外部` → 語、`kind:` / `kind: 1` → 不正。 |
| OR の字句 | ASCII の独立した `OR` と `|`（v5 追補）。両側が空白、入力端、または括弧（波括弧の中では `}` も）なら予約字句。中置演算子として有効なのは前後が空白で有効な項がある場合。語に付いた `|` は語の一部。 | `foo OR bar`・`foo | bar` → OR、`foo OR: or` → 3 語の AND、`a|b`・`a |b` → 語、`(OR)` / `foo OR(bar)` / `| a` → 不正。 |
| AND の字句（v5 追補） | 大文字の独立した `AND` は暗黙の AND と同じで、AST に残らない。前後に有効な項が要る。小文字の `and` は語。 | `a AND b` → `a b`、`ANDROID` → 語、`AND a` / `a AND` / `a AND OR b` → 不正。 |
| 波括弧（v5 追補） | 項の先頭の `{` から対応する `}` まで。中の項を空白で区切って OR にする（項の間に `OR`・`|` を書いてもよい。`}` の直前の `OR` は不正）。`-{…}` は否定。語の中の `{`・`}` と、波括弧の外の `}` は語の一部。 | `{猫 犬}` → `猫 OR 犬`、`写真 -{猫 犬}` → `写真 -(猫 OR 犬)`、`a{b}` → 語、`{}` / `{a b` / `{a AND b}` / `{a OR }` → 不正。 |
| AROUND（v5 追補） | 大文字の `AROUND`、空白、数字の並びで、数字の後が空白・括弧・入力端のもの。直前と直後の項がどちらも 1 語の語か空白を含まない引用なら近接の引用にする（v6 からほかの形は次行の近接の関係）。項が無い、否定、キーは `invalid_around`、数字が 1〜10 でなければ `invalid_proximity`。項の先頭でも予約語（直前の項が無いので `invalid_around`）。数字の続かない `AROUND` は語。 | `東京 AROUND 3 タワー` → `"東京 タワー"~3`、`WALK AROUND here`・`WALK AROUND 3x` → 語、`a AROUND 3 -b`・`a AROUND 3`・`{a AROUND 2 b}` → `invalid_around`。 |
| 近接の関係（v6） | `AROUND n`（v5 追補）に加えて、`BEFORE`、`BEFORE n`、`-AROUND n`。両側は語・引用か、括弧・波括弧で囲んだそれらの OR（`(東京 OR 大阪) AROUND 3 駅`）。`BEFORE` の後の数字は、その後に空白と項が続くときだけ間の語数（`a BEFORE 3` は語 `3` が後に来る）。項の先頭の独立した `BEFORE` は予約語（`invalid_around`）。`AROUND n` で両側が 1 語の語か空白の無い引用のときは今までどおり `"A B"~n`。 | `a BEFORE b`、`a BEFORE 2 b`、`a -AROUND 3 b`、`{a b} AROUND 3 c` → 有効、`BEFORE a`・`a BEFORE`・`a AROUND 3 t:b`・`a AROUND 3 -b` → `invalid_around`、`a AROUND 0 b` → `invalid_proximity`。 |
| 前方一致（v6） | 語の末尾に `*` を一つ。`*` の前が文字・数字だけ（Unicode の英字・数字。漢字・かなを含む）のとき、NFKC の後に ASCII の英数字 3 字以上なら前方一致、それ以外（1〜2 字、漢字・かな・アクセント付きの文字を含む `東京*`・`café*`）は `invalid_prefix`。記号を含む語（`a-b*`、`c++*`、`foo_b*`）と `*` だけは今までどおり語。`t:` の値の末尾の `*` は、`*` の前が文字・数字だけで 3 字以上なら前方一致（文字の種類は問わない。`_` や `-` を含むタグ値 `t:foo_bar*` は前方一致ではなく、`*` まで含めた値の完全一致になり、ふつうは何にも一致しない）。語の前方一致とタグの前方一致はそれぞれ式に 1 つまで（`too_many_prefixes`）。 | `nost*`・`NIP50*`・`t:nos*`・`t:日本語*` → 前方一致、`ab*`・`t:ab*` → `invalid_prefix`、`nost* relay*` → `too_many_prefixes`、`東京*` → `invalid_prefix`、`a-b*` → 語。 |
| `+` の字句（v5 追補） | 項の先頭の `+` に語か引用が直結したら引用。`+` だけ・語中の `+` は語。 | `+猫` → `"猫"`、`+"a b"` → `"a b"`、`+ a`・`a+b` → 語。 |
| `-` の字句 | 項の開始位置で一つだけ直結。語中の `-` は普通の文字。 | `foo -bar` と `foo -(bar OR baz)` → 否定、`foo-bar` → 語、`foo - bar` / `--foo` → 不正。 |
| 連接と引用 | 括弧の内側、否定の後、キーの値の開始位置は空白不要。二つの項の間の空白は必須。引用が閉じたら値も終了。 | `(foo) bar` と `t:"x" OR bar` → 有効、`foo"bar"` / `(foo)bar` / `t:"x"OR bar` / `t:"x"y` → 不正。 |
| 普通の語 | 原表記を AST に残す。全角記号、URL、未知キーはここで分割・正規化しない。 | `12:30 Re:ゼロ https://example.org/a :smile: ＯＲ －foo OR:` → 7 語。引用した `"OR"` と `"-foo"` は raw プリミティブ。 |

### 値と照合先

| キー・項 | 値と意味 |
| --- | --- |
| 普通の語 | 引用と同じ照合（次行）。両方の解析で語が空なら理由つきのエラー。 |
| `"..."` | 語のつながり（フレーズ）。引用の中身を普通の語と同じ二つの解析にかけ、両方で同じ並びの連続を要求する。一つは本文を NFKC_Casefold、カタカナをひらがなに寄せ、記号を区切り、ICU の語分割と CJK の 2 文字組にしたもの、もう一つは記号の並びだけを取り出したもの（どちらかで語が得られない側は条件にしない）。大文字・小文字、全角・半角、ひらがな・カタカナ、空白の種類と数は区別しない。`"Nostr"` は `nostr`・`NOSTR`・`ＮＯＳＴＲ`、`"ｶﾞ"` は `ガ`、`"ﬁ"` は `fi`、`"ずんだもん"` は `ズンダモン`・`ｽﾞﾝﾀﾞﾓﾝ`、`"今日は 寒い"` は改行や全角空白をはさんだ `今日は`・`寒い` に一致する。語の単位で比べるので、ラテン文字の語の一部（`"Rust"` と `Rustacean`）には一致しない。CJK の連なりが 1 字だけの部分を含む語・引用（`2024年`、`iPhoneの`、`第3回`）と CJK 1 字だけの語は、2 文字組ではなく CJK を 1 字ずつに分けた解析で同じ並びを比べる。この場合は CJK の連なりの間の空白を区別しない（`"猫 犬"` は `猫犬` にも一致する）。CJK 1 字だけで、どの解析でも語が得られない字（単独の `々` など）は空の語のエラー。異体字セレクタ（U+FE0E/FE0F）は引用と本文の両方から除いて比べる（`"❤️"` は `❤` に、`"❤"` は `❤️` に一致する）。`ς` と `σ` は NFKC_Casefold で同じ字になる。普通の語と同じ規則なので、普通の語の `nip50` と `nip-50` の特例も持たない（`NIP-50` は `nip` `50` の並び）。引用の中の改行・タブなどの制御文字、空白だけの引用は構文エラー。 |
| `from:` | 64 桁 hex、`npub`、または `name@domain`（`_@domain` 可、ドメインだけは `_@domain`、大文字は小文字にそろえる。v5）。厳密な `Pubkey` を作り作者欄を照合する。nip05 は [NIP-05 の規則](history/s3-design.md#10-nip-05-の解決) で解決（serve が TCP 443 で `/.well-known/nostr.json` を取得する）。 |
| `to:`、`mention:` | 同義。hex 公開鍵・`npub`、`name@domain`・ドメインだけの NIP-05（v5。`from:` と同じ解決と上限）、または `note`／`nevent`、明示の `e:<id>`・`a:<kind>:<pubkey>:<d>`・`i:<外部参照>`。S1 `mention` の `p:`・`e:` 等の派生キーを照合する。裸の hex は公開鍵。所定の kind で派生しない参照は一致なし。 |
| `reply:` | hex イベント ID、`note`、`nevent`、明示の `e:`・`a:`・`i:`。S1 の `reply_to` を照合。NIP-10 の root のみ、NIP-22 の小文字の親と大文字のルート、kind 42 のチャンネル root と親は `thread_tags` の契約に従う。 |
| `thread:` | v5。hex イベント ID、`note`、`nevent`、明示の `e:`。その投稿（root）と、root がそれである投稿すべて（`e` の root マーカー、マーカーの無い最初の `e`、NIP-22 の大文字 `E`）。正規形は `thread:<hex>`。 |
| `is:` | v5。`reply` と、v6 の追補で `bot`（v7 で `quote`・`bridged`。ほかは `invalid_value`）。`quote`: ほかの投稿を引用している（`q` タグか、本文の `nostr:` の `note`・`nevent`・`naddr`）。`bridged`: `proxy` タグ（NIP-48）がある。`reply`: 返信先を持つ投稿（S1 の `reply_to`: NIP-10 の kind 1・42、NIP-22 の kind 1111）。kind 1111 はすべて返信（URL など外部へのトップレベルのコメントも）。root マーカーだけの kind 42 のチャンネル投稿は返信ではない。`bot`: プロフィール（kind 0）の最新版の content が JSON の object で `"bot": true`（NIP-24。真偽値だけ）の投稿者の投稿。serve が投稿者の一覧を持ち（`following:` の一覧と同じく `pubkey` の `terms`、live は投稿者ごとの照合）、公開された新しいプロフィールで数秒のうちに更新する（旗を外した投稿者は外れる。1 時間ごとに読み直し、消えた・期限切れのプロフィールの投稿者も外れる）。投稿は書き換えず、索引も変えない。live は照合の時点の一覧で、bot と名乗った直後の数秒の投稿は `-is:bot` を通りうる。HTTP のページはそれぞれその時点の一覧で、ページの間に一覧が変わると次のページから投稿者が加わる・外れる。1 回の要求（HTTP の 1 ページ、または REQ・COUNT の全フィルタ）に `is:bot` は 4 つまで（超えると 400 `too_many_bot_filters`。それぞれが一覧全体の `terms` になるため）。起動して一覧を読み終えるまで（30 秒ほどまで）`is:bot` を含む検索は 503 `search_unavailable`。 |
| `"..."~N` | v5。近接。N は 1〜10（先頭の 0 なし。範囲外は `invalid_proximity`、`"a"~3x` は構文エラー）。v6 から、引用を空白で区切った部分（それぞれは続いた並び）が順を問わず現れ、部分の間のほかの語が合わせて N 個まで（OpenSearch の `intervals`、`content.uni`。語の単位は CJK 1 字、ほかの文字は 1 語。逆の順も間の語だけを数える。v5 は順が違うと約 2 多く数えた）。部分が 1 つだけ（`"東京タワー"~2`）ならその語が順に並び、間の語が N 個まで。記号を含む部分は記号の並びも続いて現れることを求める。演算子 1 個と数える。 |
| `A AROUND n B`・`A BEFORE [n] B`・`A -AROUND n B` | v6。近接の関係。両側は語・引用か、それらの OR の組（`(a OR b)`・`{a b}`）。`AROUND n`: 両側が順を問わず、間のほかの語が n 個まで。`BEFORE`: 左が右より前（間の語数は問わない）、`BEFORE n`: 左が右より前で間が n 個まで。`-AROUND n`: 左を含み、そのどの出現の周り n 語以内にも右が無い（右が本文に無いか、離れているだけなら一致。左が複数回あり 1 つでも右から離れていれば一致）。引用の部分はそれぞれ続いた並び。照合は `"A B"~N` と同じ `content.uni` の `intervals`。両側の記号は照合に使わない（`foo BEFORE bar!` は `bar` で比べる。NFKC の後に文字・数字の無い選択肢は除き、選択肢が残らない側は何にも一致しない。`"A B"~N` は記号の並びも求める点が違う）。live は同じ問いをパーコレータの葉として登録し、一度きりの検索と同じ結果を返す。演算子は関係 1 個と、両側の組の括弧 1 個と `OR` ごと（正規形と同じ数）。否定の下では括弧で囲む（`x -(a BEFORE b)`）。 |
| 語の前方一致 `stem*` | v6。英数字 3 字以上（NFKC の後に ASCII の英字・数字だけ）。本文の語（`content.gram`、ラテン文字の語の単位）のどれかが stem で始まる。大文字・小文字と全角・半角は区別しない（`NOST*` は `nost*`、正規形は小文字の stem）。式に 1 つまで。live の購読はサーバ全体で 16 個まで（超えると一度きりの検索として答え、NIP-50 の `CLOSED` の理由は `live updates unavailable: prefix limit`）。演算子 1 個と数える。 |
| `similar:` | v6。`note`・`nevent`・64 桁 hex のイベント ID。その投稿に似た投稿（その投稿自身を除く）。意味検索が使えるサーバでは投稿の本文の意味の近さ（`mode:semantic` と同じ。`mode:keyword` を書けば語）、ほかでは本文の語（OpenSearch の `more_like_this`）。投稿が索引に無いか本文が空なら `similar_not_found`（422）。置き場所は修飾子と同じ規則（否定の下、OR の枝そのもの、重複は `invalid_similar_placement`）で、ほかの条件と AND で組める（`similar:note1… kind:1`）。並びは既定で関連度順。**一度きり**: REQ は EOSE の後 `live updates only without similar:` で閉じ、COUNT と `/api/aggregate` は `unsupported_similar`（422）。演算子 1 個と数える。 |
| `kind:` | 一つの十進 u16。複数は `(kind:1 OR kind:42)`。索引外の種別は一致なし。kind 3（フォローの一覧）は検索の結果に出さないので `kind:3` も一致なし。負数・桁あふれ・CSV はエラー。 |
| `t:` | 小文字 `t` タグの第 2 要素か、本文に書いた `#タグ`（v7）。たとえば `t:"猫 写真"`。大文字・小文字（v6）と全角・半角（v7、NFKC）は区別しない（`t:Nostr` は `nostr`・`NOSTR`・`ＮＯＳＴＲ` に一致）。かな・カタカナは区別する。本文のタグは `#` か `＃` の後に続く文字・数字・`_`（文字を 1 つ以上含む。`#123` は違う）で、前が文字・数字・`&` のもの（`a#b`）と URL の中は数えない。幅をそろえる比べ方と本文のタグは 64 文字まで。値が 256 byte を超えて索引でハッシュにしたタグは、書いたとおりの完全一致だけ。値の末尾の `*` は前方一致（v6、3 字以上、式に 1 つまで、大文字・小文字を区別しない。ハッシュにした長いタグには一致しない）。 |
| `since:`、`until:` | ISO `YYYY-MM-DD` の JST の日付。作成時刻の下限・上限を含む。wire の timestamp と AND。v5 から、オフセット付きの時刻 `YYYY-MM-DDTHH:MM[:SS]`＋`Z` か `±HH:MM`（その時刻を含む。正規形は秒付き、オフセット 0 は `Z`）と、今からの時間 `-N` に `m`・`h`・`d`・`w`（N は 1 以上、先頭の 0 なし、3,650 日まで）も受け付ける。存在しない日付、オフセットの無い時刻、UTC で 0000〜9999 年を外れる時刻、日本語の相対日付、`now-30m`・`-0d`・`-1y`・`-1H` は `invalid_date`。 |
| `has:` | `image`、`video`、`url`、v7 で `audio`（本文・`imeta` の URL の拡張子か `imeta` の MIME）、`cw`（`content-warning` タグ、NIP-36）、`emoji`（`emoji` タグ、NIP-30）、`hashtag`（`t:` で引けるタグが一つでもある）を一つ指定。画像・動画・URL は `extract_features` と同じ本文 URL、拡張子、`imeta` URL/MIME の規則。`has:zap` は受領 zap の kind 9735 の照合が必要なため D7 により未対応。ほかの値は不正値。 |
| `site:` | ASCII/IDNA のドメインを小文字・末尾ドットなしにする。本文の HTTP(S) URL のホストと、S1 が格納したラベル境界の親。URL、ポート、IP、ワイルドカード、単一ラベルは不正値。 |
| `len:`、`images:`、`pow:` | v7。数 `N`（ちょうど）か範囲 `>=N`・`<=N`・`>N`・`<N`・`N..M`（両端を含む。N は 9 桁まで。上下が逆なら `invalid_value`）。正規形は `>=`・`<=`・`N..M`・`N`。`len:` は content の文字数（Unicode scalar。署名された書き方のまま、URL も `nostr:` の参照も数える）。`images:` は画像の数（本文と `imeta` の URL で、拡張子か MIME が画像のもの。同じ URL は一つ）。`pow:` は NIP-13 の PoW で、`nonce` タグが示した目標のビット数と、ID の先頭の 0 のビット数の小さい方。目標を示さない投稿は `pow:` に一致しない（`pow:0` にも `pow:<=5` にも）。プロフィール（kind 0）は `len:`・`images:` を持たない。 |
| `title:` | v7。別名 `subject:`。`title` タグ（無ければ `subject` タグ）の中の語のつながり。値は引用と同じ照合で、`title:"冬の 日記"` のように書く。前方一致は無い（`title:nost*` は `invalid_value`）。 |
| `quote:` | v7。`note`・`nevent`・`naddr`・64 桁 hex・`e:<id>`・`a:<kind>:<pubkey>:<d>`。それを引用した投稿（`is:quote` と同じ見つけ方）。 |
| `emoji:` | v7。カスタム絵文字（NIP-30 の `emoji` タグ）の名前。大文字・小文字は区別しない。両端のコロン（`emoji::neko:`）は除く。 |
| `client:`、`via:` | v7。`client` タグ（NIP-89）の名前と、`proxy` タグ（NIP-48）の仕組みの名前（`activitypub`・`rss`・`web` など）。全体の一致で、全角・半角と大文字・小文字は区別しない。投稿者のクライアントが書いた値のままで、確かめたものではない。 |
| `label:` | v7。投稿者が自分の投稿に付けたラベル（NIP-32 の `l` タグ）。値だけ（`label:ja`）か、`名前空間/値`（`label:ISO-639-1/ja`。名前空間の無いラベルは `ugc`）。大文字・小文字は区別しない。ほかの人が付けたラベル（kind 1985）は見ない。 |
| `geo:` | v7。`geo:<geohash>` か `geo:<geohash>~<半径>`。[場所](#場所) を参照。 |
| `url:` | v7。URL を含む投稿（本文、`imeta`、`r` タグ）。ホストだけ（`url:example.com`）ならそのホストちょうど（サブドメインは含まない。含めるのは `site:`）、パスまで書けば（`url:example.com/blog/`）その文字列で始まる URL。スキームは要らず、書いても見ない。80 と 443 のほかのポートは書く（`example.com:8080/`）。ホストは小文字・punycode、残りは URL の規則で符号化して比べ、正規形は ASCII の外の文字と数字を読める形で書く（パスの大文字・小文字は区別する。`#` 以降は除く）。先頭の 512 byte まで。 |
| `likes:`、`reposts:`、`zaps:`、`replies:` | v8。反応した人の数。`>=N` か `<N` だけで、N は 1、2、3、5、10、20、30、50、100、200、300、500、1000、2000、3000、5000、10000、20000 のどれか（ほかは `invalid_step`）。[反応の数](#反応の数) を参照。 |
| `per_author:` | v7。修飾子。1〜10。結果の 1 ページ（HTTP の 1 ページ、REQ のフィルタごとの最初の結果）に、同じ投稿者の投稿を N 件まで（並びの上から）残す。live の配信では、購読ごとに同じ投稿者の投稿を 1 時間に N 件まで。次のページでは数え直す。`offset:`（1 以上）とは一緒に使えない（`per_author_with_offset`）。COUNT と `/api/aggregate` は数に反映しない（`/api/aggregate` は警告 `ignored_per_author`）。 |
| `language:`、`lang:` | 投稿の言語。ISO 639-1 の小文字 2 字（`ja`、`en`）。ほかは `invalid_value`。`lang:` は別名で、正規形は `language:`。言語は索引に入れるとき本文から決める（[言語の判定](#言語の判定)）。言語の分からない投稿・プロフィール（kind 0）は言語を持たないので、`language:` には一致せず、`-language:ja` には一致する。 |
| `following:` | `from:` と同じ形（64 桁 hex、`npub`、`name@domain`）。その公開鍵の、Argus に届いた最新の kind 3（フォローの一覧）の `p` タグに並ぶ公開鍵が書いた投稿に絞る。NIP-05 は `from:` と同じ規則と上限（識別子 2 個は `from:` と合わせて数える）。一覧は索引にある最新のもの（作成時刻の新しい順、同時刻は ID の小さい方。索引は置き換えられた古い一覧を残さないので、P では絞らない）で、`p` タグのうち 64 桁 hex の公開鍵（重複は一つ）を使う。一覧が無いか有効期限（NIP-40）が切れていれば何にも一致せず、HTTP の検索は警告 `following_unknown` を返す（`-following:` なら全部に一致し、同じ警告を返す）。20,000 人を超える一覧、1 回の要求（HTTP の 1 ページ、または REQ・COUNT の全フィルタ）で 5 人以上の `following:`、合わせて 40,000 人を超える一覧は `following_too_large`（400）。HTTP のページはそれぞれ一覧を引き直すので、ページの間に一覧が置き換わると次のページから新しい一覧になり、結果が動きうる。live の REQ は REQ の時点の一覧を使い続ける（新しい一覧や一覧の期限切れ・削除は次の REQ から。接続の寿命 `ws_max_lifetime` で必ず送り直されるので、遅れは最大でおよそ 1 時間）。kind 3 自体は検索の結果に出ない。 |
| `feed:` | v9。`naddr1…`（kind 31890 だけ。ほかの kind は `invalid_value`）か `a:31890:<hex>:<d>`。正規形は `feed:a:31890:<hex>:<d>`（リレーの手がかりは落とす）。演算子 1 個と数え、否定・OR の下にも置ける。[フィードと me](#フィードと-me) を参照。 |
| `in:` | v10。`naddr1…`（kind 30000 か 39089。ほかの kind と、`d` が `mute` の 30000 は `invalid_value`）か `a:<kind>:<hex>:<d>`。リストの公開のメンバーが書いた投稿。正規形は `in:a:<kind>:<hex>:<d>`。演算子 1 個と数え、否定・OR の下にも置ける。[人のリスト](#人のリスト) を参照。 |
| `me:` | v9。修飾子。`from:` と同じ形の公開鍵。式と、式が使うフィードの中の `me` が指す人。NIP-05 は `from:` と合わせて数える。`me` があって `me:` が無ければ `me_required`（400）。 |
| `include:` | `include:spam` は修飾子（[修飾子の位置](#修飾子の位置)）で、既定のスパムの絞り込みを外す（NIP-50）。絞り込みはまだ無いので、今は何も変えない。ほかの値は無視する拡張（警告 `ignored_include`）。 |
| `nsfw:` | 修飾子。`true`（既定）か `false`。`false` は NSFW の点数が閾値以上の投稿を隠す（NIP-50）。点数はまだ無いので、`nsfw:false` は警告 `ignored_nsfw` を返して何も隠さない。ほかの値は `invalid_value`。 |
| `sentiment:`、`domain:` | 既知の無視する拡張。値の形は空でない字句のみ。AST に残して警告コードを返す。NIP-50 の `domain:` は検証済み NIP-05 ドメインの指定。 |
| `live:` | **廃止（2026-12-17）。受け付けて無視する。** 以前の NIP-50 REQ の配送指定で、古いリンク・保存した検索・クライアントのために文法だけ残す。裸の小文字 `true` または `false`。式全体に一つまで（[修飾子の位置](#修飾子の位置)）。否定の下、OR の枝そのもの、重複は `invalid_live_placement`。空値と引用値は `invalid_live_value`。警告 `ignored_live` を返す。REQ が EOSE の後も続くかは順序で決まる（新しい順は続き、`sort:relevance` と `offset:` のページは一度きり。[API](api.md#41-検索の-reqnip-50)）。 |
| `mode:` | `keyword` は既定を明示。`semantic` は意味の近さ、`hybrid` は語の一致の後に意味の近い投稿（[API §3.4](api.md#34-意味検索)）。serve で意味検索が無効なら `unsupported_mode`。モード指定は式全体に一つまで（位置は `live:` と同じ規則、誤りは `invalid_mode_placement`）。 |
| `sort:` | 結果の順序。`newest`（既定、作成時刻の新しい順、同時刻は ID 昇順）、`relevance`（スコア順、同点は新しい順・ID 昇順）、v8 で `top`・`hot`（[反応の数](#反応の数)の多い順と、それに新しさを足した順）。式全体に一つまで（位置は `live:` と同じ規則）。否定の下、OR の枝そのもの、重複は `invalid_sort_placement`、他の値は `invalid_value`。検索木から取り除き、正規形には残す。HTTP の `sort` 指定と異なる場合は 400。 |
| `offset:` | 一度きりの REQ のページ位置。先頭から飛ばす件数で、10 進の数字だけ（先頭の 0 は可）、0〜999（`MAX_DEPTH` 1,000 未満）。他の値は `invalid_value`。式全体に一つまで（位置は `live:` と同じ規則）。否定の下、OR の枝そのもの、重複は `invalid_offset_placement`。検索木から取り除き、正規形には数値で残す（`offset:020` → `offset:20`）。演算子の数に含めない。`offset:`（1 以上）のある REQ は新しい順でも一度きりで、HTTP 検索では使えない（[API §4.1](api.md#41-検索の-reqnip-50)）。 |

### 別名

v5 の追補。別名は解析の時に正規のキー・値に直す（AST・正規形・WebUI のチップと共有リンクは正規のもの）。キーは大文字・小文字を区別しない。

| 書き方 | 正規形 |
| --- | --- |
| `author:`、`by:` | `from:` |
| `mentions:` | `mention:`（正規形は `to:`） |
| `tag:`、`hashtag:` | `t:`（値の先頭の `#` を一つ除く。`t:` 自体は除かない） |
| `after:`、`before:` | `since:`、`until:`（値の形は同じ） |
| `newer_than:N{d,w,m,y}`、`older_than:N{d,w,m,y}` | `since:-N…`、`until:-N…`（Gmail の書き方。`d` 日、`w` 週、`m` は 30 日、`y` は 365 日に直す。`h` などほかの単位と 3,650 日を超える値は `invalid_date`） |
| `lang:` | `language:`（v4 から） |
| `subject:` | `title:`（v7） |
| `has:images`・`photo`・`photos`・`picture`・`pictures` | `has:image` |
| `has:videos`・`movie`・`movies` | `has:video` |
| `has:link`・`links` | `has:url` |
| `is:replies` | `is:reply` |
| `has:hashtags` | `has:hashtag` |
| `is:bots`・`is:quotes` | `is:bot`・`is:quote` |
| `sort:new`・`latest`・`recent` | `sort:newest` |
| `sort:relevant`・`score` | `sort:relevance` |

別名にしないもの: `domain:`（NIP-50 の意味）、綴りの誤り（`form:` は警告の候補だけ）。値の大文字・小文字は区別する（`has:Image` は `invalid_value`）。

### 知らないキーの警告

v5 の追補。項が `^-?[A-Za-z_]{2,20}:` で始まり、コロンの後が空でなく `//` で始まらず（URL）、キーが `nostr` でもない（NIP-21 の `nostr:npub1…`）のに、キーが表にも別名にも無いとき、その項は今までどおり語として探し、警告 `unknown_operator` を返す（[API §3.2](api.md#32-post-apiqueryparse)）。各項について、書いたキー、キーとコロンの範囲、近いキー（大文字・小文字を区別しない編集距離（隣の入れ替えは 1）が、4 字のキーで 1、5 字以上で 2 まで。3 字以下のキーは隣の 2 字の入れ替え（`ot:` → `to:`）だけ。別名に近ければその正規のキー）、予定のキー（`likes:`・`reposts:`・`zaps:`・`replies:`）かどうかを返す。`-colour:red` は語 `colour:red` の否定のまま。全角コロンや 2 字未満・21 字以上のキー、引用の中は対象にしない。

NIP-19 の relay hints は使用しない。アドレスは `Address` の現行の正規形を使う。
空の d、コロン入りの d、大小を区別する raw の `i:` 値、`Address` の正規化を正負ベクトルに含める。
元のタグと派生キーの意味は独立しており、NIP-01 の `#x` は生タグの欄を使う。
[NIP-50](https://github.com/nostr-protocol/nips/blob/master/50.md)

### 同義語

v8 の追補。引用しない肯定の語が小さな辞書（[`synonyms.txt`](../crates/argus-query/src/synonyms.txt)）の語と全体で一致すれば（NFKC と小文字にそろえて比べる）、同じ組のほかの語も探す。`寿司` は `寿司 OR "鮨" OR "sushi"` と同じ結果になる。

- **止めるには引用する。** `"寿司"` は書いた語だけを探す。
- 広げないもの: 否定の語（`-寿司` は `sushi` を隠さない）、近接の両側、前方一致、`title:` などのキーの値、`mode:semantic`・`mode:hybrid`。`寿司屋` のような長い語や、空白で分けた 2 語（`open source`）も辞書を引かない。
- 検索・COUNT・`/api/aggregate`・新着の購読で同じように広げる。広げるのは serve で、辞書を変えても索引の作り直しは要らない（serve の入れ替えだけ）。
- 正規形と AST は書いたまま。広げた語は、HTTP の答えと `/api/query/parse` の `synonyms`（語の位置と、加えた語）で知らせ、WebUI は検索欄の下に示す。NIP-50 には欄が無いので知らせない。
- 語と加えた語を合わせて 128 まで。超える分の語は広げない（誤りにはしない）。演算子の数には数えない。

### 反応の数

v8。投稿ごとに、いいね（kind 7。`-` を除く）、リポスト（kind 6・16）、zap（kind 9735）、返信（索引にある kind 1・42・1111）をした人の数を数える。1 人は種類ごとに 1 と数え、投稿者自身の反応は数えない。同じ人が何度しても 1。取り消し（kind 5）、消去要求（NIP-62）、拒否リストは反映する。

- **段だけ。** 索引には数ではなく、超えた最大の段（1、2、3、5、10、20、30、50、100、200、300、500、1000、2000、3000、5000、10000、20000）を置く。だから演算子は段の値の `>=N` と `<N` だけで、正確な数は検索でも答えでも分からない。誰が反応したかは、答え・ログ・指標のどこにも出さない。
- 数えていない投稿は 0。`likes:<1` は反応の無い投稿と、まだ数えていない投稿の両方に一致する。
- `sort:top` は 4 つの段の `ln(1 + 段)` の和の大きい順。`sort:hot` はそれに新しさ（6 時間で 1）を足した順。同点は新しい順・ID 昇順。4 種類の重みは同じ。
- `likes:` などを含む REQ と `sort:top`・`sort:hot` の REQ は一度きり（反応は投稿の後に付くので、新着の購読では一致しない）。
- `sort:top`・`sort:hot` は `mode:semantic`・`mode:hybrid`・`similar:` と一緒に使えない（`sort_needs_keywords`）。
- 記事やプロフィールなど書き換えられるイベントの反応は、その版に付いたものを数え、新しい版へは移さない。Argus に無い投稿への反応は捨てる（直近 3 日の反応は 1 日 1 回読み直すので、投稿が後から届いても数える）。
- 反応は誰でもいくらでも作れる。数は目安で、人気や信頼の証明ではない。zap の額は使わない。

### フィードと me

`feed:` は、kind 31890 のイベント（NIP-FE の案）の `feed` タグにある定義を、式の木の一つの項として置き換える。置き換えは解析の後、同義語・NIP-05・並び・live の判断の前に行い、そこから先はふつうの式と同じに扱う。

| 定義（JSON の配列） | 置き換わるもの |
| --- | --- |
| `["search", q, …]` | それぞれをこの文法で解析し、OR でつなぐ |
| `["kind", …]`、`["author", …]` | `kind:`、`from:` の OR |
| `["tag", "#t", …]`、`["tag", "#p", …]` | `t:`、`to:` の OR |
| `["created_at", {since, until, relative}]` | `since:`、`until:`（`relative` の秒は分に切り上げる） |
| `["scope", "self"]`、`["scope", "follows"]` | `from:me`、`following:me` |
| `["union", …]`、`["intersection", …]`、`["difference", …]` | OR、AND、最初の項 AND NOT ほかの項 |
| `intersection` の中の `["global"]`、このサーバの `public_origin` を指す `["relay", url]` | 落とす（Argus が答える範囲そのもの） |
| `["list", {"addresses": […]}]` | `in:` の OR（[人のリスト](#人のリスト)） |
| ほかすべて、`search` の中の `similar:` | 全体を断る（`unsupported_feed`） |

定義が壊れている、空の一覧、`global` や `relay` だけ、否定の条件だけ、この文法で誤りになる検索文は `invalid_feed`。一部だけで答えることはない。

- **修飾子**: 式に `feed:` が 1 つだけあり、修飾子を置ける位置にあるとき、定義の `sort:`・`mode:`・`per_author:`・`include:spam`・`nsfw:` を既定の値として使う。式の指定と HTTP の本文の `sort` が優先し、`offset:` のある式では `per_author:` を使わない。それ以外の `feed:` と入れ子のフィードでは落とし、警告 `ignored_feed_modifiers` を返す。`offset:`・`live:`・`me:` はいつも落とす。
- **上限**: 定義 8 KiB と JSON の深さ 8（`invalid_feed`）、入れ子 3 段（`feed_too_deep`）、自分自身を使うフィード（`feed_cycle`）、1 回の要求に別々のフィード 8 個、展開した後の条件 64 個（近接は中の語の数）、木の深さ 12、フィードを使う検索の `following:` は 1 回の要求に合わせて 8 個（1 つごとに一覧全体を送るので、同じ人でも数える。いずれも `feed_too_large`）。前方一致・`is:bot`・`following:`・NIP-05 の上限は展開した後の数で見る。同義語は残りの葉（128 まで）の分だけ広げる。
- 誤りの `span` と `matched` の位置は、式の `feed:` の項を指す。

### 人のリスト

`in:` は、リスト（NIP-51）の公開のメンバーが書いた投稿に一致する。kind 30000（フォローセット）と 39089（スターターパック）を使う。メンバーは最新の版の `p` タグ（小文字の hex）で、暗号化された項目は読まない。リストを作った人は、名前が載っていなければ含まない。

- **見つからない・空**: リストが無い（消された、期限切れ、まだ取り込んでいない、大きすぎる）と `list_not_found`、公開のメンバーがいないと `list_empty`（どちらも 422）。`-in:` でも OR の中でもフィードの中でも同じで、「全員」や「0 件」にはしない。
- **上限**: 1 回の要求に別々のリスト 8 個。`in:` で送る人数は、使うたびにリスト全体を数えて合わせて 40,000 人。フォローの一覧とリストを合わせた別々の一覧も 40,000 人まで。超えると 422 `list_too_large`（フォローの一覧の側で超えると `following_too_large`）。
- **live**: REQ の時点のメンバーを使い続ける。リストの変更や削除は次の REQ から効く。
- **`mode:semantic`・`mode:hybrid`**: 順位を決める語と `in:` を OR でつなぐと、意味の検索の側では絞り込みにならない（`from:`・`following:` と同じ）。AND なら絞り込む。
- **フィードの `list`**: `addresses` のリストのどれかのメンバー。`mappings` は無いか、`p` を `author`（`authors`）に対応させるものだけ。ほかの対応、ほかの kind の番地、ほかのキーは `unsupported_feed`、空の `addresses` と壊れた番地は `invalid_feed`。
- 興味セット（30015）、ミュート（10000・30007）、リレーの一覧は使えない。

### 場所

`geo:` は、投稿が自分で付けた位置（`g` タグの geohash と、`i`・`I` タグの `geo:<geohash>`）を探す。位置の無い投稿は出ない（本文の地名からは決めない）。

- **投稿の中にある細かさのまま比べる。** Argus は投稿の geohash を 12 文字（およそ 4 × 2 cm）まで、丸めずにそのまま索引に入れる。位置を細かく書いた投稿は、細かい `geo:` でも見つかる。
- `geo:xn76u` は、その升目の中の投稿（geohash が `xn76u` で始まるもの）。値は 1〜12 文字で、大文字・小文字は区別しない。
- `geo:xn76u~5km` は、その升目の中心から半径 5 km の円に触れる升目の投稿。半径は `50m`・`1.5km` の形で 1 m〜500 km。正規形は km で割り切れれば km、ほかは m。円は 64 個までの升目で覆うので、端では円の少し外（升目 1 つ分まで）の投稿も出る。
- 円を覆う升目より粗い位置だけの投稿（`xn` だけなど）は、半径つきの検索には出ない。
- `from:` などほかの条件と自由に組める。

### 言語の判定

索引の `lang` は mirror が文書を作るときに本文から決める（索引の版 5）。NFKC にして URL と `nostr:` の参照を除いた本文で、

1. かな（U+3041–30FF、U+FF66–FF9F）があれば `ja`、ハングルの音節があれば `ko`。
2. かなもハングルも無く、漢字がほかの文字（ラテン文字など）の数以上なら `ja`。ただし CLD2 が確かに中国語と答え、漢字が 30 字以上なら `zh`。漢字が少なくほかの文字が多い本文（英文に漢字が一つ、など）は 3 へ進む。
3. ほかは CLD2 の答え。確かな答え（reliable）で、ISO 639-1 の 2 字で、本文の文字と合う（`ru` ならキリル文字がある、`en` ならラテン文字がある）ときだけ使う。`zh-Hant` は `zh`、CLD2 の古い符号 `iw`・`jw` は `he`・`jv`。
4. それ以外は言語なし。対象は kind 1・20・42・1111・30023。kind 0 と kind 3 は言語を持たない。

判定の規則か CLD2 を変えると索引の版が上がり、mirror が索引を作り直す。判定の版は索引の `_meta.argus_lang_version`。
版 4 の索引には `lang` が無い。版 5 の作り直しが終わって別名が切り替わるまで、検索と COUNT の `language:` は何にも一致せず、`-language:ja` はすべてに一致するこの間は警告も出ない。live は serve が新しい投稿ごとに判定するので、古い索引の遅れが `mirror_lag_limit_seq` の内にあって live の REQ が続く間は効く（[運用 §6.7](operations.md#67-opensearch-の索引を作り直す)）。

### 日付と評価

- `since` はその日の 00:00:00 JST、`until` はその日の 23:59:59 JST。うるう年、日付と UNIX 秒への変換範囲を検査する。
- 日付と時刻は参照時刻に依存しない。同じ式は時刻によらず同じ範囲を表し、ライブも同じ範囲で判定する。
- 今からの時間（v5）は評価の時刻から数える。HTTP の検索は最初のページの時刻で決め、カーソルが保つ。live の REQ は時計と一緒に動く: 投稿は、条件に初めて合ったときに 1 度届く（`until:-1h` なら書かれてから約 1 時間後。[API §4.2](api.md#42-live)）。
- 無視する拡張と修飾子（`mode:keyword`、`sort:`、`offset:`、`live:`、`include:spam`、`nsfw:`、`per_author:`）は検索木から枝ごと取り除く。AND・OR の残った枝を使い、NOT の子が全部取り除かれれば NOT も取り除く。たとえば `猫 OR domain:example.org` は猫の条件のみ。
- 空白だけ、無視する拡張だけ、負条件だけの式は理由つきで拒否する。式を満たす各 OR 経路に一つ以上の肯定の語・引用・属性条件を要求する。純粋な属性式は可。
- 制限の検査では否定の極性を伝播し、否定下では AND と OR の役割を反転する。肯定条件の保証は AND でいずれかの子、OR ですべての子に必要。論理積の分配展開はしない。

### 修飾子の位置

`live:`・`sort:`・`mode:`・`offset:`・`include:spam`・`nsfw:`・`per_author:`・`me:`（修飾子）は照合に使わず、式全体の扱いを決める。演算子の数に含めない（v4）。AND は OR より強く結び付くので、`猫 OR 犬 live:true` は木の上では `猫 OR (犬 live:true)` になるが、修飾子は書いた枝ではなく式全体に効く（`(猫 OR 犬) live:true` と同じ）。正規形は書いた位置を保つ。

- 置ける: 式の直下、括弧の中、AND の項（OR の枝の中の AND を含む）。
- 置けない: 否定の下（`-live:true`、`-(猫 live:true)`）、OR の枝そのもの（`猫 OR live:true`、`猫 (sort:newest OR 犬)`、修飾子だけの枝 `猫 OR (live:true sort:newest)`）、同じ修飾子の重複。誤りはそれぞれ `invalid_live_placement`・`invalid_sort_placement`・`invalid_mode_placement`・`invalid_offset_placement`・`invalid_include_placement`・`invalid_nsfw_placement`・`invalid_per_author_placement`・`invalid_me_placement`。
- v2 の初版は「式直下の平坦な AND 項」に限っていた。広げたのは 2026-12-17（v3-ui、文法 v3 に含む）。以前に有効だった式の意味と正規形は変わらない。

### 上限と正規形

| 対象 | 数え方 |
| --- | --- |
| 256 文字、最大 1,024 UTF-8 bytes | JSON デコード後、空白・引用・エスケープを含む原入力の Unicode scalar。v9 から `feed:` と `me:`、v10 から `in:` の値を除いて数え、全体は 1,024 文字まで（正規形も同じ数え方）。正規化後の増加は別に検査する。 |
| 演算子 8 個（v6。v5 までは 5 個） | キー付きの各項（修飾子を除く）、`OR`・`|` ごと、単項否定ごと、括弧一組ごと、波括弧の中の項の間ごと、波括弧の組は正規形で括弧になるところ（否定の下、ほかの項と並ぶ AND の項）だけ（正規形と同じ数）、`AROUND n` ごと（近接 1 個）。v6 の形: 近接の関係（`AROUND n`・`BEFORE`・`-AROUND n`）は 1 個と両側の組の括弧と `OR`（正規形と同じ数。波括弧の組も括弧として数える）、語の前方一致・`t:` の前方一致・`similar:` はそれぞれ 1 個。`AND` と `+` は数えない。無視する拡張や重複も原入力の出現回数で数える。修飾子（`sort:`・`mode:`・`offset:`・`live:`・`include:spam`・`nsfw:`・`per_author:`・`me:`）、暗黙 AND と引用符自体はこの数に含めない。 |
| AST の深さ 8・項 32 | 括弧と否定の深さを構築中に検査。展開前の葉の出現を数える。AND/OR の連鎖は平たい子配列。 |
| コンパイル後の葉 128 | 別名と欄の分岐を含め、発行する term・phrase の要素・属性条件・raw 述語の各出現を数える。超過を起こした元の葉の span で返す。 |
| 値の上限 | NIP-05 は filter 当たり異なる識別子 2 個、REQ 当たり 4 個。正規形のシリアライズは同一上限内に収まる入力だけを受理。 |

`live:` は `ORDINARY_KEY` から除き、コロンの次の値全体を検査する。
`"live:true"` は従来の raw 本文条件。`Live:true` と `live：true` は v5 の追補から `live:true` と同じ。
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
