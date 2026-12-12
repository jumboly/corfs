# corfs-gdal — GDAL 仮想ファイルシステム `/vsicorfs/`

GDAL を使うソフトウェア（`gdalinfo` / `ogrinfo` / `ogr2ogr` / `gdal_translate` など）から、
CORFS アーカイブの中のファイルを取り出さずに開くための GDAL プラグイン。計画は [`docs/gdal-vsi-plan.md`](../../docs/gdal-vsi-plan.md)。

```shell
ogrinfo  /vsicorfs/dataset.corfs/map/osaka/roads.shp
ogrinfo  /vsicorfs/dataset.corfs/map/osaka            # ディレクトリとしても開ける
gdalinfo /vsicorfs//data/dataset.corfs/dem/tile_001.tif
gdalinfo /vsicorfs/{/data/archive-without-ext}/dem/tile_001.tif
# HTTP / クラウド上のアーカイブ（GDAL の /vsicurl/・/vsis3/ などを経由。下の「リモートのアーカイブ」）
ogrinfo  /vsicorfs/{/vsicurl/https://example.com/data/dataset.corfs}/map/osaka/roads.shp
gdalinfo /vsicorfs//vsis3/bucket/dataset.corfs/dem/tile_001.tif
```

## 状態

- 段階 1（ローカルのアーカイブ）と段階 2（別の GDAL 仮想ファイルシステムの上にあるアーカイブ）。読み取り専用。
- 検証した環境は **macOS aarch64 + GDAL 3.12.3（Homebrew）のみ**。リモートは **ローカルの HTTP テストサーバーと `/vsimem/` でのみ** 確かめた
  （実際の S3 / Azure / GCS、プロキシ、認証付きの HTTP は未検証）。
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
  `{}` の中身はそのまま使う（入れ子の `{}` も可）。
- `<アーカイブ>` は別の GDAL 仮想ファイルシステムのパスでもよい（`/vsi` で始まるもの。次節）。区切り方は同じ:
  `/vsicorfs//vsicurl/https://host/p/a.corfs/dir/x.shp` はそのまま通る。
  **`{}` が必要な場合**: URL にクエリ文字列がある（`a.corfs?sig=…` は `.corfs` で終わる名前にならない）、
  ホスト名やディレクトリ名が `.corfs` で終わる（`https://data.corfs/…`）、拡張子が無い。
  例: `/vsicorfs/{/vsicurl/https://host/a.corfs?X-Amz-Signature=…}/dir/x.shp`。
- `/vsicorfs/a.corfs` と `/vsicorfs/a.corfs/` はアーカイブのルートディレクトリ。
- 逆向きの入れ子も GDAL の側でそのまま使える: アーカイブ内の ZIP を `/vsizip//vsicorfs/a.corfs/x.zip/inner.shp` で開ける
  （HTTP 上のアーカイブでも確認した）。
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
  開いたアーカイブはプロセス内で最大 16 個まで共有し（ローカル・リモート合わせて）、次に使うときに長さか更新日時が変わっていれば開き直す
  （リモートでの意味は次節の「オブジェクトの置き換え」）。

## リモートのアーカイブ（`/vsicurl/`・`/vsis3/`・`/vsiaz/`・`/vsigs/`・`/vsimem/` …）

`<アーカイブ>` が `/vsi` で始まると、アーカイブを **GDAL 自身の VSI 関数**（`VSIStatExL` / `VSIFOpenL` / `VSIFReadL`）で範囲読み出しする
（`corfs::remote::RemoteArchive` に、それらで実装した `RangeSource` を渡す）。HTTP の処理・認証・プロキシ・再試行・設定オプション・GDAL の HTTP キャッシュは
すべて GDAL のもので、プラグインは HTTP のコードを持たない（`corfs` の `http` 機能も使わない）。ローカルの通常パスは段階 1 と同じく mmap で読む。

```shell
# HTTP(S)。Range 要求に応じるサーバーが必要（無視して 200 で全体を返すサーバーは GDAL がエラーにする）
ogrinfo  /vsicorfs/{/vsicurl/https://example.com/data/dataset.corfs}/map/osaka/roads.shp
ogrinfo  /vsicorfs//vsicurl/https://example.com/data/dataset.corfs/map/osaka    # ディレクトリとして（一覧は索引から）

# S3（認証は GDAL の通常の設定: AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY / AWS_REGION、
# ~/.aws の設定、AWS_NO_SIGN_REQUEST=YES など）。Azure は /vsiaz/（AZURE_STORAGE_CONNECTION_STRING など）、
# GCS は /vsigs/（GS_* / GOOGLE_APPLICATION_CREDENTIALS など）。いずれも GDAL の文書どおり。
AWS_REGION=ap-northeast-1 gdalinfo /vsicorfs//vsis3/bucket/dataset.corfs/dem/tile_001.tif
```

