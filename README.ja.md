# RakuTrans AI v2

[English](README.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md)

**Rust + Tauri 2 + Svelte 5** で構築された高速・ネイティブなオープンソース（**AGPL-3.0-or-later**）AIドキュメント翻訳デスクトップ & CLI アプリケーションです。

**PDF (`.pdf`)**、**Word (`.docx`)**、**Excel (`.xlsx`)**、**PowerPoint (`.pptx`)**、**CSV/TSV (`.csv`, `.tsv`)**、**JSON (`.json`)**、**プレーンテキスト (`.txt`)**、**Markdown (`.md`)** のレイアウト・書式・数式を保ったまま翻訳できるほか、**19組のフォーマット変換**をオフラインかつ純Rustで実行できます。

---

## 使用技術 (v2)

- **コアエンジン**: Rust Workspace（Edition 2024, MSRV 1.92）— 実行時に Python 不要
- **デスクトップ GUI**: Tauri 2 + Svelte 5 + TypeScript + Vite
- **インプレース PDF 翻訳**: MuPDF（`mupdf` crate）によるベクター表検出・スクリプト別 OS フォント選択・バイリンガル交互ページ PDF 出力
- **Office 文書 (DOCX / PPTX / XLSX)**: ロスレス XML パッチャー（`ooxml-patch`: `zip` + `xot`）により数式・グラフ・ハイパーリンク・コメント・バイリンガルシートを保持
- **オフライン形式変換**: 純 Rust の 19 組変換（PDF, DOCX, PPTX, XLSX, CSV/TSV, Markdown, TXT）。`docx → pdf` は LibreOffice (`soffice`) 優先＋内蔵 MuPDF フォールバック対応
- **AI プロバイダー**: 非同期 REST クライアント（`reqwest`）による **Google Gemini**、**OpenAI**（Ollama / LM Studio 等の互換サーバー含む）、**Anthropic Claude** 直接接続
- **セキュリティ & キャッシュ**: OS キーチェーン / 資格情報マネージャー（`keyring`）で API キーを安全に保管（`config.json` には平文保存しません）、SQLite WAL 翻訳メモリキャッシュ（`rusqlite` + `blake3`）

## ドキュメント

- [速度・詳細設定ガイド（図解付き）](docs/ADVANCED_SETTINGS.ja.md) — レート制限プリセット、文書分割、カスタム API サーバー URL（Ollama / LM Studio / 社内プロキシ）の仕組みと HTTP 429 トラブルシューティング。

---

## 開発者向けクイックスタート

### 必要環境

- **Rust**（stable `>= 1.92`、`cargo` / `rustfmt` / `clippy`）
- **Node.js**（`>= 20`）& `npm`
- **Linux のみ**: `libwebkit2gtk-4.1-dev`, `libappindicator3-dev`, `librsvg2-dev`, `patchelf`, `libclang-dev`, `libssl-dev`, `pkg-config`

### デスクトップアプリを起動（開発モード）

```bash
cd apps/desktop
npm install
npm run tauri dev
```

### ヘッドレス CLI の使い方

```bash
# アプリ情報と対応形式を表示
cargo run -p rakutrans-cli -- info

# ドキュメント構造と推定リクエスト数を解析（--json 対応）
cargo run -p rakutrans-cli -- inspect path/to/document.pdf --json

# ドキュメント翻訳（APIキーは OS キーチェーンまたは環境変数から取得）
cargo run -p rakutrans-cli -- translate path/to/report.xlsx --target ja --bilingual

# オフライン形式変換（AI API 不要）
cargo run -p rakutrans-cli -- convert path/to/slides.pptx --to md

# SQLite 翻訳キャッシュ管理
cargo run -p rakutrans-cli -- cache stats
cargo run -p rakutrans-cli -- cache clear
```

### テスト・品質チェック

```bash
(cd apps/desktop && npm run check && npm run build)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo-deny check advisories licenses sources
```

---

## パッケージング & リリース

### ローカルでのインストーラービルド

```bash
cd apps/desktop
npm ci
npm run tauri build
```

成果物は `target/release/bundle/` に出力されます：
- **macOS**: `.app` & `.dmg`
- **Windows**: NSIS `-setup.exe` & `.msi`
- **Linux**: `.AppImage` & `.deb`

### インストール・アップデート（ユーザー向け）

[GitHub Releases](https://github.com/phunglb-pivot/rakutrans/releases) から最新版をダウンロードしてください：

- **macOS (`.dmg`)**: RakuTrans AI を終了（`⌘Q`）し、`.dmg` を開いて **RakuTrans AI.app** を **Applications** へドラッグし **「置き換える (Replace)」** を選択します。*(未署名ビルドで初回起動がブロックされた場合は、**システム設定 → プライバシーとセキュリティ → このまま開く**、または `xattr -cr "/Applications/RakuTrans AI.app"` を実行してください。)*
- **Windows (`-setup.exe`)**: NSIS インストーラーをそのまま実行してインストール・上書き更新できます。*(未署名ビルドで SmartScreen 警告が出た場合は **詳細情報 → 実行** を選択してください。)*
- **Linux (`.AppImage` / `.deb`)**: `.AppImage` に実行権限を付与して起動するか、`.deb` パッケージを導入してください。
- **アプリ内アップデート確認**: 起動時に GitHub Releases を自動確認します（**設定 → バージョン・アップデート** から変更可能）。

### 新バージョンのリリース手順（開発者向け）

1. `Cargo.toml`（`[workspace.package].version`）、`apps/desktop/src-tauri/tauri.conf.json`、`apps/desktop/package.json` のバージョンを揃えて更新し、`main` にコミットします。
2. 一致するタグを作成してプッシュします：
   ```bash
   git tag v2.0.0 && git push origin main v2.0.0
   ```
3. GitHub Actions（[.github/workflows/release.yml](.github/workflows/release.yml)）がバージョン整合チェック、`cargo-deny`・テスト実行、macOS/Windows/Linux インストーラーおよび CLI バイナリのビルド、`SHA256SUMS.txt` 生成、GitHub Releases への公開を自動実行します。

## ライセンス

**GNU Affero General Public License v3.0 or later (`AGPL-3.0-or-later`)** のもとで公開されています。詳細は [LICENSE](LICENSE) を参照してください。
