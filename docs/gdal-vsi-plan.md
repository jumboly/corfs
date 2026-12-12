# GDAL 仮想ファイルシステム（VSI）対応の計画

状態: **段階 1〜3 実装済み**（ローカルのアーカイブと、`/vsicurl/`・`/vsis3/` など別の GDAL 仮想ファイルシステム上のアーカイブ、
Linux / macOS / Windows 向けの配布物と CI。`bindings/gdal/`。使い方・実測・制約・対応表は `bindings/gdal/README.md`）。
開発機の macOS aarch64 + GDAL 3.12.3 に加え、CI（`.github/workflows/gdal-plugin.yml`）で Linux x86_64（GDAL 3.4.1・3.13.3）、
macOS arm64・x86_64（3.13.3）、Windows x86_64（conda-forge 3.13.3）の全テストが通った（run 48960632823。リモートはローカルの HTTP テストサーバー、
`/vsimem/`、S3 モック（Linux のみ））。

## 1. 目的

GDAL を使うソフトウェア（`gdalinfo` / `ogr2ogr`、QGIS、Python の osgeo / rasterio / fiona など）から、
CORFS アーカイブの中のファイルを、取り出さずに通常のパスとして開けるようにする。

```shell
ogrinfo  /vsicorfs/dataset.corfs/map/osaka/roads.shp
gdalinfo /vsicorfs/dataset.corfs/dem/2024/tile_001.tif
gdalinfo /vsicorfs/{/vsis3/bucket/dataset.corfs}/dem/2024/tile_001.tif
```

これは「OS 上の実ファイルパスを要求する既存ライブラリからは透過的に使えない」という制約を、GDAL 系のソフトウェアについて解消するものである。
Shapefile のように複数ファイルで 1 データセットを成す形式は、ディレクトリとして見えること（Stat / ReadDir）が必要なので、ストリームのラッパーでは足りず VSI が要る。
本体が無圧縮なので、GeoTIFF / COG などへの部分読み出しはアーカイブへの Range 読み出しにそのまま対応する（ZIP の圧縮エントリーと違い、シークが効く）。

## 2. 方式

- GDAL の **C のプラグイン API**（`VSIInstallPluginHandler` と `VSIFilesystemPluginCallbacksStruct`、`cpl_vsi.h`）を使う。
  C++ の `VSIFilesystemHandler` を継承する方式は、GDAL のバージョンごとに C++ ABI が変わるため採らない。
- 実装は Rust の cdylib クレート 1 つ（`bindings/gdal/`）。`corfs` に依存し、GDAL の関数は必要な十数個だけを手書きで宣言する（`gdal-sys` 等には依存しない）。
  GDAL はリンクせず、読み込まれたプロセスにある GDAL から実行時に関数を探す（段階 3 で全 OS をこの方式にした。理由は段階 3 の項）。
  汎用の C ABI（`corfs-ffi`）を先に作る必要は無い。
- 読み込ませ方は 2 通り用意する。
  1. **ドライバープラグインとして**: `gdal_corfs.{so,dylib,dll}` を `GDAL_DRIVER_PATH` に置く。GDAL が起動時に読み込み、登録関数の中で `/vsicorfs/` を登録する。既存ソフトウェアを変更せずに使える。
  2. **明示的な登録**: アプリケーションが `corfs_gdal_register()` を呼ぶ（自前のビルドに組み込む場合）。
- コールバック構造体は GDAL の版ごとに末尾へフィールドが追加される。GDAL 側の確保関数で確保し、実行時の版を確認して、その版に存在するフィールドだけを設定する。

## 3. パスの解釈

`/vsicorfs/<アーカイブ>/<アーカイブ内パス>`。境界の決め方は `/vsizip/` に合わせる。

- `<アーカイブ>` が拡張子 `.corfs` で終わる最初の位置で区切る。
- 拡張子が無い・紛らわしい場合は `{}` で明示する: `/vsicorfs/{/data/archive}/a/b.shp`。
- `<アーカイブ>` 自体が別の VSI パスでもよい（`/vsicurl/`、`/vsis3/`、`/vsiaz/`、`/vsigs/` など）。

