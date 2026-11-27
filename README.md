# RakuTrans AI v2

[English](README.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md)

Fast, native, open-source (**AGPL-3.0-or-later**) Desktop & CLI AI document translator built in **Rust + Tauri 2 + Svelte 5**.

Translates **PDF (`.pdf`)**, **Word (`.docx`)**, **Excel (`.xlsx`)**, **PowerPoint (`.pptx`)**, **CSV/TSV (`.csv`, `.tsv`)**, **JSON (`.json`)**, **Plain Text (`.txt`)**, and **Markdown (`.md`)** while preserving document structure, styles, formulas, and layout — plus an offline pure-Rust converter supporting **19 cross-format conversion pairs**.

---

## Tech Stack (v2)

- **Core & Engine**: Rust (Edition 2024, MSRV 1.92) workspace — zero Python required at runtime
- **Desktop GUI**: Tauri 2 + Svelte 5 + TypeScript + Vite
- **In-Place PDF Engine**: MuPDF (`mupdf` crate) with vector table detection, script-aware OS font selection, and bilingual interleaved PDF export
- **Office Formats (DOCX / PPTX / XLSX)**: Custom lossless XML patcher (`ooxml-patch` via `zip` + `xot`) preserving formulas, charts, themes, hyperlinks, comments, and bilingual Excel sheets
- **Offline Format Converter**: Pure-Rust 19-pair converter (PDF, DOCX, PPTX, XLSX, CSV/TSV, Markdown, TXT), with optional LibreOffice (`soffice`) acceleration for `docx → pdf` and built-in MuPDF fallback
- **AI Providers**: Direct async REST clients (`reqwest`) for **Google Gemini**, **OpenAI** (and OpenAI-compatible servers like Ollama / LM Studio), and **Anthropic Claude**
- **Security & Storage**: OS Keychain / Credential Manager (`keyring`) for API keys (never stored in plaintext JSON), SQLite WAL translation memory cache (`rusqlite` + `blake3`)

## Documentation

- [Speed & Advanced Settings Guide (with Diagrams)](docs/ADVANCED_SETTINGS.md) — rate-limit presets, document batching, Custom API Server URLs (Ollama / LM Studio / corporate proxies), and troubleshooting HTTP 429 errors.

---

## Development Quick Start

### Prerequisites

- **Rust** (stable `>= 1.92`) with `cargo`, `rustfmt`, `clippy`
- **Node.js** (`>= 20`) & `npm`
- **Linux only**: `libwebkit2gtk-4.1-dev`, `libappindicator3-dev`, `librsvg2-dev`, `patchelf`, `libclang-dev`, `libssl-dev`, `pkg-config`

### Run Desktop App (Dev Mode)

```bash
cd apps/desktop
npm install
npm run tauri dev
```

### Run Headless CLI

```bash
# Show app info & supported formats
cargo run -p rakutrans-cli -- info

# Inspect a document (supports --json)
cargo run -p rakutrans-cli -- inspect path/to/document.pdf --json

# Translate a document (API key from OS Keychain or GEMINI_API_KEY / OPENAI_API_KEY / ANTHROPIC_API_KEY)
cargo run -p rakutrans-cli -- translate path/to/report.xlsx --target vi --bilingual

# Convert between formats offline (zero AI calls)
cargo run -p rakutrans-cli -- convert path/to/slides.pptx --to md

# Manage SQLite translation memory cache
cargo run -p rakutrans-cli -- cache stats
cargo run -p rakutrans-cli -- cache clear
```

### Run Tests & Quality Checks

```bash
(cd apps/desktop && npm run check && npm run build)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo-deny check advisories licenses sources
```

---

## Packaging & Releases

### Build Standalone Desktop Installers Locally

```bash
cd apps/desktop
npm ci
npm run tauri build
```

Generated bundles are written under `target/release/bundle/`:
- **macOS**: `.app` & `.dmg`
- **Windows**: NSIS `-setup.exe` & `.msi`
- **Linux**: `.AppImage` & `.deb`

### Downloading & Upgrading (End Users)

Download the latest release from [GitHub Releases](https://github.com/phunglb-pivot/rakutrans/releases):

- **macOS (`.dmg`)**: Quit RakuTrans AI (`⌘Q`), open the `.dmg`, drag **RakuTrans AI.app** into **Applications**, and choose **Replace**. *(On unsigned builds, allow first launch via **System Settings → Privacy & Security → Open Anyway** or run `xattr -cr "/Applications/RakuTrans AI.app"`.)*
- **Windows (`-setup.exe`)**: Run the installer directly to install or upgrade. *(If Windows SmartScreen appears on unsigned builds, click **More info → Run anyway**.)*
- **Linux (`.AppImage` / `.deb`)**: Run `chmod +x *.AppImage && ./RakuTrans*.AppImage` or install the `.deb`.
- **In-App Update Check**: RakuTrans AI checks GitHub Releases automatically on startup (configurable under **Settings → Application & Updates**).

### Publishing a New Release (Maintainers)

1. Update the version consistently in `Cargo.toml` (`[workspace.package].version`), `apps/desktop/src-tauri/tauri.conf.json`, and `apps/desktop/package.json`, then commit to `main`.
2. Tag and push:
   ```bash
   git tag v2.0.0 && git push origin main v2.0.0
   ```
3. GitHub Actions ([.github/workflows/release.yml](.github/workflows/release.yml)) verifies version alignment, runs `cargo-deny` and workspace tests, builds macOS/Windows/Linux installers + CLI binaries, generates `SHA256SUMS.txt`, and publishes the GitHub Release.

## License

Licensed under the **GNU Affero General Public License v3.0 or later (`AGPL-3.0-or-later`)**. See [LICENSE](LICENSE) for details.
