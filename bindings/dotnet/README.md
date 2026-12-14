# Corfs — CORFS を読むための .NET ラッパー

CORFS アーカイブを .NET から読むためのライブラリ。C ABI（[`bindings/c`](../c/README.md) の共有ライブラリ `corfs_c`）を
P/Invoke で呼ぶ薄い層で、ファイルを `System.IO.Stream` として返す。読み出しだけ（作成・検証・取り出しは CLI を使う）。

## 対応ターゲット

| ターゲット | 向け | 内容 |
|---|---|---|
| `netstandard2.0` | .NET Framework 4.6.2 以降（と、それを参照する任意の .NET） | `Stream`（`Read` / `Seek` / `ReadAsync`）、`byte[]`、`ReadAt` |
| `net8.0` | .NET 8 以降 | 上記に加えて `Span<byte>` / `Memory<byte>` 版と、ゼロコピー参照（`UseData`） |

公開 API の形は同じで、`net8.0` には追加のメンバーがあるだけ。

## 最小の例

```csharp
using Corfs;

using var archive = CorfsArchive.OpenMapped("dataset.corfs");    // URL なら CorfsArchive.OpenUrl("https://...")
Console.WriteLine($"{archive.FileCount} files");  // コレクションでは null

using (Stream s = archive.OpenRead("map/osaka/roads.shp"))      // 無ければ FileNotFoundException
using (var reader = new BinaryReader(s))
{
    int code = reader.ReadInt32();
}

byte[] tile = archive.ReadAllBytes("tiles/18/100/200.png");

if (archive.GetEntry("map/osaka") is { Kind: CorfsEntryKind.Directory })
{
    foreach (CorfsEntry e in archive.EnumerateEntries("map/osaka"))   // 遅延。巨大なディレクトリでも全件を持たない
    {
        Console.WriteLine($"{e.FullName} {e.Kind} {e.Length}");
    }
}
```

## API

- `CorfsArchive.OpenMapped(path)` / `OpenUnmapped(path)` / `OpenUrl(url)`、`FileCount`、`Length`（アーカイブのバイト数）、`IsCaseInsensitive`
- `CorfsArchive.OpenCollectionMapped(path)` / `OpenCollectionUnmapped(path)` / `OpenCollectionUrl(url)`: コレクション（`spec/collection.md`、複数のアーカイブを 1 つとして読む）の
  マニフェストを開く。戻り値は同じ `CorfsArchive` で、ほかのメンバーはそのまま使える。`FileCount` と `Length` は `null`（数えるには全アーカイブを開く必要があるため）。
  欠けている・行と合わないアーカイブは、それを初めて使う呼び出しが `InvalidDataException`（「見つからない」にはしない）。
  異なるアーカイブが 128 個より多いコレクションは、開いたままにするのを 128 個までとし、最近使っていないものから閉じて、次に使うときに開き直す（既定値のまま。変える口は無い）。
  開いている `CorfsFileStream` は自分のアーカイブを保つので、`UseData` のゼロコピー参照はそのまま使える
- `GetEntry(path)` → `CorfsEntry?`、`Exists(path)`、`OpenRead(path)` → `CorfsFileStream`、`ReadAllBytes(path)`
- `EnumerateEntries(directory = "", kinds = All)`、`EnumerateEntries(directory, kinds, afterKind, afterName)`（続きから）
- `CorfsFileStream`: 読み取り専用・シーク可能な `Stream`。`ReadAt(position, …)`（位置を使わず、複数スレッドから同時に呼べる）。
  `net8.0` では `Read(Span<byte>)`、`ReadAt(long, Span<byte>)`、`UseData(state, func)`
- `CorfsEntry`（`FullName`、`Name`、`Kind`、`Length`）、`CorfsEntryKind`、`CorfsListKinds`、`CorfsException`（`Error`: `CorfsError`）

アーカイブ内のパスは `/` 区切りで先頭の `/` なし、`""` がルート。`"/a"`・`"a//b"`・`"dir/"` は単に見つからない。

### 見つからない場合

| 操作 | 見つからないとき | 理由 |
|---|---|---|
| `GetEntry` / `Exists` | `null` / `false` | 存在の確認が目的の操作で、無いのは正常な答え（`ZipArchive.GetEntry` と同じ） |
| `OpenRead` / `ReadAllBytes` | `FileNotFoundException`（`FileName` にパス） | 中身を求めた呼び出しで、`File.OpenRead` と同じ。ディレクトリを指したときも同じ |
| `EnumerateEntries` | `DirectoryNotFoundException`（列挙の開始時） | `Directory.EnumerateFiles` と同じ型。遅延列挙なので呼び出し時ではなく最初の `MoveNext` で出る |
| `OpenMapped` / `OpenUnmapped`（アーカイブのファイル） | `FileNotFoundException` | `File.Open` と同じ |

### 例外

ネイティブのエラーコードは次のように写す。メッセージはネイティブ側の最後のエラー（スレッドごと）を、失敗した呼び出しの直後に同じスレッドで読んだもの。