## 4. アーカイブの読み方（Sans-I/O の使いどころ）

| `<アーカイブ>` | 読み方 |
|---|---|
| 通常のローカルパス | `corfs::Archive`（mmap）。ゼロコピーで GDAL のバッファへ写す |
| それ以外（`/vsi…/`） | `corfs::remote::RemoteArchive` に、**GDAL 自身の VSI 関数（`VSIFOpenL` / `VSIFReadL` 等）で実装した `RangeSource`** を渡す |

後者により、S3・Azure・GCS・認証・プロキシ・再試行・GDAL 側の設定オプションを、すべて GDAL に任せられる。
CORFS 側に S3 署名などを実装する必要が無くなる（GDAL 経由の利用に限れば、`docs/design.md` の「S3 署名付きアクセス」の課題が解消する）。

開いたアーカイブはプロセス内のレジストリ（パス → `Archive` / `RemoteArchive`、件数上限つき）で共有し、同じアーカイブへのファイルオープンのたびに mmap やヘッダー解析を繰り返さない。

## 5. 実装するコールバック

| コールバック | 内容 |
|---|---|
| open | 読み取りモードのみ。書き込み・更新モードは失敗させる |
| stat | ファイル（サイズ）かディレクトリか。日時は 0 |
| read_dir | 直下の名前の列挙。GDAL が渡す件数上限（`GDAL_READDIR_LIMIT_ON_OPEN`、既定 1000）で打ち切る |
| seek / tell / read / eof / close | ハンドルごとに位置を持つ（共有インスタンスには持たせない） |
| read_multi_range | 段階 2 で実装（COG の切り出しで必要が実測で確認できたため。プレフィックス単位なのでローカルにも効く） |

unlink / mkdir / rename / write などは登録しない。

## 6. 既知の制約（文書に明記する）

- 読み取り専用。更新モードで開くドライバーや、`.aux.xml` などのサイドカーを書こうとする処理は失敗する（`GDAL_PAM_ENABLED=NO` などで回避）。
- ファイルの日時は無い。日時で更新判定するキャッシュ機構は効かない。
- GDAL のドライバーは、ファイルを開くとき親ディレクトリを列挙して付随ファイルを探す。数百万ファイルが並ぶディレクトリでは件数上限で打ち切られるが、
  付随ファイルの検出に影響しうる（GDAL 側の `GDAL_DISABLE_READDIR_ON_OPEN` の扱いと同じ）。
- アーカイブを開いている間に書き換えない、という運用条件はそのまま当てはまる。

## 7. 検証

開発機には GDAL 3.12.3（Homebrew）がある。Python の osgeo と QGIS は入っていない。

- Shapefile 一式・GeoTIFF・タイル群を含む小さなアーカイブを作り、`ogrinfo` / `gdalinfo` / `gdal_translate` の結果が、展開したファイルに対する結果と一致することを確認する。
- ローカルの HTTP サーバーに置いたアーカイブを `/vsicorfs/{/vsicurl/http://…}/…` で開き、リクエスト数と転送量を記録する（COG の部分読み出しが全体取得にならないこと）。段階 2 で実施し、結果は README に記載。
- 複数スレッドから同じアーカイブの別ファイルを同時に開いて読む。
- 壊れたアーカイブ・存在しないパスで、GDAL がクラッシュせずエラーを返すこと。Rust の panic が FFI 境界を越えないこと（全コールバックで捕捉）。
- 対応する GDAL の最低バージョンは、実装時にコールバック構造体の履歴を調べて決める。
- **未検証になる見込み**: 実際の S3 / Azure、QGIS からの利用。Windows / Linux でのビルドと読み込みは段階 3 の CI で確認した（8 節）。

## 8. 段階

