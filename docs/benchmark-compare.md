# 他形式との比較ベンチマーク結果

計画: `docs/benchmark-compare-plan.md`。ベンチマーク本体: `benchmarks/compare/`（`corfs-compare`、ルートの workspace の外で独自の `Cargo.lock` を持つ）。
乱数列・checksum・rusage・出力の形式は `corfs-benchmarks` と同じコード（`benchmarks/src/common.rs`）を使う。

状態: **Phase 1 の手順 1〜4 まで**（2026-12-12）。手順 3（同じバイト列の確認）と手順 4（容量）は計数なので実行済み。
時間を測る手順 5〜6 はコードだけ用意し、**未測定**である。表の数値はすべて実測の計数で、推定値は「推定値」と書いた箇所にだけ置く。

## 測定条件

| 項目 | 値 |
|---|---|
| マシン | 未記入（時間の計測時に記入。`docs/benchmark.md` と同じ開発機の予定） |
| OS / Rust | 未記入（手順 3・4 の計数は rustc 1.100.1、`--release`） |
| ライブラリ | 未記入（計測時のコミット） |
| CORFS | `corfs`（path 依存）。読み出しは `Archive`（mmap） |
| ZIP | `zip` 8.6.0、`default-features = false`、無圧縮 (Stored)、ZIP64。作り方は `corfs-benchmarks zip` と同じ（出力はバイト単位で一致） |
| SQLite | `rusqlite` 0.44.0（`default-features = false`、`bundled` + `blob`）、`libsqlite3-sys` 0.41.0、同梱の SQLite 3.55.0（2026-12-07）。コンパイル時の設定は `libsqlite3-sys` の既定（`SQLITE_ENABLE_DBSTAT_VTAB`、`SQLITE_THREADSAFE=1` など。`SQLITE_MAX_LENGTH` は既定の 1,000,000,000） |
| PMTiles | `pmtiles` 0.28.1（`default-features = false`、`write` + `iter`。tokio を引き込まない）。`bytes` 1.12.2、`memmap2` 0.9.12 |
| ページキャッシュ | `purge` に sudo が要るため削除できない。**cold は測らない**。「warm」= 同じプロセス内で直前に全データを 1 回読んだ状態 |

依存が要求する Rust の版: `rusqlite` 1.89、`libsqlite3-sys` / `pmtiles` / `zip` 1.88（`corfs-compare` の `rust-version` は 1.89）。

データセット A は `docs/benchmark.md` と同じ生成器（`corfs-benchmarks gen`）で作った: `tiles/{z}/{x}/{y}.png`、z0〜z8、87,381 ファイル、本体 260,731,408 B、ディレクトリ 521 個。
空白タイル（3 種類の同一内容）が 27,280 個ある。

### 各方式の作り方

| 方式 | 作り方 |
|---|---|
| CORFS | `pack_dir`（重複排除 none / directory / archive）。メモリ上のデータからは `ArchiveWriter` に同じ順で渡し、ルートの予約も `pack_dir` と同じ見積もりにする（出力はバイト単位で一致） |
| ZIP | 上記。`pack_dir` と同じ順序 |
| SQLite 方式 A | `CREATE TABLE files (path TEXT PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID` |
| SQLite 方式 B | `CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, data BLOB NOT NULL)` |
| SQLite 整数キー | `CREATE TABLE tiles (id INTEGER PRIMARY KEY, data BLOB NOT NULL)`。`id = z << 48 \| x << 24 \| y`（シフトと OR で計算も逆算もでき、順序は z、x、y の数値順。PMTiles の Hilbert 順は配置の問題なので Phase 3 で扱う） |
| PMTiles | タイル ID（Hilbert）順に `add_tile`（clustered になる）。`TileType::Png` でタイル本体は無圧縮のまま、ディレクトリとメタデータはライブラリ既定の gzip。重複排除ありはライブラリ既定（内容の 128 ビットハッシュ）、なしは全タイルにキーを渡さない（`dedup_by_key` + `None`） |

