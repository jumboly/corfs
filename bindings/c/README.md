# corfs-c — CORFS を読むための C ABI

CORFS アーカイブを C（および C ABI を呼べる言語）から読むための共有ライブラリ・静的ライブラリと、手書きのヘッダー
[`include/corfs.h`](include/corfs.h)。C++ のラッパー（[`../cpp`](../cpp/README.md)）と .NET のラッパー（[`../dotnet`](../dotnet/README.md)）はこの上にある。
規則の正はヘッダーの冒頭のコメントで、この文書はその要約である。

## 状態

- 読み出しだけ: ローカル（mmap または位置指定読み出し）と URL（HTTP Range）のアーカイブを開く、`stat`、ディレクトリ一覧、ファイルの位置指定読み出し、ローカルのゼロコピー参照。
- CI（`cargo test --workspace`、C / C++ プログラムのコンパイルと実行を含む）で Linux x86_64（GCC）・macOS arm64（Apple clang）・
  Windows x86_64（MSVC）を確認。開発機（macOS arm64）では Homebrew GCC 15 でも確認。リモートはテスト内の HTTP サーバーでのみ確認（実際の HTTPS は未確認）。

## 配布物から入れる

リリースの配布物 `corfs-c-<版>-<os>-<arch>.tar.gz` / `.zip`（[Releases](https://github.com/jumboly/corfs/releases)。Linux x86_64・macOS universal・Windows x86_64）は、
`include/`（`corfs.h` と C++ のラッパー `corfs.hpp`）と `lib/`（下の表の共有ライブラリ・静的ライブラリ。URL 対応ありのビルド）を持つ。
`-I include -L lib -lcorfs_c` でビルドし、共有ライブラリをプログラムの隣など、ローダーが探す場所に置く（中の `INSTALL.txt`）。
Linux 版は Ubuntu 22.04 でビルドしたので glibc 2.35 以上、macOS 版は macOS 11 以上。Windows 版は Rust の既定どおり Visual C++ のランタイム（`VCRUNTIME140.dll`）を使う。

## ビルドと成果物

```shell
cargo build -p corfs-c --release                        # URL 対応あり（既定）
cargo build -p corfs-c --release --no-default-features  # URL 対応なし（TLS スタックを含まない）
```

| OS | 共有ライブラリ | 静的ライブラリ |
|---|---|---|
| Linux | `target/release/libcorfs_c.so` | `libcorfs_c.a` |
| macOS | `libcorfs_c.dylib`（install name は `@rpath/libcorfs_c.dylib`） | `libcorfs_c.a` |
| Windows（MSVC） | `corfs_c.dll` と インポートライブラリ `corfs_c.dll.lib` | `corfs_c.lib` |

名前を `corfs_c` にしたのは、同じ target ディレクトリにある `corfs` クレートの成果物（`libcorfs.rlib`）と区別するため。
URL 対応なしのビルドでも `corfs_archive_open_url` は存在し、`CORFS_UNSUPPORTED` を返す（ヘッダーは 1 つ）。
静的ライブラリをリンクするときに要るシステムライブラリは、
`cargo rustc -p corfs-c --release --lib --crate-type staticlib -- --print native-static-libs` で表示される。

## 最小の使用例

```c
#include "corfs.h"
#include <stdio.h>
#include <string.h>

int main(void) {
    corfs_archive *a;
    corfs_file *f;
    char buf[4096];
    size_t n;
    uint64_t off = 0;
    const char *path = "data/readme.txt";

    if (corfs_archive_open_mapped("dataset.corfs", strlen("dataset.corfs"), &a) != CORFS_OK) {
        fprintf(stderr, "%s\n", corfs_last_error());
        return 1;
    }
    switch (corfs_file_open(a, path, strlen(path), &f)) {
    case CORFS_OK:
        while (corfs_file_read_at(f, off, buf, sizeof buf, &n) == CORFS_OK && n > 0) {
            fwrite(buf, 1, n, stdout);
            off += n;
        }
        corfs_file_close(f);
        break;
    case CORFS_NOT_FOUND:
        fprintf(stderr, "no such file\n");
        break;
    default:
        fprintf(stderr, "%s\n", corfs_last_error());
    }
    corfs_archive_close(a);
    return 0;
}
```

## 規則（詳細はヘッダー）

- **文字列はポインタと長さ**（UTF-8、NUL 終端は不要）。長さ 0 ならポインタは NULL でよい。UTF-8 でなければ `CORFS_INVALID_ARGUMENT`。
  アーカイブ内のパスは `/` 区切りで先頭の `/` なし、`""` がルート。ローカルのパスも全 OS で UTF-8（Windows では UTF-16 に変換して OS に渡す）。
- **エラー**: 戻り値の `corfs_status`。`CORFS_OK`(0)、`NOT_FOUND`、`INVALID_ARGUMENT`、`IO_ERROR`、`CORRUPT`、`UNSUPPORTED_VERSION`、
  `REMOTE_ERROR`、`UNSUPPORTED`、`INTERNAL_ERROR`（panic を境界で止めたもの）。値は変えない。知らない値は一般のエラーとして扱う。
  詳細は `corfs_last_error()`（スレッドごと、次の呼び出しまで有効）。アーカイブ内のエントリーの `NOT_FOUND` は異常ではないので文言を作らず `""` にする。
- **ハンドル**: `corfs_archive` / `corfs_file` / `corfs_dir` は不透明。`*_close(NULL)` は何もしない。二重解放・解放後の使用は未定義（検出しない）。
  ファイルと一覧のハンドルは元のアーカイブを保持するので、閉じる順序は自由。
- **ゼロコピー参照**（`corfs_file_data`、ローカルのみ）: ポインタはその `corfs_file` を閉じるまで有効（アーカイブのハンドルを先に閉じても有効）。
- **スレッド**: `corfs_archive` と `corfs_file` は複数スレッドから同時に使える（`read_at` は共有の位置を持たない）。`corfs_dir` は同時には 1 スレッド。
  `*_close` だけは他の使用と重ねない。
- **一覧**: 反復ハンドル（`corfs_dir_open` → `corfs_dir_next` → `corfs_dir_close`）。内部では 1,024 件ずつ取り出して続きから再開するので、
  巨大なディレクトリでもメモリは一定。`after` で途中から始められる（空の `after` は最初の `corfs_dir_next` が `CORFS_INVALID_ARGUMENT`）。
  存在しない（またはファイルである、パスとして不正な）ディレクトリは `CORFS_NOT_FOUND`（`spec/format.md` 6.5。空の一覧にはしない）。
- **ローカルのアーカイブの開き方は 2 つ**で、どちらで開くかを関数の名前で選ぶ（ライブラリは置き場所を判定しない）。
  - `corfs_archive_open_mapped`: mmap。ローカルディスク向けで最も速く、`corfs_file_data` でゼロコピー参照できる。
    開いている間にファイルを変更・切り詰めしないこと（切り詰めは SIGBUS になりうる）。
  - `corfs_archive_open_unmapped`: 位置指定読み出し。ネットワークファイルシステム（NFS・SMB・EFS など）上のアーカイブ向けで、
    通信障害はプロセスの異常終了ではなく `CORFS_IO_ERROR` になる。読み方は URL と同じ（インデックスブロックは 64 MiB のキャッシュ、`corfs_file_read_at` は 1 回の読み出し、
    `corfs_file_data` は `CORFS_UNSUPPORTED`）。URL 対応なしのビルドでも使える。

- **コレクション**（`spec/collection.md`、複数のアーカイブを 1 つとして読む）: `corfs_collection_open_mapped` / `_unmapped` / `_url` で
  マニフェストを開くと、同じ `corfs_archive` が返り、ほかの関数はそのまま使える。アーカイブは初めて使うときに開いて行と照合し、
  欠けている・合わないアーカイブはその呼び出しが `CORFS_CORRUPT`（`CORFS_NOT_FOUND` にはしない）。不正なマニフェストは開く時点で `CORFS_CORRUPT`、
  版の違うマニフェストは `CORFS_UNSUPPORTED_VERSION`。`corfs_archive_info` はファイル数と大きさに `CORFS_UNKNOWN`（`UINT64_MAX`）を返す
  （数えるには全アーカイブを開く必要があるため）。新しい情報取得の関数は足していない（コレクションかどうかはこの値で分かる）。
  異なるアーカイブが 128 個以下なら使ったものを開いたまま持ち、それより多ければ開いたままにするのは 128 個までで、最近使っていないものから閉じ、次に使うときに開き直して照合する
  （既定値のまま。変える関数は無い）。
  `corfs_file` は自分のアーカイブを開いたまま保つので、`corfs_file_data` のポインタはコレクションが閉じた後もその `corfs_file` を閉じるまで有効。

## ABI の互換方針

`CORFS_ABI_VERSION`（= `corfs_abi_version()`）は互換でない変更のときだけ上げる: 関数の削除、引数・意味の変更、定数の付け替え、上の規則の緩和。
関数や定数（エラーコードを含む）の追加では上げない。利用側は読み込み時に `corfs_abi_version() == CORFS_ABI_VERSION` を確かめる。
版 1 は最初に公開する時点の形であり、それまでの変更（開く関数の改名など）では上げていない。

## 入れていないもの

作成（pack）、検証（verify）、取り出し（extract）、差分、複数ファイルのまとめ読み（`get_many`）、非同期 API、
リモートの設定（ブロックキャッシュ 64 MiB などは既定値で固定）、ファイル全体を 1 回で読む簡便な関数（`size` と `read_at` で足りる）。

## テスト

```shell
cargo test -p corfs-c                        # 下の 3 つすべて
cargo test -p corfs-c --no-default-features  # URL 対応なしのビルド
```

- `tests/api.rs`: Rust から全関数を呼ぶ（NULL、UTF-8 でない文字列、範囲外の読み出し、壊れたアーカイブ、スレッド、巨大なディレクトリ、URL のアーカイブなど）。
- `tests/header.rs`: `tests/c/smoke.c` をシステムのコンパイラー（`cc` クレートで探す。Windows では MSVC）で C99 と C++17 としてコンパイルし、
  このテストのために cargo が作った共有ライブラリにリンクして、実際のアーカイブで実行する。ヘッダーと実装の食い違いはここで分かる。
- `tests/cpp.rs`: C++ ラッパーのテスト（[`../cpp/tests/wrapper.cpp`](../cpp/tests/wrapper.cpp)）を C++17 と C++20 で同様にコンパイル・実行する。
- `tests/common/`: 上の 3 つが共有する、テスト用アーカイブの作成、小さな HTTP サーバー、コンパイルとリンクの手順。
