# corfs.hpp — CORFS を読むための C++ ラッパー

C ABI（[`../c/include/corfs.h`](../c/include/corfs.h)、ライブラリ `libcorfs_c`）の上に被せた、ヘッダーのみの薄いラッパー
[`include/corfs.hpp`](include/corfs.hpp)。**C++17 以降**。依存は C++ 標準ライブラリと `corfs.h` だけ。
規則の正はヘッダー冒頭のコメント（と `corfs.h` の CONVENTIONS）で、この文書はその要約である。

## 状態

- 範囲は C ABI と同じ（読み出しだけ）: ローカル（mmap または位置指定読み出し）と URL（HTTP Range）のアーカイブを開く、情報、`stat`、ファイル（位置指定読み出し、
  全体の読み出し、ローカルのゼロコピー参照、`std::istream`）、ディレクトリ一覧。
- C++17 / C++20 の両方を、CI（`cargo test --workspace`）で Linux x86_64（g++）・macOS arm64（Apple clang）・Windows x86_64（MSVC、`/std:c++17`・`/std:c++20`）、
  開発機（macOS arm64）で Homebrew GCC 15 でも確認。

## 使い方

インクルードパスに `bindings/cpp/include` と `bindings/c/include` を足し、C と同じく `libcorfs_c`（Windows では `corfs_c.dll` とインポートライブラリ
`corfs_c.dll.lib`）をリンクする。ライブラリのビルドと成果物は [`../c/README.md`](../c/README.md) を参照。
リリースの配布物 `corfs-c-<版>-<os>-<arch>` には `corfs.hpp` も入っている（`include/` に `corfs.h` と並ぶので、`-I include` 1 つでよい）。

```shell
c++ -std=c++17 -I bindings/cpp/include -I bindings/c/include app.cpp -L target/release -lcorfs_c
```

```cpp
#include "corfs.hpp"
#include <iostream>
#include <string>

int main() {
    try {
        corfs::archive a = corfs::archive::open_mapped("dataset.corfs");  // URL なら archive::open_url

        if (auto f = a.open_file("data/readme.txt")) {              // 無ければ空の optional
            corfs::file_istream in(std::move(*f));
            std::string line;
            while (std::getline(in, line)) {
                std::cout << line << '\n';
            }
        }

        for (const corfs::entry &e : a.list("data")) {              // 巨大なディレクトリでも全件を確保しない
            std::cout << (e.kind == corfs::entry_kind::dir ? "D " : "F ") << e.name << ' ' << e.size << '\n';
        }
    } catch (const corfs::error &e) {                               // 見つからない以外の失敗
        std::cerr << e.code() << ": " << e.what() << '\n';
        return 1;
    }
}
```

## 公開しているもの

| 名前 | 内容 |
|---|---|
| `archive::open_mapped(path)` / `archive::open_unmapped(path)` / `archive::open_url(url)` | アーカイブを開く（パスは全 OS で UTF-8）。`open_unmapped` は mmap せず位置指定読み出しで読む |
| `archive::open_collection_mapped(path)` / `open_collection_unmapped(path)` / `open_collection_url(url)` | コレクション（`spec/collection.md`）のマニフェストを開く。戻り値は同じ `archive` で、ほかの関数はそのまま使える。異なるアーカイブが 128 個より多ければ、開いたままにするのは 128 個まで（最近使っていないものから閉じ、使うときに開き直す）。`file` は自分のアーカイブを保つので `file::data()` は有効なまま |
| `archive::info()` | `archive_info { file_count, archive_size, case_insensitive }`。コレクションでは `file_count`・`archive_size` が空の `std::optional` |
| `archive::stat(path)` | `std::optional<stat_info { kind, size }>` |
| `archive::open_file(path)` | `std::optional<file>`（ディレクトリのときも空） |
| `archive::list(dir = "", kinds = list_kinds::all)` | `listing`（入力範囲。要素は `entry { kind, name, size }`） |
| `archive::list(dir, kinds, after_kind, after_name)` | その項目の直後から再開する一覧 |
| `file::size()` / `file::read_at(offset, buf, len)` / `file::read_all()` | 長さ、位置指定読み出し、全体を `std::string` に |
| `file::data()` | ゼロコピー参照 `bytes_view { const std::byte *data; size_t size; }`（ローカルのみ） |
| `file::span()` | 同じものを `std::span<const std::byte>` で（`__cpp_lib_span` があるとき = C++20 以降） |
| `file_streambuf` / `file_istream` | ファイルを所有する、シーク可能な読み取り専用の `std::streambuf` / `std::istream` |
| `error` | 唯一の例外型。`code()` が `corfs_status`（`CORFS_*` と比べる）、`what()` がライブラリのメッセージ |

## 規則