SQLite の構築は、ページサイズを指定（`PAGE`、既定 4096）し、`journal_mode=OFF`・`synchronous=OFF`・単一トランザクション・キー順の入力で挿入し、閉じた後にファイルを 1 回 fsync する。
方式 A・B はパスのバイト順（`pack_dir` の順はデータセット A ではこれと一致し、構築時に検査する）、整数キーは id 順に入れる。
全方式とも fsync を含む（`pack_dir` と ZIP は従来から fsync 込み）。
構築時間は「ツリーから」（ファイルの読み込みを含む）と「メモリ上のデータから」（`SOURCE=mem`、先に全ファイルを読み込み、書き出しだけを測る）を分けて測る。

### 読み出しの設定

| 方式 | 設定 |
|---|---|
| SQLite | `file:...?immutable=1` の URI で読み取り専用・`SQLITE_OPEN_NO_MUTEX`。Prepared Statement は接続ごとに 1 回だけ作って再利用する。`PRAGMA mmap_size` は `SQLITE_MMAP`（バイト、既定 0 = mmap なし）、ページキャッシュは既定（`cache_size=-2000`） |
| SQLite 方式 B の BLOB I/O | パスから `SELECT id` で行 ID を引き、1 つの `sqlite3_blob` を `sqlite3_blob_reopen` でその行に移して読む |
| PMTiles（file） | ライブラリ既定の `PmTilesReader::new_with_path`: `pread` で読み出しごとに新しいバッファを確保、ディレクトリキャッシュなし |
| PMTiles（mmap） | ファイルを mmap して `Bytes` として渡す（読み出しはスライスで、コピーしない）+ `HashMapCache`（ディレクトリキャッシュ） |
| マルチスレッド | CORFS はスレッドごとに `Archive` を複製（同じ mmap を共有）、PMTiles は 1 つのリーダーを共有、SQLite と ZIP はスレッドごとに独立に開く。各スレッドが開き終えてから時間を測り始める |

### 読み出しの 4 段階（計画書 2 節）

方式が対応しない段は出力しない（表では空欄）。段 3・4 は、方式に検査の有無があれば両方を測る（`check=on` / `check=off`）。

| 方式 | 1. 存在の確認 | 2. 参照・ハンドル | 3. 全バイト（checksum） | 4. 呼び出し側のバッファへコピー | 本体の検査（`check=on`） |
|---|---|---|---|---|---|
| 通常ファイル | `fs::metadata` | `File::open` + 長さ | 開いて 64 KiB のバッファで読む | 開いて再利用する `Vec` に `read_to_end` | なし |
| CORFS | `metadata` | `get`（mmap のスライス） | `get` のスライスを直接 | スライスを `Vec` にコピー | CRC-32C を計算する（比較はしない。ローカルの `get` は検査しないため、計算のコストを見る） |
| ZIP | `index_for_name` | `by_index_with_options`（ローカルヘッダーを読む） | 64 KiB のバッファで読む | `read_to_end` | ライブラリ既定の CRC-32 の照合。`check=off` は `ignore_crc32` |
| SQLite A / B / 整数キー | `SELECT 1 ... WHERE key = ?` | `SELECT data ...` の値を借用（長さだけ使う） | 借用した値を直接 | 値を `Vec` にコピー | なし |
| SQLite B（BLOB I/O） | — | `SELECT id` + `sqlite3_blob_reopen` | 64 KiB のバッファで読む | 長さ分の `Vec` に `read_at_exact` | なし |
| PMTiles（file / mmap） | —（本体を読まずに検索する API が無い） | `get_tile`（`Bytes`） | `Bytes` を直接 | `Vec` にコピー | なし |

SQLite の段 2 は、行に進んだ時点で SQLite が値を用意する（オーバーフローページにまたがる値は SQLite 内部のバッファに組み立てられる）ので、本体に触れないハンドルではない。
PMTiles（file）の段 2 も、ライブラリが本体を読んで新しいバッファに入れた後の値である。

その他の項目:

| 項目 | 内容 |
|---|---|
| 不在検索 | 通常ファイル・CORFS・ZIP・SQLite A / B は拡張子を `.webp` に変えたパス（同じディレクトリ）。PMTiles と SQLite 整数キーは z9 のタイル（データセット A は z8 までの完全なピラミッドで欠落が無いため）。意味が違うので並べるときに注記する |
| 逐次 | 全ファイルを格納順に読み、checksum を取る。3 回のうち 1 回目がプロセス内の暖機。PMTiles はライブラリがタイル ID でしか読めないので、`entries()` の順に 1 タイルずつ `get_tile` する（検索を含む）。SQLite は `SELECT data FROM ...` の全行、BLOB I/O は行 ID 1〜N を順に |
| 全件列挙 | 本体を読まずに全キーを取り出す。CORFS は `entries()`、ZIP は中央ディレクトリの名前（メモリ上）、SQLite は `SELECT path`（方式 B は索引）/ `SELECT id`、PMTiles は `entries()` のタイル ID、通常ファイルはディレクトリの走査 |
| ディレクトリ一覧 | `tiles`（9 件）、`tiles/8`（子ディレクトリ 256、配下のファイル 65,536）、`tiles/8/128`（ファイル 256）。「直下のみ」は通常ファイルと CORFS、「配下の全件」（ファイル数）は通常ファイル・CORFS・SQLite A / B（パスの範囲 `>= 'dir/' AND < 'dir0'`）。SQLite で直下だけを返すには列か表の追加が要る。ZIP・PMTiles・整数キーは対象外 |
| マルチスレッド | 段 3（`check=off`）を 1 / 2 / 4 / 6 スレッドで、総読み出し回数を固定して測る |

## 手順 3: 同じバイト列の確認（実測）

ツリーの全ファイルを `pack_dir` の順に、方式ごとのリーダーでパス（またはタイル座標）から 1 つずつ読み、各ファイルの長さと本体を続けた CRC-32C と、バイトの合計をツリーと比べた。
あわせて、方式の列挙（全件列挙、BLOB I/O は行 ID の走査）が 87,381 件であることを確かめた。

| 対象 | ファイル | バイト | バイトの合計 | CRC-32C | 列挙 |
|---|---|---|---|---|---|
| ツリー | 87,381 | 260,731,408 | 33,242,397,227 | `92f7c895` | — |
| 通常ファイル、CORFS（none / directory / archive）、ZIP、SQLite A / B / B の BLOB I/O / 整数キー（4 KiB ページ）、PMTiles 重複排除あり / なし（file / mmap の両方） | 87,381 | 260,731,408 | 33,242,397,227 | `92f7c895` | 87,381 |

全方式が一致した（`check all_match=true`）。
加えて、比較用バイナリで作った CORFS（none）と ZIP は `corfs-benchmarks pack` / `zip` の出力と、メモリ上のデータから作った CORFS（none / archive）・ZIP・PMTiles（重複排除あり）・SQLite 方式 B はツリーから作ったものと、それぞれ `cmp` でバイト単位で一致した。
読み出しの動作確認（各方式 100 回）では、全方式・全段の checksum が同じ値になり、乱数列は `corfs-benchmarks read` と同じだった（同じ 100 回の合計が一致）。

## 手順 4: 容量（実測の計数）

管理情報 = 全体 − 格納された本体。重複排除する方式では格納された本体が元の本体（260,731,408 B）より小さい。