**実際の S3 / Azure / GCS では試していない。** 確かめたのはローカルの HTTP テストサーバー（`tests/common/http.rs`）上の `/vsicurl/` と、`/vsimem/` だけ。
`/vsis3/` などは GDAL が `VSIFOpenL` / `VSIFReadL` の下で処理するので同じ経路を通るはずだが、未確認である。

### 読み方と、その理由（実測）

- アーカイブを開くとき: GDAL の stat（`/vsicurl/` では HEAD 1 回）で大きさを得て、先頭 64 KiB（ヘッダーとルート）を 1 回読む。以後は索引ブロックを必要な分だけ
  （CRC を照合し、`corfs` の LRU にキャッシュ）、ファイルの中身を必要な範囲だけ読む。開いたアーカイブはレジストリで共有し、同じアーカイブを
  複数のスレッドが同時に初めて使っても開くのは 1 回（レジストリ全体のロックは開く間保持しない。他のアーカイブは待たされない）。
- `VSILFILE*` は同時に複数スレッドから使えないので、アーカイブごとに **ハンドルの小さなプール**（空きは最大 4 個）を持つ。
  読み出しは、直前の読み出しがその位置の手前 16 KiB 以内で終わったハンドルを使い（無ければ新しく開く。満杯なら最も古いものを使う）、I/O の間ロックを持たない。
  理由: GDAL の `/vsicurl/` は **ハンドルごとに** 連続した読み出しを検出して先読み量を倍々に増やす。1 本のハンドルを共有すると、
  OGR が `.shp` と `.dbf` を交互に読むせいで先読みが育たず、`ogrinfo -al`（下表 a）が 67 リクエストになった（平置き 23）。プールにして 18。
  2 本目以降のハンドルを開いてもリクエストは増えない（GDAL は大きさと取得済みの範囲をプロセス単位でキャッシュする。同じ URL を 5 回開いても HEAD 1 回: `tests/api.rs`）。
- GDAL の `read_multi_range` コールバックを実装した。近い範囲（隙間 64 KiB 以下、`corfs` の `get_many` と同じ `plan_ranges`）をまとめて 1 回ずつ読む。
  これがあると GTiff ドライバーは COG の複数タイルを 1 回の呼び出しで要求する。無しでは 1 タイルずつの読み出しが GDAL の 16 KiB 単位と先読みに丸められ、
  300×200 の切り出し（下表 b）が 7 リクエスト・511 KB、`gdalinfo -checksum` が 6.23 MB（COG は 4.79 MB。先読みがファイル末尾を越えて次のファイルまで読んだ）。
  実装後は 5 リクエスト・347 KB と 4.80 MB。このコールバックはプレフィックス単位なのでローカルのアーカイブにも効く（mmap からの複写。結果は同じ）。
- プラグイン側にデータのキャッシュや先読みは持たない。GDAL の `/vsicurl/` が取得済みの範囲を（既定 16 MB まで）キャッシュしており、上の 2 点で足りた。
  GDAL 側のハンドルごとのバッファ（コールバック構造体の `nBufferSize` / `nCacheSize`）も 0 のまま。

### リクエスト数と転送量（実測）

ローカルの HTTP テストサーバーに、同じファイルを平置き（`/vsicurl/http://127.0.0.1:…/plain/dir/roads.shp`）と、
まとめたアーカイブ（`/vsicorfs/{/vsicurl/http://127.0.0.1:…/a.corfs}/dir/roads.shp`）で置き、コマンドごとに新しいプロセス（キャッシュ無し）で数えた。
出力（`-srcwin` などは出力ファイル）は全シナリオで平置きと一致した。数は 2 回の実行で同じだった（`cargo test --test remote -- --nocapture` で表が出る）。

設定: `GDAL_HTTP_MAX_RETRY=0`（失敗を 1 リクエストとして数えるため）と、127.0.0.1 をプロキシの対象外にすることだけ。ほかは既定値
（`CPL_VSIL_CURL_CHUNK_SIZE` 16 KiB、`CPL_VSIL_CURL_CACHE_SIZE`、`GDAL_DISABLE_READDIR_ON_OPEN=NO`、`GDAL_HTTP_MULTIRANGE`、`GDAL_NUM_THREADS` なし）。
データ: Shapefile 1 式（3,000 本の折れ線。`.shp` 648 KB、`.dbf` 582 KB、`.shx` 24 KB、`.prj`、`.cpg`）、2000×2000 の COG（DEFLATE、256 タイル、概観付き、4.79 MB）、
300 本の Shapefile 10 式、c ではこれらと同じものを 5,000 個の小さなファイルと同じディレクトリに置いた。アーカイブは 6〜7 MB。GDAL 3.12.3。

