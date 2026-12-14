# CORFS — Cloud Optimized Read-Only File Store

変更しない小さなファイルの大きな集まりを 1 つのアーカイブにまとめ、展開せずに、パスを指定してそのまま読むための形式とライブラリです。手元のディスクでも、共有フォルダーでも、HTTP 越しでも読めます。

[English](README.md) | 日本語

> Don't make the algorithm more complicated. Make the data easier to access.

## なぜ作ったか

数十万から億の単位の小さなファイルでできたデータがあります。地図タイル、大量の Shapefile、分割された画像などです。
こうしたデータは、コピーにも転送にも削除にも時間がかかります。途中でファイルが欠けたり壊れたりしていないかが気になり、どこまでが一式なのかもはっきりしません。
ZIP にまとめれば転送は楽になりますが、使うときにはたいてい展開し直すことになります。

欲しかったのは、データ一式を 1 個のファイルにまとめ、展開せずに、パスを指定してそのまま読めることでした。置き場所が手元のディスクでも、ファイルサーバーでも、HTTP の先のオブジェクトストレージでも同じように読めることです。
CORFS はそのためのものです。地図タイルに対する PMTiles の使い勝手を、任意のファイル群に、と考えると分かりやすいと思います。PMTiles の代わりではありません（[向く用途・向かない用途](#向く用途向かない用途)）。

きっかけは GIS のデータですが、形式とライブラリは GIS のことを何も知りません。ゲームのアセット、静的なウェブコンテンツ、機械学習のデータセットなど、変更しないファイル群なら使える可能性があります（試してはいません）。

![URL で開いたアーカイブを CORFS Viewer で見ているところ](apps/viewer/screenshots/remote-light.png)

*URL で開いたアーカイブを CORFS Viewer で見ているところ。フォルダーのようにたどれ、必要な部分だけを HTTP の Range 要求で取得します。
（ビューアーのテストで、モックのバックエンドとモックのデータを使って撮った画面です。）*

## 最初に知っておくこと

- **CORFS はファイルシステムではなく、ファイルの形式と、それを読むライブラリです。** OS に組み込まれるものではないので、既存のアプリケーションからアーカイブの中のファイルは見えません。
  CORFS のライブラリやプラグインを通して読みます。拡張の仕組みを持つプログラムなら、プラグインで変更を小さくできます。
  たとえば [GDAL プラグイン](bindings/gdal/README.md)を入れると、GDAL を使うツールが `/vsicorfs/dataset.corfs/map/osaka/roads.shp` のようなパスをそのまま開けます。
- **アーカイブは読み取り専用です。** 何かを変えるときは、新しいアーカイブを作ります。
- **保存するのはパスとファイルの中身だけです。** 更新日時、所有者、パーミッション、シンボリックリンクは保存しません。

## 状態

- 開発の初期段階です。フォーマット（version 1）はドラフトで、互換性はまだ保証しません。今作ったアーカイブが、今後の版で読めなくなることがあります。
- CI では、Linux x86_64・macOS arm64・Windows x86_64（MSVC）で、ライブラリと CLI、C・C++・.NET のラッパー（Windows では .NET Framework 4.8 も）、Python パッケージのテストが通っています。
  GDAL プラグインは実際の GDAL で試験しています（Linux の GDAL 3.4 と最新版、macOS の arm64 と x86_64、Windows）。Rust のコードは Rust 1.85 でもビルドできます。
  ビューアーには CI がありません。
- テストとベンチマークのデータはすべて合成したものです。実際のデータセットではまだ試していません。

## すぐ試す

[Rust](https://www.rust-lang.org/ja/tools/install) が必要です。このリポジトリを clone した場所で:

```shell
cargo install --path crates/corfs-cli

corfs pack ./data dataset.corfs          # ディレクトリを新しいアーカイブにまとめる
corfs list dataset.corfs                 # 全ファイルのパス
corfs list dataset.corfs map/osaka       # 1 つのディレクトリ: ファイル、次にサブディレクトリ（末尾に /）
corfs cat dataset.corfs map/osaka/roads.shp > roads.shp
corfs verify dataset.corfs               # 構造と全ファイルのチェックサムを検査
corfs extract dataset.corfs ./restored   # 普通のファイルに戻す
```

`extract` でいつでも元のファイル群に戻せます（空のディレクトリも戻ります）。更新日時やパーミッションは保存していないので、戻りません。

HTTP の Range 要求に応えるウェブサーバーかオブジェクトストレージにアーカイブを置けば（静的なファイルとして置くだけです。CORFS 用のサーバーはありません）、同じコマンドに URL を渡して読めます。

```shell
# example.com は自分のサーバーに読み替えてください
corfs info https://example.com/dataset.corfs
corfs list https://example.com/dataset.corfs map/osaka
corfs cat  https://example.com/dataset.corfs map/osaka/roads.shp > roads.shp
```

すべてのコマンドとオプション: [`docs/cli.md`](docs/cli.md) と `corfs --help`。

## 何がうれしいか

**管理。** データ一式が 1 個のファイルになります。コピーも移動も公開も削除も、1 個のファイルとして扱えます。
87,381 ファイルの試験用のツリーは `rm -rf` で 4.3〜4.7 秒かかり、アーカイブの削除は測れないほど短い時間でした（[`docs/benchmark.md`](docs/benchmark.md) A-8）。
`verify` で全ファイルを CRC-32C と照合でき、`diff` で 2 つの版の違いを一覧できます。
CRC-32C が検出するのは偶発的な破損だけです。意図的な改変は防げず、アーカイブが発行したものと同じであることも証明できません。それには、ファイル全体のハッシュ（`sha256sum` など）を比べます。

**手元のディスク。** アーカイブを mmap し、ファイルはコピーせずに読みます。開くのにかかるのはマイクロ秒単位で、ファイルを読むたびにファイルシステムのファイルを開くことはありません。
ファイルは隙間なく並ぶので、小さなファイルがそれぞれファイルシステムのブロックを占めることもありません（試験用の 87,381 ファイルは、`du` で中身の 1.87 倍を使っていました）。
実測値は「[数字](#数字)」にあります。

**共有フォルダー（NFS、SMB）。** サーバーから見ると、多数のファイルではなく 1 個のファイルで、検索はそのファイルの一部を読むだけです。
共有フォルダーでは位置指定読み出し（`open_unmapped`）で開いてください。通信障害がプロセスの異常終了ではなくエラーになります（mmap ではプロセスが落ちることがあります）。
遅いファイルサーバーで効くと期待していますが、**実際の NFS や SMB では測っていません**。

**クラウド。** アーカイブは HTTP の Range 要求で読む静的なオブジェクトなので、オブジェクトストレージや CDN からサーバーのプログラムなしに読め、転送されるのは読んだ部分だけです。
下の要求数はローカルのファイルに対して数えたものです。**実際の S3 や CDN での時間は測っていません**。

## 数字

### 他の形式との比較

合成した地図タイル（`tiles/{z}/{x}/{y}.png`、z0〜z8）のデータセット 1 種類（87,381 ファイル、261 MB、中央値 3 KB）を、開発機 1 台
（Apple A18 Pro、RAM 8 GB、内蔵 SSD、macOS）で、ページキャッシュに載った状態（warm）だけで測りました。ライブラリはコミット 3125f0c（読み出しとオープンは 42e64f5 で測り直し）。
範囲は計測ごとのばらつきです。条件の詳細と、ほかの結果: [`docs/benchmark-compare.md`](docs/benchmark-compare.md)。

| | 通常のファイル | ZIP（無圧縮） | SQLite | PMTiles | CORFS |
|---|---|---|---|---|---|
| 任意のパスをキーにできる | できる | できる | できる（文字列のキー） | できない（タイル z/x/y のみ） | できる |
| ディレクトリの一覧 | できる | 全部の名前を走査して | 列か表の追加が要る [^dir] | ディレクトリが無い | できる |
| HTTP の Range で読む | ファイルごとに 1 オブジェクト | ZIP を範囲読み出しで読むライブラリがあれば [^remote] | HTTP 対応の VFS が別に要る [^remote] | できる | できる |
| 管理情報（1 ファイルあたり）[^overhead] | — | 112 B | 562 B [^sqlite] | 1.6 B | 28 B |
| オープン（繰り返しの中央値） | — | 121 ms | 32〜34 µs | 10〜17 µs [^pmtiles] | 14.5〜17.9 µs |
| 1 ファイルの読み出し（1 スレッド） | 16〜24 µs | 1.3〜1.5 µs | 1.2〜1.4 µs [^sqlite] | 0.41〜0.47 µs / 55〜59 µs [^pmtiles] | 0.60〜0.75 µs |

[^dir]: ディレクトリの直下（256 ファイル）の一覧: 通常のファイル 99〜110 µs、CORFS 10.6〜12.7 µs。測った SQLite のスキーマでは、配下全体をキーの範囲で走査するしかありません。
[^remote]: ここでは測っていません。HTTP で読むことを前提に作られているのは PMTiles と CORFS です。
[^overhead]: アーカイブの大きさから格納したファイルの中身を引き、ファイル数で割った値。
[^sqlite]: `(id INTEGER PRIMARY KEY, path TEXT UNIQUE, data BLOB)`、4 KiB ページ、`mmap_size` 1 GiB（SQLite の既定の mmap なしより約 2 倍速い設定）。ほかのスキーマとページサイズの管理情報は 198〜2,838 B。
[^pmtiles]: PMTiles を mmap してディレクトリをキャッシュした場合 / ライブラリ既定のファイル読み出しの場合（ディレクトリのキャッシュが無く、読むたびにディレクトリを展開する）。

PMTiles が優れている点が 2 つあり、どちらも本当の差です。**索引は約 18 分の 1**（1 ファイルあたり 1.6 B と 28 B）で、**1 スレッドでは読み出しが速い**
（ファイル全体で CORFS の 0.6〜0.7 倍、無いタイルの検索で約 0.3 倍の時間）。PMTiles は展開したディレクトリをメモリに持って整数のタイル ID で引き、CORFS は符号化したままの索引の上でパスの文字列を比べるためです。
6 スレッドでは CORFS の方が速くなりました（全スレッドを合わせて 1 回あたり 192〜241 ns と 253〜274 ns）。
ZIP は名前の検索が速い（21〜64 ns。開くときに作るハッシュ表を引く）代わりに、開くのに 0.12 秒と 52 MB かかります。

### 1 億ファイル

索引だけの計測です。ファイルの中身はすべて 0 バイトなので、データの読み出しではなく索引についての数字です。同じ開発機で測りました（[`docs/benchmark.md`](docs/benchmark.md) の B と B-2）。

| | 1 億パス（実測） |
|---|---|
| 作成時間 / 作成側のピークメモリ | 21.0 秒（うちパスの生成 5.1 秒）/ 11.6 MB |
| アーカイブの大きさ（= 索引） | 2.87 GB、1 ファイルあたり 28.7 B。ルートテーブル 1.47 MB |
| `verify` | 14.1 秒 |
| 範囲読み出しで開く | 2 回、1.47 MB |
| 範囲読み出しで 1 ファイルを引く（キャッシュ空） | 1 回、65,548 バイト（索引ブロック。中身のあるファイルなら、中身の取得が 1 回加わる） |
| 範囲読み出しで子ディレクトリ 8,411 個のディレクトリを一覧 | 5 回、328 KB（以前のフォーマットでは 8,417 回、552 MB） |

「範囲読み出し」は、ネットワーク越しではなく、ローカルのファイルに対して要求を数えたものです。一覧の回数は、一覧の末尾で 1 回減ることがある後の変更より前に数えた値です。
10 億ファイルなら索引は約 28.7 GB、ルートテーブルは約 14.7 MB になる見込みですが、**これは外挿した推計で、実測ではありません**。

### HTTP での要求数

- アーカイブを開く: ルートテーブルがヘッダーの直後にあって最初の 64 KiB に収まれば 1 回、そうでなければ 2 回です。標準のライターでは数百万エントリー（ファイルとディレクトリ）程度まで 1 回で開けます（実測したルートテーブルの大きさからの計算）。
- キャッシュに無いファイルを読む: 2 回（索引ブロック、次に中身）。索引ブロックがキャッシュにあれば 1 回です。
- 最初の要求（既定 64 KiB）に収まる小さなアーカイブは丸ごと届くので、開いてファイルを読むまでで合わせて 1 回です。
- `get_many` は近くにあるファイルを 1 回の要求でまとめて取ります。合成データで、Shapefile の 5 ファイルの中身が 1 回、地図タイルの 4×4 が 4 回でした。
- ディレクトリの一覧の要求数は、アーカイブの大きさではなく、一覧の大きさに比例します。

いずれも回数（テストで固定しています）で、実際のネットワークでかかる時間は測っていません。詳細: [`docs/design.md`](docs/design.md) 5 節。

## 向く用途・向かない用途

向くもの: 公開後に変更しない小さなファイルが多数あり、パスで読み、1 個のファイルとして保管・配布し、ディスク、ファイルサーバー、静的なストレージから読むもの。

向かないもの:

- **更新が必要なデータ。** CORFS はアーカイブをその場で更新できません。データベースや普通のファイルを使ってください。
- **圧縮が必要なデータ。** CORFS は各ファイルのバイト列をそのまま格納し、圧縮しません。すでに圧縮されたファイル（PNG、JPEG、gzip したタイルなど）なら問題ありません。
- **地図タイルだけを扱う場合。** PMTiles の方が索引がずっと小さく、1 スレッドでは速く、ツールやビューアーの実績もあります。
- **OS のファイルパスを要求するツール。** CORFS のライブラリやプラグインが無ければ、既存のプログラムはアーカイブの中のファイルを開けません。そのツールのためには展開してください。

## コレクション

何でも 1 個のアーカイブにまとめると、それはそれで困ることがあります。1 つの地域が変わるたびに全体を作り直すことになり、1 台では作成に時間がかかりすぎることもあります。
コレクションは、パスとアーカイブの対応を書いた小さな JSON のマニフェストで、複数のアーカイブを 1 つとして読めるようにします。物理的には複数のファイル、論理的には 1 つのツリーです。
地域ごとに新しいアーカイブを作って差し替えたり、地域ごとに並列に作ったり、後で `corfs merge` で再統合したりできます。
差し替えはアーカイブの上書きではなく、新しいアーカイブを別の名前で置き、マニフェストを切り替えることで行います。
仕様: [`spec/collection.md`](spec/collection.md)、コマンド: [`docs/cli.md`](docs/cli.md)、読み出し側の内部: [`docs/design.md`](docs/design.md) 5 節。

## 部品

| 部品 | 内容 | 文書 |
|---|---|---|
| CLI（`corfs`） | 作成、一覧、読み出し、検証、展開、差分、結合。コレクションのマニフェスト | [`docs/cli.md`](docs/cli.md) |
| Rust（`corfs` クレート） | 作成と読み出し: mmap、位置指定読み出し、HTTP（feature `http`）、コレクション | 下記。`cargo doc -p corfs --open` |
| C ABI | 共有ライブラリと手書きのヘッダー `corfs.h` | [`bindings/c`](bindings/c/README.md) |
| C++ | C ABI の上の、ヘッダーのみの C++17 ラッパー | [`bindings/cpp`](bindings/cpp/README.md) |
| .NET | P/Invoke のラッパー。`netstandard2.0`（.NET Framework 4.6.2 以降）と `net8.0` | [`bindings/dotnet`](bindings/dotnet/README.md) |
| Python | 仕様だけから書いた純 Python の読み出し。Rust のコードのラッパーではない独立した実装です。必須の依存なし。fsspec のファイルシステム（`corfs://`） | [`bindings/python`](bindings/python/README.md) |
| GDAL プラグイン | GDAL の仮想ファイルシステム `/vsicorfs/`（単一のアーカイブ。コレクションはまだ） | [`bindings/gdal`](bindings/gdal/README.md) |
| ビューアー | 閲覧、プレビュー、作成、検証、展開をするデスクトップアプリ（Tauri）。URL とコレクションも開ける | [`apps/viewer`](apps/viewer/README.md) |

crates.io、PyPI、NuGet にはまだ公開していません。このリポジトリからビルドしてください。

Rust:

```rust
use corfs::{Archive, WriteOptions};

corfs::pack_dir("data".as_ref(), "dataset.corfs".as_ref(), WriteOptions::default())?;

let fs = Archive::open_mapped("dataset.corfs".as_ref())?;
let bytes = fs.get("map/osaka/roads.shp")?;          // Option<Cow<[u8]>>: no copy from the mapping
for e in fs.read_dir("map/osaka")? { println!("{}", e.name); }

// Over HTTP (feature "http"): the same Archive type and methods
use corfs::remote::{HttpSource, RemoteOptions};
let fs = Archive::open_remote(HttpSource::new("https://example.com/dataset.corfs")?, RemoteOptions::default())?;
let set = fs.get_many(&["map/osaka/roads.dbf", "map/osaka/roads.shp", "map/osaka/roads.shx"])?;
```

ローカルのファイルは `open_mapped`（最も速い。ローカルディスク向け）か `open_unmapped`（位置指定読み出し。ネットワークファイルシステム向け）で開きます。どちらが要るかをライブラリは推測しません。
`RangeSource` トレイト（`read_range` と `read_prefix`）を実装すれば、ほかのストレージからも読めます。
アーカイブ全体を対象にする操作（`entries`、`verify`、展開、差分）は、mmap で開いたアーカイブだけで使えます。
どの読み方で CRC を検査するか、コレクションの規則は [`docs/design.md`](docs/design.md) 5 節にあります。

Python（`pip install "git+https://github.com/jumboly/corfs#subdirectory=bindings/python"`）:

```python
import corfs

with corfs.Archive.open_mapped("dataset.corfs") as a:   # or corfs.Archive.open_url("https://...")
    data = a.get("map/osaka/roads.shp")                 # bytes, or None
    for e in a.list("map/osaka"):
        print(e.name, e.size)
```

## しくみの要点

アーカイブが持つのは、ファイルの中身と、それをパスで探すための索引です。索引はブロックに分かれ、先頭の小さなルートテーブルがどのブロックにどのパスがあるかを示します。
読み出し側はヘッダーとルートテーブルを一度だけ読み、あとは 1 回の検索ごとに索引ブロック 1 つとファイルの中身を読みます。アーカイブは変わらないので、更新の手順も、トランザクションも、空き領域の管理もありません。
形式は [`spec/format.md`](spec/format.md) で公開しており、読み出しの実装は独立に 2 つあります。Rust のものと、仕様だけから書いた純 Python のものです。

## 運用上の前提

- アーカイブは作成後に変更しません。更新するときは新しいアーカイブを作り、参照先を切り替えます。
- ローカルで開いている間、そのファイルを書き換えたり切り詰めたりしないでください。mmap で開いたアーカイブは、切り詰められるとプロセスが落ちることがあります（SIGBUS）。`open_unmapped` で開いた場合はエラーになります。
- コレクションのアーカイブも上書きしません。新しい版は別の名前で置き、マニフェストを切り替えます。
- HTTP では、不変なオブジェクト名を使うか、ETag を返すサーバーを使ってください。ETag が無いと、版の混在は CRC を検査する読み出しでしか検出できません。
- 最初の要求で丸ごと届く小さなアーカイブ（既定 64 KiB。コレクションでは 1 アーカイブあたり 16 KiB）は、そのバイト列から読みます。
  HTTP と位置指定読み出しでは、後でファイルが置き換えられても、開いた時点の内容を返し続けます。
- `corfs pack` と `corfs merge` は、作ったアーカイブのルートテーブルが、HTTP と位置指定読み出しの読み出し側が既定で受け付ける大きさ（256 MiB）を超えると警告します。アーカイブ自体は正しく、mmap では問題なく読めます。
- CRC-32C が検出するのは偶発的な破損です。意図的な改変は防げず、中身の違う 2 つのアーカイブでルートの CRC が一致することもあります。
  コピーが発行したアーカイブと同じかを確かめるには、ファイル全体のハッシュ（`sha256sum` など）を比べてください。
- ストリームの API はありますが、OS 上の実際のファイルパスを要求するライブラリからは、アーカイブを直接読めません。
- `extract` は出力先のファイルシステムの影響を受けます。
  - 出力先のディレクトリは、存在しないか空である必要があります。何も上書きしません。
  - 大文字・小文字を区別しない、または Unicode を正規化するファイルシステム（macOS と Windows の既定）では、大文字・小文字や正規化だけが違う 2 つのパス（`A` と `a` など）が衝突し、`extract` は途中でエラーになって止まります。
  - 出力先で表現できない名前もエラーになります。Windows では `\` や `:` を含む名前と、`CON`・`NUL` などの予約名を拒否します。それ以外は OS が拒否したときに失敗します。
  - 失敗や中止の後は、それまでに書いたもの（書きかけのファイルを含むことがあります）が残ります。やり直す前に出力先を消してください。
- `corfs list` は 1 行に 1 つのパスを出すので、名前に改行を含むパスは、2 つのパスと区別できません。プログラムでパスを処理するときは、ライブラリの API を使ってください。

## 文書

- フォーマットの仕様: [`spec/format.md`](spec/format.md)、コレクションのマニフェスト: [`spec/collection.md`](spec/collection.md)
- 設計、決めたことと理由: [`docs/design.md`](docs/design.md)
- 実測: [`docs/benchmark.md`](docs/benchmark.md)、[`docs/benchmark-compare.md`](docs/benchmark-compare.md)
- CLI の詳細: [`docs/cli.md`](docs/cli.md)
- 計画と状態: [`docs/roadmap.md`](docs/roadmap.md)、[`docs/gdal-vsi-plan.md`](docs/gdal-vsi-plan.md)、[`docs/viewer-plan.md`](docs/viewer-plan.md)、[`docs/mount-plan.md`](docs/mount-plan.md)、[`docs/tile-collection.md`](docs/tile-collection.md)

## ライセンス

[MIT](LICENSE-MIT) と [Apache-2.0](LICENSE-APACHE) のどちらかを選べます（MIT OR Apache-2.0）。
