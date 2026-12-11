# Google Drive Desktop (Rust)

Lightweight native desktop GUI client for Google Drive built with Rust, [`eframe`](https://github.com/emilk/egui), and [`google-drive3`](https://crates.io/crates/google-drive3).

## Features

- **Native & Lightweight:** No Electron/Chromium overhead; zero background CPU/RAM usage when closed.
- **Browse, Search & Sort:** Navigate folders with breadcrumbs, double-click to open folders, search by name, sort by Name / Newest / Size, and paginate with "Muat lebih banyak".
- **Multi-File Upload & Progress:** Resumable upload with live progress bar via native multi-file picker or **drag & drop**.
- **Streaming Download & Auto-Export:** Stream downloads straight to `Downloads` with live progress bar (auto-exports Google Docs → `.pdf`, Sheets → `.xlsx`, Slides → `.pptx`) and collision-safe filenames.
- **File Management:** Create folders, rename items, copy Drive links to clipboard, and move to Trash or delete permanently.
- **Dark / Light Theme:** Switch between Dark and Light modes anytime.
- **Windows App Icon:** Embedded multi-resolution `.ico` in the compiled `.exe`.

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
   On first launch, a Google OAuth login URL will appear. After granting access, your token is cached locally in `tokencache.json`.

## Security Notice

Never commit `client_secret.json` or `tokencache.json` to version control. Both are excluded in `.gitignore`.

## License

[MIT](LICENSE)
