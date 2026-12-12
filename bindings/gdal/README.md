# corfs-gdal — GDAL 仮想ファイルシステム `/vsicorfs/`

GDAL を使うソフトウェア（`gdalinfo` / `ogrinfo` / `ogr2ogr` / `gdal_translate` など）から、
CORFS アーカイブの中のファイルを取り出さずに開くための GDAL プラグイン。計画は [`docs/gdal-vsi-plan.md`](../../docs/gdal-vsi-plan.md)。

```shell
ogrinfo  /vsicorfs/dataset.corfs/map/osaka/roads.shp
ogrinfo  /vsicorfs/dataset.corfs/map/osaka            # ディレクトリとしても開ける
gdalinfo /vsicorfs//data/dataset.corfs/dem/tile_001.tif
gdalinfo /vsicorfs/{/data/archive-without-ext}/dem/tile_001.tif
```

## 状態

- 段階 1（ローカルのアーカイブ）。読み取り専用。
- 検証した環境は **macOS aarch64 + GDAL 3.12.3（Homebrew）のみ**。
- 対応する GDAL は 3.0 以上（使う C API とコールバック構造体の各フィールドが揃う版。コールバック構造体の履歴から決めた）。
  3.12.3 以外では動かしていない。3.0 未満では登録せず、エラーを出す。

## ビルドと導入

GDAL 本体はリンクしない。読み込んだ側のプロセス（gdalinfo、QGIS など）にある libgdal のシンボルを実行時に使う。

```shell
cd bindings/gdal
cargo build --release
mkdir -p ~/gdal-plugins
cp target/release/libcorfs_gdal.dylib ~/gdal-plugins/gdal_corfs.dylib   # Linux: libcorfs_gdal.so → gdal_corfs.so
export GDAL_DRIVER_PATH=~/gdal-plugins
```

GDAL は `GDAL_DRIVER_PATH` の各ディレクトリ（その下に `3.12` のような版のディレクトリがあればそちら）から、
名前が `gdal_` で始まり拡張子が `so` / `dylib` / `dll` のファイルを読み込み、`GDALRegister_<残りの名前>` を呼ぶ（3.12.3 で確認）。
したがってファイル名は `gdal_corfs.<拡張子>` でなければならない（`libcorfs_gdal.dylib` のままでは読まれない）。
読み込まれたかは `CPL_DEBUG=ON gdalinfo --version` の `Auto register …gdal_corfs… using GDALRegister_corfs` で確認できる。

自前のアプリケーションに組み込む場合は、ライブラリを読み込んで `corfs_gdal_register()`（成功で 0）を呼ぶ。何度呼んでもよい。

## パス

`/vsicorfs/<アーカイブ>/<アーカイブ内パス>`。

- `<アーカイブ>` は、名前が `.corfs`（大文字・小文字を問わない）で終わる最初のパス要素まで。相対パスも絶対パスも可（絶対パスは `/vsicorfs//data/a.corfs/…`）。
- 拡張子が無い場合や、手前に `.corfs` で終わるディレクトリがある場合は `{}` で囲む: `/vsicorfs/{/data/archive}/a/b.shp`。
- `/vsicorfs/a.corfs` と `/vsicorfs/a.corfs/` はアーカイブのルートディレクトリ。
- `pack --ignore-case` で作ったアーカイブは、どの表記でも開ける（一覧は格納時の表記）。
- `\` は区切りとして扱わない。

## 制約

- 読み取り専用。書き込み・更新モードで開こうとすると失敗する（`gdal_translate … /vsicorfs/…`、`ogrinfo -update` など）。
  `.aux.xml` などのサイドカーを書こうとする処理も失敗するので、必要なら `GDAL_PAM_ENABLED=NO` などで回避する。
- ファイルの日時は無い（0）。日時で更新を判定するキャッシュ機構は効かない。
- GDAL はラスターを開くとき親ディレクトリを列挙して付随ファイルを探す。直下が `GDAL_READDIR_LIMIT_ON_OPEN`（既定 1000）件を超えると
  GDAL は一覧を使わず、候補の名前（`.ovr`、`.aux.xml`、`.tfw` …）を 1 つずつ `stat` / `open` する。結果は同じだが呼び出しは増える
  （外部 `.ovr` 付き GeoTIFF の `gdalinfo` 1 回で、`stat` 4 → 64 回、`open` 2 → 18 回を観測）。Shapefile ドライバーは列挙せず付随ファイルを名前で開くので影響を受けない。
- 開いているアーカイブを書き換えない（`corfs` の運用条件と同じ）。置き換えは別ファイルを作って rename する。
  開いたアーカイブはプロセス内で最大 16 個まで共有し、次に使うときに長さか更新日時が変わっていれば開き直す。

## 未実装

- `/vsicurl/`・`/vsis3/` などの上にあるアーカイブ（`/vsicorfs/{/vsicurl/https://…}/…`）。現状はエラー「not supported yet」になる（段階 2）。
- Windows（`gdal.dll` のインポートライブラリが要る）。Linux はビルド手順だけ用意し、未検証。
- QGIS、Python（osgeo / rasterio / fiona）からの利用は未検証。

## テスト

```shell
cd bindings/gdal
cargo test
```

パス解析とレジストリの単体テストは GDAL 無しで動く。`tests/cli.rs`（GDAL のコマンドを実行）と `tests/api.rs`（libgdal を `dlopen` して C API を直接呼ぶ）は
GDAL（`gdalinfo`、`gdal-config` など）が必要で、`gdalinfo` が見つからなければ `SKIPPED …` と表示して何もしない。
このクレートはルートの workspace に含めていない（GDAL の無い環境の `cargo test --workspace` を壊さないため）。
