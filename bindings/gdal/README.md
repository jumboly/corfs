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

- 段階 1（ローカルのアーカイブ）、段階 2（別の GDAL 仮想ファイルシステムの上にあるアーカイブ）、段階 3（Linux / macOS / Windows 向けのビルドと配布物）。読み取り専用。
- 開発機では macOS aarch64 + GDAL 3.12.3（Homebrew）。CI（`.github/workflows/gdal-plugin.yml`）で Linux x86_64（GDAL 3.4.1 と 3.13.3）、
  macOS arm64 / x86_64（3.13.3）、Windows x86_64（3.13.3）の `cargo test` 全件と配布物の読み込みが通った
  （[run 48960632823](https://github.com/jumboly/corfs/actions/runs/48960632823)。下の対応表）。
- リモートは、ローカルの HTTP テストサーバー（Range・basic 認証・リダイレクト）、`/vsimem/`、S3 の **モック**（moto。HTTP と自己署名の HTTPS）で確かめた。
  実際の AWS S3 / Azure / GCS、プロキシは未検証。
- 対応する GDAL は 3.0 以上（使う C API とコールバック構造体の各フィールドが揃う版。コールバック構造体の履歴から決め、その表を単体テストにした）。
  3.0 未満では登録せず、エラーを出す。

### 対応表

| OS / 配布物 | GDAL | 状態 |
|---|---|---|
| macOS arm64（`gdal_corfs.dylib`、arm64 のみの配布物） | Homebrew 3.12.3 | **この開発機でテスト済み**（`cargo test` 全件、配布物を展開して `ogrinfo`） |
| macOS arm64 | Homebrew 3.13.3（`macos-15`） | **CI で通過**（`cargo test` 全件。S3 モックのテストは moto が無く SKIPPED） |
| macOS universal（arm64 + x86_64）の配布物 | Homebrew 3.13.3 | **CI で作成**（`lipo` で 2 アーキテクチャ、`minos 11.0`、展開したものを `GDAL_DRIVER_PATH` から `gdalinfo` が登録） |
| macOS x86_64 | conda-forge 3.13.3（`macos-15-intel`） | **CI で通過**（`cargo test` 全件。S3 モックは SKIPPED）。テストしたのは x86_64 のビルドで、universal の x86_64 側そのものではない |
| Linux x86_64（`gdal_corfs.so`、glibc 2.35 以上） | Ubuntu 22.04 の apt 3.4.1 | **CI で通過**（`cargo test` 全件、S3 モック込み。`gdal` コマンドが無いので `gdal vsi …` の確認は省略）。配布物を作成（必要な glibc は 2.34 まで） |
| Linux x86_64 | conda-forge 3.13.3 | **CI で通過**（`cargo test` 全件、S3 モック込み） |
| Linux aarch64 | — | 配布物なし（`cargo check` が通ることだけ確認） |
| Windows x86_64（`gdal_corfs.dll`） | conda-forge 3.13.3（`windows-2022`） | **CI で通過**（下記） |
| Windows x86_64 | OSGeo4W / QGIS の GDAL | 未検証（CI でも試していない） |
| QGIS（各 OS） | 同梱の GDAL | 未検証 |
| Python osgeo / rasterio / fiona / pyogrio | 各自の GDAL | pyogrio 0.13.0（macOS arm64）は、地物 3 件のサンプルで地物・属性・座標参照系が元データと一致した（[#4](https://github.com/jumboly/corfs/issues/4)）。ほかは未検証（libgdal を `RTLD_LOCAL` で読んだ状態はテスト済み: `tests/local_load.rs`） |

**Windows で確かめたこと**（同じ run。読み込み済みモジュールから GDAL を探す方式が実際に動いた最初の回）: conda-forge の GDAL 3.13.3 で、
単体テスト 20 件、`tests/api.rs` 8 件（テストが `gdalinfo.exe` の隣の DLL を `LoadLibraryW` し、プラグインはその中から GDAL を見つける。
`/vsimem/` と `/vsicurl/` 上のアーカイブ、複数スレッド、途中で切れる転送）、`tests/cli.rs` 7 件（`gdalinfo` / `ogrinfo` / `gdal_translate` /
`gdal vsi` が `GDAL_DRIVER_PATH` からプラグインを読む。Shapefile・ラスター・壊れた入力・書き込みの拒否・大きなディレクトリ・大文字小文字）、
`tests/remote.rs` 6 件（ローカルの HTTP サーバー越し。リクエスト数、パスの形、basic 認証とリダイレクト、サーバーの異常）。
加えて `package.sh` の `.zip` を展開し、そのディレクトリを `GDAL_DRIVER_PATH` にした `gdalinfo` が `GDALRegister_corfs` で登録した。
**Windows で未確認**: `tests/local_load.rs`（Unix のみ）、S3 モック（moto を入れていない）、OSGeo4W / QGIS の GDAL（DLL 名が `gdal313.dll` のように版付き）、
Python の wheel の GDAL（`gdal-<ハッシュ>.dll`）、QGIS からの利用。プラグインは DLL 名に依存しないが、その組み合わせは動かしていない。

## GDAL の見つけ方

プラグインは GDAL 本体をリンクしない。読み込まれたプロセス（gdalinfo、QGIS、Python …）に既にある GDAL の関数を、
登録時に実行時に探して使う（`src/ffi.rs`）。どの OS でも 1 つのバイナリが、どの配布元の GDAL 3.0 以上とも組み合わせられるようにするため。

- **Windows**: DLL は未解決のシンボルを持てない。インポートライブラリにリンクすると DLL 名に縛られるが、GDAL の DLL 名は配布元で違う
  （OSGeo4W と QGIS のインストーラーは `bin\gdal313.dll` のように版付き、conda-forge・vcpkg・GISInternals は `gdal.dll`、
  rasterio などの wheel は `gdal-<ハッシュ>.dll`）。そこで読み込み済みのモジュールを列挙し（`K32EnumProcessModules`）、
  `GDALVersionInfo` を公開している最初のものから `GetProcAddress` で関数を得る。GDAL 自身のドライバープラグインは配布元ごとにビルドされ
  その DLL にリンクしているが、配布元の外で作る本プラグインではそれができない。
- **Linux / macOS**: まずプロセスの大域スコープ（`dlsym(RTLD_DEFAULT)`）、無ければ読み込み済みの全イメージ（`dl_iterate_phdr` /
  `_dyld_get_image_name` を `RTLD_NOLOAD` で開き直す）から探す。段階 2 まではリンク時の未解決シンボル（macOS の `-undefined dynamic_lookup`）で
  済ませていたが、libgdal が `RTLD_LOCAL` で読まれていると（Python の `ctypes`、Python 拡張モジュールの依存として読まれた libgdal）
  シンボルが見えず、**macOS + GDAL 3.12.3 でプロセスが SIGSEGV で落ちた**（実測）。今の方式では読める（`tests/local_load.rs`）。
  GDAL は Unix でプラグインを `dlopen(RTLD_LAZY)` で開くので、Linux でも同じ状況では最初の呼び出しで落ちていたはず。
- GDAL の関数は C の呼び出し規約。`CPL_STDCALL` の付く関数（`GDALVersionInfo` など）は MSVC では `__stdcall` だが、
  x86_64 / arm64 では C と同じなので区別しない。32 ビット Windows はビルドを拒否する。
- **1 つのプロセスに別々の libgdal が複数あるとき**（例: Python で `osgeo` と rasterio の wheel を両方 import）は、最初に見つかったものを使う。
  それがプラグインを読み込んだ GDAL とは限らない。プラグインの登録はプロセスで 1 回なので、2 つ目の GDAL には `/vsicorfs/` が登録されない。
  呼び出し元の GDAL を移植性のある方法で特定する手段は無い。

## ビルドと導入

### 配布物から入れる

リリースの配布物（[Releases](https://github.com/jumboly/corfs/releases) の `corfs-gdal-<版>-<os>-<arch>.tar.gz` / `.zip`。Linux x86_64・macOS universal・Windows x86_64）を展開し、
中の `INSTALL.txt` に従う（下の「置き場所と `GDAL_DRIVER_PATH`」と同じ内容）。配布物はこの節の `package.sh` で CI が作ったもの。

### 配布物を作る

```shell
cd bindings/gdal
./package.sh                                          # このマシン向け → dist/corfs-gdal-<版>-<os>-<arch>.tar.gz
./package.sh aarch64-apple-darwin x86_64-apple-darwin # macOS universal（lipo で結合し ad-hoc 署名）
```

中身は `gdal_corfs.<so|dylib|dll>`（GDAL が探す名前に変えたもの）、`INSTALL.txt`、`THIRD-PARTY.txt`（静的に組み込まれた crate とライセンス。本文を含む）。
Windows では Git Bash から実行し、`.zip` を作る。リポジトリのライセンス文（`LICENSE-MIT`・`LICENSE-APACHE`）も入れる。

- macOS: 依存は `/usr/lib/libSystem.B.dylib` と `/usr/lib/libiconv.2.dylib`（Rust の標準ライブラリが使う）だけで、libgdal を参照しない（`otool -L`）。
  `MACOSX_DEPLOYMENT_TARGET=11.0` を明示（Apple silicon の最初の macOS）。最低 macOS 11。
  QGIS 4 の macOS 版は universal（arm64 + x86_64）、LTR は arm64 のみのビルドなので、両方を含む universal で配る。
- Linux: `ubuntu-22.04` でビルドするので **glibc 2.35 以上**が必要（CI で最新のシンボル版を表示する）。manylinux のような古い glibc 向けのビルドはしない。
  GDAL への依存は無い（`readelf -d` の NEEDED は C ライブラリ類のみのはず。CI で表示）。
- Windows: GDAL の DLL 名に依存しない。Rust の既定どおり `VCRUNTIME140.dll` と UCRT を使う（QGIS・conda には含まれる）。

### 置き場所と `GDAL_DRIVER_PATH`

GDAL は `GDAL_DRIVER_PATH` の各ディレクトリ（区切りは Unix が `:`、Windows が `;`。その下に `3.12` のような版のディレクトリがあればそちら）から、
名前が `gdal_` で始まり拡張子が `so` / `dylib` / `dll` のファイルを読み込み、`GDALRegister_<残りの名前>` を呼ぶ（3.12.3 で確認。GDAL の
`gdaldrivermanager.cpp` も同じ）。したがってファイル名は `gdal_corfs.<拡張子>` でなければならない。
読み込まれたかは `CPL_DEBUG=ON gdalinfo --version` の `Auto register …gdal_corfs… using GDALRegister_corfs` で確認できる。
未設定のときの既定は GDAL のビルド時のディレクトリ（`<prefix>/lib/gdalplugins`）。そこに置いてもよいが、パッケージ管理の領域なので `GDAL_DRIVER_PATH` を勧める。

- **コマンドラインツール**（Linux / macOS）: `export GDAL_DRIVER_PATH=~/gdal-plugins`。
- **conda**: 環境の有効化スクリプトが `GDAL_DRIVER_PATH` を `$CONDA_PREFIX/lib/gdalplugins`（Windows は `%CONDA_PREFIX%\Library\lib\gdalplugins`）に設定する。
  そこに置くか、有効化の後で自分のディレクトリを足す。
- **OSGeo4W（Windows）**: `etc\ini\gdal.bat` が `GDAL_DRIVER_PATH=%OSGEO4W_ROOT%\apps\gdal\lib\gdalplugins` を設定する。そこへ置くのが簡単（未検証）。
- **QGIS（未検証）**: QGIS は利用者が設定した `GDAL_DRIVER_PATH` を尊重する。「設定 → オプション → システム → 環境」で
  `GDAL_DRIVER_PATH` を追加し、QGIS を再起動する（GDAL のドライバー登録は初めて GDAL を使うときなので、この設定の後になる）。
  Windows の QGIS は OSGeo4W 製なので上の `apps\gdal\lib\gdalplugins` に置く方法もある。
  macOS の QGIS 4 は hardened runtime で署名され、`com.apple.security.cs.disable-library-validation` を持つので（qgis/qgis-notarize の entitlements）、
  ad-hoc 署名の本プラグインを読み込めるはず。ブラウザで落とした場合は隔離属性を外す（`xattr -d com.apple.quarantine gdal_corfs.dylib`）。
  ターミナルから起動した QGIS は、シェルの `GDAL_DRIVER_PATH` も引き継ぐ。
- **Python（未検証）**: `import` の前に `os.environ["GDAL_DRIVER_PATH"]` を設定するか、`gdal.SetConfigOption("GDAL_DRIVER_PATH", …)` の後に
  `gdal.AllRegister()` を呼ぶ。**rasterio / fiona / pyogrio の wheel は自前の libgdal（`libgdal-<ハッシュ>.so`、`gdal-<ハッシュ>.dll` などに改名）を同梱**しており、
  その GDAL もプラグインを探すが、同じプロセスに別の libgdal（osgeo など）もあると上の「複数あるとき」の制約に当たる。
- 未署名である: macOS は隔離属性、Windows はダウンロードした DLL の「ブロックの解除」（`Unblock-File`）が要ることがある（`INSTALL.txt`）。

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
- `pack --ignore-case` で作ったアーカイブは、どの表記でも開ける（一覧の名前は小文字。元の表記は保存されない）。
- `\` は区切りとして扱わない（アーカイブ内の名前に `\` を含められるため）。
- **Windows のパス**: `/` で区切って書く。`/vsicorfs/C:/data/a.corfs/dir/x.shp`、`{}` を使うなら `/vsicorfs/{C:/data/archive}/dir/x.shp`。
  `.corfs` で終わる要素までがアーカイブなので、アーカイブ部分だけなら `\` でも通る（`/vsicorfs/C:\data\a.corfs/dir/x.shp`、`/vsicorfs/{C:\data\archive}/dir/x.shp`）が、
  アーカイブ内のパスは必ず `/`。GDAL が付随ファイルの名前を作るときは `/vsi` のパスに `/` を使うので、`.shx` / `.dbf` も見つかる（GDAL の `CPLFormFilename` による。Windows では未確認）。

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
（`corfs::Archive::open_remote` に、それらで実装した `RangeSource` を渡す）。HTTP の処理・認証・プロキシ・再試行・設定オプション・GDAL の HTTP キャッシュは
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

**実際の S3 / Azure / GCS では試していない。** 確かめたのは、ローカルの HTTP テストサーバー（`tests/common/http.rs`）上の `/vsicurl/`、`/vsimem/`、
そしてローカルの **S3 モック**（moto 5.2.7 の `moto_server`、`tests/s3.rs`）上の `/vsis3/` である。

### S3 モック・認証・リダイレクト（実測、GDAL 3.12.3）

- **`/vsis3/`（モック）**: `AWS_S3_ENDPOINT=127.0.0.1:<port>`、`AWS_HTTPS=NO`、`AWS_VIRTUAL_HOSTING=FALSE`、ダミーの鍵、空の `AWS_CONFIG_FILE` /
  `AWS_SHARED_CREDENTIALS_FILE`。`ogrinfo -al`（Shapefile）と `gdalinfo -checksum`（COG）の出力は平置きのオブジェクトと一致した。
  これで GDAL の S3 の経路（署名付き要求、S3 の一覧 API、エラー応答）の上でプラグインが動くことは確かめたが、**モックであって AWS ではない**。
  moto は署名を検証しない（誤った鍵でも通る）一方、署名の無い要求は `403` で拒む。したがって「署名して送っている」ことは分かるが「署名が正しい」ことは分からない。
  - 要求数（コールドなプロセス 1 回ずつ。moto のアクセスログから）: `ogrinfo -al` 平置き 6 / CORFS 5、`gdalinfo -checksum`（1000×700 の COG）平置き 7 / CORFS 9。
    S3 では GDAL が一覧 API（`GET /bucket/?delimiter=/&prefix=…`）で付随ファイルの有無を 1 回で知るので、素の HTTP サーバーのときのような
    「付随ファイルを 1 つずつ HEAD」は起きず、CORFS の要求数の利点はほぼ無い（先頭と索引の読み取りの分、COG では多い）。
  - 署名なし（`AWS_NO_SIGN_REQUEST=YES`）→ `cannot stat archive /vsis3/…: HTTP response code: 403`（「無い」ではなく状態コードを伝える）。存在しないキー → `No such file or directory`。
- **HTTPS・自己署名の証明書**（moto の `-s`）: 既定では `CURL error: SSL certificate problem: self signed certificate` で失敗し、
  `GDAL_HTTP_UNSAFESSL=YES` で読める（`gdalinfo -checksum` が平置きと一致）。
- **HTTP basic 認証**（テストサーバーが `401` を返す）: 認証情報なし・誤りは `HTTP response code: 401` で失敗。`GDAL_HTTP_USERPWD=user:pass` で読め、
  出力は認証なしのときと一致。curl は最初から認証ヘッダーを付けて送るので要求数は増えない（`ogrinfo -al` で 18）。
- **リダイレクト**（`/moved/a.corfs` → `302` → `/a.corfs`）: 読め、出力は一致。ただし GDAL の `/vsicurl/` は通常の HTTP のリダイレクト先を覚えないので、
  **すべての要求が 302 を経由し、要求数が倍**になった（`ogrinfo -al` で 18 → 36、うち 302 が 18）。リダイレクトを挟む配信では、最終 URL を直接指定する方がよい。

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
  （GDAL のドライバーはファイルを範囲ごとに読むため。`corfs` の `File::read_at` と同じ）。同じ大きさで中身だけ違うオブジェクトに置き換わると、
  新しいオブジェクトのバイトを古い索引の位置から読んでしまい、検出できない。運用は「アーカイブを上書きせず、新しい名前（URL）で置く」こと。

### 失敗のしかた（テストで確認したもの）

| 状況 | 結果（GDAL のエラーメッセージ） |
|---|---|
| アーカイブが 404 / 接続拒否 | `No such file or directory` / `cannot stat archive …: CURL error: Failed to connect to …`（続きは libcurl の版で違う） |
| 500 | `cannot stat archive …: HTTP response code: 500` |
| Range を無視して 200 で全体を返すサーバー | GDAL の `/vsicurl/` が `Range downloading not supported by this server!` で拒否 |
| 応答が途中で切れる（開くとき / 読み出し中） | `cannot read archive …: read 57344 of 65536 bytes …` / 読み出しが短く終わり `VSIFErrorL` が真、`remote read failed: …` |
| ヘッダーより短い・CORFS でない | `… is not a readable CORFS archive: …` |
| 使用中に別のアーカイブに置き換わる | `index block …: CRC-32C mismatch`（上記） |

どれもクラッシュ・ハングせず、コマンドは非 0 で終わる。GDAL の再試行（`GDAL_HTTP_MAX_RETRY`、`GDAL_HTTP_RETRY_DELAY`）はそのまま効く。
GDAL 3.9 未満では、失敗した stat の結果を GDAL が理由なしでキャッシュするため、500 などの理由が出るのは同じプロセスでそのアーカイブを最初に参照したときだけで、
2 回目以降は「存在しない」扱いになる（GDAL 3.4.1 の CI で、`ogrinfo` の 2 回目の参照に理由が出ないことを確認。3.13 では毎回出る）。GDAL 3.4 の `ogrinfo` は、存在しないパスに対して理由を表示せず
`Unable to open datasource … with the following drivers.` だけを出す（通常のファイルでも同じ）。

### 関係する GDAL の設定

`GDAL_HTTP_MAX_RETRY` / `GDAL_HTTP_RETRY_DELAY`（再試行）、`CPL_VSIL_CURL_CHUNK_SIZE`（最小の読み出し単位、既定 16 KiB）、
`CPL_VSIL_CURL_CACHE_SIZE`（取得済み範囲のキャッシュ、既定 16 MB）、`CPL_VSIL_CURL_USE_HEAD`、`GDAL_HTTP_*`（ヘッダー・認証・プロキシ・タイムアウト）、
各クラウドの認証（`AWS_*`、`AZURE_*`、`GS_*` など）。`GDAL_DISABLE_READDIR_ON_OPEN` はアーカイブの外（平置き）でのディレクトリ取得の試みを止めるもので、
アーカイブの中の一覧はプラグインが索引から答える。

## 未実装

- 実際の S3 / Azure / GCS、プロキシ経由での確認。
- OSGeo4W / QGIS の GDAL、Python の wheel の GDAL との組み合わせ（Linux・Windows・macOS x86_64 は CI で実行済み。上の対応表）。
  GDAL 3.0〜3.3 と 3.5〜3.12 のうち 3.12.3 以外は動かしていない（CI は 3.4.1 と 3.13.3）。
- QGIS、Python（osgeo / rasterio / fiona / pyogrio）からの利用（pyogrio の 1 例だけ確認済み。上の対応表）。
- 署名・公証（macOS）と署名（Windows）。保留（隔離属性・ブロックを外す手順で回避。`INSTALL.txt`）。

## テスト

```shell
cd bindings/gdal
cargo test
```

パス解析・レジストリ・コールバック構造体の版ごとのフィールド（GDAL 3.0 / 3.2 / 3.7 / 3.10 / 3.12 のヘッダーの履歴との照合）の単体テストは GDAL 無しで動く。
`tests/cli.rs`（GDAL のコマンドを実行）、`tests/api.rs`（libgdal を読み込んで C API を直接呼ぶ）、`tests/local_load.rs`（libgdal を `RTLD_LOCAL` で読む。Unix のみ）は
GDAL が必要で、`gdalinfo` が見つからなければ `SKIPPED …` と表示して何もしない。**`CORFS_GDAL_REQUIRE=1` なら飛ばさずに失敗する**（CI で設定）。
libgdal の場所は `CORFS_GDAL_LIB` で指定できる（無ければ `gdal-config --prefix` の `lib/`、それも無ければ動的ローダーの探索。Windows は `gdalinfo.exe` の隣の `gdal*.dll`）。
`tests/remote.rs` と `tests/api.rs` の HTTP を使うテストは、`tests/common/http.rs` のテスト用 HTTP サーバー（127.0.0.1 のみ。外部ネットワークは使わない）を立てる。
GDAL が curl 無しでビルドされていれば `SKIPPED …` と表示して飛ばす（`gdalinfo --build` の `CURL_ENABLED` で判断。これを出さない GDAL 3.7 未満では、
`/vsicurl/` がテスト用サーバーにリクエストを送るかを試す）。GDAL 3.4 の `ogrinfo` のように存在しないパスの理由を表示しないツールでは、
「存在しない」ことの確認を、存在しない通常のファイルに対する同じツールの出力との一致で行い、`NOTE …` と表示する。
`tests/s3.rs` は `moto_server`（`pip install "moto[server]"`）を `CORFS_MOTO_SERVER` か PATH から探し、無ければ `SKIPPED …`（`CORFS_GDAL_REQUIRE` に関係なく。
`CORFS_MOTO_SERVER` を指定したときは必須）。アップロードに `curl` コマンドを使う。
GDAL 3.11 より前（`gdal` コマンドが無い）では、`gdal vsi list` / `gdal vsi copy` を使う確認だけを `NOTE …` と表示して省く。
`cargo test --test remote -- --nocapture` で上のリクエスト数の表を表示し、`CORFS_TEST_LOG=1` を付けると各リクエストも表示する（`tests/s3.rs` も同じ）。
このクレートはルートの workspace に含めていない（GDAL の無い環境の `cargo test --workspace` を壊さないため）。

### CI（`.github/workflows/gdal-plugin.yml`）

`bindings/gdal/**`・`crates/**`・ワークフロー自身の変更と手動実行で動く。lint（fmt・clippy。GDAL 不要）、Linux（Ubuntu 22.04 の apt の GDAL 3.4 と、
conda-forge の最新。前者で配布物を作り、moto を入れて S3 のテストも必須にする）、macOS（arm64 + Homebrew で universal の配布物、Intel + conda-forge）、
Windows（conda-forge）。各ジョブで `cargo test --no-fail-fast` を、apt の Linux・Homebrew の macOS・Windows で `package.sh` を実行し、
配布物をワークフローの成果物として上げる。リリースのワークフロー（`.github/workflows/release.yml`、手順は `docs/release.md`）がこのワークフローを呼び出し、同じ配布物を添付する。全ジョブが通った最初の実行は
[run 48960632823](https://github.com/jumboly/corfs/actions/runs/48960632823)。

ここでは Windows 向けに `CARGO_FEATURE_PURE=1 cargo clippy --target x86_64-pc-windows-msvc --all-targets` まで通している
（`CARGO_FEATURE_PURE=1` は blake3 のアセンブリ（`ml64.exe` が要る）を避けるための、確認専用の回避策。CI の Windows では不要）。
