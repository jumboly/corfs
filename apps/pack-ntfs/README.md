# corfs-pack-ntfs

VHD・VHDX・生のディスクイメージの中の NTFS を、マウントせずに直接読んで CORFS のアーカイブを作るツール。
数百万個以上の小さいファイルでは、OS でファイルを 1 つずつ開くよりずっと速い（実測は [#20](https://github.com/jumboly/corfs/issues/20)）。
できるアーカイブは、イメージをマウントして `corfs pack` で作ったものとバイト単位で同じになる。同じにできないものは、違うデータにせずエラーにする。

配布物には入れていない。本体のワークスペースとは別で、Rust 1.99 以上が要る。

## ビルド

```shell
cd apps/pack-ntfs
cargo build --release      # target/release/corfs-pack-ntfs
```

## 使い方

```shell
corfs-pack-ntfs <イメージ> <中のディレクトリ> <出力>
corfs-pack-ntfs data.vhdx tiles tiles.corfs                      # tiles を 1 つのアーカイブにする
corfs-pack-ntfs data.vhdx tiles out --split-depth 1              # tiles の直下のディレクトリごとに 1 つ（out は新規か空）
corfs-pack-ntfs data.vhdx tiles rest --split-depth 1 --only k07  # そのうち k07 だけ（繰り返し可）
```

- 中のディレクトリは `/` 区切り。ルートは `""`。
- `--split-depth`・`--only`・`--ignore-case`・`--dedup`・`--block-size` の意味は `corfs pack` と同じ（[docs/cli.md](../../docs/cli.md)）。`--progress` は数秒ごとに 1 行を標準エラーに出す。
- イメージは、マウントを外してから渡す。Windows では、ほかのプログラムが書き込める状態で開いているイメージはエラーになる。
- ルート全体を対象にすると、`$RECYCLE.BIN` や `System Volume Information` も入る（`--split-depth 1` ではそれぞれのアーカイブになる）。要らなければ、ディレクトリか `--only` で指定する。
  ルートを robocopy で数えると、権限の無い `System Volume Information` の分が合わない。

## 対応していないもの（エラーになる）

- 正常に取り外されていない NTFS。ファイルの欠けや古い内容に気付けないので、回避するオプションは無い。
  イメージの**コピー**を Windows でマウントし、正常に取り外してから、そのコピーでやり直す。
- 差分ディスク、ログが空でない VHDX、NTFS のパーティションが 2 つ以上あるディスク、MBR の拡張パーティションがあるディスク、NTFS 以外。
- リパースポイント（シンボリックリンク、ジャンクション、重複除去や CompactOS で圧縮されたファイルなど）、NTFS で暗号化されたファイル。NTFS の圧縮とスパースは読める。
- 代替データストリームは読まない（`corfs pack` と同じ）。

## 結果の確認

(a) 毎回: 件数と合計バイト数を、イメージを読み取り専用でマウントして数えたものと比べる。

```powershell
Mount-DiskImage -ImagePath C:\data\data.vhdx -Access ReadOnly
robocopy X:\tiles C:\empty /L /E /BYTES /NFL /NDL     # C:\empty は空の場所。/L なので何もコピーしない
Dismount-DiskImage -ImagePath C:\data\data.vhdx
```

robocopy の表の「ファイル」と「バイト」の「合計」が、ツールの最後の `files:` と `source bytes:`（全アーカイブの通算）に一致すればよい。
`--split-depth` で `N file(s) above depth … left out` と出たときは、その N 個の分だけ robocopy の方が多い。

(b) データの提供元や形式が変わったとき: 1 本だけマウントしたドライブから作り、バイト単位で比べる（ほかのオプションはツールに渡したものとそろえる）。

```powershell
corfs pack X:\tiles C:\check --split-depth 1 --only k07
fc.exe /b C:\check\k07.corfs C:\out\k07.corfs
```
