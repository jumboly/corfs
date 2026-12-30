# CORFS ロードマップ

今後の作業の順位と、それぞれの最小限の計画。実装済みのことは書かない（`git log` と `docs/design.md` が正）。
順位は「小さく確実で後続の前提になるもの」→「利用範囲を広げるもの」→「検証環境や設計判断の制約が大きいもの」の順に付けた。
各項目は、前の項目が動く状態で完了してから着手する。規模は S（数時間）/ M（1〜2 日）/ L（それ以上）の見積もりで、実測ではない。

## 現在の状態と保留事項（2026-12-30 時点）

新しいセッションはここから読む。完了した項目の詳細は各節と `git log` にある。

**状態**

- 基盤（`crates/`）: フォーマット（version 1。2026-12-30 に凍結。保証範囲は `spec/format.md` の冒頭）、作成・読み出し（ローカル / リモート）・検証・取り出し・差分・CLI。CI は Linux / macOS / Windows と Rust 1.85 で成功。
- 読み出し API を整理した（動作・リクエスト数は不変）: ローカルとリモートを 1 つの `Archive` にまとめ、
  パスの情報は `Stat`、一覧は `read_dir` と `list` に統一。全走査（`entries`・`verify`・取り出し・差分）は単一の mmap のアーカイブ専用で、それ以外では `Error::Unsupported`。
  開く関数は開き方を名前に出す（2026-12-13）: `open_mapped` / `open_unmapped` / `open_remote`（C `corfs_archive_open_mapped`、C++ `archive::open_mapped`、.NET `CorfsArchive.OpenMapped`）。
  旧名の別名は残していない。C ABI の版は 2（0.1.1 で公開済みのコレクションの関数と `CORFS_UNKNOWN` を削除した（#13）ので、0.2.0 で 1 から上げた）。
  機能の出し分けは `is_mapped()`（全件走査。`get` と `File::as_bytes` がマップを貸すかも同じ）（`is_local()` は廃止）。
- ネットワークファイルシステム上のアーカイブを mmap せず位置指定読み出しで開く経路を追加した（`remote::FileSource`、C `corfs_archive_open_unmapped`、C++ / .NET の `open_unmapped`）。
  実際の NFS・SMB での動作・障害時の振る舞い・性能は未検証（「基盤の小さな宿題」）。
- GDAL VSI プラグイン（`bindings/gdal/`）: 段階 1〜3 完了。CI は Linux（GDAL 3.4 / 3.13）・macOS（arm64 / x86_64）・Windows で成功。
- 言語ラッパー（順位 6）: C ABI（`bindings/c/`、手書きのヘッダー `corfs.h`）、C++17 のヘッダーのみのラッパー（`bindings/cpp/`）、
  .NET（`bindings/dotnet/`、`netstandard2.0` + `net8.0`）を実装済み。読み出しの同期 API のみ。
  CI（`ci.yml`、`dotnet.yml`）は Linux x86_64（GCC）・macOS arm64（Apple clang）・Windows x86_64（MSVC）と、.NET 8 / 10 ランタイム・.NET Framework（`net48`）で成功。
- Python（順位 8、`bindings/python/`）: 仕様だけから書いた純 Python の読み出し専用パッケージを実装した（2026-12-13）。必須の依存なし、Python 3.10 以降。
  `Archive.open_mapped` / `open_unmapped` / `open_url` / `open_remote`、fsspec の `corfs://`（エントリーポイントで登録）。
  CI（`python.yml`）は Linux・macOS・Windows × Python 3.10・3.14 で、任意の依存なし／`fsspec`・`crc32c` ありの両方。詳細は 8 節。
- ビューアー（`apps/viewer/`）: 段階 1・2・3a 完了（閲覧、レイアウト、並べ替え、ユーティリティ、検索、URL を指定してリモートのアーカイブを開く）。
  テストの CI は無い（ローカルでのテストと実アプリの自己診断のみ。リリースのワークフローがビルドと `npm test`・`npm run check` を行う）。リモートはローカルの HTTP テストサーバーでのみ確認（実際の HTTPS・CDN・署名付き URL では未確認）。
- リモートのエラーの種類（#22、2026-12-30）: `Error::Remote` に `RemoteErrorKind` を持たせた（Rust の API の非互換な変更。C ABI などは変えていない）。`dev` に実装済みで、0.3.0 で出す。
- S3 の非公開オブジェクト（#18、2026-12-30）: feature `s3`（`Archive::open_url`、`remote::S3Source`）。`dev` に実装済みで、0.3.0 で出す。
  Lambda・ECS Fargate・EC2 と、`aws login` でログインした Windows の PC から、実際の S3 で読めることを確かめた。確かめていない項目は `docs/operations.md` にある。
- crates.io（2026-12-30）: `corfs-core`・`corfs`・`corfs-cli` を 0.3.0 から出す準備をした。まだ公開していない。手順は `docs/release.md`。
- Windows の位置指定読み出し（#17、2026-12-30）: 並行する読み出しで最大 4 つのハンドルを使い分ける。完了（0.3.0 で出す）。
- NTFS のイメージからの直接の pack（`apps/pack-ntfs/`、#20、2026-12-30）: VHD・VHDX をマウントせずに読む独立したツール。完了。配布物には入れない。
  正常に取り外されていない NTFS はエラーにする。CI（`pack-ntfs.yml`）は Linux と Windows。実データの VHD・VHDX 各 1 つで、全 35 本が以前に作ったアーカイブとバイト単位で一致した。
- 他形式との比較ベンチマーク（`benchmarks/compare/`、計画 `docs/benchmark-compare-plan.md`、結果 `docs/benchmark-compare.md`）: Phase 1 完了
  （データセット A での SQLite・PMTiles・ZIP・通常ファイルとの比較: 容量、構築、オープン、読み出し、一覧、マルチスレッド）。
  Phase 2（大規模インデックス、キャッシュミス時の検索、部分読み出し、重複排除）と Phase 3（リモートの計数、地理的な局所性）は未着手。
- コレクション（順位 10。複数のアーカイブを 1 つとして読む `*.corfs.json` のマニフェスト）は、2026-12-13 に実装したが、仕様・実装ともに削除した（#13、2026-12-17）。
  理由と再び足す場合の条件は `docs/design.md` 7 節。`corfs pack --split-depth` は深さで割った複数のアーカイブを作るだけになり（マニフェストは作らない）、
  どのアーカイブを開くかはアプリが決める（`docs/split-archives.md`）。削除した API: Rust の `Archive::open_collection_*`・`corfs::collection`・`Error::Collection`・
  `RemoteOptions::for_collection`・`max_open_archives`・`open_prefix_bytes`・`get_borrows`・`can_scan`（`is_mapped` の 1 つにした）・`is_case_insensitive`（`header().case_insensitive`）・
  `collection_rows`（ヘッダーの値の `Option` も戻した）、CLI の `corfs collection`、
  C ABI の `corfs_collection_open_*`・`CORFS_UNKNOWN`、C++ の `open_collection_*`、.NET の `OpenCollection*`、Python の `open_collection_*`・`CollectionError`・fsspec のマニフェスト・`open_url` / `open_remote` の `prefix_bytes`、
  ビューアーのマニフェストを開く機能。コレクションの単純化（#5・#6、2026-12-16）もこれで無くなった。