| シナリオ | 平置き: リクエスト | バイト | CORFS: リクエスト | バイト |
|---|---:|---:|---:|---:|
| a. `ogrinfo -al -so roads.shp` | 11 | 49,302 | 7 | 150,497 |
| a. `ogrinfo -al roads.shp` | 23 | 1,254,512 | 18 | 1,346,529 |
| b. `gdalinfo cog.tif` | 43 | 16,384 | 3 | 68,577 |
| b. `gdalinfo -checksum cog.tif` | 52 | 4,794,822 | 17 | 4,803,553 |
| b. `gdal_translate -srcwin 700 900 300 200 cog.tif` | 43 | 260,927 | 5 | 347,105 |
| b. `gdal_translate -outsize 10% 10% cog.tif`（概観） | 42 | 49,152 | 3 | 68,577 |
| c. `ogrinfo -al roads.shp`（5,000 ファイルのディレクトリ） | 23 | 1,254,512 | 18 | 1,361,761 |
| c. `gdalinfo cog.tif`（同） | 43 | 16,384 | 4 | 165,729 |
| c. `gdalinfo -checksum cog.tif`（同） | 52 | 4,794,822 | 18 | 4,900,705 |
| c. `gdal_translate -srcwin … cog.tif`（同） | 43 | 260,927 | 6 | 444,257 |
| d. 10 個の Shapefile を 1 プロセスで（OGR VRT に並べて `ogrinfo -al`） | 141 | 1,259,120 | 63 | 1,330,145 |
| d. そのディレクトリを `ogrinfo -al -so` | 2（失敗） | 0 | 25 | 445,409 |

読み方:

- **リクエスト数はすべてのシナリオで CORFS の方が少ない。** 平置きの大半は、GDAL が付随ファイル（`.aux.xml`、`.ovr`、`.msk`、`_rpc.txt` …）を
  1 つずつ HEAD で探す分（ラスター 1 回で約 40）。素の HTTP サーバーではディレクトリを列挙できず（`GET dir/` は 404）、名前で探すしかないため。
  CORFS では一覧も有無も索引から答えるので、それらは要求にならない。d の 10 データセットでは索引ブロックのキャッシュが効き、141 → 63。
- **ディレクトリの列挙は CORFS でだけできる**（d の 2 行目。平置きは GDAL がレイヤーを見つけられず失敗する）。
- **転送量は CORFS の方が多い。** 理由と大きさ:
  - 開くたびに先頭 64 KiB（ヘッダーとルート）と索引ブロックを読む。1 ファイルの小さな読み出しでは支配的になる（a の `-so` 150 KB 対 49 KB、b の `gdalinfo` 69 KB 対 16 KB）。
  - 列挙する大きなディレクトリでは、その一覧の索引ブロックを読む（c の `gdalinfo` 166 KB 対 16 KB。GDAL は 1,001 件まで列挙して打ち切る）。
  - `-srcwin` では、近いタイル範囲をまとめて読む分と GDAL の 16 KiB 単位への丸めで、必要な量より多い（347 KB 対 261 KB。5,000 ファイルでは索引分が加わり 444 KB）。
  - 連続読み出しの先読みは、内側のファイルの末尾を知らずにアーカイブ上で次のファイルまで進みうる（GDAL の先読み 1 回分。上の `read_multi_range` の後は表の範囲では目立たない）。
  いずれも小さな定数分か、読み出し量に比例しない分で、リクエスト数の削減と引き換えになっている。これより小さくする手段（先頭の読み取り量を減らす等）は
  `corfs` の側の判断（`OPEN_PREFIX`）であり、ここでは変えていない。
- 同じアーカイブを複数スレッドが同時に初めて使うと、GDAL の stat が並行して HEAD を出しうる（GDAL は並行する初回の stat をまとめない。8 スレッドで最大 8 回）。開くのは 1 回。

### オブジェクトの置き換え

- レジストリはリモートのアーカイブを、GDAL の stat が返す **大きさと更新日時**（HTTP では `Content-Length` と `Last-Modified`）で同一とみなす。
  この stat は GDAL のプロセス内キャッシュから答えられるので、使うたびに確かめてもリクエストは増えない。その代わり、GDAL がキャッシュしている間は置き換えに気づかない。
