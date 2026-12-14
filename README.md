# CORFS — Cloud Optimized Read-Only File Store

大量の不変な小ファイル群を 1 つのアーカイブにまとめ、ローカル (mmap) でもクラウド (HTTP Range Request) でも
通常のファイルシステムに近い形で読むためのフォーマットとライブラリ。中身は永続化された読み取り専用の `Map<Path, Bytes>` である。

> Don't make the algorithm more complicated. Make the data easier to access.

> 状態: 開発初期。フォーマット (version 1) はドラフトで、互換性保証はまだ無い。CI で Linux x86_64・macOS arm64・Windows x86_64（MSVC）のテストが通過（ライブラリ・CLI、C / C++ / .NET のラッパー、Python パッケージ。データはすべて合成）。Rust 1.85 でビルドできることも CI で確認。

- フォーマット仕様: [`spec/format.md`](spec/format.md)
- 設計と決定の理由・未着手の項目: [`docs/design.md`](docs/design.md)
- 実測結果: [`docs/benchmark.md`](docs/benchmark.md)
- 今後の計画: [`docs/roadmap.md`](docs/roadmap.md)

## CLI

```shell
cargo install --path crates/corfs-cli

corfs pack ./data dataset.corfs                    # --dedup none|directory|archive, --ignore-case, --block-size <bytes>
corfs info dataset.corfs
corfs list dataset.corfs                           # 全パス
corfs list dataset.corfs map/osaka                 # 直下の子のみ
corfs cat  dataset.corfs map/osaka/roads.shp > roads.shp
corfs verify dataset.corfs                         # 全構造と全ファイルの CRC を検査
corfs extract dataset.corfs ./restored             # 出力先は存在しないか空であること
corfs extract dataset.corfs ./osaka map/osaka      # そのディレクトリの配下だけ（パスはそこからの相対）
corfs verify --progress dataset.corfs              # pack / verify / extract の --progress で標準エラーに進捗を表示（端末では 1 行を書き換え、それ以外は 10 秒ごとに 1 行）
corfs diff old.corfs new.corfs                     # 追加・削除・変更を列挙（本体は読まない。--exact で本体も比較）
corfs pack ./data all.corfs --expand zip,corfs     # 中の ZIP・CORFS を展開して格納（tokyo/roads.zip → tokyo/roads/…）
corfs pack ./maps maps.corfs --expand pmtiles,mbtiles   # タイルセットを {z}/{x}/{y}.{拡張子} と header.json・metadata.json に展開
corfs merge east.corfs west.corfs -o all.corfs     # パスを保ったまま 1 つに結合（同じファイルが複数の入力にあればエラー）

corfs info https://example.com/dataset.corfs       # info / list / cat は URL も受け付ける
```

コレクション（複数のアーカイブを 1 つとして読む。下記）のマニフェストは `corfs collection` で作って確かめ、`info`・`list`・`cat` で読む
（名前が `.json` で終わればマニフェスト。URL も可）:

```shell
corfs collection create world.corfs.json =base-v1.corfs map/kinki/osaka=regions/osaka-v2.corfs
corfs collection create world.corfs.json --rows-from rows.tsv   # 行が多いとき: 1 行に「パス<TAB>アーカイブ」（- で標準入力）
corfs collection check world.corfs.json            # 全アーカイブが揃い、行と合う（大きさ・ルートの CRC・大小文字）か。--full で各アーカイブを verify（各アーカイブの自己整合性の検査で、発行物との一致の検査ではない。一致は sha256sum などで確かめる）
corfs info world.corfs.json                        # 行数と各行（パス -> アーカイブ）
corfs list world.corfs.json map/kinki              # 一覧はディレクトリを指定する（全件の一覧・verify・extract・diff・merge はアーカイブごとに）
corfs cat  world.corfs.json map/kinki/osaka/roads.shp
```

`create` は各アーカイブのヘッダーから `size` と `root_crc32c` を埋め、マニフェストからの相対参照（マニフェストのディレクトリの配下のみ。
名前は英数字と `-._~`）で書く。行はパスの順に並べるので、同じ行からは同じバイト列になる。既存のファイルは上書きしない。
行の配下に中身が無いアーカイブ（パスの書き間違いの疑い）は警告する。

