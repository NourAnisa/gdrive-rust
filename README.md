# Google Drive Desktop (Rust)

Lightweight native desktop GUI client for Google Drive built with Rust, [`eframe`](https://github.com/emilk/egui) (`glow` OpenGL backend), and [`google-drive3`](https://crates.io/crates/google-drive3).

![Google Drive Desktop](assets/preview.png)

## Features

- **Native & Lightweight:** ~9 MB single binary, no Electron/Chromium overhead, zero background CPU/RAM usage when closed.
- **Multi-Account Manager:** Save multiple Google accounts and switch between them in one click.
- **Full Drive Navigation:** Browse **My Drive**, **Drive Bersama (Shared Drives)**, **Berbintang (Starred)**, **Dibagikan (Shared with Me)**, and **Sampah (Trash)** with breadcrumbs, sorting, type filters, and pagination.
- **Upload, Download & Folder Sync:**
  - Multi-file & recursive folder upload (file picker or drag & drop) via resumable upload.
  - Streaming file & recursive folder download (auto-exports Google Docs → `.pdf`, Sheets → `.xlsx`, Slides → `.pptx`) with live progress bar and **Cancel** button.
  - **Recursive Folder Sync / Backup** with configurable **Auto-Sync** interval (5 / 15 / 30 min) and in-place file updates (`files().update`) to avoid duplicates.
- **File Management & Preview:**
  - Quick side-panel preview for images (`PNG`, `JPG`, `WEBP`, `GIF`) and text/code files.
  - Right-click & `⋮` menu for **Detail & Revisions**, **Share / Permissions** (public link & email invites), **Copy Link**, **Rename**, **Move**, **Trash / Restore**, and **Empty Trash**.
  - Custom default download folder in **Pengaturan** and **Dark / Light** theme toggle.

## Keyboard Shortcuts

- `F5` — Refresh current folder
- `Ctrl + F` — Focus search bar
- `Delete` — Delete selected items
- `Esc` — Close open modals or preview panel

## Prerequisites

1. [Rust](https://rustup.rs/) (`cargo` and `rustc`)
2. A Google Cloud project with **Google Drive API** enabled and an **OAuth 2.0 Client ID (Desktop app)** JSON file.

## Setup

1. Clone this repository:
   ```bash
   git clone https://github.com/NourAnisa/gdrive-rust.git
   cd gdrive-rust
   ```
2. Copy the example credentials template and fill in your Google Cloud OAuth credentials (or replace it with the downloaded Desktop OAuth JSON renamed to `client_secret.json`):
   ```bash
   cp client_secret.example.json client_secret.json
   ```
3. Build and run:
   ```bash
   cargo run --release
   ```
   On first launch, your browser opens automatically to complete Google OAuth login. Tokens are stored locally in `accounts/`.

## Security Notice

Never commit `client_secret.json`, `tokencache.json`, or `accounts/` to version control. All are excluded in `.gitignore`.

## Cross-Platform Support

- **Windows, Linux, & macOS (Siap Jalan):**
  - **Windows:** `cargo build --release`
  - **Linux (Ubuntu/Debian):** Install `libgtk-3-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libssl-dev`, lalu `cargo build --release`
  - **macOS (Apple Silicon / Intel):** `cargo build --release`
- **Android & iPhone (iOS):**
  - Mesin UI (`egui`/`eframe`) mendukung Android & iOS, tetapi build `.apk`/`.ipa` memerlukan **Android SDK/NDK** (`cargo-apk`/`android-activity`) dan **macOS + Xcode** (untuk iOS), serta adaptasi khusus mobile untuk file picker (`rfd` khusus desktop) dan OAuth redirect (`ASWebAuthenticationSession` / Android Custom Tabs).

## License

[MIT](LICENSE)
