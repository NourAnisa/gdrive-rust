use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use eframe::egui;
use google_drive3::{DriveHub, hyper_rustls, hyper_util};

pub type Hub = DriveHub<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
>;

pub const MAX_THUMBNAIL_CACHE: usize = 48;
pub const MAX_TRANSFER_HISTORY: usize = 120;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DriveItem {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub is_folder: bool,
    pub starred: bool,
    pub size_bytes: Option<i64>,
    pub md5_checksum: Option<String>,
    pub thumbnail_link: Option<String>,
    pub modified_str: String,
    pub web_view_link: Option<String>,
    pub parents: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewTab {
    MyDrive,
    SharedDrives,
    Starred,
    Shared,
    Trash,
}

impl ViewTab {
    pub fn label_i18n(self, en: bool) -> &'static str {
        if en {
            match self {
                ViewTab::MyDrive => "My Drive",
                ViewTab::SharedDrives => "Shared Drives",
                ViewTab::Starred => "Starred",
                ViewTab::Shared => "Shared with Me",
                ViewTab::Trash => "Trash",
            }
        } else {
            match self {
                ViewTab::MyDrive => "My Drive",
                ViewTab::SharedDrives => "Drive Bersama",
                ViewTab::Starred => "Berbintang",
                ViewTab::Shared => "Dibagikan",
                ViewTab::Trash => "Sampah",
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct RevisionEntry {
    pub id: String,
    pub modified_str: String,
    pub size_bytes: Option<i64>,
    pub author: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SizeFilter {
    All,
    Over10MB,
    Over100MB,
}

impl SizeFilter {
    pub fn label_i18n(self, en: bool) -> &'static str {
        if en {
            match self {
                SizeFilter::All => "Size: All",
                SizeFilter::Over10MB => "Size: >10 MB",
                SizeFilter::Over100MB => "Size: >100 MB",
            }
        } else {
            match self {
                SizeFilter::All => "Ukuran: Semua",
                SizeFilter::Over10MB => "Ukuran: >10 MB",
                SizeFilter::Over100MB => "Ukuran: >100 MB",
            }
        }
    }

    pub fn next(self) -> Self {
        match self {
            SizeFilter::All => SizeFilter::Over10MB,
            SizeFilter::Over10MB => SizeFilter::Over100MB,
            SizeFilter::Over100MB => SizeFilter::All,
        }
    }

    pub fn matches(self, item: &DriveItem) -> bool {
        match self {
            SizeFilter::All => true,
            SizeFilter::Over10MB => item.size_bytes.unwrap_or(0) >= 10 * 1024 * 1024,
            SizeFilter::Over100MB => item.size_bytes.unwrap_or(0) >= 100 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UploadConflictMode {
    Rename,
    Overwrite,
    Skip,
}

impl UploadConflictMode {
    pub fn from_str(s: &str) -> Self {
        match s {
            "overwrite" => Self::Overwrite,
            "skip" => Self::Skip,
            _ => Self::Rename,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rename => "rename",
            Self::Overwrite => "overwrite",
            Self::Skip => "skip",
        }
    }

    pub fn label_i18n(self, en: bool) -> &'static str {
        if en {
            match self {
                Self::Rename => "Keep Both (Rename)",
                Self::Overwrite => "Overwrite Existing",
                Self::Skip => "Skip Existing",
            }
        } else {
            match self {
                Self::Rename => "Simpan Keduanya",
                Self::Overwrite => "Timpa File Lama",
                Self::Skip => "Lewati Jika Ada",
            }
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Rename => Self::Overwrite,
            Self::Overwrite => Self::Skip,
            Self::Skip => Self::Rename,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TypeFilter {
    All,
    Folders,
    Images,
    Docs,
    Videos,
}

impl TypeFilter {
    pub fn label_i18n(self, en: bool) -> &'static str {
        if en {
            match self {
                TypeFilter::All => "Type: All",
                TypeFilter::Folders => "Type: Folders",
                TypeFilter::Images => "Type: Images",
                TypeFilter::Docs => "Type: Docs",
                TypeFilter::Videos => "Type: Videos",
            }
        } else {
            match self {
                TypeFilter::All => "Filter: Semua",
                TypeFilter::Folders => "Filter: Folder",
                TypeFilter::Images => "Filter: Gambar",
                TypeFilter::Docs => "Filter: Dokumen",
                TypeFilter::Videos => "Filter: Video",
            }
        }
    }

    pub fn next(self) -> Self {
        match self {
            TypeFilter::All => TypeFilter::Folders,
            TypeFilter::Folders => TypeFilter::Images,
            TypeFilter::Images => TypeFilter::Docs,
            TypeFilter::Docs => TypeFilter::Videos,
            TypeFilter::Videos => TypeFilter::All,
        }
    }

    pub fn matches(self, item: &DriveItem) -> bool {
        match self {
            TypeFilter::All => true,
            TypeFilter::Folders => item.is_folder,
            TypeFilter::Images => is_image_item(item),
            TypeFilter::Docs => {
                is_text_item(item)
                    || item.mime_type.starts_with("application/vnd.google-apps.")
                        && !item.is_folder
                    || item.name.to_lowercase().ends_with(".pdf")
            }
            TypeFilter::Videos => {
                let lower = item.name.to_lowercase();
                item.mime_type.starts_with("video/")
                    || lower.ends_with(".mp4")
                    || lower.ends_with(".mkv")
                    || lower.ends_with(".mov")
                    || lower.ends_with(".avi")
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct PermEntry {
    pub id: String,
    pub perm_type: String,
    pub role: String,
    pub email: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Name,
    Newest,
    Size,
}

impl SortMode {
    pub fn label_i18n(self, en: bool) -> &'static str {
        if en {
            match self {
                SortMode::Name => "Sort: Name",
                SortMode::Newest => "Sort: Newest",
                SortMode::Size => "Sort: Size",
            }
        } else {
            match self {
                SortMode::Name => "Urut: Nama",
                SortMode::Newest => "Urut: Terbaru",
                SortMode::Size => "Urut: Ukuran",
            }
        }
    }

    pub fn order_by(self) -> &'static str {
        match self {
            SortMode::Name => "folder,name",
            SortMode::Newest => "folder,modifiedTime desc",
            SortMode::Size => "folder,quotaBytesUsed desc",
        }
    }

    pub fn next(self) -> Self {
        match self {
            SortMode::Name => SortMode::Newest,
            SortMode::Newest => SortMode::Size,
            SortMode::Size => SortMode::Name,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AccountEntry {
    pub id: String,
    pub email: String,
    pub token_file: String,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct AccountRegistry {
    pub active_id: Option<String>,
    pub accounts: Vec<AccountEntry>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SyncProfile {
    pub name: String,
    pub local_dir: String,
    pub drive_folder_id: String,
    pub drive_folder_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PinnedFolder {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AppSettings {
    pub sync_local_dir: Option<String>,
    pub download_dir: Option<String>,
    #[serde(default)]
    pub auto_sync_minutes: u64,
    #[serde(default)]
    pub sync_profiles: Vec<SyncProfile>,
    #[serde(default = "default_true")]
    pub dark_mode: bool,
    #[serde(default)]
    pub view_grid: bool,
    #[serde(default)]
    pub sort_mode: String,
    #[serde(default = "default_lang")]
    pub language: String,
    #[serde(default = "default_docs_fmt")]
    pub export_docs_fmt: String,
    #[serde(default = "default_sheets_fmt")]
    pub export_sheets_fmt: String,
    #[serde(default = "default_slides_fmt")]
    pub export_slides_fmt: String,
    #[serde(default = "default_conflict_mode")]
    pub upload_conflict_mode: String,
    #[serde(default)]
    pub pinned_folders: Vec<PinnedFolder>,
    #[serde(default)]
    pub sync_two_way: bool,
    #[serde(default)]
    pub bandwidth_limit_kbps: u64,
}

fn default_true() -> bool {
    true
}

fn default_lang() -> String {
    "id".to_string()
}

fn default_docs_fmt() -> String {
    "pdf".to_string()
}

fn default_sheets_fmt() -> String {
    "xlsx".to_string()
}

fn default_slides_fmt() -> String {
    "pptx".to_string()
}

fn default_conflict_mode() -> String {
    "rename".to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            sync_local_dir: None,
            download_dir: None,
            auto_sync_minutes: 0,
            sync_profiles: Vec::new(),
            dark_mode: true,
            view_grid: false,
            sort_mode: "name".to_string(),
            language: "id".to_string(),
            export_docs_fmt: "pdf".to_string(),
            export_sheets_fmt: "xlsx".to_string(),
            export_slides_fmt: "pptx".to_string(),
            upload_conflict_mode: "rename".to_string(),
            pinned_folders: Vec::new(),
            sync_two_way: false,
            bandwidth_limit_kbps: 0,
        }
    }
}

pub fn export_mime_and_ext(google_mime: &str, settings: &AppSettings) -> Option<(&'static str, &'static str)> {
    match google_mime {
        "application/vnd.google-apps.document" => Some(match settings.export_docs_fmt.as_str() {
            "docx" => (
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "docx",
            ),
            "txt" => ("text/plain", "txt"),
            "md" => ("text/markdown", "md"),
            _ => ("application/pdf", "pdf"),
        }),
        "application/vnd.google-apps.spreadsheet" => Some(match settings.export_sheets_fmt.as_str() {
            "csv" => ("text/csv", "csv"),
            "pdf" => ("application/pdf", "pdf"),
            _ => (
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "xlsx",
            ),
        }),
        "application/vnd.google-apps.presentation" => Some(match settings.export_slides_fmt.as_str() {
            "pdf" => ("application/pdf", "pdf"),
            _ => (
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                "pptx",
            ),
        }),
        _ => None,
    }
}

pub fn export_options_for_mime(google_mime: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    match google_mime {
        "application/vnd.google-apps.document" => &[
            ("PDF (.pdf)", "application/pdf", "pdf"),
            (
                "Word (.docx)",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "docx",
            ),
            ("Plain Text (.txt)", "text/plain", "txt"),
            ("Markdown (.md)", "text/markdown", "md"),
        ],
        "application/vnd.google-apps.spreadsheet" => &[
            (
                "Excel (.xlsx)",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "xlsx",
            ),
            ("CSV (.csv)", "text/csv", "csv"),
            ("PDF (.pdf)", "application/pdf", "pdf"),
        ],
        "application/vnd.google-apps.presentation" => &[
            (
                "PowerPoint (.pptx)",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                "pptx",
            ),
            ("PDF (.pdf)", "application/pdf", "pdf"),
        ],
        _ => &[],
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SearchTimeFilter {
    Anytime,
    Last7Days,
    Last30Days,
}

impl SearchTimeFilter {
    pub fn label_i18n(self, en: bool) -> &'static str {
        if en {
            match self {
                SearchTimeFilter::Anytime => "Time: Any",
                SearchTimeFilter::Last7Days => "Time: 7 Days",
                SearchTimeFilter::Last30Days => "Time: 30 Days",
            }
        } else {
            match self {
                SearchTimeFilter::Anytime => "Waktu: Semua",
                SearchTimeFilter::Last7Days => "Waktu: 7 Hari",
                SearchTimeFilter::Last30Days => "Waktu: 30 Hari",
            }
        }
    }

    pub fn next(self) -> Self {
        match self {
            SearchTimeFilter::Anytime => SearchTimeFilter::Last7Days,
            SearchTimeFilter::Last7Days => SearchTimeFilter::Last30Days,
            SearchTimeFilter::Last30Days => SearchTimeFilter::Anytime,
        }
    }

    pub fn days_ago(self) -> Option<u64> {
        match self {
            SearchTimeFilter::Anytime => None,
            SearchTimeFilter::Last7Days => Some(7),
            SearchTimeFilter::Last30Days => Some(30),
        }
    }
}

pub struct QuotaInfo {
    pub email: String,
    pub used_bytes: i64,
    pub limit_bytes: Option<i64>,
}

pub enum PreviewContent {
    Text(String),
    CsvTable(Vec<Vec<String>>),
    Image(egui::TextureHandle),
    Unsupported(String),
}

pub fn parse_csv_preview(bytes: &[u8]) -> Vec<Vec<String>> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .take(80)
        .map(|line| {
            line.split(',')
                .take(12)
                .map(|cell| cell.trim().trim_matches('"').to_string())
                .collect()
        })
        .collect()
}

pub struct PreviewState {
    pub item_name: String,
    pub content: PreviewContent,
}

#[derive(Clone, Debug)]
pub enum TransferKind {
    Upload,
    Download,
    Sync,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferStatus {
    Success,
    Failed,
}

#[derive(Clone, Debug)]
pub struct TransferRecord {
    pub kind: TransferKind,
    pub status: TransferStatus,
    pub summary: String,
    pub local_path: Option<PathBuf>,
    pub retry_item: Option<DriveItem>,
}

#[derive(Clone, Debug)]
pub struct DuplicateGroup {
    pub size_bytes: i64,
    pub items: Vec<DriveItem>,
}

#[derive(Clone, Debug, Default)]
pub struct StorageScanResult {
    pub duplicates: Vec<DuplicateGroup>,
    pub largest_files: Vec<DriveItem>,
    pub total_scanned: usize,
    pub duplicate_waste_bytes: i64,
}

pub struct TransferProgress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancelled: AtomicBool,
    pub paused: AtomicBool,
    pub items_done: AtomicU64,
    pub items_total: AtomicU64,
    pub started_at: std::time::Instant,
    pub current_file: std::sync::Mutex<String>,
    pub last_repaint_ms: AtomicU64,
    pub max_bytes_per_sec: AtomicU64,
}

impl TransferProgress {
    pub fn new(total: u64) -> Self {
        Self {
            done: AtomicU64::new(0),
            total: AtomicU64::new(total),
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            items_done: AtomicU64::new(0),
            items_total: AtomicU64::new(0),
            started_at: std::time::Instant::now(),
            current_file: std::sync::Mutex::new(String::new()),
            last_repaint_ms: AtomicU64::new(0),
            max_bytes_per_sec: AtomicU64::new(0),
        }
    }

    pub fn set_bandwidth_limit_kbps(&self, kbps: u64) {
        self.max_bytes_per_sec.store(kbps.saturating_mul(1024), Ordering::Relaxed);
    }

    pub fn excess_delay_ms(&self) -> u64 {
        let max_bps = self.max_bytes_per_sec.load(Ordering::Relaxed);
        if max_bps == 0 {
            return 0;
        }
        let done = self.done.load(Ordering::Relaxed);
        let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
        let expected_ms = done.saturating_mul(1000) / max_bps.max(1);
        expected_ms.saturating_sub(elapsed_ms).min(150)
    }

    pub fn set_items_total(&self, total: u64) {
        self.items_total.store(total, Ordering::Relaxed);
    }

    pub fn inc_items_done(&self) {
        self.items_done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_current_file(&self, name: &str) {
        if let Ok(mut g) = self.current_file.lock() {
            *g = name.to_string();
        }
    }

    pub fn current_file_name(&self) -> String {
        self.current_file
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn toggle_pause(&self) {
        let cur = self.paused.load(Ordering::Relaxed);
        self.paused.store(!cur, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn should_repaint(&self) -> bool {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        let prev = self.last_repaint_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(prev) >= 80 {
            self.last_repaint_ms.store(now_ms, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn speed_bytes_per_sec(&self) -> f64 {
        let elapsed = self.started_at.elapsed().as_secs_f64();
        if elapsed < 0.15 {
            return 0.0;
        }
        self.done.load(Ordering::Relaxed) as f64 / elapsed
    }

    pub fn eta_display(&self) -> String {
        let total = self.total.load(Ordering::Relaxed);
        let done = self.done.load(Ordering::Relaxed);
        let speed = self.speed_bytes_per_sec();
        if total == 0 || done >= total || speed < 1.0 {
            return "--".to_string();
        }
        let rem_secs = ((total - done) as f64 / speed).round() as u64;
        if rem_secs < 60 {
            format!("{rem_secs}s")
        } else if rem_secs < 3600 {
            format!("{}m {:02}s", rem_secs / 60, rem_secs % 60)
        } else {
            format!("{}h {:02}m", rem_secs / 3600, (rem_secs % 3600) / 60)
        }
    }

    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return None;
        }
        let done = self.done.load(Ordering::Relaxed).min(total);
        Some(done as f32 / total as f32)
    }

    pub fn summary(&self) -> String {
        let done = self.done.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        let speed = self.speed_bytes_per_sec();
        let speed_str = if speed >= 1.0 {
            format!(" • {}/s", format_size(Some(speed as i64)))
        } else {
            String::new()
        };
        if total > 0 {
            format!(
                "{} / {} ({:.0}%){} • ETA: {}",
                format_size(Some(done as i64)),
                format_size(Some(total as i64)),
                (done as f64 / total as f64 * 100.0).min(100.0),
                speed_str,
                self.eta_display()
            )
        } else if done > 0 {
            format!("{}{}", format_size(Some(done as i64)), speed_str)
        } else {
            String::new()
        }
    }

    pub fn detail_line(&self) -> String {
        let name = self.current_file_name();
        let it_done = self.items_done.load(Ordering::Relaxed);
        let it_total = self.items_total.load(Ordering::Relaxed);
        let state = if self.is_paused() { " [Dijeda]" } else { "" };
        if it_total > 1 && !name.is_empty() {
            format!("{name} ({}/{it_total}){state}", (it_done + 1).min(it_total))
        } else if !name.is_empty() {
            format!("{name}{state}")
        } else {
            format!("Mentransfer...{state}")
        }
    }
}

pub struct ProgressReader<R> {
    pub inner: R,
    pub progress: Arc<TransferProgress>,
    pub ctx: egui::Context,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.progress.is_paused() {
            if self.progress.is_cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Transfer dibatalkan",
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if self.progress.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Transfer dibatalkan",
            ));
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.progress.done.fetch_add(n as u64, Ordering::Relaxed);
            if self.progress.should_repaint() {
                self.ctx.request_repaint();
            }
            let delay = self.progress.excess_delay_ms();
            if delay > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
        }
        Ok(n)
    }
}

impl<R: Seek> Seek for ProgressReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let offset = self.inner.seek(pos)?;
        self.progress.done.store(offset, Ordering::Relaxed);
        Ok(offset)
    }
}

pub enum BgMessage {
    Connected {
        hub: Arc<Hub>,
        quota: Option<QuotaInfo>,
    },
    FilesLoaded {
        items: Vec<DriveItem>,
        next_page_token: Option<String>,
        append: bool,
    },
    FoldersForMove(Vec<DriveItem>),
    PermissionsLoaded(Vec<PermEntry>),
    RevisionsLoaded(Vec<RevisionEntry>),
    AuthUrl(String),
    PreviewLoaded {
        item_name: String,
        bytes: Vec<u8>,
        is_image: bool,
        is_text: bool,
    },
    ThumbnailLoaded {
        item_id: String,
        bytes: Vec<u8>,
    },
    StorageScanDone(StorageScanResult),
    ActionDone(String, bool),
    DownloadDone(String, PathBuf, Option<DriveItem>),
    DownloadFailed(String, Option<DriveItem>),
    Error(String),
}

pub struct Palette {
    pub canvas: egui::Color32,
    pub panel: egui::Color32,
    pub border: egui::Color32,
    pub card: egui::Color32,
    pub card_border: egui::Color32,
    pub text_primary: egui::Color32,
    pub text_secondary: egui::Color32,
    pub text_muted: egui::Color32,
    pub accent: egui::Color32,
    pub link: egui::Color32,
    pub danger_bg: egui::Color32,
    pub danger_fg: egui::Color32,
    pub error_text: egui::Color32,
}

impl Palette {
    pub fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                canvas: egui::Color32::from_rgb(11, 17, 32),
                panel: egui::Color32::from_rgb(17, 24, 39),
                border: egui::Color32::from_rgb(30, 41, 59),
                card: egui::Color32::from_rgb(23, 33, 52),
                card_border: egui::Color32::from_rgb(38, 52, 77),
                text_primary: egui::Color32::from_rgb(241, 245, 249),
                text_secondary: egui::Color32::from_rgb(148, 163, 184),
                text_muted: egui::Color32::from_rgb(100, 116, 139),
                accent: egui::Color32::from_rgb(37, 99, 235),
                link: egui::Color32::from_rgb(96, 165, 250),
                danger_bg: egui::Color32::from_rgb(69, 26, 26),
                danger_fg: egui::Color32::from_rgb(252, 165, 165),
                error_text: egui::Color32::from_rgb(248, 113, 113),
            }
        } else {
            Self {
                canvas: egui::Color32::from_rgb(241, 245, 249),
                panel: egui::Color32::from_rgb(255, 255, 255),
                border: egui::Color32::from_rgb(226, 232, 240),
                card: egui::Color32::from_rgb(255, 255, 255),
                card_border: egui::Color32::from_rgb(203, 213, 225),
                text_primary: egui::Color32::from_rgb(15, 23, 42),
                text_secondary: egui::Color32::from_rgb(71, 85, 105),
                text_muted: egui::Color32::from_rgb(100, 116, 139),
                accent: egui::Color32::from_rgb(37, 99, 235),
                link: egui::Color32::from_rgb(37, 99, 235),
                danger_bg: egui::Color32::from_rgb(254, 226, 226),
                danger_fg: egui::Color32::from_rgb(185, 28, 28),
                error_text: egui::Color32::from_rgb(220, 38, 38),
            }
        }
    }
}

pub fn item_badge(item: &DriveItem) -> (&'static str, egui::Color32, egui::Color32) {
    if item.is_folder {
        return (
            "FOLDER",
            egui::Color32::from_rgb(66, 48, 18),
            egui::Color32::from_rgb(251, 191, 36),
        );
    }
    match item.mime_type.as_str() {
        "application/vnd.google-apps.document" => (
            "DOC",
            egui::Color32::from_rgb(23, 46, 84),
            egui::Color32::from_rgb(96, 165, 250),
        ),
        "application/vnd.google-apps.spreadsheet" => (
            "SHEET",
            egui::Color32::from_rgb(20, 62, 43),
            egui::Color32::from_rgb(74, 222, 128),
        ),
        "application/vnd.google-apps.presentation" => (
            "SLIDE",
            egui::Color32::from_rgb(68, 43, 20),
            egui::Color32::from_rgb(251, 146, 60),
        ),
        _ => (
            "FILE",
            egui::Color32::from_rgb(38, 50, 68),
            egui::Color32::from_rgb(203, 213, 225),
        ),
    }
}

pub fn is_image_item(item: &DriveItem) -> bool {
    let lower = item.name.to_lowercase();
    item.mime_type.starts_with("image/")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
}

pub fn is_text_item(item: &DriveItem) -> bool {
    let lower = item.name.to_lowercase();
    item.mime_type.starts_with("text/")
        || item.mime_type == "application/json"
        || lower.ends_with(".txt")
        || lower.ends_with(".md")
        || lower.ends_with(".json")
        || lower.ends_with(".csv")
        || lower.ends_with(".log")
        || lower.ends_with(".rs")
        || lower.ends_with(".toml")
        || lower.ends_with(".py")
        || lower.ends_with(".js")
        || lower.ends_with(".ts")
}

pub fn apply_theme(ctx: &egui::Context, dark: bool) {
    let theme = if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ctx.set_theme(theme);

    let mut visuals = if dark {
        let mut v = egui::Visuals::dark();
        v.window_fill = egui::Color32::from_rgb(17, 24, 39);
        v.panel_fill = egui::Color32::from_rgb(11, 17, 32);
        v.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(23, 33, 52);
        v.widgets.inactive.bg_fill = egui::Color32::from_rgb(38, 52, 77);
        v.widgets.hovered.bg_fill = egui::Color32::from_rgb(51, 65, 85);
        v.widgets.active.bg_fill = egui::Color32::from_rgb(37, 99, 235);
        v
    } else {
        let mut v = egui::Visuals::light();
        v.window_fill = egui::Color32::from_rgb(255, 255, 255);
        v.panel_fill = egui::Color32::from_rgb(241, 245, 249);
        v.widgets.inactive.bg_fill = egui::Color32::from_rgb(226, 232, 240);
        v.widgets.hovered.bg_fill = egui::Color32::from_rgb(203, 213, 225);
        v.widgets.active.bg_fill = egui::Color32::from_rgb(37, 99, 235);
        v
    };
    visuals.selection.bg_fill = egui::Color32::from_rgb(37, 99, 235);
    ctx.set_visuals_of(theme, visuals);

    let mut style = (*ctx.style_of(theme)).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    ctx.set_style_of(theme, style);
}

pub fn open_local_folder(dir: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(dir).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(dir).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android"), not(target_os = "ios")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = dir;
    }
}

pub fn format_size(size: Option<i64>) -> String {
    let Some(bytes) = size else {
        return "-".to_string();
    };
    let b = bytes as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.1} KB", b / 1024.0)
    } else if b < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", b / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn count_total_bytes(paths: &[PathBuf]) -> u64 {
    let mut total = 0u64;
    for p in paths {
        if p.is_file() {
            total += std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        } else if p.is_dir() {
            if let Ok(entries) = std::fs::read_dir(p) {
                let sub: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                total += count_total_bytes(&sub);
            }
        }
    }
    total
}

pub fn unique_download_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|e| e.to_str());

    for idx in 1..1000 {
        let numbered = match ext {
            Some(e) => format!("{stem} ({idx}).{e}"),
            None => format!("{stem} ({idx})"),
        };
        let p = dir.join(numbered);
        if !p.exists() {
            return p;
        }
    }
    candidate
}

pub fn rfc3339_days_ago(days: u64) -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .saturating_sub(days * 86_400);
    let z = (secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T00:00:00Z")
}
