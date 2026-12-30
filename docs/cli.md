# CLI（`corfs`）

`corfs` コマンドの使い方の詳細。入門は [README](../README.ja.md) の「すぐ試す」、オプションの一覧は `corfs --help` と `corfs <コマンド> --help`。

```shell
cargo install corfs-cli      # clone した場所からは cargo install --path crates/corfs-cli
```

## コマンド

```shell
corfs pack ./data dataset.corfs                    # --dedup none|directory|archive, --ignore-case, --block-size <bytes>
corfs info dataset.corfs
corfs list dataset.corfs                           # 全ファイルのパス（1 行 1 件）
corfs list dataset.corfs map/osaka                 # 直下の子のみ（ファイル、次にディレクトリ。ディレクトリは末尾に /）
corfs cat  dataset.corfs map/osaka/roads.shp > roads.shp
corfs verify dataset.corfs                         # 全構造と全ファイルの CRC を検査
corfs extract dataset.corfs ./restored             # 出力先は存在しないか空であること
corfs extract dataset.corfs ./osaka map/osaka      # そのディレクトリの配下だけ（パスはそこからの相対）
corfs verify --progress dataset.corfs              # 標準エラーに進捗を表示（下記）
corfs diff old.corfs new.corfs                     # 追加・削除・変更を列挙（本体は読まない。--exact で本体も比較）
corfs pack ./data all.corfs --expand zip,corfs     # 中の ZIP・CORFS を展開して格納（tokyo/roads.zip → tokyo/roads/…）
corfs pack ./maps maps.corfs --expand pmtiles,mbtiles   # タイルセットを {z}/{x}/{y}.{拡張子} と header.json・metadata.json に展開
corfs merge east.corfs west.corfs -o all.corfs     # パスを保ったまま 1 つに結合（同じファイルが複数の入力にあればエラー）
corfs pack ./tiles out --split-depth 2             # 深さ 2 のフォルダごとに 1 つのアーカイブにする（out/tiles/14.corfs など）
corfs pack ./tiles rest --split-depth 2 --only tiles/14   # そのうち指定したフォルダだけ（繰り返し可。止まった分割の続きなど）

corfs info https://example.com/dataset.corfs       # info / list / cat は URL も受け付ける
```

`verify`・`extract`・`diff`・`merge` はローカルのアーカイブだけを扱う（全体を読むため）。

`extract` で常に元のファイル群へ戻せる（空ディレクトリを含む）。シンボリックリンク、日時やパーミッションは保存されない。
出力先のファイルシステムによっては途中で止まることがある（大文字・小文字を区別しない出力先での名前の衝突など）。その条件は [`docs/operations.md`](operations.md) に書いた。

`list` の全件の出力は 1 行 1 件なので、名前に改行を含むパスは区別できない（[`docs/operations.md`](operations.md)）。

## 作成時の統計とルートテーブルの警告

`pack` と `merge` は、作ったアーカイブの統計を標準出力に書く。

```text
files:         5
dirs:          4
data bytes:    30
deduped files: 0
deduped bytes: 0
index bytes:   326
root bytes:    45
archive bytes: 631
```

`root bytes` はルートテーブルの大きさで、`info` も同じ行（と、ルートがヘッダーの直後にあるかを示す `root offset`）を出す。
リモート（HTTP）と位置指定読み出しの読み出し側は、開いている間ルートテーブルをメモリに持ち、既定では 256 MiB（`RemoteOptions::max_root_bytes`。Python の `max_root_bytes` も同じ）を超えるものを開かない
（mmap には上限が無い）。ルートがこれを超えると、`pack` と `merge` は標準エラーに警告を出す（ブロックサイズを大きくする、複数のアーカイブに分ける（`--split-depth`）、読み出し側の上限を上げる、の案内付き）。
アーカイブ自体は正しく、作成は成功する。

## 進捗（`--progress`）

`pack`・`merge`・`verify`・`extract` に `--progress` を付けると、標準エラーに進捗を出す。
行は、処理したファイル数（総数が分かれば `/総数`。`verify`・`merge`・アーカイブ全体の `extract` は分かり、ディレクトリからの `pack` は分からない）、バイト数、
開始からの平均の速さ（files/s、bytes/s）、今のパス（長ければ先頭と末尾を残して中央を省く）。終わると最後の件数を 1 行出す。

```text
1/5 files, 6 bytes (6319 files/s, 37915 bytes/s)  readme.txt
5/5 files, 30 bytes
```