`extract` で常に元のファイル群へ戻せる（空ディレクトリを含む）。シンボリックリンク、日時やパーミッションは保存されない。

`pack --expand` は、指定した種類（`zip`、`corfs`）の入れ物を、拡張子を外した名前のディレクトリとして中身ごと格納する（入れ子も展開する）。
種類は拡張子（大小無視）で選び、中身がその形式でなければエラーにする。展開先の名前が既存のファイル・ディレクトリ・別の入れ物と重なる場合、
ZIP 内の名前が不正（`..`、絶対パス、`\`、重複など）な場合、暗号化・シンボリックリンク・無圧縮と deflate 以外の圧縮方式もエラーにする。
UTF-8 でない ZIP 内の名前は `--zip-encoding cp932` のように文字コードを指定しないとエラーになる。
元には戻せない（`extract` で出るのは展開後のツリー）。ZIP の目録はメモリに読む（目録の大きさに比例）。入れ物の中の入れ物は一時領域に取り出してから開く。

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

`merge` は複数のアーカイブを、各入力の中のパスをそのまま保って 1 つにする（領域ごとに作ったアーカイブの再統合など）。
出力は、和集合のツリーを同じ設定で `pack` したものとバイト単位で同じになる。入力はローカルのファイルのみで、大文字小文字のモードが揃っていること。

`--ignore-case` で作ったアーカイブは、ASCII の大文字・小文字を区別せずに検索できる（`Map/ROADS.SHP` でも `map/roads.shp` でも同じファイル）。
元の表記は保存され、一覧や `extract` では元の名前が得られる。全角英字などの非 ASCII 文字は区別されたままである。

## ライブラリ (Rust)

```rust
use corfs::{Archive, WriteOptions};

corfs::pack_dir("data".as_ref(), "dataset.corfs".as_ref(), WriteOptions::default())?;

let fs = Archive::open_mapped("dataset.corfs".as_ref())?; // 共有 mmap。Clone は Arc
let bytes = fs.get("map/osaka/roads.shp")?;                 // Option<Cow<[u8]>>。ローカルはゼロコピー
let mut f = fs.open_file("map/osaka/roads.shp")?.unwrap(); // std::io::Read + Seek
for e in fs.read_dir("map/osaka")? { println!("{}", e.name); }
```

リモート（feature `http`）:

```rust
use corfs::Archive;
use corfs::remote::{HttpSource, RemoteOptions};