| `corfs_status` | 例外 |
|---|---|
| `INVALID_ARGUMENT` | `ArgumentException`（不正な URL など）。.NET 側の検査で `ArgumentNullException` / `ArgumentOutOfRangeException`、孤立サロゲートを含むパスは `EncoderFallbackException`（`ArgumentException` の派生。U+FFFD に置き換えて別のパスを引かないため） |
| `CORRUPT` | `InvalidDataException`（`ZipArchive` と同じ） |
| `UNSUPPORTED` | `NotSupportedException`（URL 非対応のビルドでの `OpenUrl`、`OpenUrl`・`OpenUnmapped` で開いたアーカイブでの `UseData`） |
| `IO_ERROR`、`UNSUPPORTED_VERSION`、`REMOTE_ERROR`、`INTERNAL_ERROR`、将来の未知のコード | `CorfsException`（`IOException` の派生。`Error` でコードが分かる） |

破棄後の使用は `ObjectDisposedException`。読み込んだネイティブライブラリの ABI の版（`corfs_abi_version()`）が合わなければ、最初の `OpenMapped` / `OpenUnmapped` / `OpenUrl` で
`InvalidOperationException`、ライブラリが見つからなければ `DllNotFoundException`。

## 寿命とスレッド安全性

- アーカイブ・ファイル・一覧のネイティブハンドルはそれぞれ `SafeHandle` で持つ。`Dispose` を忘れてもファイナライザーが `*_close` を呼ぶ。
  ネイティブ側でファイルと一覧のハンドルがアーカイブを保持するので、解放の順序（ファイナライザーの順序を含む）は問わない。
  アーカイブを `Dispose` した後も、それ以前に開いたストリームと列挙は使える。
- P/Invoke には `SafeHandle` をそのまま渡すので、呼び出し中は参照カウントでハンドルが保たれる。別スレッドの `Dispose` は呼び出しが戻るまで解放を遅らせる。
- `CorfsArchive` のメンバーは複数スレッドから同時に呼べる。`CorfsFileStream` は位置を持つのでスレッドセーフではないが、
  同じアーカイブ（同じファイル）から開いた複数のストリームは別々のスレッドで同時に読める。`ReadAt` は位置を使わないので 1 つのストリームでも同時に呼べる。
- 列挙子は同時には 1 スレッドで使う（別々の列挙は別スレッドで同時に可）。`foreach` を途中で抜けると列挙子が破棄され、ネイティブの反復ハンドルも閉じる。
  `IEnumerable` は列挙のたびに新しいハンドルを開くので、何度でも列挙できる。
- ローカルのアーカイブはメモリーマップされる。開いている間にファイルを変更・切り詰めしないこと（他のプロセスからも。切り詰めはプロセスを落としうる）。

### ゼロコピー参照（`net8.0`、ローカルのみ）

```csharp
using var s = archive.OpenRead("tiles/18/100/200.png");
int sum = s.UseData(0, static (ReadOnlySpan<byte> data, int _) => Checksum(data));
```

バイト列はアーカイブのマッピングの中にあり、ネイティブのファイルハンドルが開いている間だけ有効。そのため `ReadOnlySpan<byte>` を返す形にはしていない
（呼び出し側が `Dispose` 後に読むと解放済みのメモリを読む。`Memory<byte>` / `MemoryManager<byte>` も保存できるので同じ）。
コールバックに渡すスパンは `ref struct` で保存できず、呼び出しの間はハンドルの参照カウントを上げているので、別スレッドから `Dispose` されても
呼び出しが終わるまでは有効。2 GiB 以上のファイルとリモートのアーカイブでは `NotSupportedException`。

### mmap と位置指定読み出し（ネットワークファイルシステム上のアーカイブ）

ローカルのファイルの開き方は 2 つで、どちらで開くかを名前で選ぶ（ライブラリは置き場所を判定しない）。
ローカルディスクは `CorfsArchive.OpenMapped(path)`（mmap。最も速く、`UseData` でゼロコピー参照できる）。
NFS・SMB・EFS などの上のアーカイブは `CorfsArchive.OpenUnmapped(path)` で開く。mmap ではなく位置指定読み出しなので、通信障害はプロセスの異常終了ではなく例外になる。
読み方は `OpenUrl` と同じ（下記の先読みバッファ、`UseData` 不可）。

### リモートの読み出しとバッファ

リモートでは `corfs_file_read_at` 1 回が HTTP リクエスト 1 回になる。`CorfsFileStream` はリモートのときだけ 64 KiB の先読みバッファを持ち、
小さな読み出し（`BinaryReader`、パーサー）が 1 回ずつリクエストにならないようにする。64 KiB 以上の読み出しはバッファを通さず直接読む。
ローカルでは読み出しがメモリーコピーなのでバッファを持たない（`BufferedStream` で包む必要もない）。`ReadAt` と `ReadAllBytes` はバッファを使わない（1 回 1 リクエスト）。

### `ReadAsync`

`Stream` の既定の実装に任せている（同期の `Read` をスレッドプールで実行する）。C ABI に非同期 API が無いので、専用の実装を書いても
これ以上にはならない。ローカルではメモリーコピーなので待ちは生じない。リモートではスレッドプールのスレッドが HTTP の応答を待つ間ふさがる。

