# CORFS — Cloud Optimized Read-Only File Store

[![CI](https://github.com/jumboly/corfs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/jumboly/corfs/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/corfs)](https://crates.io/crates/corfs)
[![docs.rs](https://img.shields.io/docsrs/corfs)](https://docs.rs/corfs)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#ライセンス)

[English](README.md) | 日本語

変更しない小さなファイルの大きな集まりを 1 個のアーカイブにまとめ、展開せずに、手元のディスク・共有フォルダー・HTTP のどこからでも、パスを指定して読めます。
ひとことで言えば、地図タイルに対する PMTiles の使い勝手を、任意のファイル群に。

![URL で開いたアーカイブを CORFS Viewer で見ているところ](apps/viewer/screenshots/remote-light.png)

*URL で開いたアーカイブを CORFS Viewer で見ているところ（ビューアーのテストで、モックのデータを使って撮った画面です）。*

## 何がうれしいか

- **大量のファイルが 1 個のファイルになります。** 数十万〜数億のファイルでも、コピー・公開・削除は 1 ファイル分で済み、どこまでが一式かが明確です。
  （87,381 ファイルのツリーの `rm -rf` は 4.3〜4.7 秒、アーカイブの削除は測れないほど短い時間でした。）
- **展開せずに使えます。** パスを指定して 1 ファイルを読む、1 つのディレクトリを一覧する、ができます。`extract` でいつでも元のファイル群に戻せます。
- **置き場所を選びません。** 同じアーカイブを、手元のディスクでは mmap（コピーなし）、共有フォルダーでは位置指定読み出し、クラウドでは HTTP の Range 要求で読みます。専用のサーバーは要らず、静的なファイルとして置くだけです。
- **手元のディスクで速く読めます。** 1 ファイルの読み出しは 0.60〜0.75 µs（通常のファイルでは 16〜24 µs）、アーカイブを開くのは 14.5〜17.9 µs です。
- **HTTP 越しでも要求が少なくて済みます。** 開くのに 1〜2 回、キャッシュに無いファイルの読み出しに 2 回です。64 KiB 以下のアーカイブなら合わせて 1 回です。
- **管理情報が小さく、億単位まで扱えます。** 1 ファイルあたり約 28 B です。1 億パス（中身は空）を 21.0 秒、作成側のメモリ 11.6 MB で作れ、範囲読み出しで 2 回（1.47 MB）で開けました。
- **壊れていないか確かめられます。** ファイルごとに CRC-32C を持ち、`verify` で全部を検査します（偶発的な破損の検出用）。
- **多くの言語から使え、形式は単純で公開されています。** Rust、C/C++、.NET、Python、GDAL プラグイン、デスクトップのビューアー。形式は[仕様](spec/format.md)があり、読み出しは Rust と、仕様だけから書いた純 Python の独立した 2 実装があります。
  設計の方針は「読む側を賢くするのではなく、データを読みやすく並べる」です。読み出しは二分探索に少し足した程度の手順で済みます。

数字は合成データ、開発機 1 台、ページキャッシュに載った状態（warm）のものです。要求の回数はローカルのファイルに対して数えました（実際のネットワークと NFS/SMB では測っていません）。詳細: [`docs/benchmark.md`](docs/benchmark.md)。

## 最初に知っておくこと

- **ファイルシステムではありません。** CORFS のライブラリかプラグインを通して読みます。既存のアプリケーションから、中のファイルがそのまま見えるわけではありません。
  [GDAL プラグイン](bindings/gdal/README.md)を入れると、GDAL を使うツールが `/vsicorfs/dataset.corfs/map/osaka/roads.shp` のようなパスを開けます。
- **読み取り専用で、保存するのはパスと中身だけです。** 変えるときは新しいアーカイブを作ります。更新日時、所有者、パーミッション、シンボリックリンクは保存しません。
- **開発の初期段階です。** ライブラリの API、C ABI、CLI は今後も変わることがあります。フォーマット（version 1）は 2026-12-30 に凍結し、正しい version 1 のアーカイブは今後の版でも読めます（[保証範囲](spec/format.md)）。それより前に作ったアーカイブ（v0.1.1 以前で作ったものを含む）は古いドラフトの形のことがあるので、現在の `corfs verify` で確かめ、拒否されたものは作り直してください。自動テストのデータは合成したものです。ほかに、実データ 2 組（計 35 本のアーカイブ）が `corfs verify` に合格しています。状態: [`docs/roadmap.md`](docs/roadmap.md)。
- **運用上の前提**（更新、共有フォルダー、HTTP のキャッシュ、`extract` の制限）: [`docs/operations.md`](docs/operations.md)。

## すぐ試す

`corfs` は [Releases](https://github.com/jumboly/corfs/releases) の配布物を使うか、`cargo install corfs-cli` でビルドします。
すべてのコマンド: [`docs/cli.md`](docs/cli.md) と `corfs --help`。

```shell
corfs pack ./data dataset.corfs          # ディレクトリを新しいアーカイブにまとめる
corfs list dataset.corfs                 # 全ファイルのパス
corfs list dataset.corfs map/osaka       # 1 つのディレクトリ: ファイル、次にサブディレクトリ（末尾に /）
corfs cat dataset.corfs map/osaka/roads.shp > roads.shp
corfs verify dataset.corfs               # 構造と全ファイルのチェックサムを検査
corfs extract dataset.corfs ./restored   # 普通のファイルに戻す
```

HTTP の Range 要求に応えるサーバーにアーカイブを置けば、URL を渡して読めます。

```shell
corfs list https://example.com/dataset.corfs map/osaka
corfs cat  https://example.com/dataset.corfs map/osaka/roads.shp > roads.shp
```

## 他の形式との比較

| | 通常のファイル | ZIP（無圧縮） | SQLite | PMTiles | CORFS |
|---|---|---|---|---|---|
| 任意のパスをキーにできる | できる | できる | できる（文字列のキー） | できない（タイル z/x/y のみ） | できる |
| ディレクトリの一覧 | できる | 全部の名前を走査して | 列か表の追加が要る | ディレクトリが無い | できる |
| HTTP の Range で読む | ファイルごとに 1 オブジェクト | ZIP を範囲読み出しで読むライブラリがあれば | HTTP 対応の VFS が別に要る | できる | できる |
| 管理情報（1 ファイルあたり） | — | 112 B | 562 B | 1.6 B | 28 B |
| 1 ファイルの読み出し（1 スレッド） | 16〜24 µs | 1.3〜1.5 µs | 1.2〜1.4 µs | 0.41〜0.47 µs（キャッシュあり） | 0.60〜0.75 µs |

合成した地図タイル（87,381 ファイル、261 MB）、開発機 1 台、warm。条件とほかの結果は [`docs/benchmark-compare.md`](docs/benchmark-compare.md) にあります。PMTiles の「キャッシュあり」は mmap してディレクトリをキャッシュした場合です（ライブラリ既定のファイル読み出しでは 55〜59 µs）。
PMTiles が優れている点が 2 つあります。索引が約 18 分の 1 で、1 スレッドでは読み出しも速いことです。

## 向かない用途

- **更新が要るデータ。** アーカイブはその場で更新できません。データベースか普通のファイルを使ってください。
- **圧縮が要るデータ。** 中身はそのまま格納し、圧縮しません（PNG のように圧縮済みのファイルなら問題ありません）。
- **地図タイルだけを扱う場合。** PMTiles の方が索引がずっと小さく、ツールやビューアーもそろっています。
- **OS のファイルパスを要求する既存のツール。** CORFS のライブラリやプラグインが無ければ、そのツールのために展開してください。

## 部品

| 部品 | 内容 | 文書 |
|---|---|---|
| CLI（`corfs`） | 作成、一覧、読み出し、検証、展開、差分、結合、複数のアーカイブへの分割 | [`docs/cli.md`](docs/cli.md) |
| Rust（`corfs` クレート） | 作成と読み出し: mmap、位置指定読み出し、HTTP（feature `http`）、S3 の非公開オブジェクト（feature `s3`） | [`crates/corfs`](crates/corfs/README.md)（英語）、`cargo doc -p corfs --all-features --open` |
| C ABI | 共有ライブラリとヘッダー `corfs.h` | [`bindings/c`](bindings/c/README.md) |
| C++ | ヘッダーのみの C++17 ラッパー | [`bindings/cpp`](bindings/cpp/README.md) |
| .NET | `netstandard2.0`（.NET Framework 4.6.2 以降）と `net8.0` | [`bindings/dotnet`](bindings/dotnet/README.md) |
| Python | 純 Python の読み出し、必須の依存なし。fsspec（`corfs://`） | [`bindings/python`](bindings/python/README.md) |
| GDAL プラグイン | 仮想ファイルシステム `/vsicorfs/`（単一のアーカイブ） | [`bindings/gdal`](bindings/gdal/README.md) |
| ビューアー | デスクトップアプリ（Tauri）: 閲覧、プレビュー、作成、検証、展開 | [`apps/viewer`](apps/viewer/README.md) |

Rust のクレートは 0.3.0 から crates.io にあります: `corfs`（ライブラリ）、`corfs-core`（I/O を持たないフォーマットの処理）、`corfs-cli`（コマンド）。0.x の間は API が変わることがあります。
PyPI と NuGet には公開していません。ほかの部品は、[Releases](https://github.com/jumboly/corfs/releases) の配布物（Linux x86_64、macOS universal、Windows x86_64）を使うか、このリポジトリからビルドします。
配布物は署名していません。macOS と Windows でビューアーを起動する手順は [`apps/viewer`](apps/viewer/README.md#unsigned-builds) にあります。

Rust:

```rust
use corfs::{Archive, WriteOptions};

corfs::pack_dir("data".as_ref(), "dataset.corfs".as_ref(), WriteOptions::default())?;
let fs = Archive::open_mapped("dataset.corfs".as_ref())?;
let bytes = fs.get("map/osaka/roads.shp")?;          // Option<Cow<[u8]>>: no copy from the mapping
for e in fs.read_dir("map/osaka")? { println!("{}", e.name); }
```

S3 の非公開オブジェクトは、署名付き URL を使わずに読めます（feature `s3`。Rust のライブラリだけで、CLI には入っていません）。

```rust
let fs = Archive::open_url("s3://bucket/path/dataset.corfs")?;
```

必要な権限は `s3:GetObject` だけです（SSE-KMS で暗号化したオブジェクトでは、鍵の権限も）。認証情報は、AWS Lambda・ECS・EC2 と、AWS CLI でログインした PC では自動で見つけます。EKS には対応していません。
探す順番、`trace` ログの注意、AWS で確かめたことと確かめていないことは [`docs/operations.md`](docs/operations.md#s3-の非公開オブジェクトrust-の-feature-s3) にあります。

Python（`pip install "git+https://github.com/jumboly/corfs#subdirectory=bindings/python"`）:

```python
import corfs

with corfs.Archive.open_mapped("dataset.corfs") as a:   # or corfs.Archive.open_url("https://...")
    data = a.get("map/osaka/roads.shp")                 # bytes, or None
    for e in a.list("map/osaka"):
        print(e.name, e.size)
```

## 文書

- フォーマット: [`spec/format.md`](spec/format.md)
- 設計と決めたこと: [`docs/design.md`](docs/design.md)、運用上の前提: [`docs/operations.md`](docs/operations.md)
- 実測: [`docs/benchmark.md`](docs/benchmark.md)、[`docs/benchmark-compare.md`](docs/benchmark-compare.md)
- 計画と状態: [`docs/roadmap.md`](docs/roadmap.md)

## ライセンス

[MIT](LICENSE-MIT) と [Apache-2.0](LICENSE-APACHE) のどちらかを選べます。