- 置き換えを反映させるには GDAL のキャッシュを消す（C API の `VSICurlClearCache()` / `VSICurlPartialClearCache(prefix)`、Python では
  `gdal.VSICurlClearCache()`）。次の stat で大きさか更新日時が変わっていれば、プラグインは自動でアーカイブを開き直す（`tests/api.rs` で確認）。
  プラグイン独自のキャッシュ消去関数は用意していない（GDAL 側を消せば足りるため）。
- 置き換えに気づかないまま使った場合: 後から読む **索引ブロックは CRC で照合されるので、古いルートと食い違えばエラーになる**
  （`index block 1: CRC-32C mismatch`。誤った答えにはならない）。一方、**ファイルの中身の部分読み出しは CRC を照合できない**
  （GDAL のドライバーはファイルを範囲ごとに読むため。`corfs` の `RemoteFile::read_at` と同じ）。同じ大きさで中身だけ違うオブジェクトに置き換わると、
  新しいオブジェクトのバイトを古い索引の位置から読んでしまい、検出できない。運用は「アーカイブを上書きせず、新しい名前（URL）で置く」こと。

### 失敗のしかた（テストで確認したもの）

| 状況 | 結果（GDAL のエラーメッセージ） |
|---|---|
| アーカイブが 404 / 接続拒否 | `No such file or directory` / `cannot stat archive …: CURL error: … Couldn't connect to server` |
| 500 | `cannot stat archive …: HTTP response code: 500` |
| Range を無視して 200 で全体を返すサーバー | GDAL の `/vsicurl/` が `Range downloading not supported by this server!` で拒否 |
| 応答が途中で切れる（開くとき / 読み出し中） | `cannot read archive …: read 57344 of 65536 bytes …` / 読み出しが短く終わり `VSIFErrorL` が真、`remote read failed: …` |
| ヘッダーより短い・CORFS でない | `… is not a readable CORFS archive: …` |
| 使用中に別のアーカイブに置き換わる | `index block …: CRC-32C mismatch`（上記） |

どれもクラッシュ・ハングせず、コマンドは非 0 で終わる。GDAL の再試行（`GDAL_HTTP_MAX_RETRY`、`GDAL_HTTP_RETRY_DELAY`）はそのまま効く。

### 関係する GDAL の設定

`GDAL_HTTP_MAX_RETRY` / `GDAL_HTTP_RETRY_DELAY`（再試行）、`CPL_VSIL_CURL_CHUNK_SIZE`（最小の読み出し単位、既定 16 KiB）、
`CPL_VSIL_CURL_CACHE_SIZE`（取得済み範囲のキャッシュ、既定 16 MB）、`CPL_VSIL_CURL_USE_HEAD`、`GDAL_HTTP_*`（ヘッダー・認証・プロキシ・タイムアウト）、
各クラウドの認証（`AWS_*`、`AZURE_*`、`GS_*` など）。`GDAL_DISABLE_READDIR_ON_OPEN` はアーカイブの外（平置き）でのディレクトリ取得の試みを止めるもので、
アーカイブの中の一覧はプラグインが索引から答える。

## 未実装

- 実際の S3 / Azure / GCS、認証付き HTTP、プロキシ経由での確認。
- Windows（`gdal.dll` のインポートライブラリが要る）。Linux はビルド手順だけ用意し、未検証。
- QGIS、Python（osgeo / rasterio / fiona）からの利用は未検証。
- 配布物（段階 3）。

## テスト

```shell
cd bindings/gdal
cargo test
```

パス解析とレジストリの単体テストは GDAL 無しで動く。`tests/cli.rs`（GDAL のコマンドを実行）と `tests/api.rs`（libgdal を `dlopen` して C API を直接呼ぶ）は
GDAL（`gdalinfo`、`gdal-config` など）が必要で、`gdalinfo` が見つからなければ `SKIPPED …` と表示して何もしない。
`tests/remote.rs` と `tests/api.rs` の HTTP を使うテストは、`tests/common/http.rs` のテスト用 HTTP サーバー（127.0.0.1 のみ。外部ネットワークは使わない）を立てる。
GDAL が curl 無しでビルドされていれば（`gdalinfo --build` に `CURL_ENABLED=YES` が無ければ）`SKIPPED …` と表示して飛ばす。
`cargo test --test remote -- --nocapture` で上のリクエスト数の表を表示し、`CORFS_TEST_LOG=1` を付けると各リクエストも表示する。
このクレートはルートの workspace に含めていない（GDAL の無い環境の `cargo test --workspace` を壊さないため）。