## ネイティブライブラリの置き方

P/Invoke は `corfs_c` を読み込む（Windows: `corfs_c.dll`、Linux: `libcorfs_c.so`、macOS: `libcorfs_c.dylib`）。アプリの出力ディレクトリに置けばよい。

- NuGet パッケージでは `runtimes/<RID>/native/` に同梱する（.NET (Core) はこれを自動で見つける）。リリースの配布物 `Corfs.<版>.nupkg`
  （[Releases](https://github.com/jumboly/corfs/releases)）は `linux-x64`・`osx-arm64`・`osx-x64`・`win-x64` の 4 つを持つ（CI の `.github/workflows/release.yml` が
  各 OS でビルドしたものを集め、`-p:CorfsRuntimesDir=<dir>` で渡す。`<dir>/<RID>/native/<ファイル>` の形をそのまま入れる）。
  手元の `dotnet pack` は、この機械で cargo が作ったライブラリ 1 つだけを SDK の RID（例: `osx-arm64`）の下に入れる。
  nuget.org への公開はしていない。配布物はダウンロードしたディレクトリをパッケージのソースにして入れる:
  `dotnet add package Corfs --version 0.1.0 --source <nupkg を置いたディレクトリ>`（または `nuget.config` にそのディレクトリを足す）。
- **.NET Framework**: ネイティブライブラリのビット数とプロセスのビット数を合わせる。cargo の既定（x86_64-pc-windows-msvc）は 64 bit なので、
  アプリは `PlatformTarget` を `x64` にするか、AnyCPU なら「32 ビットを優先」（`Prefer32Bit`）を外す。32 bit のプロセスでは `BadImageFormatException` になる。
  SDK 形式の .NET Framework の実行プロジェクトは RID を推定して `runtimes/win-x64/native/` をコピーするはずだが、`packages.config` 形式のプロジェクトは
  コピーしないので、`corfs_c.dll` を出力ディレクトリへ置く設定が要る（どちらも未検証）。

## ビルドとテスト

```shell
cargo build -p corfs-c -p corfs-cli          # ネイティブライブラリと、テスト用アーカイブを作る CLI
cd bindings/dotnet
dotnet build Corfs.slnx                      # 警告はエラー扱い（TreatWarningsAsErrors）
dotnet test Corfs.slnx
dotnet pack src/Corfs/Corfs.csproj -o out    # target/debug のライブラリを runtimes/<RID>/native/ に入れる
```

`-p:CorfsProfile=release` で `target/release` のものを使う（`cargo build --release` が必要）。

- テスト用のアーカイブは、テスト実行の最初に `target/<profile>/corfs pack` で一時ディレクトリに作る（フォーマットはまだ凍結前なので、
  バイナリをリポジトリに置くと古くなる。実際のライターで作ればその心配がない）。
- `tests/Corfs.Tests`: `net8.0`・`net10.0`（ライブラリの `net8.0` ビルドを通る）と、Windows では `net48`（`netstandard2.0` ビルドを .NET Framework で通る）。
  `RollForward=Major` なので、.NET 8 ランタイムが無い機械では `net8.0` のテストも新しいランタイムで動く。
- `tests/Corfs.Tests.NetStandard`: 同じテストのソースを `net10.0` でビルドし、ライブラリの `netstandard2.0` ビルドを参照する
  （`SetTargetFramework`）。.NET Framework が無い macOS / Linux でも `netstandard2.0` 側のコード経路を実行するため。
  読み込んだライブラリが意図したビルドかどうかをテスト（`RunsAgainstTheIntendedLibraryBuild`）で確かめている。
- リモートのテストは、テスト内で立てる Range 対応の小さな HTTP サーバー（`TcpListener`）に対して行う。

## 確認状況

- 確認済み（CI の `.github/workflows/dotnet.yml`）: Linux x86_64・macOS arm64・Windows x86_64 で、ビルド（警告 0）、`Corfs.Tests` の `net8.0`（.NET 8 ランタイム）と
  `net10.0`、`Corfs.Tests.NetStandard`、`dotnet pack`。Windows では `net48`（.NET Framework の x64 プロセスで `netstandard2.0` ビルド）も。
- 確認済み（CI の `.github/workflows/release.yml` の smoke）: リリースの nupkg をローカルのソースから参照した `net8.0` のコンソールアプリが、Linux x86_64・macOS arm64・
  Windows x86_64 でネイティブライブラリを見つけて読める（`dotnet run`）。
- 未確認: NuGet パッケージ経由でのネイティブライブラリの解決のうち、SDK 形式・`packages.config` 形式の .NET Framework プロジェクト、`osx-x64`（Intel の Mac）、32 bit プロセス、arm64 の Linux / Windows、実際の HTTPS（リモートはテスト内の HTTP サーバーのみ）。

## 入れていないもの

作成・検証・取り出し、非同期の専用 API、リモートの設定（バッファの大きさ、キャッシュ）、パッケージ登録所（nuget.org）への公開。
