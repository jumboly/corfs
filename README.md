# CORFS — Cloud Optimized Read-Only File System

大量の不変な小ファイル群を 1 つのアーカイブにまとめ、ローカル (mmap) でもクラウド (HTTP Range Request) でも
通常のファイルシステムに近い形で読むためのフォーマットとライブラリ。中身は永続化された読み取り専用の `Map<Path, Bytes>` である。

> Don't make the algorithm more complicated. Make the data easier to access.

> 状態: 開発初期。フォーマット (version 1) はドラフトで、互換性保証はまだ無い。CI で Linux x86_64・macOS arm64・Windows x86_64（MSVC）のテストが通過（ライブラリ・CLI、C / C++ / .NET のラッパー。データはすべて合成）。Rust 1.85 でビルドできることも CI で確認。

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
corfs verify --progress dataset.corfs              # pack / verify / extract の --progress で標準エラーに進捗を 1 行表示
corfs diff old.corfs new.corfs                     # 追加・削除・変更を列挙（本体は読まない。--exact で本体も比較）

corfs info https://example.com/dataset.corfs       # info / list / cat は URL も受け付ける
```

`extract` で常に元のファイル群へ戻せる（空ディレクトリを含む）。シンボリックリンク、日時やパーミッションは保存されない。

`--ignore-case` で作ったアーカイブは、ASCII の大文字・小文字を区別せずに検索できる（`Map/ROADS.SHP` でも `map/roads.shp` でも同じファイル）。
元の表記は保存され、一覧や `extract` では元の名前が得られる。全角英字などの非 ASCII 文字は区別されたままである。

## ライブラリ (Rust)

```rust
use corfs::{Archive, WriteOptions};

corfs::pack_dir("data".as_ref(), "dataset.corfs".as_ref(), WriteOptions::default())?;

let fs = Archive::open("dataset.corfs".as_ref())?;       // 共有 mmap。Clone は Arc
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

ネットワークファイルシステム（NFS・SMB・EFS など）上のアーカイブは、mmap ではなく位置指定読み出しで開く:
`Archive::open_remote(FileSource::open(path)?, RemoteOptions::default())`（feature 不要）。mmap は通信障害でプロセスが落ちる（SIGBUS 等）が、こちらはエラーになる。
ローカルディスクは `Archive::open` のほうが速い。どちらで開くかは利用側が選ぶ（ライブラリは置き場所を判定しない）。

## 運用上の前提

- アーカイブは作成後に変更しない。更新は新しいアーカイブを作り、参照先を切り替える。
- ローカルで開いている間、そのファイルを書き換えたり切り詰めたりしない（mmap のため、切り詰めは SIGBUS になりうる。`FileSource` で開いた場合はエラーになる）。
- リモートでは不変なオブジェクト名か ETag を返すサーバーを使う。ETag が無い場合、版の混在は CRC を検査する経路でしか検出できない。
- CRC-32C は偶発的な破損の検出用で、改ざんに対する真正性は保証しない。
- ストリーム API は提供するが、OS 上の実ファイルパスを要求する既存ライブラリからは透過的には使えない。

## ライセンス

[MIT](LICENSE-MIT) または [Apache-2.0](LICENSE-APACHE) のいずれかを選択できる（MIT OR Apache-2.0）。