- 入れ物を展開してのパッキング（順位 9）: 第 1 段階（ZIP と CORFS）を実装した（2026-12-13）。`corfs pack --expand zip,corfs`（`--zip-encoding`）と、
  パスを保って複数のアーカイブを結合する `corfs merge`（`corfs::merge`）。走査は基盤の `PackSource` / `pack_source` に一般化し、`pack_dir` はその上の実装（出力は不変）。
  第 2 段階（PMTiles・MBTiles）も実装した（2026-12-13）。`--expand pmtiles,mbtiles`（`--tile-compression keep|decompress`）で
  `header.json`・`metadata.json`・`{z}/{x}/{y}.{拡張子}`（XYZ）に展開する。残りは tar（第 3 段階）。
- リリースの仕組み（2026-12-14）: `.github/workflows/release.yml`。タグ `v<版>` 1 本で全部品の配布物（CLI、C / C++、GDAL プラグイン、.NET、Python、ビューアー）を作り、
  下書きの GitHub Release に添付する。`dev` ではリリースの手前（配布物・`SHA256SUMS`・Release のコマンドの表示）まで動く。手順は `docs/release.md`。 `v0.1.0` と `v0.1.1` を 2026-12-15 に、`v0.2.0` を 2026-12-30 に公開した
  （どれもタグから起動したワークフローで作った）。
  ビューアーの Windows 向けにポータブル版の zip（`corfs-viewer-<版>-windows-x86_64-portable.zip`）を足した（`v0.1.1` から。`v0.1.0` には含まれない）。
- フォーマットのレビュー（issue #1）: 2〜9・11〜14 は `dev` で対応した（2026-12-14。仕様の文、Python の ETag 固定、CRC の検査の表、CLI の順序、マニフェストの基準と 200 応答、
  展開先の制限の文書、先読みの再利用、一覧の末尾、ルートテーブルの警告）。10 は制限として文書に書いただけ（NUL 区切りなどの出力は無い）。
  16（実データでの評価）は 2026-12-30 に済み（フォーマットの変更は不要）、15 はコレクションの削除で対象が無くなった。
  1（旧ドラフトと正式版の識別）は行わない: 凍結時に版番号を上げず、正式版も version 1 とする（2026-12-30。利用者が作者のみのため。旧ドラフトは `verify` が拒否するので作り直す）。#1 は閉じた。
  pack の事前の数え上げ（issue #3）は 1 回の走査にした（2026-12-14）。
- 仕様のテストベクタ（issue #12、`spec/vectors/`、2026-12-30）: 言語に依存しない、正しいアーカイブと不正なアーカイブの組。Rust と Python のテストが読む。
- 大文字・小文字を区別しないモード（issue #10、2026-12-16 決定）: 区別しないアーカイブはパスを小文字化して格納し、元の表記を保存しない形に改めた（C 案。`spec/format.md` 6.4・6.5）。
  仕様、Rust 側（`corfs-core`・`corfs`・CLI、ファジングの種）、Python、ビューアーを実装し、`dev` と `main` に反映した（PR #11、#14）。
  互換でない変更だが版番号は変えていない: 旧形式の区別しないアーカイブは作り直しが要る（新しいリーダーでは「見つからない」になり、`verify` は拒否する）。
- リポジトリ: https://github.com/jumboly/corfs （公開）。作業ブランチは `dev`。`main` は PR #23（2026-12-30、0.2.0）までを反映済みで、
  その後の `dev` の内容（#17、#18、#20、#22、0.3.0 の準備）は未反映。

**利用者の判断・作業を待っているもの**（こちらからは進めない）

- QGIS でのプラグインの確認（利用者が後で試す。手順は `bindings/gdal/README.md`）。
- Docker を起動しての Linux 検証（musl + mimalloc の計測を含む）— 保留。
- 0.3.0 のリリースと crates.io への公開（`docs/release.md`）。
- 実際の Azure / GCS と、S3 の残りの項目（`docs/operations.md`）、GDAL・Python からの S3 での検証 — 保留。
- 実際の GIS データでの検証 — Shapefile の 2 組（計約 2,530 万ファイル）で索引の大きさとリクエスト数を数えた（2026-12-30、`docs/benchmark.md` の C 節）。
  計数とは別に、全 35 本が Windows での全体検証（`corfs verify`）に合格した（2026-12-30）。
  残り: Linux での検証、時間の計測、画像タイル、日本語名・長いパス・空ファイルを含むデータ。
- 地図タイルの複数のアーカイブへの分割（`docs/split-archives.md`）— アプリがタイル座標からアーカイブを選ぶ。実行環境・タイルの大きさ・浅いズームの作り方・対象範囲は実装時に相談する。
- マウント（順位 11）の検証環境と Windows の要否、rclone バックエンド案との比較（`docs/mount-plan.md`）。

**計測の積み残し**（時間の計測は、利用者に声をかけてから実施する）

- 1 億エントリー同士の `corfs diff`（順位 4 の完了条件。コマンドは 4 節）。
- 進捗コールバックを使わない経路が遅くなっていないこと（ビューアー段階 2 のライブラリ追加）。
- 大文字小文字を区別しないモードの 1 億件など、`docs/benchmark.md` で「本変更前」「旧形式」と注記した項目。#10 で区別しないアーカイブのキーは区別するアーカイブと同じ形になった（大文字混じりの名前で索引が増える問題は無くなった）ので、測るなら入口の小文字化の分だけの差を確かめる。
- 実ネットワークでのまとめ読み（`get_many`）の効果と、統合する隙間の既定値（64 KiB は推測）。

**基盤の小さな宿題**

- リモートのオープンで先頭を読む量は 64 KiB に固定（2026-12-13 に足した設定 `RemoteOptions::open_prefix_bytes` と Python の `prefix_bytes` は、コレクションとともに削除した）。
  複数のアーカイブでブロックキャッシュの予算を共有する口は無い（コレクションとともに削除した。多数のアーカイブを開くアプリや GDAL プラグインで要るなら足す）。
