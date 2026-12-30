# リリースの手順

タグ `v<版>` 1 本で全部品（CLI、C / C++、GDAL プラグイン、.NET、Python、ビューアー）を出す。
配布物は CI（`.github/workflows/release.yml`）が作り、GitHub Release の**下書き**に添付する。公開（下書きの公開）は人が GitHub 上で行う。
Rust の 3 つのクレート（`corfs-core`、`corfs`、`corfs-cli`）は、0.3.0 から crates.io にも出す。これも人が手元で行う（CI からは公開しない）。PyPI と nuget.org には出さない。

## 手順（v0.1.0 の例）

1. **版を確かめる。** 全部品の版がそろっていること（`Cargo.toml` 群、`bindings/python`、`bindings/dotnet`、`apps/viewer` の 3 ファイル）と、
   リリースノート `docs/release-notes/v0.1.0.md` があること。

   ```shell
   .github/release/check-versions.sh 0.1.0
   ```

   `dev` の最新のコミットで Release ワークフローが成功していることも見る（`dev` ではリリースに関わるファイルの変更か手動実行で動き、Release の手前で止まる）。

   ```shell
   gh workflow run release.yml --ref dev        # 最後の成功より後に部品が変わっていれば、手動で 1 回
   gh run list --workflow release.yml --branch dev --limit 3
   ```

2. **`dev` を `main` に反映する。** PR #2（`dev` → `main`）をマージする。マージの前に、`dev` の先端で全ワークフローが成功していることを見る。
   テストは `dev` への push と PR だけで動き、`main` とタグでは動かない。そのため、`dev` と中身が同じこと（次のコマンドが何も出さない）を確かめてからタグを付ける。

   ```shell
   git fetch origin && git diff --stat origin/main origin/dev
   ```

3. **タグを push する。** `main` のマージ後のコミットに付ける。

   ```shell
   git fetch origin
   git tag v0.1.0 origin/main
   git push origin v0.1.0
   ```

   Release ワークフローが動き、タグの版と全部品の版の一致を確かめてから全配布物を作り直し、下書きの Release `v0.1.0` を作る。

4. **下書きを確かめる。** GitHub の Releases で下書きを開き、添付（配布物 16 個と `SHA256SUMS`）と本文（`docs/release-notes/v0.1.0.md`）を確かめる。まだ公開しない。

5. **crates.io に公開する。** 次の節のとおり。

6. **下書きを公開する。** GitHub の Releases で「Publish release」を押す。

crates.io を 4 と 6 の間に置くのは、crates.io の版だけが取り消せないため。全部品のビルドと下書きの確認が済むまで出さない。
下書きの公開を後にするのは、リリースノートの `cargo install corfs-cli` が、読まれる時点で動くようにするため。

## crates.io への公開

最初の 1 回だけ、[crates.io](https://crates.io/) に GitHub のアカウントでログインし、メールアドレスを確認しておく（済んでいないと公開できない）。

1. **トークンを作る。** [Account Settings の API Tokens](https://crates.io/settings/tokens) で、クレートを `corfs*` に絞り、短い期限を付けて作る。
   権限は、新しいクレートを出すとき（最初の 0.3.0）は `publish-new` だけ、その後の版は `publish-update` だけでよい。`yank` と `change-owners` は付けない。
   トークンは `cargo login` の入力待ちに自分で貼り付ける。コマンドの引数・ファイル・チャットには書かない（引数はシェルの履歴に残る）。

2. **タグの付いたコミットを新しく clone する。** 作業中の変更が混ざらない。`core.autocrlf=false` は、Windows で改行が CRLF に変わったまま梱包されるのを防ぐ。

   ```shell
   git clone -c core.autocrlf=false --branch v0.3.0 https://github.com/jumboly/corfs corfs-publish
   cd corfs-publish
   .github/release/check-versions.sh 0.3.0      # Windows では Git Bash で
   ```

3. **確かめる。** `--dry-run` は、梱包とビルドまで行い、送信しない。

   ```shell
   cargo package --list -p corfs-core -p corfs -p corfs-cli
   cargo publish --dry-run --locked -p corfs-core -p corfs -p corfs-cli
   ```

4. **公開する。** cargo 1.90 以降は 3 つを 1 回で出せる。依存の順（`corfs-core` → `corfs` → `corfs-cli`）に送り、前のものが索引に載るのを待って次へ進む。

   ```shell
   cargo login
   cargo publish --locked -p corfs-core -p corfs -p corfs-cli
   cargo logout
   ```

   終わったら、作ったトークンを crates.io の画面で失効させる（`cargo logout` は手元から消すだけ）。

5. **確かめる。** `cargo install corfs-cli --version 0.3.0` が通ること、crates.io の 3 つのページの README、[docs.rs](https://docs.rs/corfs) に `HttpSource`・`S3Source` が載っていること（docs.rs のビルドは公開の後に始まる）。

**途中で失敗したとき。** 3 つの公開はひとまとまりではなく、出たものはそのまま残る。crates.io でどれが出たかを見て、**同じコミットのまま**、残りだけを `-p` に並べて打ち直す
（出たものを並べると「already exists」で止まる）。索引に載るのを待つ間の時間切れも、送信自体は済んでいることがあるので、先に crates.io を見る。

**1 つでも出したら、その版は変えられない。** 同じ版の差し替えも、版だけの削除もできない（[公式の説明](https://doc.rust-lang.org/cargo/reference/publishing.html)）。タグも動かさない。
直しが要るなら次の版を出し、使ってほしくない版は `cargo yank --version <版> <クレート>` で取り下げる（`yank` の権限を持つトークンが要る）。
yank は新しい依存を止めるだけで、中身は消えず、既にその版を固定している利用者は使い続けられる。秘密を入れてしまったら、yank ではなくその秘密を失効させる。

## ライセンス一覧

Python 以外の配布物に入れる `THIRD-PARTY.txt` は `.github/release/third-party.sh` が作り、`collect` が全部に入っていることを確かめる。
ライセンス文を同梱していない crate が依存に加わるとそこで失敗するので、上流の文を `.github/release/licenses/` に置いて `extra()` に足す。

## 失敗したとき

- 版の不一致や配布物の欠けはワークフローが失敗させ、Release は作られない。直したコミットを `main` に入れ、タグを付け直す
  （下書きの公開前で、crates.io にも 1 つも出していないときに限る: `git push --delete origin v0.1.0`、`git tag -d v0.1.0`、作りかけの下書きがあれば GitHub 上で削除）。
- 公開した後は、タグを動かさず次の版を出す。

## 次の版

`.github/release/check-versions.sh` が見るファイルの版をすべて上げ、6 つの `Cargo.lock`（ルート、`bindings/gdal`、`apps/viewer/src-tauri`、`apps/pack-ntfs`、`fuzz`、`benchmarks/compare`）と
`apps/viewer/package-lock.json` を更新し（CI は `--locked` と `npm ci` で作るため。`fuzz` と `benchmarks/compare` の古さは CI では見つからない）、`docs/release-notes/v<版>.md` を書く。
