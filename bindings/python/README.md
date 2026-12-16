# corfs — CORFS を読むための Python パッケージ

CORFS アーカイブ（とコレクション）を Python から読むためのパッケージ。仕様（[`spec/format.md`](../../spec/format.md)、
[`spec/collection.md`](../../spec/collection.md)）だけから書いた**純 Python の独立実装**で、Rust の実装を呼ばない。
必須の依存は無い（標準ライブラリのみ）。Python 3.10 以降。型ヒント付き（`py.typed`）。読み出しだけ（作成・検証・取り出し・差分は CLI の `corfs` を使う）。

- 下位の API（`corfs.Archive`）: ローカル（mmap / 位置指定読み出し）、HTTP(S) の Range、任意の読み出し元、コレクション。
- fsspec がある環境では `corfs://` のファイルシステム（`corfs.fs.CorfsFileSystem`）。pandas などから読める。

## インストール

PyPI には公開していない。リリースの配布物（[Releases](https://github.com/jumboly/corfs/releases) の wheel `corfs-<版>-py3-none-any.whl`）を入れるか、リポジトリから入れる。

```shell
pip install corfs-0.1.1-py3-none-any.whl                 # 配布物の wheel（純 Python なので全 OS で 1 つ）
pip install "corfs-0.1.1-py3-none-any.whl[fsspec,fast]"  # 任意の依存も（下記）
```

```shell
pip install "git+https://github.com/jumboly/corfs#subdirectory=bindings/python"
pip install "corfs[fsspec,fast] @ git+https://github.com/jumboly/corfs#subdirectory=bindings/python"   # fsspec と CRC-32C の C 実装も
```

追加の依存（どれも任意）:

| extra | 入るもの | 効果 |
|---|---|---|
| `fsspec` | `fsspec` | `corfs://` のファイルシステム |
| `fast` | `crc32c` | CRC-32C の C 実装（下記「整合性検査と CRC」）。`google-crc32c` が入っていればそれも使う |

## 下位の API

```python
import corfs

with corfs.Archive.open_mapped("dataset.corfs") as a:   # URL なら Archive.open_url("https://...")
    print(a.file_count, a.case_insensitive)

    data = a.get("map/osaka/roads.shp")                 # bytes。無ければ None（ディレクトリでも None）
    st = a.stat("map/osaka")                            # Stat(kind=Kind.DIR, size=0) / None

    with a.open_file("map/osaka/roads.dbf") as f:       # 読み取り専用・シーク可能（io.RawIOBase）
        header = f.read(32)
        f.seek(-16, 2)
        tail = f.read()
        part = f.read_at(1024, 100)                     # 位置を使わない読み出し

    for e in a.list("map/osaka"):                       # 遅延。巨大なディレクトリでも件数に比例するメモリを使わない
        print(e.name, e.kind, e.size)                   # Entry(name, kind, size)
```

| 名前 | 内容 |
|---|---|
| `Archive.open_mapped(path)` | ローカルのファイルを mmap で開く。最も速い。ローカルディスク向け |
| `Archive.open_unmapped(path)` | ローカルのファイルを位置指定読み出し（`os.pread`、Windows はロック付きの seek + read）で開く。ネットワークファイルシステム向け |
| `Archive.open_url(url, timeout=30.0, headers=None)` | HTTP(S) の Range リクエスト（標準ライブラリの `http.client`。接続を使い回す） |
| `Archive.open_remote(source)` | 任意の読み出し元（`RangeSource`、下記） |
| `Archive.open_collection_mapped(path)` / `_unmapped(path)` / `_url(url)` / `_remote(manifest_bytes, source_for)` | コレクションのマニフェストを開く（下記） |
| `stat(path)` | `Stat(kind, size)` か `None` |
| `get(path)` | ファイルの中身（`bytes`）か `None` |
| `open_file(path)` | `CorfsFile` か `None`。`read`・`seek`・`tell`・`readinto`・`read_at(offset, n)`・`size`・`getbuffer()` |
| `list(dir="", kinds=ListKinds.ALL, after=None)` | 直下の項目を逐次返す。ファイル、次にディレクトリの順で、それぞれキー順 |
| `read_dir(dir="")` | `list` の結果をリストで |
| `stored_path(path)` | 格納されたパス（大文字・小文字を区別しないアーカイブでは小文字にしたもの）か `None` |
| `file_count` / `archive_size` | ヘッダーの値。コレクションでは `None`（数えるには全アーカイブを開く必要があるため） |
| `case_insensitive` | ASCII の大文字・小文字を区別せずに引くか（下記） |
| `collection_rows` | コレクションの行（`Row(path, archive, size, root_crc32c)` のタプル）。単一のアーカイブでは `None` |
| `is_mapped` | `CorfsFile.getbuffer()`（ゼロコピー）が使えるか |
| `close()`・`with` | 閉じる。開いているファイルは自分のアーカイブを保つので、閉じた後も読める |

- パスは `/` 区切りで先頭の `/` なし、`""` がルート。アーカイブに存在しえないパス（`"/a"`・`"a//b"`・`"a/"`・`"."` を含むもの）は単に見つからない。
- 大文字・小文字を区別しないアーカイブ（`corfs pack --ignore-case`）は、パスを小文字にして格納する（ASCII の `A`〜`Z` だけ。`spec/format.md` 6.4）。
  どの綴りで引いても見つかるが、一覧の名前と `stored_path` は小文字で、元の表記は残らない（要るならアーカイブの外に持つ）。
- `list` の順序は仕様の一覧の順序（名前のバイト列の順）。利用者に見せる並びが要るなら並べ替える。`kinds=ListKinds.FILES` / `DIRS` はインデックスのその部分だけを読む。
  `after=entry`（または `(name, kind)`）は、以前の一覧で得た項目の直後から続ける（その項目が今もある必要は無い。名前は位置を表すだけだが、
  空の名前は `ValueError`。`spec/format.md` 6.5）。
  ディレクトリでないパスを一覧すると `NotFoundError`（ファイル・何も無いは反復を始めた時点、パスとして不正なものは呼んだ時点。
  空の一覧にしないのはパスの書き間違いに気づけるようにするためで、仕様 6.5 の定めであり、CLI・C ABI・C++・.NET と同じ）。
- 例外はすべて `CorfsError` の派生で、種類で分かれる: `NotFoundError`（アーカイブやマニフェストのファイルが無い、一覧するディレクトリが無い。`FileNotFoundError` の派生）、
  `CorruptError`（壊れている。`ValueError` の派生）、`UnsupportedVersionError`（未知の版・フラグ）、`CorfsIOError`（OS の読み出し失敗。`OSError` の派生）、
  `RemoteError`（`CorfsIOError` の派生。`status` に HTTP の状態コード）、`UnsupportedError`（書き込み、mmap でないアーカイブのゼロコピー。`NotImplementedError` の派生）、
  `CollectionError`（不正なマニフェスト、行と合わないアーカイブ）。閉じたアーカイブ・ファイルを使うと `ValueError`（`io` の流儀）。

### 開き方の使い分け

ローカルのファイルの開き方は 2 つで、どちらで開くかを名前で選ぶ（ライブラリは置き場所を判定しない。何も付かない `open` は無い）。

- **ローカルディスク**: `open_mapped`。インデックスをマップしたまま引くので速い。開いている間にファイルを変更・切り詰めしないこと（他のプロセスからも）。
- **ネットワークファイルシステム**（NFS・SMB・EFS など）: `open_unmapped`。mmap は通信障害でプロセスが落ちうる（SIGBUS 等）が、位置指定読み出しは例外になる。
  読み方はリモートと同じ（開くときに 1 回、検索ごとに最大 1 ブロック、読み出しごとに 1 回）。
- **HTTP(S)**: `open_url`。開くのは 1 リクエスト（ルートが先頭 64 KiB に無ければ 2）、未キャッシュの `get` はインデックスブロックと本体の 2、ブロックがキャッシュ済みなら 1。
  サーバーは `206 Partial Content` と正しい `Content-Range` を返すこと（Range を無視して 200 を返すサーバーは、全体をダウンロードせずに `RemoteError`）。
  応答の長さ・範囲の食い違い、オブジェクトの長さの変化（途中で差し替えられた）、タイムアウトも `RemoteError`。
  接続は使い回す（同時に読むスレッドの数だけ持つ。アイドル中にサーバーが閉じた接続は張り直す）。リダイレクトは `urllib` と同じく辿る。
  プロキシ（環境変数などから `urllib` が見つけるもの）を通す URL と、利用者情報（`user@host`）を含む URL は `urllib` で読み、接続を使い回さない。
- **その他のストレージ**: `open_remote(source)`。`RangeSource` は次の 3 つのメソッドを持つオブジェクト（`typing.Protocol`。複数のスレッドから同時に呼ばれる）。
  任意で `close()` を持てば、アーカイブが不要になったときに呼ぶ。同梱の実装は `FileSource`・`HttpSource`・`FsspecSource(fs, path)`。

  ```python
  class MySource:
      def read_range(self, offset: int, length: int) -> bytes: ...   # ちょうど length バイト。足りなければ例外
      def read_head(self, length: int) -> bytes: ...                 # 先頭の min(length, 全長) バイト
      def size(self) -> int | None: ...                              # 全長（分からなければ None）
  ```

`open_unmapped`・`open_url`・`open_remote` は `cache_bytes`（インデックスブロックのキャッシュ、既定 64 MiB）と `prefix_bytes`（開くときに先頭を読む量、既定 64 KiB）を受け取る。
また、開いている間ルートテーブルをメモリに持つので、ルートテーブルが `max_root_bytes`（既定 256 MiB。Rust の `RemoteOptions::max_root_bytes` と同じ）より大きいアーカイブは
`CorruptError` で拒否する（`corfs pack`・`merge` はこれを超えると警告する）。`open_mapped` には上限が無い。

### ゼロコピー

`get` は常に `bytes` の複製を返す。mmap のアーカイブで複製を避けたいときは `open_file(path).getbuffer()` が、マップの中を指す読み取り専用の `memoryview` を返す。

- ビューはマップを保持するので、ファイルやアーカイブを閉じた後も有効で、解放済みのメモリを読むことはない。マップが外れるのは、アーカイブとファイルが閉じられ、
  すべてのビューが解放されたとき（`view.release()` か、参照が無くなったとき）。Windows では、それまでアーカイブのファイルを削除できない。
- ファイルの CRC は検査しない（`get` と全体の読み出しは検査する。下記）。mmap でないアーカイブでは `UnsupportedError`。

## コレクション

マニフェスト（`spec/collection.md`）の行に従って、複数のアーカイブを 1 つのアーカイブと同じ `Archive` として読む。マニフェストは CLI の `corfs collection create` で作る。

```python
with corfs.Archive.open_collection_mapped("world.corfs.json") as a:       # 参照はマニフェストのディレクトリからの相対
    data = a.get("map/kinki/osaka/roads.shp")                              # パスを覆う行（高々 1 つ）のアーカイブだけを引く
    print(a.collection_rows)

a = corfs.Archive.open_collection_url("https://example.com/maps/world.corfs.json?sig=...")  # クエリは各アーカイブにも付く
a = corfs.Archive.open_collection_remote(manifest_bytes, lambda ref: MySource(ref))          # 参照の解決は呼び出し側
```

- 行は重ならない（ある行のパスが別の行のパスを覆うマニフェストは、開くときに `CollectionError`）ので、パスの持ち主の行は高々 1 つ。
  行のパスとその祖先はディレクトリ（アーカイブを読まずに答える）。どの行にも覆われないパスは、アーカイブを読まずに「無い」。
  行の祖先の一覧は行が作る名前だけで、アーカイブを読まない。行のパスとその配下の一覧は、持ち主のアーカイブの一覧だけ。
- 大文字・小文字を区別しないコレクションでは、行のパスも小文字に限る（大文字があれば不正）。与えたパスは最初に小文字にしてから引く。
- アーカイブが自分の行の配下（と行へ至るディレクトリ）の外に項目を持つコレクションは不正（仕様 6 節「アーカイブの範囲」）。読み出しはそれを前提にして調べない。
  確かめるのは `corfs collection check`（`corfs collection create` も書いた後に確かめる）。
- 各アーカイブは初めて使うときに開き（同時に使っても 1 回だけ）、行の `size`・`root_crc32c`・大小文字の扱いと照合する。欠けている・合わない・CORFS でないアーカイブは、
  それを使う操作が `CollectionError`（「無い」とは答えない。元の例外は `__cause__`）。失敗は覚えず、次に使うときに開き直す。
- 開いたままにするアーカイブは `max_open_archives`（既定 128）まで。マニフェストの異なるアーカイブがそれ以下なら、使ったものは閉じるまで開いたまま。
  それより多ければ、最近使っていないものから手放し、次に使うときに開き直して照合する（使用中の操作や開いているファイルは、自分のアーカイブを保つ）。
- `_unmapped`・`_url`・`_remote` では、全アーカイブがインデックスブロックのキャッシュ（`cache_bytes`、既定 64 MiB）を共有し、開くときに先頭 16 KiB を読む（`prefix_bytes`）。
  `max_root_bytes`（既定 256 MiB）は各アーカイブのルートテーブルに効き、超えるアーカイブはそれを使う操作が `CollectionError` になる。
- 不正なマニフェストは開くときに `CollectionError`、未知の版は `UnsupportedVersionError`。マニフェストの JSON は仕様 3 節の規則（BOM、重複したメンバー名、孤立サロゲート、
  整数の書き方、16 MiB）どおりに検査する。

## fsspec

fsspec があれば、`corfs` プロトコルがエントリーポイントで登録される。fsspec の `zip` と同じく、入れ物（アーカイブまたはマニフェスト）は `fo=` か連結 URL で指定する。
入れ物はそのファイルシステムの範囲読み出し（`cat_file`）で読むので、全体をダウンロードしない。名前が `.json` で終わる（大小無視）入れ物はコレクションのマニフェストとして開く
（URL ではクエリとフラグメントより前で判定する。`spec/collection.md` 2 節の取り決めで、CLI・ビューアーと同じ）。

```python
import fsspec
import pandas as pd

# 連結 URL（内側のパス :: 入れ物の URL）
df = pd.read_csv("corfs://data/table.csv::s3://bucket/dataset.corfs", storage_options={"s3": {"anon": True}})

fs = fsspec.filesystem("corfs", fo="dataset.corfs")                                # ローカル
fs = fsspec.filesystem("corfs", fo="bucket/dataset.corfs", target_protocol="s3", target_options={"anon": True})
fs.ls("map/osaka")
fs.cat_file("map/osaka/roads.shp", start=0, end=100)
with fs.open("map/osaka/roads.dbf", "rb") as f:
    ...
```

- 使えるもの: `ls`・`info`・`exists`・`isdir`・`isfile`・`cat`・`cat_file`（範囲指定）・`open`（読み取り専用。64 KiB のバッファ付き）・`find`・`walk`。
  書き込み系（`mkdir`・`rm`・`pipe`・`touch`・`cp_file`・`mv`・書き込みモードの `open`）は `UnsupportedError`。
- ローカルの入れ物は位置指定読み出しで開く（安全側）。速さが要るローカルディスクでは `mapped=True`。ほかに `verify_files`・`max_open_archives`。
  開いた `Archive` を `fo=` に渡すこともできる。
- コレクションの参照は、マニフェストと同じファイルシステムで、マニフェストのディレクトリから引く（http(s) の URL なら仕様 4 節の規則でクエリも引き継ぐ）。

## 整合性検査と CRC

| 対象 | いつ検査するか |
|---|---|
| ヘッダー、ルートテーブル | 開くとき（すべての開き方） |
| インデックスブロック | mmap でないとき（位置指定・HTTP・任意の読み出し元）、取得のたび。mmap では検査しない（仕様 7 節。全体検証は `corfs verify`） |
| ファイル本体 | `get` と、ファイル全体を 1 回で読んだとき（`read()`、`read_at(0, size 以上)`）。部分読み出しと `getbuffer()` は検査できない |

CRC-32C は標準ライブラリに無いので、`crc32c` か `google-crc32c`（C 拡張があるもの）が入っていればそれを使い、無ければ純 Python の表引きに切り替える
（`corfs.CRC32C_IMPLEMENTATION` が `"crc32c"`・`"google-crc32c"`・`"python"` のどれか）。

**ファイル本体の検査は既定で行う**（開く関数の `verify_files=True`）。純 Python の CRC は遅い（参考値: Apple M 系の開発機で約 15〜19 MiB/s、4 KB のファイルで約 0.2〜0.27 ms。
同じ機械で検査を含まない検索は 1 回 10〜15 µs 程度）。そのため純 Python では、小さなファイルの `get` は検査が時間の大半になる。対処は次のどちらか。

- `pip install crc32c`（または extra の `fast`）。同じ条件の `get` は約 13 µs（検査なしで約 11 µs）。
- `verify_files=False` で開く（ファイル本体の検査だけを省く。ヘッダー・ルート・インデックスブロックの検査は省けない）。

CRC は偶発的な破損の検出用で、改ざんに対する真正性は保証しない。不正なアーカイブ・マニフェストでは、範囲外の参照・過大な確保・無限ループをせず、上の例外のどれかになる。

## スレッド

- `Archive` のメソッドは複数のスレッドから同時に呼べる（キャッシュとコレクションの状態はロックで守る）。
- `CorfsFile` の `read`・`seek` は位置を持つので 1 スレッドずつ。`read_at` は位置を使わず、同時に呼べる。一覧（`list` の反復子）は 1 スレッドずつ。
- `close()` は、他のスレッドが使用中でもよい: 実際に閉じるのは、使用中の操作と開いているファイルが手放した後（参照カウント）。閉じた後に始めた操作は `ValueError`。
- Windows の位置指定読み出しは `os.pread` が無いため、1 つのアーカイブへの読み出しがロックで直列になる。

## 制限

- 読み出しだけ。作成・検証（`verify`）・展開・差分・コレクションの範囲の確かめは CLI を使う。全件の走査（Rust の `entries()`）も無い（`list` で辿れば足りる）。
- 非同期 API と再試行は無い（アイドル中に閉じられた接続の張り直しを除く）。
- 性能は Rust 実装に及ばない。検索 1 回あたり 10 µs 程度（上記の参考値。キャッシュ済み、短いパス）。

## 開発

```shell
cargo build -p corfs-cli                 # テストのアーカイブは Rust の CLI（corfs pack / collection create / merge）で作る
cd bindings/python
uv sync                                  # または python -m venv .venv && pip install -e . pytest fsspec crc32c mypy ruff
uv run pytest
uv run ruff format --check . && uv run ruff check . && uv run mypy
```

- テストは、乱数（種を固定）で作った木を `corfs pack` でアーカイブにし、mmap・位置指定・HTTP（テスト内の Range 対応サーバー）・fsspec の 4 通りで読んで元の木と突き合わせる。
  コレクションは `corfs collection create` で作り、木全体と比べる。CLI は `target/debug` か `target/release`、`CORFS_CLI`、`PATH` の順に探し、無ければ該当のテストを飛ばす
  （`CORFS_REQUIRE_CLI=1` なら失敗にする。CI はこちら）。
- CI（`.github/workflows/python.yml`）: Linux・macOS・Windows × Python 3.10・3.14 で、任意の依存なし（純 Python の CRC、fsspec なし）と、`fsspec`・`crc32c` ありの 2 回。
  ruff と mypy（strict）は別のジョブ。
