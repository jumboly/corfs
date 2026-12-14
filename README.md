# CORFS — Cloud Optimized Read-Only File Store

大量の不変な小ファイル群を 1 つのアーカイブにまとめ、ローカル (mmap) でもクラウド (HTTP Range Request) でも
通常のファイルシステムに近い形で読むためのフォーマットとライブラリ。中身は永続化された読み取り専用の `Map<Path, Bytes>` である。

> Don't make the algorithm more complicated. Make the data easier to access.

> 状態: 開発初期。フォーマット (version 1) はドラフトで、互換性保証はまだ無い。CI で Linux x86_64・macOS arm64・Windows x86_64（MSVC）のテストが通過（ライブラリ・CLI、C / C++ / .NET のラッパー、Python パッケージ。データはすべて合成）。Rust 1.85 でビルドできることも CI で確認。

- フォーマット仕様: [`spec/format.md`](spec/format.md)
- 設計と決定の理由・未着手の項目: [`docs/design.md`](docs/design.md)
- 実測結果: [`docs/benchmark.md`](docs/benchmark.md)
- 今後の計画: [`docs/roadmap.md`](docs/roadmap.md)
- CLI: [`docs/cli.md`](docs/cli.md)

## CLI

```shell
cargo install --path crates/corfs-cli
corfs pack ./data dataset.corfs
corfs list dataset.corfs
corfs cat  dataset.corfs map/osaka/roads.shp > roads.shp
corfs verify dataset.corfs
corfs extract dataset.corfs ./restored
corfs info https://example.com/dataset.corfs       # info / list / cat は URL も受け付ける
```

コマンドとオプションの詳細（`--expand`、PMTiles・MBTiles、`merge`、`--ignore-case`、`collection`、`--progress`）は [`docs/cli.md`](docs/cli.md)。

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