let fs = Archive::open_remote(HttpSource::new("https://example.com/dataset.corfs")?, RemoteOptions::default())?;
let bytes = fs.get("map/osaka/roads.shp")?;   // 未キャッシュで 2 リクエスト、ブロックがキャッシュ済みなら 1
let set = fs.get_many(&["map/osaka/roads.dbf", "map/osaka/roads.shp", "map/osaka/roads.shx"])?; // 近くにある本体はまとめて 1 リクエスト
```

ローカルと同じ `Archive` 型で、検索・一覧・読み出しは同じように使える。全体を走査する操作（`entries`・`verify`・取り出し・差分）はローカルだけで、リモートでは `Error::Unsupported` になる。
静的ファイルとして置くだけでよく、専用サーバーは要らない。`RangeSource` トレイト（メソッド 1 つ）を実装すれば他のストレージも読める。

ローカルのファイルは 2 通りの開き方があり、どちらで開くかを名前で選ぶ（ライブラリは置き場所を判定しない）。

- `Archive::open_mapped(path)`: mmap。ローカルディスク向けで、最も速く、`get` はコピーしない。
- `Archive::open_unmapped(path)`: 位置指定読み出し（feature 不要）。ネットワークファイルシステム（NFS・SMB・EFS など）上のアーカイブ向け。
  mmap は通信障害でプロセスが落ちる（SIGBUS 等）が、こちらはエラーになる。読み方はリモートと同じ（ブロックキャッシュ、CRC 検査）。

### CORFS コレクション（複数のアーカイブを 1 つとして読む）

マニフェスト（JSON。仕様は `spec/collection.md`、ドラフト）に「このパスの配下は、このアーカイブにある」という行を並べると、
複数のアーカイブを 1 つのアーカイブと同じ `Archive` として読める。地域単位の差し替え、領域ごとに並列生成したアーカイブの束ね、後からの再統合（`corfs merge`）に使う。

```json
{"format": "corfs-collection", "version": 1, "case_insensitive": false, "rows": [
  {"path": "", "archive": "base-v1.corfs", "size": 812345678901, "root_crc32c": 2882400018},
  {"path": "map/kinki/osaka", "archive": "osaka-v2.corfs", "size": 23456789, "root_crc32c": 305419896}
]}
```

```rust
let fs = Archive::open_collection_mapped("world.corfs.json".as_ref())?; // ほかに _unmapped / _remote / _url（feature http）
let bytes = fs.get("map/kinki/osaka/roads.shp")?;                      // 最も長く一致する行のアーカイブを 1 回だけ引く（mmap なら借用。下記の LRU のときは複製）
```

- パスに最も長く一致する行（パスの区切りで一致）のアーカイブだけを引く。行のパスとその祖先はディレクトリで、どの行にも覆われないパスは（アーカイブを読まずに）無い。
- 各アーカイブは初めて使うときに開き、行の `size` とルートテーブルの CRC-32C（ヘッダーの値）で版を照合する。欠けている・合わないアーカイブは `Error::Collection`。
- マニフェストは CLI の `corfs collection create` で作れる。プログラムで作るなら `collection::Manifest` の `to_json()`（正規の順序で書き出す）。
- 全件走査（`entries`・`verify`・取り出し・差分）はコレクションには無い（`can_scan()` が偽）。個々のアーカイブに対して行う。
- 機能の出し分けは `can_scan()`（全件走査）・`is_mapped()`（ゼロコピー）・`collection_rows()`（コレクションの行数）。`header()` などヘッダーの値はコレクションでは `None`。
- 開いたままにするアーカイブは既定で 128 個まで（開くときに `open_collection_mapped_with(path, n)` や `RemoteOptions::max_open_archives` で変える）。
  マニフェストの異なるアーカイブがそれ以下なら、全部を開いたまま持ち、`get` は mmap なら借用（ゼロコピー）を返す。それより多ければ、最近使っていないものから閉じ、
  次に使うときに開き直して照合する（LRU）。このときの `get`・`get_many` は mmap でも**複製したバイト列**を返す（読み出しの結果は同じ。`get_borrows()` でどちらか分かる）。
  LRU でゼロコピーが要るなら `open_file(path)` の `File::as_bytes()`（`File` が自分のアーカイブを開いたまま保つ。上限は「コレクションが保持する数」で、`File` が保つ分はそれを超えうる）。
  常に借用にしたければ、上限をアーカイブの数以上にする。

## Python

[`bindings/python`](bindings/python/README.md) は、仕様だけから書いた純 Python の読み出し専用パッケージ（必須の依存なし、Python 3.10 以降、PyPI には未公開）。
`corfs.Archive.open_mapped` / `open_unmapped` / `open_url` / `open_remote` とコレクション用の `open_collection_*` で開き、`stat`・`get`・`open_file`・`list` で読む。
fsspec があれば `corfs://` のファイルシステムになり、S3 などの上のアーカイブを範囲読み出しで pandas などから読める
（`pip install "git+https://github.com/jumboly/corfs#subdirectory=bindings/python"`）。

## 運用上の前提

- アーカイブは作成後に変更しない。更新は新しいアーカイブを作り、参照先を切り替える。
- ローカルで開いている間、そのファイルを書き換えたり切り詰めたりしない（mmap のため、切り詰めは SIGBUS になりうる。`open_unmapped` で開いた場合はエラーになる）。
- コレクションのアーカイブも上書きしない。新しい版は別の名前で置き、マニフェストの差し替えで切り替える。
- リモートでは不変なオブジェクト名か ETag を返すサーバーを使う。ETag が無い場合、版の混在は CRC を検査する経路でしか検出できない。
- CRC-32C は偶発的な破損の検出用で、改ざんに対する真正性は保証しない。
- ストリーム API は提供するが、OS 上の実ファイルパスを要求する既存ライブラリからは透過的には使えない。

## ライセンス

[MIT](LICENSE-MIT) または [Apache-2.0](LICENSE-APACHE) のいずれかを選択できる（MIT OR Apache-2.0）。