- `corfs` のエラーで、シンボリックリンク・非 UTF-8 名・大文字小文字の衝突が同じ種類になっており、利用側が区別できない（ビューアーからの指摘）。
- 取り出しでサブツリーの総ファイル数が分からない（進捗が不確定表示になる）。
- ネットワークファイルシステム（NFS・SMB 等）上のアーカイブ向けに、ファイルを位置指定で読む `RangeSource`（mmap と違い、通信障害がクラッシュでなくエラーになる）。**実装済み。**
  - 使い分け: ローカルディスクは mmap（`Archive::open_mapped`）、ネットワークファイルシステムは位置指定読み出し。
  - どちらで開くかは利用側が明示的に選ぶ。ライブラリは置き場所を自動判定しない（割り当てドライブやマウントはパスから確実に見分けられず、誤判定するとクラッシュしうる側に倒れるため）。
  - 作ったもの: `corfs::remote::FileSource`（feature 不要。Unix は `read_exact_at`、Windows は `seek_read` の繰り返しで、最大 4 ハンドル）を `Archive::open_remote` で使う。
    当初は `Archive` に専用のコンストラクターを足さなかったが、開き方を名前で選ばせるため `Archive::open_unmapped` を足した（2026-12-13）。C ABI `corfs_archive_open_unmapped`、C++ `archive::open_unmapped`、.NET `CorfsArchive.OpenUnmapped`。
    読み出しの仕組み（ブロックキャッシュ・CRC・単一フライト）はリモートと共通。全走査（`entries`・`verify`・取り出し・差分）は `Unsupported` のまま。
  - テストはローカルディスク上のファイルでのみ（mmap と結果が一致すること、存在しない・切り詰めた・開いた後に壊した・切り詰めたファイル、複数スレッド、読み出し回数）。
    CI の Linux・macOS・Windows（`seek_read` の経路）と .NET のワークフローで成功。
  - 未検証: 実際の NFS・SMB・EFS 上での動作と、通信障害時に本当にエラーで返ること（タイムアウトの長さは OS とマウント設定次第）、Windows の実共有フォルダー（CI の Windows はローカルディスク）、性能（時間は未計測）。
  - 入れていないもの: 再試行、タイムアウト、キャッシュ設定の公開、CLI・GDAL プラグイン・ビューアーへの組み込み。

## 順位表

| 順位 | 項目 | 規模 | フォーマット変更 | 詳細 |
|---|---|---|---|---|
| 0 | エントリーキー・空ディレクトリ・ASCII 小文字化（済） | L | あり | `spec/format.md` |
| 1 | 1 リクエストでのオープン（済） | S | なし | 下記 |
| 2 | 複数ファイルのまとめ読み（済） | M | なし | 下記 |
| 3 | GDAL VSI プラグイン（段階 1・2 済: ローカルと、`/vsicurl/` 等を経由したリモートのアーカイブ。残り: 配布物、実クラウド・Linux・Windows・QGIS での検証） | L | なし | `docs/gdal-vsi-plan.md`、`bindings/gdal/README.md` |
| 4 | アーカイブ同士の差分表示（済） | S | なし | 下記 |
| 5 | ビューアー兼ユーティリティ（Tauri）（段階 1・2・3a 済。残り: 段階 3b = 地図プレビュー、段階 4 = 配布） | L | なし | `docs/viewer-plan.md`、`apps/viewer/README.md` |
| 6 | C ABI・C++・.NET ラッパー（済。残り: 複数 OS のネイティブライブラリを集めた NuGet パッケージと公開、非同期 API、他言語） | L | なし | 下記、`bindings/c/README.md`、`bindings/cpp/README.md`、`bindings/dotnet/README.md` |
| 7 | WASM バインディングとエッジ関数での URL 変換 | L | なし | 下記 |
| 8 | Python（fsspec）（済。残り: PyPI への公開、必要になれば PyO3） | M | なし | 下記、`bindings/python/README.md` |
| 9 | 入れ物を展開してのパッキング（ZIP・CORFS・PMTiles・MBTiles・tar）（第 1 段階 = ZIP・CORFS と `merge`、第 2 段階 = PMTiles・MBTiles は済。残り: tar） | L | なし | 下記 |
| 10 | CORFS コレクション（複数アーカイブを 1 つとして読む）（実装後に削除した。#13） | — | なし | 下記、`docs/split-archives.md` |
| 11 | OS レベルのマウント | L | なし | `docs/mount-plan.md` |

## 1. 1 リクエストでのオープン（済）

- 作ったもの: ライターのルート用確保領域（`pack_dir` が自動で決める）と、先頭 64 KiB の 1 回で開くリモートのリーダー。リクエスト数はテストで固定した。
- 1 回で開けるのは、ルートが先頭 64 KiB に収まる場合（計算上、タイル状のパスと既定のブロックサイズで約 440 万エントリーまで）。それを超えるアーカイブは従来どおり 2 回。
  確保領域は最大でも 64 KiB − 64 バイトに制限している（それ以上確保してもリクエスト数は減らず、使われないゼロが残るだけのため）。
- 当初の完了条件のうち「余った確保領域を `info` で表示」は実装していない。確保量はフォーマットに記録されず、本体の開始位置を知るにはインデックスの走査が要るため。`info` はルートの位置（先頭 / 末尾）を表示する。
- 未実測: 1 回で開ける上限の実際の値、実際の HTTP サーバー・CDN での先頭 Range（短いオブジェクト・空のオブジェクトを含む）の挙動。

## 2. 複数ファイルのまとめ読み（済）

- 作ったもの: `Archive::get_many(paths)`（当時は `RemoteArchive`）。インデックスは `get` と同じ経路で引き、本体は純粋関数 `remote::plan_ranges` が立てた計画で取得する
  （隙間が `RemoteOptions::merge_gap_bytes`（既定 64 KiB）以下で、まとめた長さが 16 MiB 以下なら 1 リクエスト。同一・重なるエクステントは 1 回）。CRC はファイルごと。
  リクエスト数と転送量はテストで固定した。
- 実測（合成データでのリクエスト数・転送量。時間ではない。`cargo test -p corfs --test remote scenario -- --nocapture`）:
  - Shapefile（`pack_dir`、1 データセット 5 ファイル計 640 KB）: 5 ファイル = 本体 1 リクエスト（`get` ×5 では 5）、転送量は同じ。
    `.cpg` / `.prj` / `.shx` だけ（間に 204 KB の `.dbf` と 408 KB の `.shp`）: 既定では 3 リクエスト・28 KB（`get` と同じ）。隙間 1 MiB なら 1 リクエストだが 640 KB。
  - タイル（`z/x/y.png`、1 枚 2〜6 KB、32×32）: 4×4 の 1 画面 = 既定で 4 リクエスト（列ごと）・60 KB（`get` ×16 では 16）。
    列をまたぐ隙間（116 KB）まで許すと 1 リクエストだが 396 KB（6.6 倍）。
  - どちらもインデックスは 1 ブロックに収まり、キャッシュ空でもブロック取得は `get` と同じ 1 回。
- 未実測: 実際のネットワークでの所要時間の差、既定の隙間（64 KiB）の妥当性。
- ライターの配置指定は今は作らない。タイルは配置を変えなくても 16 → 4 リクエストで、残りの 4 → 1 に転送量 6.6 倍以上の価値があるかは時間を測るまで分からないため。

## 4. アーカイブ同士の差分表示（済）

- 作ったもの: `corfs diff <OLD> <NEW> [--exact]` と `corfs::diff`。両者のインデックスを 1 回ずつ走査して突き合わせ、追加（`+`）・削除（`-`）・変更（`M`）を出す（表記のみの変更 `R` は #10 で廃止した。区別しないアーカイブは表記を保存しないため）。
  既定ではファイル本体を読まず、サイズと CRC-32C の一致で同一とみなす（同一性の証明ではない。`--exact` で本体も比較する）。終了コードは `diff(1)` と同じ 0 / 1 / 2。
- 制約: 大文字小文字のモードが異なるアーカイブ同士は比較できない。ローカルのアーカイブのみ。
- 未測定: 完了条件としていた「1 億エントリー同士の差分が、インデックスの全走査 2 回分程度で終わること」。

## 6. C ABI・C++・.NET ラッパー（済）

