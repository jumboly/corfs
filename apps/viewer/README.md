# CORFS Viewer

CORFS アーカイブを開いて中を見るデスクトップアプリ（Tauri v2 + Svelte 5）。現在は段階 1（読むだけ）と段階 2a（レイアウト・一覧の並び・使い勝手）。
計画と範囲は `docs/viewer-plan.md`。

## 構成

```text
apps/viewer/
├── src-tauri/   Rust（クレート corfs-viewer。ルート workspace の外。独自の Cargo.lock と target/）
├── src/         フロントエンド（Svelte 5 + TypeScript + Vite）
├── tests/       Playwright（モックのバックエンドでブラウザーから操作）
└── screenshots/ Playwright が保存した主要画面（ライト・ダーク）
```

- ファイル本体は IPC ではなくカスタムスキーム `corfs:` で WebView に渡す（`src-tauri/src/protocol.rs` に安全上の規則）。
- フロントエンドがバックエンドと話すのは `src/lib/api.ts` だけ。`vite --mode mock` でメモリー上の偽アーカイブ（`src/lib/backend/mock.ts`）に差し替わる。
- 画面の文言はすべて `src/lib/strings.ts`。
- Rust 側の主なモジュール: `listing`（フォルダー先・キー順のページング、前方一致の位置決め）、`sorted`（10 万件以下のディレクトリの並べ替えとそのキャッシュ）、
  `natural`（自然順の比較）、`preview`（表示方法と文字コードの判定）、`gdal`（`/vsicorfs/` 形式）、`settings`（レイアウトと前回の場所）、`recent`、`registry`、`protocol`。

## 実行

```sh
cd apps/viewer
npm ci
cargo tauri dev                 # 開発（http://localhost:1420 の Vite を使う）
npm run dev:mock                # バックエンドなしでブラウザーで見る（http://localhost:1421/?open）
```

## ビルド

```sh
cargo tauri build --debug       # src-tauri/target/debug/bundle/macos/CORFS Viewer.app
cargo tauri build               # リリース
```

成果物は数 GB になる（`src-tauri/target/`）。不要になったら `cargo clean --manifest-path src-tauri/Cargo.toml` と `rm -rf node_modules`。

未署名のビルドを配布・起動する際の注意（Gatekeeper / SmartScreen）は `docs/viewer-plan.md` 3 節「段階 4」を参照。

## テスト

```sh
cargo test --manifest-path src-tauri/Cargo.toml   # Rust: 一覧の順序とページング、前方一致、並べ替え、文字コード判定、設定、GDAL パス、Range ほか
npm test                                          # vitest: 仮想スクロール・ページング、レイアウト計算、履歴、パンくず、入力ジャンプ、文字コード
npm run check                                     # svelte-check（型）
npm run build                                     # 本番ビルド
npx playwright install --only-shell chromium      # 初回のみ
npm run e2e                                       # Playwright（モック）。screenshots/ を更新する

# 実アプリの自己診断: 起動し、引数のアーカイブを開いて一覧を表示し、WebView の中で次を確かめて "ok" を出力して終了する（終了コード 0）。
# corfs: スキーム（Range・HEAD・パストラバーサル拒否・<img>）、フォルダーが先に並ぶこと、引数のアーカイブが開かれたこと、
# TextDecoder の shift_jis / euc-jp、Shift_JIS のテキスト（あれば）の判定と復号、設定の保存と読み込み（一時ディレクトリを使う）。
CORFS_VIEWER_SELF_TEST=1 "src-tauri/target/debug/bundle/macos/CORFS Viewer.app/Contents/MacOS/corfs-viewer" path/to/archive.corfs

# 並べ替えの実測（1 回だけ。リリースビルド）
cargo test --manifest-path src-tauri/Cargo.toml --release --lib -- --ignored --nocapture measure
```

## キーボード操作

| 操作 | キー |
|---|---|
| 一覧の移動 | ↑ ↓、PageUp / PageDown、Home / End（途中から表示中の Home は先頭から読み直す） |
| フォルダーを開く / 上の階層へ | Enter・⌘↓ / Backspace・⌘↑ |
| 入力した文字の名前へジャンプ | 一覧で文字を打つ（1 秒止めると打ち直し） |
| クイックルック | Space（閉じる: Space / Esc、前後のファイル: ← → ↑ ↓） |
| パスを編集 | ⌘L（またはパンくずの空いているところをクリック。Enter で移動、Esc で取り消し） |
| 戻る / 進む | ⌘[ / ⌘]（マウスの戻る・進むボタンも） |
| パスをコピー / GDAL 用のパスをコピー | ⌥⌘C / ⇧⌥⌘C（右クリックのメニューにもある） |
| コンテキストメニュー | 右クリック、Shift+F10 |
| ツリー / プレビュー / 詳細を隠す・表示 | ⌃⌘S / ⇧⌘P / ⌥⌘I |
| 境界（スプリッター） | Tab で選んで ← → または ↑ ↓（Shift で大きく）、Enter で隠す・戻す、Home で隠す、End で最大。ダブルクリックで既定の大きさ |

## 段階 1 に含むもの

開く（ダイアログ、ドラッグ&ドロップ、コマンドライン引数、最近開いたもの）、遅延読み込みのツリー、
仮想スクロール + カーソルによるページングの一覧、プレビュー（画像・テキスト・16 進ダンプ）、詳細表示、
パス入力でのジャンプ、キーボード操作、名前を付けて保存、ライト/ダーク、大文字・小文字を区別しないアーカイブの表示、
開いているアーカイブのファイルが変更されたときの検出（5 秒ごと）。

## 段階 2a で足したもの

- レイアウト: 3 つの境界をドラッグ・キーボードで調整。端まで寄せると隠れ、ツールバーのボタンとショートカットで戻す。
  大きさと表示状態は設定ディレクトリの `settings.json` に保存（ピクセルで持ち、ウィンドウを小さくすると一覧以外が先に縮む・隠れる）。
  「アーカイブ情報」は折りたたみ（既定は見出しだけ）。インデックスの大きさを表示。
- 一覧の並び: フォルダーが先。10 万件以下のディレクトリは Rust 側で全件を読んで並べ替え（既定は自然順。列見出しで名前・種類・サイズ、昇順・降順）、
  一覧は並べ替え済みの結果をページ単位で読む。10 万件を超えるディレクトリはアーカイブの順（キー順）で、見出しは押せない（理由をツールチップと「アーカイブの順」の表示で示す）。
  ツリーのフォルダーは、1 ページ（200 件）に収まるときは自然順、それ以上はキー順。
- 使い勝手: パンくずと戻る・進む（選択も復元）、入力した文字へのジャンプ（巨大なディレクトリでは見つけた位置から一覧を表示し直す）、
  パスのコピー（アーカイブ内パスと `/vsicorfs/…`）、クイックルック、文字コードの切り替え（UTF-8 / Shift_JIS / EUC-JP）、
  前回のアーカイブと場所の復元（コマンドライン引数があればそちらを開く。変わっていたら開かずに知らせる）。
- 詳細: ファイルのオフセットと CRC-32C。大文字・小文字を区別しないアーカイブでパス入力した後も、格納された表記を表示する。

含まない（段階 2b 以降）: pack / verify / extract、検索、リモート URL、地図プレビュー、自動更新、設定画面。