1. ローカルのアーカイブ + open / stat / read_dir / read。`ogrinfo` で Shapefile が開けるところまで。
2. GDAL の VSI を `RangeSource` にしたリモート対応、アーカイブのレジストリ。
3. 配布物（各 OS 向けのプラグインのビルド手順、`GDAL_DRIVER_PATH` の設定方法の文書化）。

**段階 1 で実装したもの**（段階 2 のレジストリを含む）:

- `/vsicorfs/` の stat / read_dir / open / read / seek / tell / eof / close、GDAL 3.10 以上では error / clear_err。
  flush も登録した（何もせず成功）。Shapefile ドライバーは読み取り専用のハンドルも閉じるときに flush し、未登録だと GDAL がエラーを出すため。
- 最低 GDAL 3.0（`VSIInstallPluginHandler`・確保関数・`read_dir` の件数上限が揃う版）。構造体のフィールドは版を見て、存在するものだけ書く
  （3.2 で `nBufferSize` / `nCacheSize` / `sibling_files`、3.7 で `advise_read`、3.10 で `error` / `clear_err` が追加された）。GDAL 側のバッファリングは使わない（mmap からの複写がもう 1 段増えるだけ）。
- `GDAL_DRIVER_PATH` からの読み込み（`gdal_corfs.<so|dylib|dll>` → `GDALRegister_corfs`）と、明示登録の `corfs_gdal_register()`。
- アーカイブのレジストリ（正規化したパス → `Archive`、16 件、LRU、長さと更新日時が変われば開き直す）。
- `read_dir` は件数上限 + 1 件まで返す。GDAL は「上限を超えた」ことでしか打ち切りを知らないため（`GDALOpenInfo::GetSiblingFiles`）。
- テスト: Shapefile（`.cpg` 付き、ディレクトリとしても）・GeoTIFF・COG の結果が展開したファイルと一致、書き込みの拒否、壊れた入力、
  大文字・小文字を区別しないアーカイブ、5,000 ファイルのディレクトリ、`/vsimem/` と同じ eof・位置の振る舞い、複数スレッドからの同時読み出し。

**段階 2 に向けて観測したこと**（GDAL 3.12.3、1 コマンドあたりのコールバック回数）:

| コマンド | 直下が少ないディレクトリ | 直下 5,000 ファイル |
|---|---|---|
| `gdalinfo` GeoTIFF（外部 `.ovr` 付き） | stat 4、open 2、read_dir 1 | stat 64、open 18、read_dir 2 |
| `gdalinfo` COG | stat 2、open 1、read_dir 1 | stat 53、open 11、read_dir 1 |
| `ogrinfo -al` Shapefile | open 8、stat・read_dir なし | 同じ |
| `ogrinfo -al -so` ディレクトリ | stat 2、open 13、read_dir 2 | 同じ |

列挙が上限を超えると、存在しない付随ファイルの確認が数十回の stat / open になる。リモートではこれらが同じインデックスブロックに当たる限りキャッシュで済むが、
ブロック取得と同時に「このディレクトリに無いこと」を答えられるか（否定のキャッシュ）が段階 2 の要点になる。

**段階 2 で実装したもの**:

- `<アーカイブ>` が `/vsi…` のとき、GDAL の VSI 関数（`VSIStatExL` / `VSIFOpenL` / `VSIFSeekL` / `VSIFReadL`）で実装した `RangeSource` を
  `RemoteArchive` に渡す。HTTP のコードは持たない（`corfs` の `http` 機能も使わない）。ローカルの通常パスは段階 1 のまま mmap。
- アーカイブごとの `VSILFILE*` のプール（空き最大 4。直前の読み出しの続きを同じハンドルへ）。1 本を共有すると GDAL の `/vsicurl/` の
  ハンドル単位の先読みが育たず、`ogrinfo -al` が 67 リクエスト（平置き 23）だった。プールで 18。同じ URL の再オープンは要求を出さないことも確認した。
