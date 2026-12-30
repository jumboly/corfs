# リリースの手順

タグ `v<版>` 1 本で全部品（CLI、C / C++、GDAL プラグイン、.NET、Python、ビューアー）を出す。
配布物は CI（`.github/workflows/release.yml`）が作り、GitHub Release の**下書き**に添付する。公開（下書きの公開）は人が GitHub 上で行う。
パッケージ登録所（crates.io、PyPI、nuget.org）には出さない。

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

2. **`dev` を `main` に反映する。** PR #2（`dev` → `main`）をマージし、`main` の CI が通るのを待つ。

3. **タグを push する。** `main` のマージ後のコミットに付ける。

   ```shell
   git fetch origin
   git tag v0.1.0 origin/main
   git push origin v0.1.0
   ```

   Release ワークフローが動き、タグの版と全部品の版の一致を確かめてから全配布物を作り直し、下書きの Release `v0.1.0` を作る。

4. **下書きを確かめて公開する。** GitHub の Releases で下書きを開き、添付（配布物 16 個と `SHA256SUMS`）と本文（`docs/release-notes/v0.1.0.md`）を確かめて
   「Publish release」を押す。

## ライセンス一覧

Python 以外の配布物に入れる `THIRD-PARTY.txt` は `.github/release/third-party.sh` が作り、`collect` が全部に入っていることを確かめる。
ライセンス文を同梱していない crate が依存に加わるとそこで失敗するので、上流の文を `.github/release/licenses/` に置いて `extra()` に足す。

## 失敗したとき

- 版の不一致や配布物の欠けはワークフローが失敗させ、Release は作られない。直したコミットを `main` に入れ、タグを付け直す
  （公開前に限る: `git push --delete origin v0.1.0`、`git tag -d v0.1.0`、作りかけの下書きがあれば GitHub 上で削除）。
- 公開した後は、タグを動かさず次の版を出す。

## 次の版

`.github/release/check-versions.sh` が見るファイルの版をすべて上げ、6 つの `Cargo.lock`（ルート、`bindings/gdal`、`apps/viewer/src-tauri`、`apps/pack-ntfs`、`fuzz`、`benchmarks/compare`）と
`apps/viewer/package-lock.json` を更新し（CI は `--locked` と `npm ci` で作るため。`fuzz` と `benchmarks/compare` の古さは CI では見つからない）、`docs/release-notes/v<版>.md` を書く。
