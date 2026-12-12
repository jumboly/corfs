# CORFS Viewer

CORFS アーカイブを開いて中を見るデスクトップアプリ（Tauri v2 + Svelte 5）。現在は段階 1（読むだけ）。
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
cargo test --manifest-path src-tauri/Cargo.toml   # Rust: レジストリ、ページング、Range、Content-Type、パス検証、破損
npm test                                          # vitest: 仮想スクロール・ページング、パス
npm run check                                     # svelte-check（型）
npm run build                                     # 本番ビルド
npx playwright install --only-shell chromium      # 初回のみ
npm run e2e                                       # Playwright（モック）。screenshots/ を更新する

# 実アプリの自己診断: 起動し、引数のアーカイブを開いて一覧を表示し、WebView から corfs: スキームで
# ファイルを取得（Range・HEAD・パストラバーサル拒否・<img>）して "ok" を出力して終了する（終了コード 0）
CORFS_VIEWER_SELF_TEST=1 "src-tauri/target/debug/bundle/macos/CORFS Viewer.app/Contents/MacOS/corfs-viewer" path/to/archive.corfs
```

## 段階 1 に含むもの・含まないもの

含む: 開く（ダイアログ、ドラッグ&ドロップ、コマンドライン引数、最近開いたもの）、遅延読み込みのツリー、
仮想スクロール + カーソルによるページングの一覧、プレビュー（画像・テキスト・16 進ダンプ）、詳細表示、
パス入力でのジャンプ、キーボード操作、名前を付けて保存、ライト/ダーク、大文字・小文字を区別しないアーカイブの表示、
開いているアーカイブのファイルが変更されたときの検出（5 秒ごと）。

含まない: pack / verify / extract、検索、リモート URL、地図プレビュー、自動更新、設定画面（段階 2 以降）。
ファイルごとのオフセット・CRC は `corfs` の公開 API に無いため表示しない。
