# RakuTrans AI v2

[English](README.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md)

Ứng dụng Desktop & CLI dịch tài liệu bằng AI mã nguồn mở (**AGPL-3.0-or-later**), viết thuần bằng **Rust + Tauri 2 + Svelte 5**.

Hỗ trợ dịch giữ nguyên bố cục cho **PDF (`.pdf`)**, **Word (`.docx`)**, **Excel (`.xlsx`)**, **PowerPoint (`.pptx`)**, **CSV/TSV (`.csv`, `.tsv`)**, **JSON (`.json`)**, **Plain Text (`.txt`)** và **Markdown (`.md`)** — kèm bộ chuyển đổi định dạng offline thuần Rust hỗ trợ **19 cặp định dạng**.

---

## Công nghệ sử dụng (v2)

- **Lõi xử lý**: Rust Workspace (Edition 2024, MSRV 1.92) — không cần Python ở runtime
- **Giao diện (GUI)**: Tauri 2 + Svelte 5 + TypeScript + Vite
- **Dịch PDF tại chỗ**: MuPDF (`mupdf`) nhận diện bảng vector, tự chọn font hệ thống theo ngôn ngữ và hỗ trợ xuất PDF song ngữ xen kẽ trang
- **Tài liệu Office (DOCX / PPTX / XLSX)**: Bộ vá XML không mất dữ liệu (`ooxml-patch` trên `zip` + `xot`), bảo toàn công thức, biểu đồ, hyperlink, ghi chú và xuất Excel song ngữ
- **Chuyển đổi định dạng offline**: Thuần Rust 19 cặp định dạng (PDF, DOCX, PPTX, XLSX, CSV/TSV, Markdown, TXT); tùy chọn dùng LibreOffice (`soffice`) cho `docx → pdf` với fallback flow-PDF tích hợp sẵn
- **Nền tảng AI**: REST client bất đồng bộ trực tiếp (`reqwest`) cho **Google Gemini**, **OpenAI** (và server tương thích như Ollama / LM Studio), **Anthropic Claude**
- **Bảo mật & Cache**: Lưu API key an toàn trong OS Keychain / Credential Manager (`keyring`, không bao giờ ghi plaintext vào `config.json`), bộ nhớ đệm dịch thuật SQLite WAL (`rusqlite` + `blake3`)

## Tài liệu hướng dẫn

- [Hướng dẫn Cài đặt Nâng cao & Tốc độ (kèm sơ đồ)](docs/ADVANCED_SETTINGS.vi.md) — giải thích các preset tốc độ, chia batch/chunk, Custom API Server URL (Ollama / LM Studio / Proxy công ty) và xử lý lỗi HTTP 429.

---

## Khởi chạy cho nhà phát triển

### Yêu cầu môi trường

- **Rust** (stable `>= 1.92`) kèm `cargo`, `rustfmt`, `clippy`
- **Node.js** (`>= 20`) & `npm`
- **Riêng Linux**: `libwebkit2gtk-4.1-dev`, `libappindicator3-dev`, `librsvg2-dev`, `patchelf`, `libclang-dev`, `libssl-dev`, `pkg-config`

### Chạy ứng dụng Desktop (Dev Mode)

```bash
cd apps/desktop
npm install
npm run tauri dev
```

### Sử dụng CLI (Headless)

```bash
# Xem thông tin ứng dụng & định dạng hỗ trợ
cargo run -p rakutrans-cli -- info

# Phân tích cấu trúc file trước khi dịch (hỗ trợ --json)
cargo run -p rakutrans-cli -- inspect path/to/document.pdf --json

# Dịch tài liệu (API key lấy từ OS Keychain hoặc biến môi trường GEMINI_API_KEY / OPENAI_API_KEY / ANTHROPIC_API_KEY)
cargo run -p rakutrans-cli -- translate path/to/report.xlsx --target vi --bilingual

# Chuyển đổi định dạng offline (không gọi AI)
cargo run -p rakutrans-cli -- convert path/to/slides.pptx --to md

# Quản lý bộ nhớ đệm SQLite
cargo run -p rakutrans-cli -- cache stats
cargo run -p rakutrans-cli -- cache clear
```

### Chạy kiểm thử & Kiểm tra chất lượng

```bash
(cd apps/desktop && npm run check && npm run build)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo-deny check advisories licenses sources
```

---

## Đóng gói & Phát hành

### Tự build bộ cài đặt Desktop

```bash
cd apps/desktop
npm ci
npm run tauri build
```

File cài đặt được tạo trong `target/release/bundle/`:
- **macOS**: `.app` & `.dmg`
- **Windows**: NSIS `-setup.exe` & `.msi`
- **Linux**: `.AppImage` & `.deb`

### Tải về & Cập nhật (Người dùng cuối)

Tải phiên bản mới nhất tại [GitHub Releases](https://github.com/phunglb-pivot/rakutrans/releases):

- **macOS (`.dmg`)**: Thoát RakuTrans AI (`⌘Q`), mở file `.dmg`, kéo **RakuTrans AI.app** vào **Applications** và chọn **Replace**. *(Trên bản chưa ký số/notarize, nếu Gatekeeper chặn lần mở đầu tiên, chọn **System Settings → Privacy & Security → Open Anyway** hoặc chạy `xattr -cr "/Applications/RakuTrans AI.app"`.)*
- **Windows (`-setup.exe`)**: Chạy thẳng bộ cài NSIS để cài mới hoặc nâng cấp. *(Nếu Windows SmartScreen hiện cảnh báo trên bản chưa ký số, chọn **More info → Run anyway**.)*
- **Linux (`.AppImage` / `.deb`)**: Cấp quyền chạy cho `.AppImage` hoặc cài gói `.deb`.
- **Kiểm tra cập nhật trong app**: Tự động kiểm tra GitHub Releases khi khởi động (tùy chỉnh trong **Cài đặt → Phiên bản & Cập nhật**).

### Quy trình phát hành phiên bản mới (Maintainer)

1. Cập nhật đồng bộ version tại `Cargo.toml` (`[workspace.package].version`), `apps/desktop/src-tauri/tauri.conf.json` và `apps/desktop/package.json`, sau đó commit lên `main`.
2. Tạo và đẩy tag:
   ```bash
   git tag v2.0.0 && git push origin main v2.0.0
   ```
3. GitHub Actions ([.github/workflows/release.yml](.github/workflows/release.yml)) tự động kiểm tra khớp version, chạy `cargo-deny` và test, build bộ cài macOS/Windows/Linux + CLI, tạo `SHA256SUMS.txt` và đăng lên GitHub Releases.

## Giấy phép

Phát hành theo giấy phép **GNU Affero General Public License v3.0 or later (`AGPL-3.0-or-later`)**. Xem chi tiết tại [LICENSE](LICENSE).