| 方式 | 全体 | 格納された本体 | 管理情報 | 管理情報 / ファイル | 内訳 |
|---|---|---|---|---|---|
| CORFS dedup=none | 263,205,559 | 260,731,408 | 2,474,151 | 28.31 | インデックス 2,472,694（ルート 1,275、ブロック 38）、ヘッダー 64、ルートの予約の残り 1,393 |
| CORFS dedup=directory | 250,603,439 | 248,129,288 | 2,474,151 | 28.31 | 同上 |
| CORFS dedup=archive | 250,006,819 | 247,532,668 | 2,474,151 | 28.31 | 同上 |
| ZIP（Stored） | 270,497,316 | 260,731,408 | 9,765,908 | 111.76 | ローカルヘッダー、中央ディレクトリ（ZIP64） |
| PMTiles 重複排除あり | 247,670,402 | 247,532,668 | 137,734 | 1.58 | ヘッダー 127、ルート 88、リーフ 121,328、メタデータ 22、未使用 16,169。エントリー 60,476、格納タイル 60,104 |
| PMTiles 重複排除なし | 260,867,672 | 260,731,408 | 136,264 | 1.56 | ヘッダー 127、ルート 78、リーフ 119,858、メタデータ 22、未使用 16,179。エントリー 87,381 |

インデックスだけ（CORFS はインデックス、PMTiles はルート + リーフ）の 1 ファイル当たり: CORFS 28.30 B、PMTiles 1.39 B（重複排除あり）/ 1.37 B（なし）。
PMTiles の「未使用」は、ライターがヘッダーとルートのために先頭に確保する 16 KiB の残りである。
PMTiles の重複排除ありと CORFS dedup=archive は、格納された本体が同じ（247,532,668 B。どちらもアーカイブ全体で同一内容を 1 つにする）。

SQLite（全体は `ls` の大きさ、ページの内訳は `dbstat`。空きページは 0）:

| スキーマ | ページ | 全体 | 管理情報 | 管理情報 / ファイル | オーバーフローページ（うち未使用のバイト） | 備考 |
|---|---|---|---|---|---|---|
| A（WITHOUT ROWID） | 4 KiB | 373,882,880 | 113,151,472 | 1,294.92 | 79,016（105,981,615） | |
| A | 16 KiB | 508,706,816 | 247,975,408 | 2,837.86 | 21,600（232,727,995） | |
| A | 64 KiB | 339,214,336 | 78,482,928 | 898.17 | 1,000（51,183,959） | |
| B（ROWID + UNIQUE） | 4 KiB | 309,862,400 | 49,130,992 | 562.26 | 32,084（1,198,718） | 索引 648 ページ = 2,654,208 B |
| B | 16 KiB | 316,686,336 | 55,954,928 | 640.36 | 1,114（415,127） | 索引 162 ページ = 2,654,208 B |
| B | 64 KiB | 282,066,944 | 21,335,536 | 244.17 | 2（0） | 索引 41 ページ = 2,686,976 B |
| 整数キー | 4 KiB | 306,327,552 | 45,596,144 | 521.81 | 31,912（1,195,202） | |
| 整数キー | 16 KiB | 312,508,416 | 51,777,008 | 592.54 | 1,111（415,976） | |
| 整数キー | 64 KiB | 278,003,712 | 17,272,304 | 197.67 | 2（0） | |

方式 B・整数キーの管理情報の大半は表の葉ページの未使用領域である（`dbstat` の unused: B は 4 KiB で 41,682,272 B、16 KiB で 49,917,987 B、64 KiB で 15,881,606 B）。

### SQLite の仕様の確認（同梱の SQLite 3.55.0 のソース）

- 行がページ内に置ける最大の長さ: WITHOUT ROWID の表は索引と同じ B-tree で、`maxLocal = (usable − 12) × 64 / 255 − 23`（4 KiB で 1,002 B、16 KiB で 4,086 B、64 KiB で 16,422 B）。
  ROWID の表の葉は `maxLeaf = usable − 35`（4 KiB で 4,061 B、16 KiB で 16,349 B、64 KiB で 65,501 B）。超えた分はオーバーフローページに回る。
  計画書 3 節 1 の「4 KiB ページで約 1 KB」（未確認）は、この式で確かめられた（行全体の長さなので、パスの分だけ本体に使える長さは短い）。
- BLOB の上限: `SQLITE_MAX_LENGTH` の既定は 1,000,000,000 B（`libsqlite3-sys` の同梱ビルドも変えていない）。1 GiB（1,073,741,824 B）はこれを超えるので、既定のビルドでは格納できない。
  ハードの上限は 2³¹ − 1 で、コンパイル時に引き上げられる（計画書 3 節 6 の「未確認」はこれで確かめられた。実際に格納を試してはいない）。