当初構想の優先項目。GDAL VSI（順位 3）は C ABI を必要としないので後ろに置いた。いずれも読み出しの同期 API のみ。

- 作ったもの:
  - C ABI（`bindings/c/`、`libcorfs_c`）: 不透明ハンドル、エラーコード、64 bit オフセット、所有権とスレッド安全性の明文化、panic を境界で止める。
    文字列はポインタと長さで受ける（C++ の `string_view` と .NET のバイト列をそのまま渡せる）。一覧は反復ハンドル（1,024 件ずつ取り出し、メモリは一定）。
    ファイルと一覧のハンドルはアーカイブを保持するので、閉じる順序（`SafeHandle` の解放順序を含む）に依存しない。
    ABI の版（`corfs_abi_version()`）は互換でない変更のときだけ上げる。
  - C++（`bindings/cpp/include/corfs.hpp`）: ヘッダーのみの薄い RAII ラッパー。`std::optional`、`std::string_view`、`std::istream`（ローカルは mmap 領域を
    そのまま get 領域にする。リモートは 64 KiB のバッファ）、一覧の入力範囲。失敗は `corfs::error` の 1 種類（見つからないは空の `optional`）。
  - .NET（`bindings/dotnet/`）: `CorfsArchive` と `System.IO.Stream` の `CorfsFileStream`。ハンドルごとの `SafeHandle`、リモートだけ 64 KiB の先読み。
    ネイティブのエラーは .NET の標準の例外型に写す（`FileNotFoundException`、`InvalidDataException` など）。
- 決めたこと:
  - C++ は**最低 C++17**（2026-12-12。GDAL・QGIS が C++17 を要求しており、利用者の環境と揃う）。`std::span<const std::byte>` 版は `__cpp_lib_span` が
    定義されている場合（C++20 以降）だけ。C++14 以前は C ABI を直接使う。
  - .NET は **`netstandard2.0` と `net8.0` のマルチターゲット**（2026-12-12。業務で .NET Framework 4.x から使うため）。公開 API の形は揃え、
    `net8.0` は `Span<byte>` / `Memory<byte>` のオーバーロードとゼロコピー参照（`UseData`、コールバックの間だけ有効なスパン）を足すだけ。
    ゼロコピー参照を `ReadOnlySpan<byte>` で返さないのは、`Dispose` 後に読まれると解放済みのメモリになるため。
  - テスト用のアーカイブはリポジトリに置かず、テストの中で実際のライター（Rust のテストは `pack_dir`、.NET は `corfs pack`）で作る（決めた当時、フォーマットが凍結前だったため）。
  - C / C++ のテストは `cargo test -p corfs-c` からシステムのコンパイラーで実際にコンパイル・リンク・実行する（ヘッダーと実装の食い違いを捕らえる）。
- 確認状況: CI で Linux x86_64（Ubuntu、GCC）・macOS arm64（Apple clang）・Windows x86_64（MSVC）の C99 / C++17 / C++20 のコンパイルと実行、
  .NET は 3 OS で `net8.0`（.NET 8 ランタイム）・`net10.0`・`netstandard2.0` ビルド、Windows で `net48`（.NET Framework、x64 プロセス）、`dotnet pack`。
  開発機（macOS arm64）では加えて Homebrew GCC 15。未検証: 32 bit・arm64 の Linux / Windows、.NET Framework の `packages.config` 形式や
  NuGet パッケージ経由でのネイティブライブラリの解決、実際の HTTPS（リモートはテスト内の HTTP サーバーのみ）。
- 残り: 複数 OS のネイティブライブラリを集めた NuGet パッケージ（いまの `dotnet pack` はその機械のライブラリ 1 つだけを入れる）と、その公開。
  非同期 API（必要性が具体的に確認できた言語から追加する）。他の言語（Python は順位 8、WASM は順位 7 で別に扱う）。

## 7. WASM バインディングとエッジ関数での URL 変換

- **WASM**: コア（確認済みで wasm32 ビルド可）に `wasm-bindgen` の薄い層を被せ、TypeScript から「ヘッダー解析」「キー検索」「接頭辞の列挙」を呼べるようにする。I/O とキャッシュは JS 側（Fetch + Range、File / Blob.slice）。
- **エッジ関数**: Cloudflare Workers などで、`/tiles/18/100/200.png` のような通常の URL を、オブジェクトストレージ上のアーカイブへの Range 読み出しに変換する関数の実装例。
  既存のクライアントが CORFS を知らずに使える。専用サーバーではなく、静的配置 + 数十〜百行程度の関数という位置づけ。
- **ブラウザー**: MapLibre GL JS のカスタムプロトコルの実装例。
- **検証の制約**: 実際のエッジ環境へのデプロイは外部公開と費用を伴うので、ローカルのエミュレーターまでを自律範囲とする。

## 8. Python（fsspec）（済）

- **作ったもの**（2026-12-13）: `bindings/python/`（パッケージ名・import 名 `corfs`、ビルドは `flit_core`、`py.typed`）。当初の方針 (a) のとおり、
  仕様（`spec/format.md`、当時は `spec/collection.md` も）だけから書いた純 Python の独立実装で、Rust の実装コードは読んでいない（仕様の検証を兼ねた。結果は下記）。
  - 下位の API: `Archive.open_mapped`（`mmap`）・`open_unmapped`（`os.pread`。Windows はロック付きの seek + read）・`open_url`（`http.client` の Range、接続を使い回す。206・`Content-Range`・長さ・
    長さの変化を検査し、Range 非対応のサーバーはエラー）・`open_remote`（`RangeSource` = `read_range`・`read_head`・`size` の小さなプロトコル）。
    `stat`・`get`・`stored_path`・`open_file`（`io.RawIOBase`、`read_at`、mmap では `getbuffer()` がゼロコピーの `memoryview`）・`list`（種類・再開・逐次）・`read_dir`。
    例外は種類別（`NotFoundError`・`CorruptError`・`UnsupportedVersionError`・
    `CorfsIOError`・`RemoteError`・`UnsupportedError`）で、近い組み込みの例外も継承する。
  - fsspec: `corfs.fs.CorfsFileSystem`（`fsspec.specs` のエントリーポイント）。`zip` と同じく `fo=`・`target_protocol`・`target_options`・連結 URL。入れ物はそのファイルシステムの
    `cat_file` の範囲で読む。書き込み系は `UnsupportedError`。