- **見つからない**: `stat` と `open_file` は空の `std::optional` を返す（例外にしない）。`list` だけは、ディレクトリでないパスに対して
  `CORFS_NOT_FOUND` の `error` を投げる（一覧は在ると分かっているディレクトリに対して求めるもので、`for (auto &e : a.list("dir"))` と書けるように）。
- **それ以外の失敗**は `corfs::error`。例外を使わない系統の API は無い（必要なら C ABI を直接使う）。
- **開き方の使い分け**: ローカルディスクは `archive::open_mapped`（mmap）、ネットワークファイルシステム（NFS・SMB・EFS など）上は `archive::open_unmapped`
  （通信障害がプロセスの異常終了ではなく `corfs::error` になる。読み方は URL と同じで `file::data()` は使えない）。どちらを使うかは呼び出し側が選ぶ。
- **ABI の版**: `archive::open_mapped` / `open_unmapped` / `open_url` が `corfs_abi_version() == CORFS_ABI_VERSION` を確かめ、違えば `CORFS_UNSUPPORTED` を投げる。
  他のオブジェクトはすべてアーカイブから作るので、ここで確かめれば全体を覆え、大域の初期化も要らない。
- **ハンドル**: `archive`・`file`・`listing` はムーブ可能・コピー不可（RAII）。ムーブ元はハンドルを持たず、使うと `CORFS_INVALID_ARGUMENT` を投げる
  （C ABI の NULL 検査による。クラッシュしない）。`file` と `listing` は元のアーカイブを保持するので、`archive` を先に破棄してよい。
  `archive` もコピー不可にした: 2 つ目の所有者を要する場面が無く（ファイルと一覧がすでに保持する）、スレッド間では `const archive&` で共有できるため。
  共有所有が要るなら `std::shared_ptr<corfs::archive>` に入れる。
- **寿命**: `file::data()` / `span()` の指す先は、その `file` オブジェクトが生きている間有効（ムーブしても指す先は変わらず、ムーブ先が生きている間有効）。
  一時オブジェクトに対しては呼べない（`&&` 版を削除）ので、`(*a.open_file("x")).data()` のような即座に宙づりになる書き方はコンパイルエラーになる。
  残り（`file` を破棄した後に参照を使うこと）は利用者の責任。`entry::name` は `std::string` で、一覧が進んでも有効（反復子から集めてよい）。
  `listing` の反復子は `listing` 自体を指すので、反復中に `listing` をムーブしない。
- **スレッド**: C ABI と同じ。`archive` と `file` は `const` 参照を通して複数スレッドから同時に使える（`read_at` は位置を持たない）。
  `listing`（とその反復子）、`file_streambuf`、`file_istream` は位置を持つので同時には 1 スレッド。ムーブと破棄は他の使用と重ねない。
- **ストリーム**: ローカルのファイルは mmap した領域をそのまま get 領域にする（コピーも読み出し呼び出しも無い）。リモートは最大 64 KiB の内部バッファを
  通して読み（`read_at` 1 回が HTTP リクエスト 1 回なので）、バッファより大きい `read` は利用者のメモリへ直接 1 回で読む。
  シークできるのは `[0, size]`（範囲外は失敗して failbit）。読み出しの失敗（ネットワークなど）は `std::istream` の規則どおり badbit になり、
  `exceptions(std::ios::badbit)` を設定していれば `corfs::error` がそのまま投げ直される。`file_istream` はムーブできない
  （`std::istream` が内部の streambuf を指すため）。C++17 の copy elision により、関数から値で返すことはできる。
- **一覧**: `listing` は 1 回だけ回せる入力範囲（`begin()` は 1 回）。内部では C の反復ハンドルが 1,024 件ずつ取り出すので、メモリは件数によらず一定。
  順序はファイル、次にサブディレクトリ、それぞれアーカイブのキー順。

## C++20 で有効になるもの

`__cpp_lib_span` が定義されていれば `file::span()`（`std::span<const std::byte>`）。他の API は C++17 と同じ。

## 入れていないもの

C ABI に無いもの全般（作成、検証、取り出し、非同期、リモートの設定など）、`std::filesystem::path` を受ける版（C++20 で `u8string` の型が変わるため。
UTF-8 の `std::string_view` を渡す）、`file_istream` のムーブ、C++14 以前への対応（C ABI を直接使う）。

## テスト

```shell
cargo test -p corfs-c --test cpp
```

[`../c/tests/cpp.rs`](../c/tests/cpp.rs) が [`tests/wrapper.cpp`](tests/wrapper.cpp) をシステムのコンパイラーで C++17 と C++20 としてコンパイルし
（gcc / clang は `-Wall -Wextra -pedantic -Werror`、MSVC は `/W4`）、cargo が作った共有ライブラリにリンクして、実際のアーカイブで実行する。
URL 対応ありのビルドでは、テスト内の HTTP サーバーが配るアーカイブも読み、リクエスト数が内部バッファで抑えられていることを確かめる。