## 時間（未測定）

以下は枠だけで、値は計測時に入れる（計画書 5 節の手順 5〜6）。

### 予備測定: SQLite の設定（手順 5）

| スキーマ | ページ | `mmap_size` | 段 3 1 スレッド | 段 3 6 スレッド | 逐次 |
|---|---|---|---|---|---|
| B | 4 / 16 / 64 KiB | 0 / 1 GiB | 未測定 | 未測定 | 未測定 |

### 構築（ツリーから / メモリ上のデータから）

| 方式 | ツリーから | メモリから | ピーク RSS |
|---|---|---|---|
| CORFS none / directory / archive | 未測定 | 未測定 | 未測定 |
| ZIP | 未測定 | 未測定 | 未測定 |
| SQLite A / B / 整数キー | 未測定 | 未測定 | 未測定 |
| PMTiles 重複排除あり / なし | 未測定 | 未測定 | 未測定 |

### オープン、読み出し、検索

| 処理 | 通常ファイル | CORFS | ZIP | SQLite A | SQLite B | SQLite B BLOB | SQLite 整数キー | PMTiles file | PMTiles mmap |
|---|---|---|---|---|---|---|---|---|---|
| オープン（中央値 / 初回 / RSS） | | 未測定 | 未測定 | 未測定 | 未測定 | | 未測定 | 未測定 | 未測定 |
| 1. 存在の確認 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | | 未測定 | | |
| 2. 参照・ハンドル | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 |
| 3. 全バイト（検査なし / あり） | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 |
| 4. コピー（検査なし / あり） | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 |
| 不在検索 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | | 未測定（z9） | 未測定（z9） | 未測定（z9） |
| 逐次（warm） | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 |
| 全件列挙 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | | 未測定 | 未測定 | 未測定 |

### ディレクトリ一覧

| ディレクトリ | 通常ファイル（直下 / 配下） | CORFS（直下 / 配下） | SQLite A（配下） | SQLite B（配下） |
|---|---|---|---|---|
| `tiles` | 未測定 | 未測定 | 未測定 | 未測定 |
| `tiles/8` | 未測定 | 未測定 | 未測定 | 未測定 |
| `tiles/8/128` | 未測定 | 未測定 | 未測定 | 未測定 |

### マルチスレッド（段 3、合計 reads/s）

| スレッド数 | 1 | 2 | 4 | 6 |
|---|---|---|---|---|
| 各方式 | 未測定 | 未測定 | 未測定 | 未測定 |

## 再現手順

```sh
cargo build --release -p corfs-benchmarks
(cd benchmarks/compare && cargo build --release)
X=target/release/corfs-benchmarks
C=benchmarks/compare/target/release/corfs-compare
D=/path/to/scratch   # 手順 3・4 で最大約 3 GB（SQLite を 1 つずつ作って消す場合）

$X gen $D/tree

# 手順 2: 構築（SOURCE=mem でメモリ上のデータから。PAGE は SQLite のページサイズ）
for d in none directory archive; do /usr/bin/time -l $C build corfs-$d $D/tree $D/$d.corfs; done
/usr/bin/time -l $C build zip $D/tree $D/stored.zip
/usr/bin/time -l $C build pmtiles $D/tree $D/dedup.pmtiles
/usr/bin/time -l $C build pmtiles-nodedup $D/tree $D/nodedup.pmtiles
for s in a b int; do PAGE=4096 /usr/bin/time -l $C build sqlite-$s $D/tree $D/$s-4k.db; done
SOURCE=mem $C build corfs-none $D/tree $D/none-mem.corfs; cmp $D/none.corfs $D/none-mem.corfs

# 手順 3: 同じバイト列の確認
$C check $D/tree plain corfs=$D/none.corfs corfs=$D/directory.corfs corfs=$D/archive.corfs zip=$D/stored.zip \
  sqlite-a=$D/a-4k.db sqlite-b=$D/b-4k.db sqlite-b-blob=$D/b-4k.db sqlite-int=$D/int-4k.db \
  pmtiles-file=$D/dedup.pmtiles pmtiles-mmap=$D/dedup.pmtiles pmtiles-file=$D/nodedup.pmtiles pmtiles-mmap=$D/nodedup.pmtiles

# 手順 4: 容量（SQLite は 3 スキーマ × 3 ページサイズを 1 つずつ作って測り、消す）
$C size $D/tree corfs=$D/none.corfs corfs=$D/directory.corfs corfs=$D/archive.corfs zip=$D/stored.zip \
  pmtiles-file=$D/dedup.pmtiles pmtiles-file=$D/nodedup.pmtiles
for p in 16384 65536; do for s in a b int; do
  PAGE=$p $C build sqlite-$s $D/tree $D/$s-$p.db; $C size $D/tree sqlite-$s=$D/$s-$p.db; rm $D/$s-$p.db
done; done
```