- **決めたこと**:
  - ファイル本体の CRC は既定で検査する（`get` と全体の読み出し。mmap でも）。CRC-32C は `crc32c` / `google-crc32c` があれば使い、無ければ純 Python
    （開発機で約 15〜19 MiB/s。4 KB の `get` が約 0.22 ms になる）。省くなら `verify_files=False`（ヘッダー・ルート・インデックスブロックは常に検査）。正しさを性能より優先した。
  - インデックスブロックは mmap では検査しない（Rust と同じ。仕様 7 節の推奨）。それ以外は取得のたびに検査し、上限つきのキャッシュ（既定 64 MiB）に置く。
  - 寿命は参照カウント: `Archive`・`CorfsFile` が下の資源を共有し、最後の 1 つが手放したときに閉じる（使用中のスレッドや開いているファイルから資源を奪わない）。
    `getbuffer()` のビューはマップを保持し、閉じた後も有効（解放済みのメモリを読まない）。
  - fsspec 経由のローカルのファイルは位置指定読み出し（安全側。`mapped=True` で mmap）。
  - 一覧するパスがディレクトリでなければ `NotFoundError`（CLI・C++・.NET と同じ）。全件走査（`entries()`）は作っていない（`list` で辿れる。当初の理由だった
    大小無視のアーカイブの表記の並びは、表記を保存しない改訂（2026-12-16、issue #10）で無くなった）。
  - 大小無視は、与えられたパスと再開の基準の名前を `Archive` の入口で 1 回小文字にするだけで、アーカイブの読み出しは区別する場合と同じ（2026-12-16 の改訂で
    `0xFE` 終端・前方一致の検索・表記の復元・一覧の合成を削除）。`stored_path` は小文字にしたパスを返す。
- **テスト**（pytest、`fsspec`・`crc32c` ありで 103 件、任意の依存なしで 80 件成功・16 件は fsspec か CRC-32C の C 拡張が無いので飛ばす。いずれも実行して成功（2026-12-17、コレクションの削除後）。CI では各 OS・版で 2 回）: 乱数の木を `corfs pack`（重複排除 3 種、ブロックサイズ、大小無視）で作り、mmap・位置指定・HTTP（テスト内の Range 対応サーバー）・
  fsspec のメモリ上のファイルの 4 通りで全パスの `stat`・`get`・`open_file`（シーク・部分読み出し）・`stored_path`・全ディレクトリの `read_dir`・`list`（種類、全項目からの再開、2 件ずつ）を元の木と比べる。
  深いパス、長い名前（パスの上限近く）、複数ブロックにまたがるディレクトリ、空のアーカイブ・ファイル・ディレクトリを含む（ZIP を `--expand zip` で展開させて、OS の名前の制限を避けた）。
  大小無視では、元の木を小文字にしたものと比べ、各パスを乱数の綴りで引く（どの綴りでも見つかる、一覧と `stored_path` は小文字、`A`〜`Z` 以外は小文字にしない）。
  Rust の golden fixtures（大小無視の fixture は新形式。中身のモデルは CLI の `corfs list` で確かめた）。
  壊れた入力: 切り詰め、fixtures のビット反転（CRC を付け直して奥まで届かせるものを含む）、種を固定した変異 400 回（確保の最大を `tracemalloc` で 64 MiB 未満に）、手で作った不正なヘッダー・キー領域。
  CRC の純 Python と C 拡張の一致。ruff と mypy（strict）。
- **計数**（リクエスト数。時間ではない）: Rust の記録と同じになった。単一のアーカイブ: 開く 1（ルートが先頭 64 KiB にあるとき。無ければ 2）、未キャッシュの `get` 2、キャッシュ済み 1、
  ファイルの `stat` 1、`open_file` は追加の読み出しなし。
- **仕様の検証で分かったこと**（仕様だけで実装でき、Rust の実装と結果が食い違った箇所は無かった。曖昧だった点）:
  - `spec/format.md` 3 節: 未知のフラグをどの種類の誤りとするか、64 バイトに満たないアーカイブでバージョンを先に見るかが書かれていなかった（Rust は 12 バイトの版 2 を「短すぎる」、
    Python は「未対応の版」）。受理・拒否は同じなので、誤りの種類は助言である旨を 3 節に 1 文足した。
  - 一覧するパスがディレクトリでない場合、`spec/collection.md` 7.2 は「一覧は空」だが、CLI・C ABI・各ラッパーは「ディレクトリが無い」誤りにしている（Python も合わせた）。
    → 仕様を誤りの側に揃えた（`spec/format.md` 6.5。存在の確認を呼び出し側に委ねる下位の手段は空を返してよく、Rust の `read_dir`・`list` はそれとして文書化）。
  - 再開（`after`）は単一のアーカイブについて `spec/format.md` に定めが無く、`spec/collection.md` 7.3 の定義を使った。大小無視では名前 `""` の後ろに何も無い（`fold(c) FE > FE` が成り立たない）。
    → 一覧の意味を `spec/format.md` 6.5 に移し、再開の基準の名前が空なら誤りと定めた（空でなければ名前でなくてもよい位置。Rust・C ABI・Python とも誤りにする）。
    （`0xFE` は 2026-12-16 の改訂で廃止。空の名前を誤りとする規則は、理由を改めて残った。）
  - マニフェストとみなす名前の規則（`.json` で終わる）は仕様に無く、CLI は大小を無視し、URL ではクエリより前を見る。Python の fsspec もこれに合わせた。
    → 道具の取り決めとして `spec/collection.md` 2 節に書いた。CLI とビューアーはローカルのパスでも `?`・`#` で切っていたので、URL（`://` を含む名前）だけに改めた。
  - 2026-12-16 の改訂（大小無視は小文字で格納、行は重ならない、アーカイブの範囲）も、仕様の差分だけから追随した（Rust の実装コードは読んでいない）。
  - 上の `spec/collection.md` に関わる項目は、コレクションの削除（#13）で仕様ごと無くなった。一覧と再開の意味は `spec/format.md` 6.5 に残る。
- **未検証**: 実際の S3・GCS・HTTP サーバー・CDN（テストはローカルの HTTP サーバーと fsspec のメモリ上のファイル）、fsspec の HTTP（aiohttp）経由、PyPy・free-threaded 版、
  大きなアーカイブでの性能（時間は開発機での短い参考値だけ。`bindings/python/README.md`）。
- **残り**: PyPI への公開（利用者の指示があってから）。純 Python の検索速度（開発機で 1 回 10〜15 µs）がローカルの大量読み出しで問題になれば、PyO3 で Rust を包む（当初の方針どおり）。

## 9. 入れ物を展開してのパッキング（ZIP・CORFS・PMTiles・MBTiles・tar）（第 1・第 2 段階は済）