- `read_multi_range`（近い範囲を `plan_ranges` でまとめる）。COG の切り出しが 7 → 5 リクエスト、`gdalinfo -checksum` の転送量が 6.2 → 4.8 MB。
- レジストリ: 項目ごとに開く処理を 1 回にし（同時の初回利用は待ち合わせる）、全体のロックは開く間保持しない。リモートは GDAL の stat の
  大きさと更新日時で再検証する（GDAL のキャッシュから答えるので要求は増えない。置き換えは `VSICurlClearCache` の後に反映）。
- stat の失敗は、無いのか（404 など）それ以外（500、接続失敗）かを GDAL の VSI エラーで区別して伝える（呼び出し側の VSI エラー状態は元に戻す）。
- テスト: Range 対応のテスト用 HTTP サーバー（std::net、全リクエストを記録）、平置きとのリクエスト数・転送量の比較と出力の一致（Shapefile・COG・
  5,000 ファイルのディレクトリ・10 データセット）、`/vsimem/` 上のアーカイブ、パスの書き方（`{}`・クエリ文字列・`/vsizip//vsicorfs/…`）、
  失敗（404・500・接続拒否・Range 無視・途中切断・ヘッダーより短い・置き換え）、複数スレッド、大文字・小文字を区別しないアーカイブ。

実測（リクエスト数はすべて平置きより少なく、転送量は先頭 64 KiB と索引ブロックの分だけ多い）と置き換え時の注意は `bindings/gdal/README.md`。
`corfs` の公開 API だけで実装でき、妨げになる不足は無かった。気づいた点（いずれも回避済みか、実測で問題にならなかったもの）:
`RemoteFile` はアーカイブ内の位置を公開しないので、`read_multi_range` を GDAL の `VSIFReadMultiRangeL` にそのまま渡せず、範囲をまとめて `read_at` を呼ぶ形にした。
開くときの先頭の読み取り量（64 KiB）は `RemoteOptions` で変えられない（1 ファイルの小さな読み出しでは転送量の大半になる）。

**段階 3 で実装したもの**:

- **GDAL の関数の見つけ方を全 OS で実行時の探索にした**（`src/ffi.rs` に集約。他のコードは OS に依存しない）。
  Windows の DLL は未解決シンボルを持てず、インポートライブラリにリンクすると GDAL の DLL 名に縛られる。その名前は配布元で違う
  （OSGeo4W / QGIS は `gdal313.dll` のような版付き、conda-forge・vcpkg・GISInternals は `gdal.dll`、Python の wheel は `gdal-<ハッシュ>.dll`）。
  配布元ごと・版ごとにバイナリを作る案（a）は組み合わせが増え続けるので採らず、読み込み済みモジュールから `GDALVersionInfo` を公開するものを探し
  `GetProcAddress` で十数個の関数を得る案（b）にした。1 つのバイナリが GDAL 3.0 以上のどれとも組み合わせられる。
  Linux / macOS も同じ形にした（大域スコープ → 読み込み済みイメージの順に探す）。段階 2 までのリンク時の解決（`-undefined dynamic_lookup`）では、
  libgdal が `RTLD_LOCAL` で読まれている（Python の `ctypes`、拡張モジュールの依存として読まれた場合）とシンボルが見えず、macOS でプロセスが SIGSEGV で落ちることを
  実測で確認したため（今は読める。`tests/local_load.rs`）。`build.rs` は不要になり削除した。
  既知の限界: 別々の libgdal が 1 プロセスに複数あると最初に見つかったものを使う（呼び出し元を移植性のある方法で特定できない）。
- `package.sh`（POSIX sh。Windows は Git Bash）: リリースビルド → `gdal_corfs.<so|dylib|dll>` に改名 → `corfs-gdal-<版>-<os>-<arch>.{tar.gz,zip}`
  （`INSTALL.txt`、組み込まれた crate とライセンスの一覧を同梱）。macOS は arm64 + x86_64 の universal（QGIS 4 の macOS 版が universal のため）、
  `MACOSX_DEPLOYMENT_TARGET=11.0`。Linux は Ubuntu 22.04 でビルドし glibc 2.35 以上。