時間の計測（手順 5〜6。**利用者に声をかけ、他のアプリを止めてから実行する**）:

```sh
# 手順 5: SQLite の予備測定（方式 B。ページサイズごとに作り、mmap なし / 1 GiB）
for p in 4096 16384 65536; do
  PAGE=$p $C build sqlite-b $D/tree $D/b-$p.db
  for m in 0 1073741824; do SQLITE_MMAP=$m $C read $D/tree sqlite-b $D/b-$p.db 300000; done
done

# 手順 6: 本測定。方式を交互に 3 プロセスずつ（1 プロセス 1 方式。最初の逐次の走査がそのプロセスの暖機）
P=4096; M=0   # 手順 5 で選んだページサイズと mmap_size
for r in 1 2 3; do
  for kf in plain:- corfs:none.corfs zip:stored.zip sqlite-a:a-$P.db sqlite-b:b-$P.db sqlite-b-blob:b-$P.db \
            sqlite-int:int-$P.db pmtiles-file:dedup.pmtiles pmtiles-mmap:dedup.pmtiles; do
    SQLITE_MMAP=$M /usr/bin/time -l $C read $D/tree ${kf%%:*} $D/${kf#*:} 300000
  done
done
for kf in corfs:none.corfs zip:stored.zip sqlite-a:a-$P.db sqlite-b:b-$P.db sqlite-int:int-$P.db \
          pmtiles-file:dedup.pmtiles pmtiles-mmap:dedup.pmtiles; do
  SQLITE_MMAP=$M $C open ${kf%%:*} $D/${kf#*:}
done
# 構築時間: 上の build を、ツリーから・SOURCE=mem で、方式を交互に 3 回ずつ
```

見込み（推定値。実行していない）: 読み出し 1 プロセスは、データの走査 3〜6 回と 30 万回 × 段の数 × 2 回で、通常ファイルが数分、他の方式は 1 分前後。
手順 6 の読み出し全体（9 方式 × 3 プロセス）で 30〜60 分、手順 5 は 6 プロセスと構築 3 回で 10〜15 分。
ディスクはツリー（`du` で約 470 MB）、CORFS 3 つ（約 760 MB）、ZIP（約 270 MB）、PMTiles 2 つ（約 510 MB）、選んだページサイズの SQLite 3 つ（約 0.9〜1.2 GB）で合計約 3 GB。
SQLite の 9 通りを残すと約 6 GB になる。メモリは、読み出し中に checksum の基準測定の 256 MiB と、mmap した方式ではアーカイブ全体がページキャッシュに載る。

## 未測定事項・制約

- 時間はすべて未測定（上記）。
- cold キャッシュ、メモリ容量を超える完全ランダムアクセス、実ネットワーク、SQLite のリモート読み出し（計画書 4 節）。
- PMTiles の段 1 は API が無いので空欄。PMTiles の逐次はタイルごとに検索を含む。
- 計画書 3 節 3 以降（大規模インデックス、キャッシュミス時の検索、部分読み出し、リモートの計数、地理的局所性）は Phase 2・3 で扱う。