- **第 1 段階で作ったもの**（2026-12-13）:
  - `corfs pack SRC ARCHIVE --expand zip,corfs [--zip-encoding LABEL]`。指定が無ければ従来どおり（出力は 1 バイトも変わらない）。未知の種類は引数の誤りとしてエラー。
  - `corfs merge IN... -o OUT [--dedup …] [--block-size …] [--progress]` とライブラリの `corfs::merge`。各入力の中のパスをそのまま保った和集合を作る。
    `--expand corfs` が入れ物の名前のディレクトリの下に入れるのに対し、`merge` はパスを変えない（順位 10 の再統合の道具）。
    同じパスのファイルが複数の入力にあれば（内容が同じでも）エラー、ファイルとディレクトリの食い違いもエラー、大文字小文字のモードが違う入力もエラー。
  - 基盤の公開 API に足したのは、木を列挙・読み出しするトレイト `PackSource`（とその子の `PackEntry`）、ファイルシステムの実装 `DirSource`、
    その木をパックする `pack_source`、`merge` だけ。`pack_dir` は `DirSource` に対する `pack_source` になった（シグネチャと出力は不変）。
    順序・衝突（大小無視を含む）・進捗・ルート確保量の決定は走査側の 1 か所にあり、ZIP・CORFS・結合は「ディレクトリの直下に何があるか」だけを答える。
  - 判定: 拡張子（大小無視。`.zip` / `.corfs`、拡張子の前に名前が無いものは対象外）で候補にし、先頭のマジックナンバー（ZIP は `PK\x03\x04` か空の ZIP の `PK\x05\x06`、
    CORFS はヘッダーのマジック）で確かめる。拡張子が合って中身が違えばエラー。
  - 入れ子の深さの上限は 8（ファイルシステム上の入れ物が 1）。各段で入れ物の一時的な複製を持ちうるので、一時領域の使用量を 1 本の経路上の大きさの和に抑えるため、
    また自分自身を含む ZIP で止まらなくなるのを防ぐため。入れ子の入れ物は一時ファイル（`TMPDIR` / `TMP` / `TEMP`）に取り出してから開き、使い終わると消す。
  - ZIP: 中央ディレクトリ（ZIP64 を含む）を CLI 内の小さな読み出し（`crates/corfs-cli/src/zip.rs`。依存は `flate2` と `crc32fast`）で読む。
    `zip` クレートを使わないのは、同名のエントリーの先の方を黙って捨て、UTF-8 でない名前を CP437 として読み替えるため（重複や化けた名前をエラーにできない）。
    無圧縮と deflate のみ。伸長した長さと CRC-32 を検査する。暗号化・シンボリックリンク・その他の圧縮方式・不正な名前（`..`、`.`、絶対パス、空の成分、`\`、ドライブ文字、重複、
    ファイルとディレクトリの食い違い）はエラーで、どの入れ物のどの名前かをエラー文に入れる。空ディレクトリのエントリーは空ディレクトリになる。
    名前は UTF-8 として正しければそのまま、そうでなければ `--zip-encoding`（WHATWG のラベル、および `cp932`）で変換し、指定が無ければエラー。
  - CORFS: 中のアーカイブを開き、ディレクトリごとに `read_dir` で列挙する。各ファイルは CRC-32C を確かめてから格納する（ローカルの読み出しは検査しないため）。
  - 重複排除・ブロックサイズ・大小無視・進捗とキャンセルは従来の仕組みにそのまま載る。
  - テスト（実行して成功）: `--expand` した結果と、同じ内容を手で展開したフォルダーを普通に `pack` した結果が、3 通りの設定（既定、`dedup=archive`、大小無視 + `dedup=directory`）で
    バイト単位で一致すること（無圧縮・deflate・空ディレクトリ・暗黙のディレクトリ・空の ZIP・大文字の拡張子・ZIP64 の記録・CORFS・入れ子 3 段と混在・大小無視）。
    `merge(pack(A), pack(B), …)` と `pack(A ∪ B ∪ …)` のバイト一致（ランダムな木 12 個 × 重複排除 3 通り × 大小 2 通り。2〜4 本と空の入力、共有するディレクトリ、領域ごとのタイル）。
    各エラーで出力と一時ファイルが残らないこと。CP932 の名前（2 バイト目が `\` になる「表」を含む）を持つ ZIP はテスト内で生成する。
- **第 1 段階の制限**: ZIP の目録はメモリに持つ（目録の大きさに比例）。入れ子の入れ物は一時領域を使う。元には戻せない。
  `merge` の入力はローカルのみ（mmap）で、メモリは現在のパス上のディレクトリの一覧の大きさ（`pack_dir` と同じ。エントリー総数には比例しない）。
  `merge` は各ファイルの CRC と、ヘッダーのファイル数と列挙で見つかった数の一致を確かめるが、`verify` の全検査はしない。
  ZIP の Info-ZIP Unicode Path 拡張フィールドは読まない（名前は本体の名前と UTF-8 フラグと `--zip-encoding` で決まる）。
  自己展開形式など、先頭に別のデータが付いた ZIP はマジックナンバーの判定でエラーになる。
- **ファジング**（2026-12-13）: ZIP の読み出し（`fuzz` の `zip`。目録と各エントリーの伸長）を 4 ワーカーで 4 分、約 290 万回。panic・停止しない入力・過大な確保は見つからなかった。
  伸長後の大きさを偽ったエントリー（宣言 1000 バイトで 64 MiB に伸びる deflate、ZIP64 で 2^50 バイトと宣言した 3 バイト）は、宣言を信じた確保をせず、
  宣言を超えた時点・足りなかった時点でエラーになることをテストした。
- **未検証**: 実データの ZIP（各種ツールが作ったもの、4 GiB を超える実際の ZIP64）、大きな目録でのメモリと時間（時間は未計測）。

- **第 2 段階で作ったもの**（2026-12-13）:
  - `corfs pack SRC ARCHIVE --expand pmtiles,mbtiles [--tile-compression keep|decompress]`。第 1 段階の規則（展開先の名前、衝突、拡張子とマジックの判定、入れ子・混在、
    指定した種類だけ）はそのまま。入れ物は `roads.pmtiles` → `roads/` に `header.json`・`metadata.json`・`{z}/{x}/{y}.{拡張子}` を置く。
    `--tile-compression` を種類なしで指定するとエラー。基盤には何も足していない（`PackSource` の上に、ズーム → 列 → タイルの各段の「直下の一覧」を答える形で載せた）。
  - 座標は XYZ（行 0 が上）。PMTiles はそのまま、MBTiles は TMS なので `y = 2^z − 1 − tile_row`。
  - 拡張子: PMTiles のタイル種別 1〜5 を `mvt`・`png`・`jpg`・`webp`・`avif`、MBTiles の `format` の `pbf`・`png`・`jpg`・`webp` を `mvt`・`png`・`jpg`・`webp`
    （`pbf` は PMTiles にそろえて `mvt`）。種別 0・6 以上、`format` が無い・それ以外（`jpeg` や大文字も）はエラー（推測しない）。
  - `metadata.json`: PMTiles は JSON メタデータを内部圧縮だけ解いてそのまま（検査も整形もしない）。MBTiles は metadata 表を名前順の JSON オブジェクトに
    （値は文字列、型の無い列に入った整数・実数は数値。同じ名前の重複・NULL・BLOB はエラー）。
  - `header.json`（PMTiles の `pmtiles show --header-json` の用語に寄せた。キーの順は固定）: `container`（`pmtiles` / `mbtiles`）、`tile_type`（`mvt`・`png`・`jpeg`・`webp`・`avif`）、
    `tile_compression`（格納したタイルの状態: `none`・`gzip`、PMTiles をそのまま格納したときは `br`・`zstd`・`unknown` も）、`minzoom`・`maxzoom`、
    `bounds`（[西, 南, 東, 北]）、`center`（[経度, 緯度, ズーム]）。PMTiles はヘッダーの値。MBTiles の `minzoom`・`maxzoom` は実際のタイルの範囲（無ければ `null`）、
    `bounds`・`center` は metadata から（無ければ `null`、数の並びとして読めなければエラー）。
  - 圧縮の確認: MBTiles は圧縮を記録しないので、空でない最初のタイルが gzip（`1f 8b`）かで決め、全タイルを読むときにそれと同じかを確かめる（食い違えばエラー。空のタイルは対象外）。
    PMTiles もヘッダーが none / gzip と宣言していれば各タイルをそれと照合する。`header.json` が実際と食い違わないようにするため。
    `decompress` は gzip を解く（ストリームで伸長し、全体をメモリに持たない）。brotli・zstd・unknown を `decompress` するとエラー。
  - PMTiles（`crates/corfs-cli/src/pmtiles.rs`、依存は既存の `flate2` のみ）: v3 のみ（v1・v2 は版を名指しでエラー）。ディレクトリの内部圧縮は none と gzip（brotli・zstd はエラー）。
    既製の `pmtiles` クレートを使わないのは、読み出しが非同期（ファイルでも tokio を引き込む）で、現行版が Rust 1.88 を要し、配信向けで不正を拒む作りではないため。
    厳密に読む: 各領域がファイル内、タイルはデータ領域内・リーフはリーフ領域内、ディレクトリの宣言数を実際のバイト数と照合してから確保、伸長後 64 MiB を超えるディレクトリはエラー、
    gzip の後ろの余分なデータ・ディレクトリの余りのバイト・長さ 0 のエントリー・同じ ID・重なる run・順序の乱れ（リーフをまたいでも、同じリーフの二重参照も）・
    ズーム 31 を超える ID・リーフの入れ子が 3 段（公式の JavaScript 版が辿る深さ）を超えるもの・ヘッダーのエントリー数と被アドレス数（0 以外のとき）の不一致はエラー。
    run length は各タイルのパスになる（本体は `dedup=archive` なら 1 つ、`dedup=none` では複製）。
  - MBTiles（`crates/corfs-cli/src/mbtiles.rs`）: `rusqlite` 0.40（`bundled`・`cache`、MIT。SQLite はパブリックドメイン）を `corfs-cli` の cargo feature `mbtiles` にし、既定で有効にした
    （CLI は既に `ring` で C コンパイラーを要するので要件は増えず、Rust 1.85 でビルドでき、CI の 3 OS で通る。無効にしたビルドでは `--expand mbtiles` が理由を示してエラー）。
    リリースビルドの実行ファイルは macOS arm64 で 4.49 MB → 6.41 MB（+1.9 MB）。SQLite のコンパイルで初回のビルドが十数秒延びる（開発機で 1 回見ただけの目安で、計測ではない）。
    `file:` URI の `mode=ro&immutable=1` で開く（入力に書かず、`-wal`・`-shm` を作らず、ロックも取らない）。そのため、隣に空でない `-wal`・`-journal` があれば
    （本体に入っていない変更がありうるので）エラーにする。読むのは `tiles`（表またはビュー）と `metadata` のみ。
    ズームが 0〜31 の整数でない・NULL、列・行が `0..2^z` の外・NULL、`tile_data` が NULL・BLOB でない、同じ (z, x, y) の重複はエラー。
  - メモリ: 目録はメモリに持つ。PMTiles は全ディレクトリのエントリーを 1 件 24 バイトで保持し（run はまとめたまま）、ズームレベルに入ったときだけ、そのレベルの全タイルを
    1 タイル 12 バイトの表（列・行・エントリー番号）にして列・行の順に並べる（走査がそのレベルを出ると解放）。MBTiles は後者だけ（タイルの本体は 1 枚ずつ SQLite から読む）。
    ほかに 1 列分の名前の一覧。小さな PMTiles でも run length で膨大なタイル数を表せるので、表の確保に失敗すればエラーにする（中断しない）。
  - テスト（`crates/corfs-cli/tests/expand_tiles.rs`、実行して成功）: `pmtiles` クレート 0.16（Rust 1.85 でビルドできる最後の版）で書いた PMTiles（複数ズーム、run、内部圧縮 none / gzip、
    タイル圧縮 none / gzip、5 種別、空）と、テスト内で作った MBTiles（表とビュー、`format` の 4 種、gzip / 無圧縮の pbf、metadata の無い項目、空）を含むフォルダーの `--expand` が、
    手で展開したフォルダーの `pack` と、3 通りの設定 × `keep`・`decompress` でバイト一致すること（大文字の拡張子、ZIP の中の PMTiles・MBTiles、ZIP・ファイルとの混在を含む）。
    リーフディレクトリは、公式の Python 実装（`pmtiles` 3.8.2）で作った固定のファイル（`tests/data/leaves.pmtiles`、27 KB、作り方は同じ場所の `leaves.py`）で、
    22,845 枚の中身と座標を作り方の規則と突き合わせる（`pmtiles` 0.16 はリーフを誤って書くため。そのファイルが拒まれることもテストした）。
    手で書いた PMTiles で、隣接オフセットの省略、リーフ 3 段（可）と 4 段・自己参照（不可）、v2・v4、brotli のディレクトリ、未知の種別、切れたディレクトリ、範囲外のデータ・リーフ・領域、
    重なる run、ポインターより前から始まるリーフ、ヘッダーの数の不一致、壊れた gzip。伸長後 100 MiB のディレクトリと 2^60 件の宣言は確保せずにエラー、64 MiB に伸びるタイルは
    バッファーせずに格納できること。MBTiles で TMS → XYZ、WAL モードのデータベースを読んでも入力のバイトもディレクトリの中身も変わらないこと、空でない `-wal` のエラー、
    重複・範囲外・負・NULL・型違い・`format` の欠落と未知・metadata の重複・`bounds` の不正・`tiles` の欠落・gzip と無圧縮の混在。宣言と中身の圧縮の食い違い、brotli のタイル
    （`keep` は可で `header.json` が `br`、`decompress` は不可）、拡張子と中身の不一致、衝突。各エラーで出力と一時ファイルが残らないこと（ZIP の中に入れた場合も）。
    feature なしのビルドで `--expand mbtiles` のエラー（CI の Linux で feature なしのテストも走らせる）。
- **第 2 段階の制限**: 元には戻せない（元の PMTiles・MBTiles のバイト列は出てこない）。展開するとタイルごとにインデックスのエントリーができ、管理情報が増える（上の留意点）。
  PMTiles の v1・v2、brotli・zstd のディレクトリ、MBTiles の `tiles`・`metadata` 以外の表（UTFGrid など）は扱わない。ZIP の中の MBTiles は隣の `-wal` を確かめない（一時ファイルに取り出したものだけを開く）。
  `pmtiles` 0.16 以前の Rust 版で作ったリーフのあるファイルは、ヘッダーのリーフ領域の長さが 0 なので拒む（新しい `pmtiles` クレートの読み出しも同じ検査で拒む）。
- **ファジング**（2026-12-13）: PMTiles の読み出し（`fuzz` の `pmtiles`。ヘッダー、全ディレクトリ、メタデータ、タイル）を 4 ワーカーで 5 分、約 360 万回。
  panic・停止しない入力・過大な確保は見つからなかった（`docs/design.md` 9 節）。
- **未検証**: 実データの PMTiles・MBTiles（planetiler・tippecanoe・go-pmtiles・GDAL などが作ったもの、億の桁のタイル）でのメモリと時間（時間は未計測）、
  ネットワーク上の MBTiles（SQLite の immutable はファイルが変わらない前提）。

- **何を**: フォルダーをパックするとき、その中にある入れ物（ZIP、CORFS、PMTiles、MBTiles、tar）を入れ物のまま格納せず、中身を展開して 1 つの CORFS にまとめる。
  入れ子（入れ物の中の入れ物）と種類の混在を許す。目的は運用の単位を 1 ファイルにすること（例: ベクタータイルの PMTiles とフォント・スプライトのファイルを 1 つに。
  各フォルダーにある ZIP をまとめて 1 つに）。複数の CORFS を 1 つに結合する用途も兼ねる（領域ごとに作ったアーカイブの再統合。`corfs merge`）。1 つの入れ物を 1 つの CORFS に変換する従来の案（`corfs import`）はこの特別な場合。
- **決めたこと**:
  1. 展開先は入れ物の拡張子を外した名前のディレクトリ（`tokyo/roads.zip` → `tokyo/roads/…`）。同名のファイルやディレクトリが既にあればエラーで止める。
  2. 展開する種類は明示的に指定する（例: `corfs pack --expand zip,pmtiles,corfs`。構文は実装時に確定）。指定が無ければ今までどおり入れ物のまま格納する。
     ZIP 形式のまま読まれるべきファイル（`.docx`、`.kmz`、`.jar`、圧縮シェープなど）があるため。
  3. PMTiles・MBTiles のタイルは `{z}/{x}/{y}.{拡張子}`（拡張子はヘッダーのタイル種別から）、メタデータは `metadata.json`。
     タイル内部の圧縮（gzip など）の扱いは指定可能にし、既定は「そのまま」。
  4. ZIP のファイル名の文字コードは指定可能にする。指定が無く UTF-8 でもない名前はエラー（化けた名前で格納しない）。
  5. 不正な名前（`..`、絶対パス、重複、大小無視で作る場合の大小違い）は飛ばさずエラー。
  6. ZIP や PMTiles を読む依存は基盤（`corfs`、`corfs-core`）に入れず、CLI 側または取り込み専用のクレートに置く。
  7. 元には戻せない（`extract` で出てくるのは展開後のツリーで、元の入れ物ではない）ことを仕様として明記する。
- **留意点**: ライターはキー順の入力を要求する。入れ物の中身は出力では 1 つのディレクトリ配下にまとまるので、入力をキー順にたどり、
  入れ物に出会ったらその目録を並べ替えて順に追加すればよい（メモリは目録の大きさに比例）。ZIP・MBTiles・PMTiles・CORFS は目録からランダム読み出しできる。
  圧縮されて格納された入れ子は位置指定で読めないので、一時領域に取り出す。tar は目録が無いので、一度走査して位置を集めてから読む（シーク可能な入力に限る）。
  圧縮されたエントリーは伸長して格納する（CORFS は無圧縮）。
  PMTiles を展開すると管理情報が増える（`docs/benchmark-compare.md` のデータセット A で、インデックスの 1 ファイルあたり CORFS 28.30 B、PMTiles 1.39 B）。
  本体は重複排除（`dedup=archive`）が効く（同データでは格納された本体が PMTiles の重複排除ありと同じ大きさ）。
- **段階**: (1) ZIP と CORFS（入れ子・混在を含む）（済）、(2) PMTiles と MBTiles（済）、(3) tar。
- **範囲**: 取り込みのみ。他形式への書き出しは `extract` 後に既存ツールで行えるので作らない。
- **関連**: 入力パスとアーカイブ内パスを分ける `corfs pack --files-from`（「アーカイブ内パス ↔ 入力パス」の一覧から作る。規則で分ける外部の道具向け）は未着手。必要になってから検討する。

## 10. CORFS コレクション（複数アーカイブを 1 つとして読む）（削除した）

2026-12-13 に仕様（`spec/collection.md`）・読み出し側（Rust・C ABI・C++・.NET・Python・ビューアー）・CLI（`corfs collection`）を実装し、
2026-12-17 に仕様・実装ともに削除した（#13）。理由と再び足す場合の条件は `docs/design.md` 7 節、当時の設計と計数は `git log`（削除の前のコミット）にある。

- 複数のアーカイブに分けるのは `corfs pack --split-depth`（深さで割ったアーカイブを作るだけ。マニフェストは作らない）。
  どのアーカイブを開くかはアプリがパスやタイル座標から決める（`docs/split-archives.md`）。統合は `corfs merge`。
- コレクションとともに削除したもの: 開いたアーカイブの LRU、複数のアーカイブで共有するブロックキャッシュ、`RemoteOptions::for_collection`（先読み 16 KiB）、
  `RemoteOptions::open_prefix_bytes`（Python の `prefix_bytes`）、マニフェストのファジングのターゲット。

## フォーマット凍結前に判断したこと（済）

version 1 は 2026-12-30 に凍結した（保証範囲は `spec/format.md` の冒頭）。その前に次を決めた。

- 位置情報（固定 20 バイト）の差分・可変長符号化: **採らない**（2026-12-30 確定）。インデックスは約 45% 減る見込みだが、エントリーが隣接エントリーに依存する。
  実データ 2 組（`docs/benchmark.md` の C 節）でもインデックスは最大の組で 502 MB と、メモリに収まる大きさで、減る量はアーカイブ全体の約 0.17% だった。
  想定規模（数億ファイル・サーバー用途）でも、インデックスは 3 億ファイルで約 8.6 GB（推定）とサーバーのメモリ（ページキャッシュ）に収まり、
  節約できる約 3.5 GB（推定）は、フォーマットの中心部分を可変長・隣接依存にする代償に見合わない。
  再検討の条件（採るなら版を上げる）: (a) メモリが数 GB のコンテナやサーバーレス環境でローカル読み出しをする、(b) 1 台で多数の大規模アーカイブを同時に開く、
  (c) 実データでの計測でインデックスがページキャッシュから溢れ、検索がディスク読み出しに支配されることが確認された。
  いずれかに当てはまった場合は、実データのサイズ分布と重複排除率で PoC を行ってから決める。
- インデックスブロックの既定サイズ: **64 KiB のまま**（2026-12-30、実データでの計数で確認）。ライターの設定なので、凍結後も変えられる。
- 本体の 2×2 メッシュ単位の配置: **採らない**。実データでの計数で、リクエスト数は全ファイルを読むときに増え、1 レイヤーでは変わらなかった（同 C 節）。
- Linux での実データの検証: **凍結の条件にしない**。CI の Linux で合成データのテストとテストベクタが通っている。

## Linux の検証環境が用意できたら測ること

- **musl（Alpine 系コンテナ）でのマルチスレッド検索と、mimalloc の効果。** サーバーを musl 系コンテナで動かす可能性がある（2026-12-12）。
  musl の標準アロケーターはマルチスレッドで遅いことで知られ、検索は 1 回につき 1 回の小さな確保をする。
  測るもの: glibc / musl / musl + mimalloc それぞれでの検索のみ・ランダム読み出し（1 スレッドと全コア）、リモート読み出し、`pack`。
  結果に応じて (a) 何もしない、(b) 実行ファイル（CLI 等）で mimalloc を既定にする、(c) 呼び出し側がバッファを渡せる検索 API を足して確保を無くす、のいずれかを選ぶ。
  ライブラリ（`corfs-core` / `corfs`）にアロケーターを持ち込むことはしない。利用者のアプリケーションが選ぶものだからである。