- CI（`.github/workflows/gdal-plugin.yml`）: Linux（apt の GDAL 3.4 と conda-forge の最新）、macOS（arm64 + Homebrew、Intel + conda-forge）、
  Windows（conda-forge。QGIS の OSGeo4W との違いは DLL 名だけで、上の方式はそれに依存しない）。テストが GDAL を見つけられないとき
  `CORFS_GDAL_REQUIRE=1` で失敗させる。公開の手順は入れていない。
- テストの追加: コールバック構造体のフィールドと版の対応（3.0〜3.12 のヘッダー履歴との照合）、`RTLD_LOCAL` の libgdal、HTTP basic 認証とリダイレクト、
  S3 モック（moto）上の `/vsis3/`（HTTP と自己署名 HTTPS）。テストの OS 依存（`dlopen`・`struct stat`・`canonicalize` の `\\?\`・`gdal` コマンドの有無・
  GDAL の版によるメッセージの違い）を吸収した。

**CI の初回実行で分かったこと**（全ジョブ通過は run 48960632823）:

- **プラグインの不具合（GDAL 3.0〜3.8）**: アーカイブの stat を `VSI_STAT_SIZE_FLAG` 付きで 1 回だけ呼んでいた。GDAL 3.9 未満の `/vsicurl/`
  （とその上のクラウドのファイルシステム）は、サイズをエラー設定なしで先に取得し、失敗を理由なしでキャッシュするので、500・403・接続拒否が
  `No such file or directory` として利用者に見えていた（3.4.1 で発覚）。存在と理由をサイズ無しで先に問い、サイズはその後に GDAL のキャッシュから得るよう直した。
  同じプロセスでの 2 回目以降の参照は、GDAL 側のキャッシュのため 3.9 未満では依然「存在しない」扱いになる。
- テストの不備: `gdalinfo --build` の `CURL_ENABLED` は GDAL 3.7 から（3.4 では `/vsicurl/` のテストが「curl 無し」で全部失敗）、
  libcurl の版で接続失敗の文言が 3 通り、GDAL 3.4 の `ogrinfo` は存在しないパスの理由を表示しない、`tests/api.rs` で 1 テストが
  アーカイブの開いた回数を数える他のテストと並行して開いていた（Linux で時々失敗）。いずれも確かめる内容を保ったまま直した。
- **Windows**: 読み込み済みモジュールから GDAL を探す方式が初めて動いた。conda-forge の GDAL 3.13.3 で単体テスト・`tests/api.rs`（libgdal を
  テストが `LoadLibraryW`）・`tests/cli.rs`（`GDAL_DRIVER_PATH` から各コマンドが読む）・`tests/remote.rs`、配布物の `.zip` からの登録が通った。
  未確認: `tests/local_load.rs`（Unix のみ）、S3 モック（moto 無し）、OSGeo4W / QGIS の `gdal<版>.dll`、Python の wheel の `gdal-<ハッシュ>.dll`。
- macOS x86_64 と Windows には moto を入れていないので、S3 モックのテストは Linux の 2 ジョブだけで動く。

**残り**: OSGeo4W / QGIS・Python の wheel の GDAL との組み合わせ。実際の S3 / Azure / GCS（認証・プロキシ）での確認。QGIS・Python からの利用の確認
（利用者が macOS の QGIS で試す予定）。公開前に、リポジトリにライセンス文を置き配布物に含めること。公開（GitHub Releases）は利用者の指示で行う。

GDAL 本体への取り込み（upstream）は、フォーマットの互換性保証を開始した後の話であり、ここでは扱わない。

## 9. 未決事項

1. ビューアー（`docs/viewer-plan.md`）との着手順。GIS 業務での効果は VSI の方が直接的なので、既定案は **VSI を先**。
2. 配布形態。既定案はビューアーと同じく GitHub Releases への添付（未署名）。