`pack --split-depth` では行頭に、この実行で作るアーカイブのうち何本目かを `[7/15]` のように付ける。件数とバイト数は全アーカイブの通算である。

標準エラーが端末なら 1 行を書き換え（約 0.2 秒ごと）、それ以外（ファイルやパイプ）なら 10 秒ごとに 1 行を足す。

## `pack --expand`

`pack --expand` は、指定した種類（`zip`、`corfs`）の入れ物を、拡張子を外した名前のディレクトリとして中身ごと格納する（入れ子も展開する）。
種類は拡張子（大小無視）で選び、中身がその形式でなければエラーにする。展開先の名前が既存のファイル・ディレクトリ・別の入れ物と重なる場合、
ZIP 内の名前が不正（`..`、絶対パス、`\`、重複など）な場合、暗号化・シンボリックリンク・無圧縮と deflate 以外の圧縮方式もエラーにする。
UTF-8 でない ZIP 内の名前は `--zip-encoding cp932` のように文字コードを指定しないとエラーになる。
元には戻せない（`extract` で出るのは展開後のツリー）。ZIP の目録はメモリに読む（目録の大きさに比例）。入れ物の中の入れ物は一時領域に取り出してから開く。

### PMTiles と MBTiles

PMTiles（`pmtiles`、v3 のみ）と MBTiles（`mbtiles`）は、タイルセットを次の形のディレクトリにする（`roads.pmtiles` → `roads/…`）:

```text
roads/header.json        タイルの種別・圧縮方式など、配信に要る情報（下記）
roads/metadata.json      元のメタデータ（PMTiles は JSON をそのまま、MBTiles は metadata 表を JSON オブジェクトに）
roads/{z}/{x}/{y}.mvt    タイル。座標は XYZ（行 0 が上）。MBTiles の TMS の行は y = 2^z − 1 − tile_row に直す
```

拡張子はタイルの種別から決める（`mvt`・`png`・`jpg`・`webp`・`avif`。MBTiles の `pbf` は `mvt` にそろえる）。種別が分からなければエラー。
タイルは既定でそのまま格納し（`--tile-compression keep`）、`--tile-compression decompress` で gzip を解いて格納する（brotli・zstd は解けずエラー）。
そのままの場合は拡張子から圧縮の有無が分からないので、`header.json` を見て `Content-Encoding` を付ける:

```json
{
  "container": "pmtiles",
  "tile_type": "mvt",
  "tile_compression": "gzip",
  "minzoom": 0,
  "maxzoom": 14,
  "bounds": [139.5, 35.5, 140, 36],
  "center": [139.75, 35.75, 10]
}
```

`tile_compression` は格納したタイルの状態（`none`・`gzip`、PMTiles をそのまま格納したときは `br`・`zstd`・`unknown` もありうる）。
MBTiles は圧縮の有無を記録しないので最初のタイルで決め、全タイルがそれと同じでなければエラーにする（PMTiles もヘッダーの宣言と食い違うタイルはエラー）。
`minzoom`・`maxzoom` は PMTiles ではヘッダーの値、MBTiles では実際にあるタイルの範囲。`bounds`・`center` は MBTiles の metadata に無ければ `null`。
同じ内容のタイル（PMTiles の run length を含む）はそれぞれのパスになり、本体は `--dedup archive` なら 1 つ、`--dedup none` では複製される。
展開するとタイルごとにインデックスのエントリーができるので、管理情報は元の形式より増える。目録はメモリに持つ: PMTiles はディレクトリの 1 エントリーあたり 24 バイト、
加えて展開中のズームレベルの 1 タイルあたり 12 バイト（MBTiles は後者のみ）。MBTiles は読み取り専用・変更しないモードで開き、隣に空でない `-wal`・`-journal` があればエラーにする。
MBTiles の読み出しは `corfs-cli` の cargo feature `mbtiles`（既定で有効。SQLite を同梱してビルドする）で、無効にしたビルドでは `--expand mbtiles` がエラーになる。

## `pack --split-depth`

`corfs pack --split-depth <深さ> <入力ディレクトリ> <出力ディレクトリ>` は、入力の木を指定した深さで割って、複数のアーカイブを一度に作る。
深さちょうどの各ディレクトリが 1 つのアーカイブになり、出力ディレクトリにそのパスを映した名前で置く（`tiles/14` なら `<出力ディレクトリ>/tiles/14.corfs`）。
アーカイブの中のパスは完全なパスのままである（`tiles/14/…`。分割したディレクトリのパスを取り除かない）。アーカイブどうしを結び付けるファイル（マニフェストなど）は作らない。
どのアーカイブを開くかは読む側のアプリが決める（`docs/split-archives.md`）。標準出力には、アーカイブごとの 1 行と数を書く:

```text
archive: out/tiles/13.corfs: 120 files, 51234 bytes
archive: out/tiles/14.corfs: 480 files, 198765 bytes
archives:      2
```

その深さより上にあるファイル（と、深さに届かないディレクトリ）はどのアーカイブにも入らない。エラーにはせず、入らなかったファイルの件数を標準エラーに 1 行出して成功で終わる（0 件なら何も出さない）:

```text
corfs: warning: 2 file(s) above depth 2 left out: only the directories at depth 2 are packed
```

浅い階層のファイルも配りたい場合は、ディレクトリに入れるか、別に `pack` する。
深さは 1 以上（分割しないなら `--split-depth` を付けない普通の `pack`）。深さ 0 と、指定した深さのディレクトリが 1 つも無い場合は、何も書かずにエラーにする。
`--dedup`・`--block-size`・`--ignore-case`・`--progress` は全アーカイブに共通で効く。`--expand` とは併用できない。

出力ディレクトリが存在して空でない場合、出力ディレクトリが入力の中にある場合、`--ignore-case` で大文字・小文字だけが違う深さちょうどのディレクトリ
（`Tiles/a` と `tiles/a` など。アーカイブの中のパスは小文字になるので、同じパスを持つ 2 つのアーカイブになる）がある場合は、書き始める前に断る。
パックの途中で失敗した場合（分割先の中にシンボリックリンクがあるなど）は、そこまでに書いたアーカイブが出力ディレクトリに残る。その旨は標準エラーに出る。
再実行は空でないディレクトリを断るので、残ったアーカイブを消してからやり直すか、次の `--only` で残りを別のディレクトリに作る。

`--only <ディレクトリ>`（繰り返し可）は、深さちょうどのディレクトリのうち指定したものだけを作る。止まった分割の続きや、1 本だけの作り直しに使う:

```shell
corfs pack ./data rest --split-depth 1 --only k07 --only k08   # できたアーカイブを、完成済みのものと同じ場所へ移す
```

- 入力とオプションが同じなら、できるアーカイブは全体を分割したときのものとバイト単位で一致する（中のパスも `k07/…` のまま）。
- 値は入力ディレクトリからの相対パスで、区切りは `/`、綴りは大文字・小文字も含めて実際のとおりに書く。その深さに無い名前が 1 つでもあれば、何も書かずにエラーにする。
- `--ignore-case` の重複の検査は、指定したものだけでなく、その深さの全ディレクトリに対して行う（別々の実行で同じパスのアーカイブを作らないため）。

電源断や強制終了で止まった場合は、書きかけの一時ファイル（`.` で始まり `.corfs-tmp` で終わる名前）がアーカイブと同じ場所に残る。
自動では消さず、空でない出力ディレクトリを断るときのエラーで知らせる。`pack` が動いていないことを確かめて消す。名前が `.corfs` で終わるファイルは完成している。

## `merge`

`merge` は複数のアーカイブを、各入力の中のパスをそのまま保って 1 つにする（領域ごとに作ったアーカイブの再統合など）。
出力は、和集合のツリーを同じ設定で `pack` したものとバイト単位で同じになる。入力はローカルのファイルのみで、大文字小文字のモードが揃っていること。

## `--ignore-case`

`--ignore-case` で作ったアーカイブは、ASCII の大文字・小文字を区別せずに検索できる（`Map/ROADS.SHP` でも `map/roads.shp` でも同じファイル）。
パスは小文字にして格納し、元の表記は保存しない。一覧や `extract` で得られる名前は小文字になる。
小文字にすると同じになる 2 つのパス（`README` と `readme`、ディレクトリ `Map/` と `map/` など）は同居できず、`pack`（`--expand` で展開した中身と `merge` を含む）はエラーにする。
全角英字などの非 ASCII 文字は変えず、区別されたままである。

## `diff`

`corfs diff old.corfs new.corfs` は 1 行に 1 つの変化を書く: `+ path` 追加、`- path` 削除、`M path` 変更。
ディレクトリは末尾に `/`。要約は標準エラー。終了コードは 0 = 差なし、1 = 差あり、2 = 失敗。
既定では大きさと CRC-32C が同じファイルを本体を読まずに同じとみなす（速いが証明ではない。違う中身が同じ CRC-32C になりうる）。`--exact` でそれらの本体も比べる。
