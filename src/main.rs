#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

use eframe::egui;
use google_drive3::api::{File, Permission, Scope};
use google_drive3::{DriveHub, hyper_rustls, hyper_util, yup_oauth2};
use http_body_util::BodyExt;

type Hub = DriveHub<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
>;

#[derive(Clone, Debug)]
struct DriveItem {
    id: String,
    name: String,
    mime_type: String,
    is_folder: bool,
    starred: bool,
    size_bytes: Option<i64>,
    modified_str: String,
    web_view_link: Option<String>,
    parents: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewTab {
    MyDrive,
    SharedDrives,
    Starred,
    Shared,
    Trash,
}

impl ViewTab {
    fn label_i18n(self, en: bool) -> &'static str {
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
struct RevisionEntry {
    id: String,
    modified_str: String,
    size_bytes: Option<i64>,
    author: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TypeFilter {
    All,
    Folders,
    Images,
    Docs,
    Videos,
}

impl TypeFilter {
    fn label_i18n(self, en: bool) -> &'static str {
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

    fn next(self) -> Self {
        match self {
            TypeFilter::All => TypeFilter::Folders,
            TypeFilter::Folders => TypeFilter::Images,
            TypeFilter::Images => TypeFilter::Docs,
            TypeFilter::Docs => TypeFilter::Videos,
            TypeFilter::Videos => TypeFilter::All,
        }
    }

    fn matches(self, item: &DriveItem) -> bool {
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
struct PermEntry {
    id: String,
    perm_type: String,
    role: String,
    email: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMode {
    Name,
    Newest,
    Size,
}

impl SortMode {
    fn label_i18n(self, en: bool) -> &'static str {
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

    fn order_by(self) -> &'static str {
        match self {
            SortMode::Name => "folder,name",
            SortMode::Newest => "folder,modifiedTime desc",
            SortMode::Size => "folder,quotaBytesUsed desc",
        }
    }

    fn next(self) -> Self {
        match self {
            SortMode::Name => SortMode::Newest,
            SortMode::Newest => SortMode::Size,
            SortMode::Size => SortMode::Name,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct AccountEntry {
    id: String,
    email: String,
    token_file: String,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct AccountRegistry {
    active_id: Option<String>,
    accounts: Vec<AccountEntry>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct SyncProfile {
    name: String,
    local_dir: String,
    drive_folder_id: String,
    drive_folder_name: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct AppSettings {
    sync_local_dir: Option<String>,
    download_dir: Option<String>,
    #[serde(default)]
    auto_sync_minutes: u64,
    #[serde(default)]
    sync_profiles: Vec<SyncProfile>,
    #[serde(default = "default_true")]
    dark_mode: bool,
    #[serde(default)]
    view_grid: bool,
    #[serde(default)]
    sort_mode: String,
    #[serde(default = "default_lang")]
    language: String,
}

fn default_true() -> bool {
    true
}

fn default_lang() -> String {
    "id".to_string()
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
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchTimeFilter {
    Anytime,
    Last7Days,
    Last30Days,
}

impl SearchTimeFilter {
    fn label_i18n(self, en: bool) -> &'static str {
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

    fn next(self) -> Self {
        match self {
            SearchTimeFilter::Anytime => SearchTimeFilter::Last7Days,
            SearchTimeFilter::Last7Days => SearchTimeFilter::Last30Days,
            SearchTimeFilter::Last30Days => SearchTimeFilter::Anytime,
        }
    }

    fn days_ago(self) -> Option<u64> {
        match self {
            SearchTimeFilter::Anytime => None,
            SearchTimeFilter::Last7Days => Some(7),
            SearchTimeFilter::Last30Days => Some(30),
        }
    }
}

struct QuotaInfo {
    email: String,
    used_bytes: i64,
    limit_bytes: Option<i64>,
}

enum PreviewContent {
    Text(String),
    Image(egui::TextureHandle),
    Unsupported(String),
}

struct PreviewState {
    item_name: String,
    content: PreviewContent,
}

struct TransferProgress {
    done: AtomicU64,
    total: AtomicU64,
    cancelled: AtomicBool,
}

impl TransferProgress {
    fn new(total: u64) -> Self {
        Self {
            done: AtomicU64::new(0),
            total: AtomicU64::new(total),
            cancelled: AtomicBool::new(false),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return None;
        }
        let done = self.done.load(Ordering::Relaxed).min(total);
        Some(done as f32 / total as f32)
    }

    fn summary(&self) -> String {
        let done = self.done.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        if total > 0 {
            format!(
                "{} / {} ({:.0}%)",
                format_size(Some(done as i64)),
                format_size(Some(total as i64)),
                (done as f64 / total as f64 * 100.0).min(100.0)
            )
        } else if done > 0 {
            format_size(Some(done as i64))
        } else {
            String::new()
        }
    }
}

struct ProgressReader<R> {
    inner: R,
    progress: Arc<TransferProgress>,
    ctx: egui::Context,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.progress.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Transfer dibatalkan",
            ));
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.progress.done.fetch_add(n as u64, Ordering::Relaxed);
            self.ctx.request_repaint();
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

enum BgMessage {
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
    ActionDone(String, bool),
    DownloadDone(String, PathBuf),
    Error(String),
}

struct GDriveApp {
    rt: tokio::runtime::Runtime,
    hub: Option<Arc<Hub>>,
    quota: Option<QuotaInfo>,
    tx: mpsc::Sender<BgMessage>,
    rx: mpsc::Receiver<BgMessage>,

    tab: ViewTab,
    items: Vec<DriveItem>,
    selected_ids: HashSet<String>,
    next_page_token: Option<String>,
    breadcrumbs: Vec<(String, String)>,
    search_query: String,
    search_in_folder_only: bool,
    search_time_filter: SearchTimeFilter,
    sort_mode: SortMode,
    type_filter: TypeFilter,
    view_grid: bool,
    dark_mode: bool,

    busy: bool,
    auth_url: Option<String>,
    progress: Option<Arc<TransferProgress>>,
    status_text: String,
    status_is_error: bool,
    activity_log: Vec<String>,
    show_log_modal: bool,

    preview: Option<PreviewState>,
    registry: AccountRegistry,
    settings: AppSettings,
    show_accounts_modal: bool,
    show_settings_modal: bool,
    show_new_folder: bool,
    new_folder_name: String,
    rename_target: Option<(DriveItem, String)>,
    move_target: Option<DriveItem>,
    move_folders: Vec<DriveItem>,
    share_target: Option<DriveItem>,
    share_perms: Vec<PermEntry>,
    share_email: String,
    share_role: String,
    sync_local_dir: Option<PathBuf>,
    sync_profile_name: String,
    show_sync_modal: bool,
    last_sync_at: Option<std::time::Instant>,
    detail_target: Option<DriveItem>,
    detail_revisions: Vec<RevisionEntry>,
    confirm_empty_trash: bool,
    last_download_dir: Option<PathBuf>,
    focus_search: bool,
    clipboard_cut: Vec<DriveItem>,
    confirm_delete: Option<DriveItem>,
}

impl GDriveApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create Tokio runtime");
        let (tx, rx) = mpsc::channel();
        let registry = load_or_migrate_registry();
        let settings = load_settings();
        let saved_sync_dir = settings.sync_local_dir.as_deref().map(PathBuf::from);
        let dark_mode = settings.dark_mode;
        let view_grid = settings.view_grid;
        let sort_mode = match settings.sort_mode.as_str() {
            "newest" => SortMode::Newest,
            "size" => SortMode::Size,
            _ => SortMode::Name,
        };
        apply_theme(&cc.egui_ctx, dark_mode);

        let mut app = Self {
            rt,
            hub: None,
            quota: None,
            tx,
            rx,
            tab: ViewTab::MyDrive,
            items: Vec::new(),
            selected_ids: HashSet::new(),
            next_page_token: None,
            breadcrumbs: vec![("root".to_string(), "My Drive".to_string())],
            search_query: String::new(),
            search_in_folder_only: false,
            search_time_filter: SearchTimeFilter::Anytime,
            sort_mode,
            type_filter: TypeFilter::All,
            view_grid,
            dark_mode,
            busy: true,
            auth_url: None,
            progress: None,
            status_text: "Menghubungkan ke Google Drive...".to_string(),
            status_is_error: false,
            activity_log: Vec::new(),
            show_log_modal: false,
            preview: None,
            registry,
            settings,
            show_accounts_modal: false,
            show_settings_modal: false,
            show_new_folder: false,
            new_folder_name: String::new(),
            rename_target: None,
            move_target: None,
            move_folders: Vec::new(),
            share_target: None,
            share_perms: Vec::new(),
            share_email: String::new(),
            share_role: "reader".to_string(),
            sync_local_dir: saved_sync_dir,
            sync_profile_name: String::new(),
            show_sync_modal: false,
            last_sync_at: None,
            detail_target: None,
            detail_revisions: Vec::new(),
            confirm_empty_trash: false,
            last_download_dir: None,
            focus_search: false,
            clipboard_cut: Vec::new(),
            confirm_delete: None,
        };

        app.connect_drive(cc.egui_ctx.clone());
        app
    }

    fn is_en(&self) -> bool {
        self.settings.language == "en"
    }

    fn tr<'a>(&self, id: &'a str, en: &'a str) -> &'a str {
        if self.is_en() { en } else { id }
    }

    fn paste_cut_items(&mut self, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        if self.clipboard_cut.is_empty() {
            return;
        }
        let dest_id = self.current_folder_id();
        let items = std::mem::take(&mut self.clipboard_cut);
        let count = items.len();
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!(
            "{} {count} item...",
            self.tr("Memindahkan", "Moving")
        );

        self.rt.spawn(async move {
            for item in &items {
                if item.id == dest_id {
                    continue;
                }
                let remove_parents = item.parents.join(",");
                let mut req = hub
                    .files()
                    .update(File::default(), &item.id)
                    .add_scope(Scope::Full)
                    .supports_all_drives(true)
                    .add_parents(&dest_id);
                if !remove_parents.is_empty() {
                    req = req.remove_parents(&remove_parents);
                }
                if let Err(e) = req.doit_without_upload().await {
                    let _ = tx.send(BgMessage::Error(format!("Gagal memindahkan: {e}")));
                    ctx.request_repaint();
                    return;
                }
            }
            let _ = tx.send(BgMessage::ActionDone(
                format!("{count} item dipindahkan"),
                true,
            ));
            ctx.request_repaint();
        });
    }

    fn push_log(&mut self, entry: &str) {
        self.activity_log.push(entry.to_string());
        if self.activity_log.len() > 100 {
            self.activity_log.remove(0);
        }
    }

    fn copy_item(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Membuat salinan {}...", item.name);

        self.rt.spawn(async move {
            let meta = File {
                name: Some(format!("Salinan - {}", item.name)),
                ..Default::default()
            };
            match hub
                .files()
                .copy(meta, &item.id)
                .add_scope(Scope::Full)
                .supports_all_drives(true)
                .doit()
                .await
            {
                Ok(c) => {
                    let cname = c.1.name.unwrap_or_else(|| item.name.clone());
                    let _ = tx.send(BgMessage::ActionDone(
                        format!("Salinan dibuat: {cname}"),
                        true,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal membuat salinan: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn current_folder_id(&self) -> String {
        self.breadcrumbs
            .last()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| "root".to_string())
    }

    fn connect_drive(&mut self, ctx: egui::Context) {
        self.busy = true;
        self.auth_url = None;
        self.hub = None;
        self.quota = None;
        self.items.clear();
        self.next_page_token = None;
        self.selected_ids.clear();
        self.preview = None;
        self.status_is_error = false;
        self.status_text = "Menghubungkan ke Google Drive...".to_string();

        let tx = self.tx.clone();
        let order_by = self.sort_mode.order_by().to_string();
        let ui_ctx = ctx.clone();
        let token_rel = self.active_token_file();
        self.rt.spawn(async move {
            match init_hub(tx.clone(), ui_ctx.clone(), &token_rel).await {
                Ok(hub) => {
                    let hub = Arc::new(hub);
                    let quota = fetch_quota(&hub).await.ok();
                    let _ = tx.send(BgMessage::Connected {
                        hub: hub.clone(),
                        quota,
                    });
                    match fetch_files(
                        &hub,
                        ViewTab::MyDrive,
                        Some("root"),
                        None,
                        &order_by,
                        None,
                    )
                    .await
                    {
                        Ok((items, next_page_token)) => {
                            let _ = tx.send(BgMessage::FilesLoaded {
                                items,
                                next_page_token,
                                append: false,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(BgMessage::Error(format!("Gagal memuat file: {e}")));
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("{e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn active_token_file(&self) -> String {
        if let Some(active) = &self.registry.active_id {
            if let Some(acc) = self.registry.accounts.iter().find(|a| &a.id == active) {
                return acc.token_file.clone();
            }
        }
        "accounts/acc_1.json".to_string()
    }

    fn active_account_label(&self) -> String {
        if let Some(active) = &self.registry.active_id {
            if let Some(acc) = self.registry.accounts.iter().find(|a| &a.id == active) {
                return acc.email.clone();
            }
        }
        "Akun".to_string()
    }

    fn switch_account(&mut self, account_id: String, ctx: egui::Context) {
        self.registry.active_id = Some(account_id);
        save_registry(&self.registry);
        self.tab = ViewTab::MyDrive;
        self.breadcrumbs = vec![("root".to_string(), "My Drive".to_string())];
        self.search_query.clear();
        self.connect_drive(ctx);
    }

    fn add_new_account(&mut self, ctx: egui::Context) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(1);
        let id = format!("acc_{ts}");
        let token_file = format!("accounts/{id}.json");
        self.registry.accounts.push(AccountEntry {
            id: id.clone(),
            email: "Akun Baru (Menunggu Login)".to_string(),
            token_file,
        });
        self.registry.active_id = Some(id);
        save_registry(&self.registry);
        self.tab = ViewTab::MyDrive;
        self.breadcrumbs = vec![("root".to_string(), "My Drive".to_string())];
        self.search_query.clear();
        self.connect_drive(ctx);
    }

    fn remove_account(&mut self, account_id: &str, ctx: egui::Context) {
        if let Some(pos) = self.registry.accounts.iter().position(|a| a.id == account_id) {
            let removed = self.registry.accounts.remove(pos);
            let _ = std::fs::remove_file(resolve_app_file(&removed.token_file));
        }
        if self.registry.active_id.as_deref() == Some(account_id) {
            self.registry.active_id = self.registry.accounts.first().map(|a| a.id.clone());
            if self.registry.accounts.is_empty() {
                self.add_new_account(ctx);
                return;
            }
            save_registry(&self.registry);
            self.tab = ViewTab::MyDrive;
            self.breadcrumbs = vec![("root".to_string(), "My Drive".to_string())];
            self.connect_drive(ctx);
        } else {
            save_registry(&self.registry);
        }
    }

    fn refresh_current(&mut self, ctx: egui::Context, page_token: Option<String>) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let append = page_token.is_some();
        if !append {
            self.selected_ids.clear();
        }
        self.busy = true;
        self.progress = None;
        self.status_is_error = false;
        self.status_text = if append {
            "Memuat halaman berikutnya...".to_string()
        } else {
            "Memuat daftar file...".to_string()
        };

        let tab = self.tab;
        let folder_id = self.current_folder_id();
        let search = self.search_query.trim().to_string();
        let in_folder_only = self.search_in_folder_only;
        let modified_after = self.search_time_filter.days_ago().map(rfc3339_days_ago);
        let order_by = self.sort_mode.order_by().to_string();
        let tx = self.tx.clone();

        self.rt.spawn(async move {
            let search_opt = if search.is_empty() {
                None
            } else {
                Some(search.as_str())
            };
            if tab == ViewTab::SharedDrives && folder_id == "drives_root" && search_opt.is_none() {
                match fetch_shared_drives(&hub).await {
                    Ok((items, next_page_token)) => {
                        let _ = tx.send(BgMessage::FilesLoaded {
                            items,
                            next_page_token,
                            append,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(BgMessage::Error(format!("Gagal memuat Drive Bersama: {e}")));
                    }
                }
                ctx.request_repaint();
                return;
            }

            let folder_opt = if (tab == ViewTab::MyDrive || tab == ViewTab::SharedDrives)
                && (search_opt.is_none() || in_folder_only)
                && folder_id != "drives_root"
            {
                Some(folder_id.as_str())
            } else {
                None
            };

            match fetch_files_filtered(
                &hub,
                tab,
                folder_opt,
                search_opt,
                modified_after.as_deref(),
                &order_by,
                page_token.as_deref(),
            )
            .await
            {
                Ok((items, next_page_token)) => {
                    let _ = tx.send(BgMessage::FilesLoaded {
                        items,
                        next_page_token,
                        append,
                    });
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal memuat file: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn upload_as_zip(&mut self, paths: Vec<PathBuf>, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() {
            return;
        }
        let parent_id = self.current_folder_id();
        let total = count_total_bytes(&files);
        let progress = Arc::new(TransferProgress::new(total));
        self.progress = Some(progress.clone());
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Mengompres {} file menjadi ZIP...", files.len());

        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let zip_name = format!("upload_{ts}.zip");
            let temp_zip = std::env::temp_dir().join(&zip_name);

            let build_res: Result<(), Box<dyn std::error::Error + Send + Sync>> = (|| {
                let f = std::fs::File::create(&temp_zip)?;
                let mut zw = zip::ZipWriter::new(f);
                let opts = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated);
                for p in &files {
                    let name = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file");
                    zw.start_file(name, opts)?;
                    let mut src = std::fs::File::open(p)?;
                    std::io::copy(&mut src, &mut zw)?;
                }
                zw.finish()?;
                Ok(())
            })();

            if let Err(e) = build_res {
                let _ = std::fs::remove_file(&temp_zip);
                let _ = tx.send(BgMessage::Error(format!("Gagal membuat ZIP: {e}")));
                ctx.request_repaint();
                return;
            }

            let zip_size = std::fs::metadata(&temp_zip).map(|m| m.len()).unwrap_or(0);
            progress.total.store(zip_size, Ordering::Relaxed);
            let res = do_upload_resumable(&hub, &temp_zip, &parent_id, progress, ctx.clone()).await;
            let _ = std::fs::remove_file(&temp_zip);
            match res {
                Ok(name) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        format!("ZIP terupload: {name}"),
                        true,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal upload ZIP: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn download_as_zip(&mut self, items: Vec<DriveItem>, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let files: Vec<DriveItem> = items.into_iter().filter(|i| !i.is_folder).collect();
        if files.is_empty() {
            return;
        }
        let dest_root = self.resolved_download_dir();
        let total: u64 = files
            .iter()
            .map(|i| i.size_bytes.unwrap_or(0).max(0) as u64)
            .sum();
        let progress = Arc::new(TransferProgress::new(total));
        self.progress = Some(progress.clone());
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Mengemas {} file ke ZIP...", files.len());

        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let zip_path = unique_download_path(&dest_root, &format!("gdrive_bundle_{ts}.zip"));
            let mut zw = match std::fs::File::create(&zip_path).map(zip::ZipWriter::new) {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal buat ZIP: {e}")));
                    ctx.request_repaint();
                    return;
                }
            };
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);

            for item in &files {
                if progress.is_cancelled() {
                    let _ = std::fs::remove_file(&zip_path);
                    let _ = tx.send(BgMessage::Error("Transfer dibatalkan".to_string()));
                    ctx.request_repaint();
                    return;
                }
                match download_bytes_for_preview(&hub, item).await {
                    Ok(bytes) => {
                        progress
                            .done
                            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                        if zw.start_file(&item.name, opts).is_err() || zw.write_all(&bytes).is_err() {
                            let _ = std::fs::remove_file(&zip_path);
                            let _ = tx.send(BgMessage::Error("Gagal menulis entri ZIP".to_string()));
                            ctx.request_repaint();
                            return;
                        }
                        ctx.request_repaint();
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&zip_path);
                        let _ = tx.send(BgMessage::Error(format!("Gagal download {}: {e}", item.name)));
                        ctx.request_repaint();
                        return;
                    }
                }
            }
            let _ = zw.finish();
            let _ = tx.send(BgMessage::DownloadDone(
                format!("ZIP tersimpan di: {}", zip_path.display()),
                dest_root,
            ));
            ctx.request_repaint();
        });
    }

    fn upload_paths(&mut self, paths: Vec<PathBuf>, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        if paths.is_empty() {
            return;
        }

        let total_bytes = count_total_bytes(&paths);
        let progress = Arc::new(TransferProgress::new(total_bytes));
        self.progress = Some(progress.clone());

        let parent_id = self.current_folder_id();
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Mengupload {} item...", paths.len());

        self.rt.spawn(async move {
            let mut uploaded_files = 0usize;
            for path in &paths {
                let res = if path.is_dir() {
                    upload_folder_recursive(&hub, path, &parent_id, progress.clone(), ctx.clone())
                        .await
                } else if path.is_file() {
                    do_upload_resumable(&hub, path, &parent_id, progress.clone(), ctx.clone())
                        .await
                        .map(|_| 1)
                } else {
                    Ok(0)
                };

                match res {
                    Ok(n) => uploaded_files += n,
                    Err(e) => {
                        let _ = tx.send(BgMessage::Error(format!(
                            "Gagal upload ({uploaded_files} file selesai): {e}"
                        )));
                        ctx.request_repaint();
                        return;
                    }
                }
            }
            let _ = tx.send(BgMessage::ActionDone(
                format!("Berhasil mengupload {uploaded_files} file"),
                true,
            ));
            ctx.request_repaint();
        });
    }

    fn resolved_download_dir(&self) -> PathBuf {
        if let Some(custom) = &self.settings.download_dir {
            let p = PathBuf::from(custom);
            if p.is_dir() {
                return p;
            }
        }
        let user_profile = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(user_profile).join("Downloads")
    }

    fn download_items(&mut self, items: Vec<DriveItem>, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        if items.is_empty() {
            return;
        }

        let dest_root = self.resolved_download_dir();
        let total: u64 = items
            .iter()
            .map(|i| i.size_bytes.unwrap_or(0).max(0) as u64)
            .sum();
        let progress = Arc::new(TransferProgress::new(total));
        self.progress = Some(progress.clone());
        self.busy = true;
        self.status_is_error = false;
        self.status_text = if items.len() == 1 {
            format!("Mendownload {}...", items[0].name)
        } else {
            format!("Mendownload {} item...", items.len())
        };

        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let mut last_path = dest_root.clone();
            let mut file_count = 0usize;
            for item in &items {
                if item.is_folder {
                    match download_folder_recursive(
                        &hub,
                        item,
                        &dest_root,
                        progress.clone(),
                        ctx.clone(),
                    )
                    .await
                    {
                        Ok((dir_path, n)) => {
                            last_path = dir_path;
                            file_count += n;
                        }
                        Err(e) => {
                            let _ = tx.send(BgMessage::Error(format!("Gagal download folder: {e}")));
                            ctx.request_repaint();
                            return;
                        }
                    }
                } else {
                    match do_download_streaming(
                        &hub,
                        item,
                        &dest_root,
                        progress.clone(),
                        ctx.clone(),
                    )
                    .await
                    {
                        Ok(saved) => {
                            last_path = saved;
                            file_count += 1;
                        }
                        Err(e) => {
                            let _ = tx.send(BgMessage::Error(format!("Gagal download: {e}")));
                            ctx.request_repaint();
                            return;
                        }
                    }
                }
            }
            let msg = if items.len() == 1 && !items[0].is_folder {
                format!("Tersimpan di: {}", last_path.display())
            } else {
                format!("Berhasil mendownload {file_count} file ke {}", dest_root.display())
            };
            let _ = tx.send(BgMessage::DownloadDone(msg, dest_root));
            ctx.request_repaint();
        });
    }

    fn open_preview(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let is_image = is_image_item(&item);
        let is_text = is_text_item(&item);
        if !is_image && !is_text {
            self.preview = Some(PreviewState {
                item_name: item.name,
                content: PreviewContent::Unsupported(
                    "Preview cepat mendukung file gambar (PNG/JPG/WEBP/GIF) dan teks (TXT/MD/JSON/CSV/kode). Gunakan Download untuk file ini.".to_string(),
                ),
            });
            return;
        }

        if item.size_bytes.unwrap_or(0) > 10 * 1024 * 1024 {
            self.preview = Some(PreviewState {
                item_name: item.name,
                content: PreviewContent::Unsupported(
                    "File lebih dari 10 MB — silakan gunakan tombol Download.".to_string(),
                ),
            });
            return;
        }

        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Memuat preview {}...", item.name);
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match download_bytes_for_preview(&hub, &item).await {
                Ok(bytes) => {
                    let _ = tx.send(BgMessage::PreviewLoaded {
                        item_name: item.name,
                        bytes,
                        is_image,
                        is_text,
                    });
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal memuat preview: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn create_folder(&mut self, name: String, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let parent_id = self.current_folder_id();
        let tx = self.tx.clone();
        self.busy = true;
        self.progress = None;
        self.status_is_error = false;
        self.status_text = format!("Membuat folder {name}...");

        self.rt.spawn(async move {
            match do_create_folder(&hub, &name, &parent_id).await {
                Ok(created_name) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        format!("Folder dibuat: {created_name}"),
                        true,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal buat folder: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn rename_item(&mut self, item: DriveItem, new_name: String, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.progress = None;
        self.status_is_error = false;
        self.status_text = format!("Mengubah nama \"{}\"...", item.name);

        self.rt.spawn(async move {
            let meta = File {
                name: Some(new_name.clone()),
                ..Default::default()
            };
            match hub
                .files()
                .update(meta, &item.id)
                .add_scope(Scope::Full)
                .doit_without_upload()
                .await
            {
                Ok(_) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        format!("Nama diubah menjadi: {new_name}"),
                        true,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal rename: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn open_move_modal(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        self.move_target = Some(item);
        self.move_folders.clear();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if let Ok((folders, _)) = fetch_files(
                &hub,
                ViewTab::MyDrive,
                None,
                None,
                "name",
                None,
            )
            .await
            {
                let only_folders: Vec<DriveItem> =
                    folders.into_iter().filter(|f| f.is_folder).collect();
                let _ = tx.send(BgMessage::FoldersForMove(only_folders));
                ctx.request_repaint();
            }
        });
    }

    fn move_item_to(&mut self, item: DriveItem, dest_folder_id: String, dest_name: String, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Memindahkan {} ke {dest_name}...", item.name);

        self.rt.spawn(async move {
            let remove_parents = item.parents.join(",");
            let mut req = hub
                .files()
                .update(File::default(), &item.id)
                .add_scope(Scope::Full)
                .add_parents(&dest_folder_id);
            if !remove_parents.is_empty() {
                req = req.remove_parents(&remove_parents);
            }
            match req.doit_without_upload().await {
                Ok(_) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        format!("Dipindah ke {dest_name}: {}", item.name),
                        true,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal memindahkan: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn toggle_star(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        let new_star = !item.starred;
        self.busy = true;
        self.status_is_error = false;
        self.status_text = if new_star {
            format!("Menandai bintang {}...", item.name)
        } else {
            format!("Menghapus bintang {}...", item.name)
        };

        self.rt.spawn(async move {
            let meta = File {
                starred: Some(new_star),
                ..Default::default()
            };
            match hub
                .files()
                .update(meta, &item.id)
                .add_scope(Scope::Full)
                .doit_without_upload()
                .await
            {
                Ok(_) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        format!(
                            "{}: {}",
                            if new_star { "Ditandai bintang" } else { "Bintang dihapus" },
                            item.name
                        ),
                        true,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal ubah bintang: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn open_share_modal(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let id = item.id.clone();
        self.share_target = Some(item);
        self.share_perms.clear();
        self.share_email.clear();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if let Ok((_, plist)) = hub
                .permissions()
                .list(&id)
                .add_scope(Scope::Full)
                .param("fields", "permissions(id,type,role,emailAddress)")
                .doit()
                .await
            {
                let entries = plist
                    .permissions
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| PermEntry {
                        id: p.id.unwrap_or_default(),
                        perm_type: p.type_.unwrap_or_default(),
                        role: p.role.unwrap_or_default(),
                        email: p.email_address,
                    })
                    .collect();
                let _ = tx.send(BgMessage::PermissionsLoaded(entries));
                ctx.request_repaint();
            }
        });
    }

    fn add_share_permission(
        &mut self,
        file_id: String,
        perm_type: String,
        role: String,
        email: Option<String>,
        ctx: egui::Context,
    ) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = "Mengatur izin berbagi...".to_string();

        self.rt.spawn(async move {
            let perm = Permission {
                type_: Some(perm_type),
                role: Some(role),
                email_address: email,
                ..Default::default()
            };
            match hub
                .permissions()
                .create(perm, &file_id)
                .add_scope(Scope::Full)
                .doit()
                .await
            {
                Ok(_) => {
                    if let Ok((_, plist)) = hub
                        .permissions()
                        .list(&file_id)
                        .add_scope(Scope::Full)
                        .param("fields", "permissions(id,type,role,emailAddress)")
                        .doit()
                        .await
                    {
                        let entries = plist
                            .permissions
                            .unwrap_or_default()
                            .into_iter()
                            .map(|p| PermEntry {
                                id: p.id.unwrap_or_default(),
                                perm_type: p.type_.unwrap_or_default(),
                                role: p.role.unwrap_or_default(),
                                email: p.email_address,
                            })
                            .collect();
                        let _ = tx.send(BgMessage::PermissionsLoaded(entries));
                    }
                    let _ = tx.send(BgMessage::ActionDone(
                        "Izin berbagi diperbarui".to_string(),
                        false,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal berbagi: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn remove_share_permission(&mut self, file_id: String, perm_id: String, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.rt.spawn(async move {
            match hub
                .permissions()
                .delete(&file_id, &perm_id)
                .add_scope(Scope::Full)
                .doit()
                .await
            {
                Ok(_) => {
                    if let Ok((_, plist)) = hub
                        .permissions()
                        .list(&file_id)
                        .add_scope(Scope::Full)
                        .param("fields", "permissions(id,type,role,emailAddress)")
                        .doit()
                        .await
                    {
                        let entries = plist
                            .permissions
                            .unwrap_or_default()
                            .into_iter()
                            .map(|p| PermEntry {
                                id: p.id.unwrap_or_default(),
                                perm_type: p.type_.unwrap_or_default(),
                                role: p.role.unwrap_or_default(),
                                email: p.email_address,
                            })
                            .collect();
                        let _ = tx.send(BgMessage::PermissionsLoaded(entries));
                    }
                    let _ = tx.send(BgMessage::ActionDone("Akses dicabut".to_string(), false));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal mencabut akses: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn sync_local_folder(&mut self, local_dir: PathBuf, ctx: egui::Context) {
        let target_folder_id = self.current_folder_id();
        let target_name = self
            .breadcrumbs
            .last()
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| "My Drive".to_string());
        self.sync_folder_to(local_dir, target_folder_id, target_name, ctx);
    }

    fn sync_folder_to(
        &mut self,
        local_dir: PathBuf,
        target_folder_id: String,
        target_name: String,
        ctx: egui::Context,
    ) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        self.settings.sync_local_dir = Some(local_dir.display().to_string());
        save_settings(&self.settings);
        self.last_sync_at = Some(std::time::Instant::now());

        let total_bytes = count_total_bytes(std::slice::from_ref(&local_dir));
        let progress = Arc::new(TransferProgress::new(total_bytes));
        self.progress = Some(progress.clone());
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Menyinkronkan subfolder & file ke {target_name}...");

        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let mut queue: Vec<(PathBuf, String)> = vec![(local_dir, target_folder_id)];
            let mut uploaded = 0usize;
            let mut updated = 0usize;
            let mut skipped = 0usize;

            while let Some((cur_dir, drive_parent_id)) = queue.pop() {
                if progress.is_cancelled() {
                    let _ = tx.send(BgMessage::Error("Sync dibatalkan".to_string()));
                    ctx.request_repaint();
                    return;
                }

                let remote = match fetch_files(
                    &hub,
                    ViewTab::MyDrive,
                    Some(&drive_parent_id),
                    None,
                    "name",
                    None,
                )
                .await
                {
                    Ok((items, _)) => items,
                    Err(e) => {
                        let _ = tx.send(BgMessage::Error(format!("Gagal membaca folder Drive: {e}")));
                        ctx.request_repaint();
                        return;
                    }
                };

                let mut existing_files: HashMap<String, (String, Option<i64>)> = HashMap::new();
                let mut existing_folders: HashMap<String, String> = HashMap::new();
                for r in remote {
                    if r.is_folder {
                        existing_folders.insert(r.name, r.id);
                    } else {
                        existing_files.insert(r.name, (r.id, r.size_bytes));
                    }
                }

                let entries: Vec<PathBuf> = std::fs::read_dir(&cur_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .collect();

                for path in entries {
                    if progress.is_cancelled() {
                        let _ = tx.send(BgMessage::Error("Sync dibatalkan".to_string()));
                        ctx.request_repaint();
                        return;
                    }
                    let fname = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string();
                    if fname.is_empty() {
                        continue;
                    }

                    if path.is_dir() {
                        let sub_id = if let Some(id) = existing_folders.get(&fname) {
                            id.clone()
                        } else {
                            match do_create_folder_returning_id(&hub, &fname, &drive_parent_id).await {
                                Ok(id) => id,
                                Err(e) => {
                                    let _ = tx.send(BgMessage::Error(format!("Gagal buat folder {fname}: {e}")));
                                    ctx.request_repaint();
                                    return;
                                }
                            }
                        };
                        queue.push((path, sub_id));
                    } else if path.is_file() {
                        let local_size = std::fs::metadata(&path).map(|m| m.len() as i64).ok();
                        if let Some((existing_id, remote_size)) = existing_files.get(&fname) {
                            if *remote_size == local_size && local_size.is_some() {
                                skipped += 1;
                                if let Some(sz) = local_size {
                                    progress.done.fetch_add(sz.max(0) as u64, Ordering::Relaxed);
                                }
                                continue;
                            }
                            match do_update_resumable(
                                &hub,
                                &path,
                                existing_id,
                                progress.clone(),
                                ctx.clone(),
                            )
                            .await
                            {
                                Ok(_) => updated += 1,
                                Err(e) => {
                                    let _ = tx.send(BgMessage::Error(format!("Gagal update {fname}: {e}")));
                                    ctx.request_repaint();
                                    return;
                                }
                            }
                        } else {
                            match do_upload_resumable(
                                &hub,
                                &path,
                                &drive_parent_id,
                                progress.clone(),
                                ctx.clone(),
                            )
                            .await
                            {
                                Ok(_) => uploaded += 1,
                                Err(e) => {
                                    let _ = tx.send(BgMessage::Error(format!("Gagal sync {fname}: {e}")));
                                    ctx.request_repaint();
                                    return;
                                }
                            }
                        }
                    }
                }
            }

            let _ = tx.send(BgMessage::ActionDone(
                format!("Sync selesai: {uploaded} baru, {updated} diperbarui, {skipped} sama"),
                true,
            ));
            ctx.request_repaint();
        });
    }

    fn open_detail_modal(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let file_id = item.id.clone();
        let is_folder = item.is_folder;
        self.detail_target = Some(item);
        self.detail_revisions.clear();
        if is_folder {
            return;
        }
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if let Ok((_, rev_list)) = hub
                .revisions()
                .list(&file_id)
                .add_scope(Scope::Full)
                .param(
                    "fields",
                    "revisions(id,modifiedTime,size,lastModifyingUser(displayName,emailAddress))",
                )
                .doit()
                .await
            {
                let entries = rev_list
                    .revisions
                    .unwrap_or_default()
                    .into_iter()
                    .rev()
                    .map(|r| {
                        let author = r
                            .last_modifying_user
                            .and_then(|u| u.email_address.or(u.display_name))
                            .unwrap_or_else(|| "-".to_string());
                        let modified_str = r
                            .modified_time
                            .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                            .unwrap_or_else(|| "-".to_string());
                        RevisionEntry {
                            id: r.id.unwrap_or_default(),
                            modified_str,
                            size_bytes: r.size,
                            author,
                        }
                    })
                    .collect();
                let _ = tx.send(BgMessage::RevisionsLoaded(entries));
                ctx.request_repaint();
            }
        });
    }

    fn download_revision(
        &mut self,
        item: DriveItem,
        rev: RevisionEntry,
        ctx: egui::Context,
    ) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let dest_root = self.resolved_download_dir();
        let total = rev.size_bytes.unwrap_or(0).max(0) as u64;
        let progress = Arc::new(TransferProgress::new(total));
        self.progress = Some(progress.clone());
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Mendownload {} (v{})...", item.name, rev.id);

        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res = hub
                .revisions()
                .get(&item.id, &rev.id)
                .add_scope(Scope::Full)
                .param("alt", "media")
                .doit()
                .await;
            let (response, _) = match res {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal download revisi: {e}")));
                    ctx.request_repaint();
                    return;
                }
            };

            let fname = format!("v{}_{}", rev.id, item.name);
            let out_path = unique_download_path(&dest_root, &fname);
            let mut out_file = match std::fs::File::create(&out_path) {
                Ok(f) => io::BufWriter::new(f),
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal buat file: {e}")));
                    ctx.request_repaint();
                    return;
                }
            };

            let mut body = response.into_body();
            while let Some(frame_res) = body.frame().await {
                if progress.is_cancelled() {
                    drop(out_file);
                    let _ = std::fs::remove_file(&out_path);
                    let _ = tx.send(BgMessage::Error("Transfer dibatalkan".to_string()));
                    ctx.request_repaint();
                    return;
                }
                match frame_res {
                    Ok(frame) => {
                        if let Some(chunk) = frame.data_ref() {
                            if let Err(e) = out_file.write_all(chunk) {
                                let _ = tx.send(BgMessage::Error(format!("Gagal tulis file: {e}")));
                                ctx.request_repaint();
                                return;
                            }
                            progress.done.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                            ctx.request_repaint();
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(BgMessage::Error(format!("Gagal baca stream: {e}")));
                        ctx.request_repaint();
                        return;
                    }
                }
            }
            let _ = out_file.flush();
            let _ = tx.send(BgMessage::DownloadDone(
                format!("Revisi v{} tersimpan di: {}", rev.id, out_path.display()),
                dest_root,
            ));
            ctx.request_repaint();
        });
    }

    fn empty_trash(&mut self, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.progress = None;
        self.status_is_error = false;
        self.status_text = "Mengosongkan Sampah...".to_string();

        self.rt.spawn(async move {
            match hub.files().empty_trash().add_scope(Scope::Full).doit().await {
                Ok(_) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        "Sampah berhasil dikosongkan".to_string(),
                        true,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal mengosongkan Sampah: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn restore_item(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Memulihkan {}...", item.name);

        self.rt.spawn(async move {
            let meta = File {
                trashed: Some(false),
                ..Default::default()
            };
            match hub
                .files()
                .update(meta, &item.id)
                .add_scope(Scope::Full)
                .doit_without_upload()
                .await
            {
                Ok(_) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        format!("Dipulihkan dari Sampah: {}", item.name),
                        true,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal memulihkan: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn remove_items(&mut self, items: Vec<DriveItem>, permanent: bool, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        if items.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        self.busy = true;
        self.progress = None;
        self.status_is_error = false;
        self.status_text = if permanent {
            format!("Menghapus permanen {} item...", items.len())
        } else {
            format!("Memindahkan {} item ke Sampah...", items.len())
        };

        self.rt.spawn(async move {
            for item in &items {
                let res: Result<(), Box<dyn std::error::Error + Send + Sync>> = if permanent {
                    hub.files()
                        .delete(&item.id)
                        .add_scope(Scope::Full)
                        .doit()
                        .await
                        .map(|_| ())
                        .map_err(|e| e.into())
                } else {
                    let meta = File {
                        trashed: Some(true),
                        ..Default::default()
                    };
                    hub.files()
                        .update(meta, &item.id)
                        .add_scope(Scope::Full)
                        .doit_without_upload()
                        .await
                        .map(|_| ())
                        .map_err(|e| e.into())
                };
                if let Err(e) = res {
                    let _ = tx.send(BgMessage::Error(format!("Gagal menghapus: {e}")));
                    ctx.request_repaint();
                    return;
                }
            }
            let msg = if items.len() == 1 {
                if permanent {
                    format!("Dihapus permanen: {}", items[0].name)
                } else {
                    format!("Dipindah ke Sampah: {}", items[0].name)
                }
            } else if permanent {
                format!("{} item dihapus permanen", items.len())
            } else {
                format!("{} item dipindah ke Sampah", items.len())
            };
            let _ = tx.send(BgMessage::ActionDone(msg, true));
            ctx.request_repaint();
        });
    }
}

impl eframe::App for GDriveApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let pal = Palette::for_mode(self.dark_mode);

        let mut need_refresh = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BgMessage::Connected { hub, quota } => {
                    self.hub = Some(hub);
                    if let Some(q) = &quota {
                        if let Some(active) = &self.registry.active_id {
                            if let Some(acc) =
                                self.registry.accounts.iter_mut().find(|a| &a.id == active)
                            {
                                if acc.email != q.email {
                                    acc.email = q.email.clone();
                                    save_registry(&self.registry);
                                }
                            }
                        }
                    }
                    self.quota = quota;
                    self.auth_url = None;
                }
                BgMessage::AuthUrl(url) => {
                    self.auth_url = Some(url);
                    self.status_is_error = false;
                    self.status_text = "Menunggu login Google di browser...".to_string();
                }
                BgMessage::FilesLoaded {
                    items,
                    next_page_token,
                    append,
                } => {
                    if append {
                        self.items.extend(items);
                    } else {
                        self.items = items;
                    }
                    self.next_page_token = next_page_token;
                    self.busy = false;
                    self.progress = None;
                    self.status_is_error = false;
                    self.status_text = format!("Terhubung | {} item", self.items.len());
                }
                BgMessage::FoldersForMove(folders) => {
                    self.move_folders = folders;
                }
                BgMessage::PermissionsLoaded(perms) => {
                    self.share_perms = perms;
                }
                BgMessage::RevisionsLoaded(revs) => {
                    self.detail_revisions = revs;
                }
                BgMessage::PreviewLoaded {
                    item_name,
                    bytes,
                    is_image,
                    is_text,
                } => {
                    self.busy = false;
                    self.status_is_error = false;
                    self.status_text = format!("Preview: {item_name}");
                    let content = if is_image {
                        match image::load_from_memory(&bytes) {
                            Ok(img) => {
                                let rgba = img.to_rgba8();
                                let size = [rgba.width() as usize, rgba.height() as usize];
                                let color_img =
                                    egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                                let tex = ctx.load_texture(
                                    format!("preview_{item_name}"),
                                    color_img,
                                    egui::TextureOptions::LINEAR,
                                );
                                PreviewContent::Image(tex)
                            }
                            Err(e) => PreviewContent::Unsupported(format!(
                                "Gagal membaca gambar: {e}"
                            )),
                        }
                    } else if is_text {
                        let text = String::from_utf8_lossy(&bytes);
                        let clipped: String = text.chars().take(20_000).collect();
                        PreviewContent::Text(clipped)
                    } else {
                        PreviewContent::Unsupported("Format tidak didukung.".to_string())
                    };
                    self.preview = Some(PreviewState { item_name, content });
                }
                BgMessage::ActionDone(s, refresh) => {
                    self.busy = false;
                    self.progress = None;
                    self.status_is_error = false;
                    self.push_log(&s);
                    self.status_text = s;
                    if refresh {
                        need_refresh = true;
                    }
                }
                BgMessage::DownloadDone(s, dir) => {
                    self.busy = false;
                    self.progress = None;
                    self.status_is_error = false;
                    self.push_log(&s);
                    self.status_text = s;
                    self.last_download_dir = Some(dir);
                }
                BgMessage::Error(e) => {
                    self.busy = false;
                    self.progress = None;
                    self.status_is_error = true;
                    self.push_log(&format!("ERROR: {e}"));
                    self.status_text = e;
                }
            }
        }
        if need_refresh {
            self.refresh_current(ctx.clone(), None);
        }

        // Keyboard shortcuts
        if ctx.input(|i| i.key_pressed(egui::Key::F5)) && !self.busy && self.hub.is_some() {
            self.refresh_current(ctx.clone(), None);
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::F)) {
            self.focus_search = true;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::A))
            && !ctx.egui_wants_keyboard_input()
        {
            for item in self.items.iter().filter(|i| self.type_filter.matches(i)) {
                self.selected_ids.insert(item.id.clone());
            }
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::X))
            && !self.selected_ids.is_empty()
            && !ctx.egui_wants_keyboard_input()
        {
            self.clipboard_cut = self
                .items
                .iter()
                .filter(|i| self.selected_ids.contains(&i.id))
                .cloned()
                .collect();
            self.status_is_error = false;
            self.status_text = format!(
                "{} {} item (Ctrl+V / Tempel di folder tujuan)",
                self.tr("Siap dipindah:", "Ready to move:"),
                self.clipboard_cut.len()
            );
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::V))
            && !self.busy
            && !self.clipboard_cut.is_empty()
            && !ctx.egui_wants_keyboard_input()
        {
            self.paste_cut_items(ctx.clone());
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.preview = None;
            self.show_accounts_modal = false;
            self.show_settings_modal = false;
            self.show_log_modal = false;
            self.show_new_folder = false;
            self.show_sync_modal = false;
            self.confirm_empty_trash = false;
            self.rename_target = None;
            self.move_target = None;
            self.share_target = None;
            self.detail_target = None;
            self.confirm_delete = None;
        }

        // Auto-Sync interval timer
        if self.settings.auto_sync_minutes > 0 && !self.busy && self.hub.is_some() {
            if let Some(dir) = self.sync_local_dir.clone() {
                let interval = std::time::Duration::from_secs(self.settings.auto_sync_minutes * 60);
                let due = match self.last_sync_at {
                    Some(t) => t.elapsed() >= interval,
                    None => false,
                };
                if due {
                    self.sync_local_folder(dir, ctx.clone());
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_secs(30));
                }
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Delete))
            && !self.busy
            && !self.selected_ids.is_empty()
            && !ctx.egui_wants_keyboard_input()
        {
            let selected: Vec<DriveItem> = self
                .items
                .iter()
                .filter(|i| self.selected_ids.contains(&i.id))
                .cloned()
                .collect();
            self.remove_items(selected, self.tab == ViewTab::Trash, ctx.clone());
        }

        // Drag & drop files or folders
        let is_hovering_file = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() && !self.busy {
            self.upload_paths(dropped, ctx.clone());
        }

        // Left Sidebar (Fixed width 205px — never moves or stretches)
        egui::Panel::left("sidebar")
            .resizable(false)
            .exact_size(205.0)
            .frame(
                egui::Frame::new()
                    .fill(pal.panel)
                    .inner_margin(egui::Margin::symmetric(14, 14))
                    .stroke(egui::Stroke::new(1.0, pal.border)),
            )
            .show(ui, |ui| {
                let inner_w = 177.0;
                ui.horizontal(|ui| {
                    egui::Frame::new()
                        .fill(pal.accent)
                        .corner_radius(7.0)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("GD")
                                    .size(14.0)
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            );
                        });
                    ui.heading(
                        egui::RichText::new("Google Drive")
                            .size(16.5)
                            .strong()
                            .color(pal.text_primary),
                    );
                });

                ui.add_space(12.0);
                let can_act = self.hub.is_some() && !self.busy;
                let in_drive = self.tab == ViewTab::MyDrive;

                let upload_btn = egui::Button::new(
                    egui::RichText::new("+ Upload File")
                        .color(egui::Color32::WHITE)
                        .strong(),
                )
                .fill(pal.accent)
                .min_size(egui::vec2(inner_w, 32.0));
                if ui.add_enabled(can_act && in_drive, upload_btn).clicked() {
                    if let Some(paths) = rfd::FileDialog::new().pick_files() {
                        self.upload_paths(paths, ctx.clone());
                    }
                }

                ui.add_space(4.0);
                let half = (inner_w - 6.0) * 0.5;
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            can_act && in_drive,
                            egui::Button::new("+ Folder").min_size(egui::vec2(half, 26.0)),
                        )
                        .clicked()
                    {
                        self.new_folder_name.clear();
                        self.show_new_folder = true;
                    }
                    if ui
                        .add_enabled(
                            can_act && in_drive,
                            egui::Button::new("+ ZIP").min_size(egui::vec2(half, 26.0)),
                        )
                        .clicked()
                    {
                        if let Some(paths) = rfd::FileDialog::new().pick_files() {
                            self.upload_as_zip(paths, ctx.clone());
                        }
                    }
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            can_act && in_drive,
                            egui::Button::new("Up Folder").min_size(egui::vec2(half, 26.0)),
                        )
                        .clicked()
                    {
                        if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                            self.upload_paths(vec![folder], ctx.clone());
                        }
                    }
                    if ui
                        .add_enabled(
                            can_act && in_drive,
                            egui::Button::new("Sync").min_size(egui::vec2(half, 26.0)),
                        )
                        .clicked()
                    {
                        self.show_sync_modal = true;
                    }
                });

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(6.0);

                for tab_opt in [
                    ViewTab::MyDrive,
                    ViewTab::SharedDrives,
                    ViewTab::Starred,
                    ViewTab::Shared,
                    ViewTab::Trash,
                ] {
                    let selected = self.tab == tab_opt;
                    let btn = egui::Button::new(
                        egui::RichText::new(tab_opt.label_i18n(self.is_en()))
                            .size(13.5)
                            .strong()
                            .color(if selected {
                                egui::Color32::WHITE
                            } else {
                                pal.text_primary
                            }),
                    )
                    .fill(if selected {
                        pal.accent
                    } else {
                        egui::Color32::TRANSPARENT
                    })
                    .min_size(egui::vec2(inner_w, 28.0));

                    if ui.add_enabled(!self.busy || selected, btn).clicked() && !selected {
                        self.tab = tab_opt;
                        self.breadcrumbs = if tab_opt == ViewTab::SharedDrives {
                            vec![("drives_root".to_string(), "Drive Bersama".to_string())]
                        } else {
                            vec![("root".to_string(), "My Drive".to_string())]
                        };
                        self.search_query.clear();
                        self.preview = None;
                        self.refresh_current(ctx.clone(), None);
                    }
                    ui.add_space(2.0);
                }

                // Push quota to bottom of sidebar
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    if let Some(q) = &self.quota {
                        if let Some(lim) = q.limit_bytes {
                            if lim > 0 {
                                let ratio = (q.used_bytes as f32 / lim as f32).clamp(0.0, 1.0);
                                ui.add(
                                    egui::ProgressBar::new(ratio)
                                        .desired_width(inner_w)
                                        .desired_height(8.0),
                                );
                                ui.add_space(3.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} / {}",
                                        format_size(Some(q.used_bytes)),
                                        format_size(Some(lim))
                                    ))
                                    .size(11.5)
                                    .color(pal.text_secondary),
                                );
                            }
                        } else {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Terpakai: {}",
                                    format_size(Some(q.used_bytes))
                                ))
                                .size(11.5)
                                .color(pal.text_secondary),
                            );
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&q.email)
                                    .size(11.0)
                                    .color(pal.text_muted),
                            )
                            .truncate(),
                        );
                        ui.label(
                            egui::RichText::new(self.tr("Penyimpanan", "Storage"))
                                .size(12.0)
                                .strong()
                                .color(pal.text_primary),
                        );
                        ui.separator();
                    }
                });
            });

        // Clean Top Header (Search + View Toggle + App Controls)
        egui::Panel::top("top_bar")
            .frame(
                egui::Frame::new()
                    .fill(pal.panel)
                    .inner_margin(egui::Margin::symmetric(16, 10))
                    .stroke(egui::Stroke::new(1.0, pal.border)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let search_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .hint_text("Cari file... (Ctrl+F)")
                            .desired_width(250.0),
                    );
                    if self.focus_search {
                        search_resp.request_focus();
                        self.focus_search = false;
                    }
                    let enter_pressed = search_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    if (ui.button(self.tr("Cari", "Search")).clicked() || enter_pressed) && !self.busy {
                        self.refresh_current(ctx.clone(), None);
                    }
                    let has_filter = !self.search_query.is_empty()
                        || self.type_filter != TypeFilter::All
                        || self.search_time_filter != SearchTimeFilter::Anytime
                        || self.search_in_folder_only;
                    if has_filter && ui.button(self.tr("Reset Filter", "Reset Filters")).clicked() && !self.busy {
                        self.search_query.clear();
                        self.type_filter = TypeFilter::All;
                        self.search_time_filter = SearchTimeFilter::Anytime;
                        self.search_in_folder_only = false;
                        self.refresh_current(ctx.clone(), None);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let raw_acc = self.active_account_label();
                        let short_acc: String = if raw_acc.chars().count() > 18 {
                            format!("{}...", raw_acc.chars().take(15).collect::<String>())
                        } else {
                            raw_acc
                        };
                        if ui.button(format!("{}: {short_acc}", self.tr("Akun", "Account"))).clicked() {
                            self.show_accounts_modal = true;
                        }

                        if ui.button(self.tr("Pengaturan", "Settings")).clicked() {
                            self.show_settings_modal = true;
                        }

                        let theme_label = if self.dark_mode {
                            self.tr("Terang", "Light")
                        } else {
                            self.tr("Gelap", "Dark")
                        };
                        if ui.button(theme_label).clicked() {
                            self.dark_mode = !self.dark_mode;
                            self.settings.dark_mode = self.dark_mode;
                            save_settings(&self.settings);
                            apply_theme(&ctx, self.dark_mode);
                        }

                        let view_label = if self.view_grid { "List" } else { "Grid" };
                        if ui.button(view_label).clicked() {
                            self.view_grid = !self.view_grid;
                            self.settings.view_grid = self.view_grid;
                            save_settings(&self.settings);
                        }

                        let can_act = self.hub.is_some() && !self.busy;
                        if ui
                            .add_enabled(can_act, egui::Button::new("Refresh"))
                            .clicked()
                        {
                            self.refresh_current(ctx.clone(), None);
                        }
                    });
                });

                ui.add_space(8.0);

                // Breadcrumbs
                ui.horizontal_wrapped(|ui| {
                    if self.tab == ViewTab::MyDrive || self.tab == ViewTab::SharedDrives {
                        if self.breadcrumbs.len() > 1 {
                            if ui.small_button("< Kembali").clicked() && !self.busy {
                                self.breadcrumbs.pop();
                                self.search_query.clear();
                                self.refresh_current(ctx.clone(), None);
                            }
                        }

                        let mut jump_to: Option<usize> = None;
                        for (idx, (_, name)) in self.breadcrumbs.iter().enumerate() {
                            if idx > 0 {
                                ui.label(egui::RichText::new("/").color(pal.text_muted));
                            }
                            let is_last = idx + 1 == self.breadcrumbs.len();
                            let label = if is_last {
                                egui::RichText::new(name).strong().color(pal.text_primary)
                            } else {
                                egui::RichText::new(name).color(pal.link)
                            };
                            if ui.link(label).clicked() && !is_last && !self.busy {
                                jump_to = Some(idx);
                            }
                        }
                        if let Some(idx) = jump_to {
                            self.breadcrumbs.truncate(idx + 1);
                            self.search_query.clear();
                            self.refresh_current(ctx.clone(), None);
                        }

                        let fid = self.current_folder_id();
                        if fid != "drives_root" {
                            ui.add_space(6.0);
                            if ui.small_button(self.tr("Drive Web", "Open in Web")).clicked() {
                                let url = if fid == "root" {
                                    "https://drive.google.com/drive/my-drive".to_string()
                                } else {
                                    format!("https://drive.google.com/drive/folders/{fid}")
                                };
                                ctx.open_url(egui::OpenUrl::new_tab(&url));
                            }
                        }

                        if !self.clipboard_cut.is_empty() && !self.busy {
                            ui.add_space(6.0);
                            if ui
                                .small_button(format!(
                                    "{} ({})",
                                    self.tr("Tempel di Sini", "Paste Here"),
                                    self.clipboard_cut.len()
                                ))
                                .clicked()
                            {
                                self.paste_cut_items(ctx.clone());
                            }
                        }
                    } else {
                        ui.label(
                            egui::RichText::new(self.tab.label_i18n(self.is_en()))
                                .strong()
                                .color(pal.text_primary),
                        );
                    }
                });

                ui.add_space(4.0);

                // Filter + Sort + Bulk Actions bar (wraps cleanly on narrow windows)
                ui.horizontal_wrapped(|ui| {
                    let can_act = self.hub.is_some() && !self.busy;
                    if !self.items.is_empty() {
                        if self.selected_ids.is_empty() {
                            if ui.small_button(self.tr("Pilih Semua", "Select All")).clicked() {
                                for item in
                                    self.items.iter().filter(|i| self.type_filter.matches(i))
                                {
                                    self.selected_ids.insert(item.id.clone());
                                }
                            }
                        } else if ui.small_button(self.tr("Batal Pilih", "Deselect")).clicked() {
                            self.selected_ids.clear();
                        }
                    }

                    if ui.button(self.type_filter.label_i18n(self.is_en())).clicked() {
                        self.type_filter = self.type_filter.next();
                    }
                    if self.tab == ViewTab::MyDrive || self.tab == ViewTab::SharedDrives {
                        let scope_txt = if self.search_in_folder_only {
                            self.tr("Cari: Folder Ini", "Scope: This Folder")
                        } else {
                            self.tr("Cari: Semua", "Scope: Everywhere")
                        };
                        if ui.small_button(scope_txt).clicked() {
                            self.search_in_folder_only = !self.search_in_folder_only;
                            if !self.search_query.trim().is_empty() {
                                self.refresh_current(ctx.clone(), None);
                            }
                        }
                    }
                    if ui
                        .add_enabled(
                            can_act,
                            egui::Button::new(self.search_time_filter.label_i18n(self.is_en()))
                                .small(),
                        )
                        .clicked()
                    {
                        self.search_time_filter = self.search_time_filter.next();
                        self.refresh_current(ctx.clone(), None);
                    }
                    if ui
                        .add_enabled(
                            can_act,
                            egui::Button::new(self.sort_mode.label_i18n(self.is_en())).small(),
                        )
                        .clicked()
                    {
                        self.sort_mode = self.sort_mode.next();
                        self.settings.sort_mode = match self.sort_mode {
                            SortMode::Name => "name",
                            SortMode::Newest => "newest",
                            SortMode::Size => "size",
                        }
                        .to_string();
                        save_settings(&self.settings);
                        self.refresh_current(ctx.clone(), None);
                    }

                    if self.tab == ViewTab::Trash
                        && !self.items.is_empty()
                        && ui
                            .add_enabled(
                                can_act,
                                egui::Button::new(
                                    egui::RichText::new("Kosongkan Sampah").color(pal.danger_fg),
                                )
                                .fill(pal.danger_bg)
                                .small(),
                            )
                            .clicked()
                    {
                        self.confirm_empty_trash = true;
                    }

                    if !self.selected_ids.is_empty() {
                        let selected_items: Vec<DriveItem> = self
                            .items
                            .iter()
                            .filter(|i| self.selected_ids.contains(&i.id))
                            .cloned()
                            .collect();
                        if self.tab != ViewTab::Trash
                            && ui
                                .add_enabled(
                                    can_act,
                                    egui::Button::new(format!(
                                        "Download ({})",
                                        selected_items.len()
                                    ))
                                    .small(),
                                )
                                .clicked()
                        {
                            self.download_items(selected_items.clone(), ctx.clone());
                        }
                        if self.tab != ViewTab::Trash
                            && selected_items.iter().any(|i| !i.is_folder)
                            && ui
                                .add_enabled(
                                    can_act,
                                    egui::Button::new(format!(
                                        "ZIP ({})",
                                        selected_items.iter().filter(|i| !i.is_folder).count()
                                    ))
                                    .small(),
                                )
                                .clicked()
                        {
                            self.download_as_zip(selected_items.clone(), ctx.clone());
                        }
                        let del_txt = if self.tab == ViewTab::Trash {
                            format!("Hapus Permanen ({})", selected_items.len())
                        } else {
                            format!("Hapus ({})", selected_items.len())
                        };
                        if ui
                            .add_enabled(
                                can_act,
                                egui::Button::new(
                                    egui::RichText::new(del_txt).color(pal.danger_fg),
                                )
                                .fill(pal.danger_bg)
                                .small(),
                            )
                            .clicked()
                        {
                            self.remove_items(
                                selected_items,
                                self.tab == ViewTab::Trash,
                                ctx.clone(),
                            );
                        }
                    }
                });
            });

        // Bottom Status Bar + Progress Bar + Storage Quota
        egui::Panel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(pal.panel)
                    .inner_margin(egui::Margin::symmetric(16, 8))
                    .stroke(egui::Stroke::new(1.0, pal.border)),
            )
            .show(ui, |ui| {
                if let Some(prog) = &self.progress {
                    if let Some(frac) = prog.fraction() {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .text(prog.summary())
                                    .desired_width(ui.available_width() - 70.0)
                                    .desired_height(14.0),
                            );
                            if ui.small_button("Batal").clicked() {
                                prog.cancel();
                                self.status_text = "Membatalkan transfer...".to_string();
                            }
                        });
                        ui.add_space(4.0);
                    }
                }
                ui.horizontal(|ui| {
                    if self.busy {
                        ui.spinner();
                    }
                    let color = if self.status_is_error {
                        pal.error_text
                    } else {
                        pal.text_secondary
                    };
                    ui.label(egui::RichText::new(&self.status_text).size(12.5).color(color));
                    if let Some(dir) = &self.last_download_dir {
                        if ui.small_button("Buka Folder").clicked() {
                            let _ = std::process::Command::new("explorer").arg(dir).spawn();
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let log_label = if self.activity_log.is_empty() {
                            "Log".to_string()
                        } else {
                            format!("Log ({})", self.activity_log.len())
                        };
                        if ui.small_button(log_label).clicked() {
                            self.show_log_modal = true;
                        }
                    });
                });
            });

        // Optional Right Preview Panel
        if let Some(prev) = &self.preview {
            let mut close_preview = false;
            egui::Panel::right("preview_panel")
                .default_size(340.0)
                .min_size(240.0)
                .frame(
                    egui::Frame::new()
                        .fill(pal.panel)
                        .inner_margin(egui::Margin::symmetric(14, 12))
                        .stroke(egui::Stroke::new(1.0, pal.border)),
                )
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(&prev.item_name)
                                .strong()
                                .size(14.0)
                                .color(pal.text_primary),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Tutup").clicked() {
                                close_preview = true;
                            }
                        });
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().show(ui, |ui| match &prev.content {
                        PreviewContent::Text(txt) => {
                            ui.add(
                                egui::TextEdit::multiline(&mut txt.as_str())
                                    .desired_width(f32::INFINITY)
                                    .font(egui::TextStyle::Monospace),
                            );
                        }
                        PreviewContent::Image(tex) => {
                            let avail = ui.available_width();
                            let tex_size = tex.resolution_vec2();
                            let scale = (avail / tex_size.x).min(1.0);
                            ui.image(egui::load::SizedTexture::new(
                                tex.id(),
                                tex_size * scale,
                            ));
                        }
                        PreviewContent::Unsupported(msg) => {
                            ui.label(
                                egui::RichText::new(msg)
                                    .size(13.0)
                                    .color(pal.text_secondary),
                            );
                        }
                    });
                });
            if close_preview {
                self.preview = None;
            }
        }

        // Main File List Area
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(pal.canvas)
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| {
                if is_hovering_file {
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgba_unmultiplied(37, 99, 235, 30))
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::symmetric(16, 12))
                        .stroke(egui::Stroke::new(1.5, pal.accent))
                        .show(ui, |ui| {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    egui::RichText::new(
                                        "Lepaskan file atau folder di sini untuk mengupload",
                                    )
                                    .size(15.0)
                                    .strong()
                                    .color(pal.link),
                                );
                            });
                        });
                    return;
                }

                if let Some(url) = self.auth_url.clone() {
                    egui::Frame::new()
                        .fill(pal.card)
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::symmetric(20, 16))
                        .stroke(egui::Stroke::new(1.5, pal.accent))
                        .show(ui, |ui| {
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new("Login Google Diperlukan")
                                        .size(16.0)
                                        .strong()
                                        .color(pal.text_primary),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(
                                        "Browser akan terbuka otomatis. Jika belum terbuka, klik tombol di bawah:",
                                    )
                                    .size(13.0)
                                    .color(pal.text_secondary),
                                );
                                ui.add_space(10.0);
                                ui.horizontal(|ui| {
                                    if ui
                                        .button(
                                            egui::RichText::new("Buka Login Google di Browser")
                                                .color(egui::Color32::WHITE)
                                                .strong(),
                                        )
                                        .clicked()
                                    {
                                        ctx.open_url(egui::OpenUrl::new_tab(&url));
                                    }
                                    if ui.button("Salin Link Login").clicked() {
                                        ctx.copy_text(url);
                                    }
                                });
                            });
                        });
                    return;
                }

                if self.items.is_empty() && !self.busy {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(60.0);
                            ui.label(
                                egui::RichText::new("Tidak ada item di sini")
                                    .size(16.0)
                                    .strong()
                                    .color(pal.text_secondary),
                            );
                        });
                    });
                    return;
                }

                let mut open_folder: Option<(String, String)> = None;
                let mut download_req: Option<DriveItem> = None;
                let mut preview_req: Option<DriveItem> = None;
                let mut rename_req: Option<DriveItem> = None;
                let mut copy_req: Option<DriveItem> = None;
                let mut move_req: Option<DriveItem> = None;
                let mut detail_req: Option<DriveItem> = None;
                let mut share_req: Option<DriveItem> = None;
                let mut star_req: Option<DriveItem> = None;
                let mut restore_req: Option<DriveItem> = None;
                let mut delete_req: Option<DriveItem> = None;
                let mut copied_link: Option<String> = None;
                let mut load_more = false;

                let q_local = self.search_query.trim().to_lowercase();
                let filtered_items: Vec<DriveItem> = self
                    .items
                    .iter()
                    .filter(|i| self.type_filter.matches(i))
                    .filter(|i| q_local.is_empty() || i.name.to_lowercase().contains(&q_local))
                    .cloned()
                    .collect();

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.view_grid {
                            let avail = ui.available_width();
                            let cols = ((avail / 250.0).floor() as usize).clamp(1, 3);
                            let card_w = (avail - (cols as f32 - 1.0) * 10.0) / cols as f32;
                            for chunk in filtered_items.chunks(cols) {
                                ui.horizontal(|ui| {
                                    for item in chunk {
                                        let (badge_text, badge_bg, badge_fg) = item_badge(item);
                                        let card_resp = egui::Frame::new()
                                            .fill(pal.card)
                                            .corner_radius(8.0)
                                            .inner_margin(egui::Margin::symmetric(12, 10))
                                            .stroke(egui::Stroke::new(1.0, pal.card_border))
                                            .show(ui, |ui| {
                                                ui.set_width(card_w - 26.0);
                                                ui.horizontal(|ui| {
                                                    let mut checked =
                                                        self.selected_ids.contains(&item.id);
                                                    if ui.checkbox(&mut checked, "").changed() {
                                                        if checked {
                                                            self.selected_ids
                                                                .insert(item.id.clone());
                                                        } else {
                                                            self.selected_ids.remove(&item.id);
                                                        }
                                                    }
                                                    egui::Frame::new()
                                                        .fill(badge_bg)
                                                        .corner_radius(5.0)
                                                        .inner_margin(egui::Margin::symmetric(6, 2))
                                                        .show(ui, |ui| {
                                                            ui.label(
                                                                egui::RichText::new(badge_text)
                                                                    .size(10.5)
                                                                    .strong()
                                                                    .color(badge_fg),
                                                            );
                                                        });
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            let can_act =
                                                                self.hub.is_some() && !self.busy;
                                                            let star_txt = if item.starred { "*" } else { "-" };
                                                            if ui
                                                                .add_enabled(
                                                                    can_act,
                                                                    egui::Button::new(star_txt)
                                                                        .small(),
                                                                )
                                                                .clicked()
                                                            {
                                                                star_req = Some(item.clone());
                                                            }
                                                        },
                                                    );
                                                });
                                                ui.add_space(4.0);
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(&item.name)
                                                            .size(13.5)
                                                            .strong()
                                                            .color(pal.text_primary),
                                                    )
                                                    .truncate(),
                                                );
                                                let sub = if item.is_folder {
                                                    format!("Folder | {}", item.modified_str)
                                                } else {
                                                    format!(
                                                        "{} | {}",
                                                        format_size(item.size_bytes),
                                                        item.modified_str
                                                    )
                                                };
                                                ui.label(
                                                    egui::RichText::new(sub)
                                                        .size(11.0)
                                                        .color(pal.text_secondary),
                                                );
                                                ui.add_space(6.0);
                                                ui.horizontal(|ui| {
                                                    let can_act =
                                                        self.hub.is_some() && !self.busy;
                                                    if self.tab == ViewTab::Trash {
                                                        if ui
                                                            .add_enabled(
                                                                can_act,
                                                                egui::Button::new("Pulihkan")
                                                                    .small(),
                                                            )
                                                            .clicked()
                                                        {
                                                            restore_req = Some(item.clone());
                                                        }
                                                    } else if item.is_folder {
                                                        if ui
                                                            .add_enabled(
                                                                can_act,
                                                                egui::Button::new("Buka").small(),
                                                            )
                                                            .clicked()
                                                        {
                                                            open_folder = Some((
                                                                item.id.clone(),
                                                                item.name.clone(),
                                                            ));
                                                        }
                                                    } else {
                                                        if ui
                                                            .add_enabled(
                                                                can_act,
                                                                egui::Button::new("Download")
                                                                    .small(),
                                                            )
                                                            .clicked()
                                                        {
                                                            download_req = Some(item.clone());
                                                        }
                                                        if ui
                                                            .add_enabled(
                                                                can_act,
                                                                egui::Button::new("Preview")
                                                                    .small(),
                                                            )
                                                            .clicked()
                                                        {
                                                            preview_req = Some(item.clone());
                                                        }
                                                    }
                                                });
                                            })
                                            .response;
                                        if item.is_folder
                                            && (self.tab == ViewTab::MyDrive
                                                || self.tab == ViewTab::SharedDrives)
                                            && card_resp
                                                .interact(egui::Sense::click())
                                                .double_clicked()
                                            && !self.busy
                                        {
                                            open_folder =
                                                Some((item.id.clone(), item.name.clone()));
                                        }
                                        ui.add_space(4.0);
                                    }
                                });
                                ui.add_space(8.0);
                            }
                        } else {
                        for item in &filtered_items {
                            let row_resp = egui::Frame::new()
                                .fill(pal.card)
                                .corner_radius(8.0)
                                .inner_margin(egui::Margin::symmetric(12, 9))
                                .stroke(egui::Stroke::new(1.0, pal.card_border))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let mut checked = self.selected_ids.contains(&item.id);
                                        if ui.checkbox(&mut checked, "").changed() {
                                            if checked {
                                                self.selected_ids.insert(item.id.clone());
                                            } else {
                                                self.selected_ids.remove(&item.id);
                                            }
                                        }

                                        let (badge_text, badge_bg, badge_fg) = item_badge(item);
                                        egui::Frame::new()
                                            .fill(badge_bg)
                                            .corner_radius(5.0)
                                            .inner_margin(egui::Margin::symmetric(7, 3))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    egui::RichText::new(badge_text)
                                                        .size(11.0)
                                                        .strong()
                                                        .color(badge_fg),
                                                );
                                            });

                                        ui.add_space(4.0);

                                        let right_reserved = if self.tab == ViewTab::Trash {
                                            210.0
                                        } else if item.is_folder {
                                            215.0
                                        } else {
                                            235.0
                                        };
                                        let info_w = (ui.available_width() - right_reserved).max(120.0);
                                        ui.allocate_ui(egui::vec2(info_w, 34.0), |ui| {
                                            ui.vertical(|ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(&item.name)
                                                            .size(14.0)
                                                            .strong()
                                                            .color(pal.text_primary),
                                                    )
                                                    .truncate(),
                                                );
                                                let sub = if item.is_folder {
                                                    format!("Folder | {}", item.modified_str)
                                                } else {
                                                    format!(
                                                        "{} | {}",
                                                        format_size(item.size_bytes),
                                                        item.modified_str
                                                    )
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(sub)
                                                            .size(11.5)
                                                            .color(pal.text_secondary),
                                                    )
                                                    .truncate(),
                                                );
                                            });
                                        });

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let can_act = self.hub.is_some() && !self.busy;

                                                if self.tab == ViewTab::Trash {
                                                    let del_btn = egui::Button::new(
                                                        egui::RichText::new("Hapus Permanen")
                                                            .color(pal.danger_fg),
                                                    )
                                                    .fill(pal.danger_bg);
                                                    if ui.add_enabled(can_act, del_btn).clicked() {
                                                        delete_req = Some(item.clone());
                                                    }
                                                    if ui
                                                        .add_enabled(
                                                            can_act,
                                                            egui::Button::new("Pulihkan"),
                                                        )
                                                        .clicked()
                                                    {
                                                        restore_req = Some(item.clone());
                                                    }
                                                    return;
                                                }

                                                ui.menu_button("...", |ui| {
                                                    if ui.add_enabled(can_act, egui::Button::new("Detail & Versi")).clicked() {
                                                        detail_req = Some(item.clone());
                                                        ui.close();
                                                    }
                                                    if ui.add_enabled(can_act, egui::Button::new("Bagikan")).clicked() {
                                                        share_req = Some(item.clone());
                                                        ui.close();
                                                    }
                                                    if let Some(link) = &item.web_view_link {
                                                        if ui.button("Buka di Browser").clicked() {
                                                            ctx.open_url(egui::OpenUrl::new_tab(link));
                                                            ui.close();
                                                        }
                                                        if ui.button("Salin Link").clicked() {
                                                            copied_link = Some(link.clone());
                                                            ui.close();
                                                        }
                                                    }
                                                    if ui.add_enabled(can_act, egui::Button::new("Rename")).clicked() {
                                                        rename_req = Some(item.clone());
                                                        ui.close();
                                                    }
                                                    if !item.is_folder
                                                        && ui.add_enabled(can_act, egui::Button::new("Buat Salinan")).clicked()
                                                    {
                                                        copy_req = Some(item.clone());
                                                        ui.close();
                                                    }
                                                    if ui.add_enabled(can_act, egui::Button::new("Cut (Ctrl+X)")).clicked() {
                                                        self.clipboard_cut = vec![item.clone()];
                                                        self.status_text = format!("Siap dipindah: {}", item.name);
                                                        ui.close();
                                                    }
                                                    if ui.add_enabled(can_act, egui::Button::new("Pindah")).clicked() {
                                                        move_req = Some(item.clone());
                                                        ui.close();
                                                    }
                                                    ui.separator();
                                                    if ui
                                                        .add_enabled(
                                                            can_act,
                                                            egui::Button::new(
                                                                egui::RichText::new("Hapus").color(pal.danger_fg),
                                                            ),
                                                        )
                                                        .clicked()
                                                    {
                                                        delete_req = Some(item.clone());
                                                        ui.close();
                                                    }
                                                });

                                                let star_txt = if item.starred { "*" } else { "-" };
                                                if ui
                                                    .add_enabled(can_act, egui::Button::new(star_txt))
                                                    .clicked()
                                                {
                                                    star_req = Some(item.clone());
                                                }

                                                if ui
                                                    .add_enabled(
                                                        can_act,
                                                        egui::Button::new("Download"),
                                                    )
                                                    .clicked()
                                                {
                                                    download_req = Some(item.clone());
                                                }

                                                if item.is_folder {
                                                    if ui
                                                        .add_enabled(
                                                            can_act,
                                                            egui::Button::new("Buka"),
                                                        )
                                                        .clicked()
                                                    {
                                                        open_folder = Some((
                                                            item.id.clone(),
                                                            item.name.clone(),
                                                        ));
                                                    }
                                                } else if ui
                                                    .add_enabled(
                                                        can_act,
                                                        egui::Button::new("Preview"),
                                                    )
                                                    .clicked()
                                                {
                                                    preview_req = Some(item.clone());
                                                }
                                            },
                                        );
                                    });
                                })
                                .response;

                            if self.tab != ViewTab::Trash {
                                let can_act = self.hub.is_some() && !self.busy;
                                row_resp.context_menu(|ui| {
                                    if item.is_folder {
                                        if ui.add_enabled(can_act, egui::Button::new("Buka")).clicked() {
                                            open_folder = Some((item.id.clone(), item.name.clone()));
                                            ui.close();
                                        }
                                    } else if ui.add_enabled(can_act, egui::Button::new("Preview")).clicked() {
                                        preview_req = Some(item.clone());
                                        ui.close();
                                    }
                                    if ui.add_enabled(can_act, egui::Button::new("Download")).clicked() {
                                        download_req = Some(item.clone());
                                        ui.close();
                                    }
                                    if ui.add_enabled(can_act, egui::Button::new("Detail & Versi")).clicked() {
                                        detail_req = Some(item.clone());
                                        ui.close();
                                    }
                                    if ui.add_enabled(can_act, egui::Button::new("Bagikan")).clicked() {
                                        share_req = Some(item.clone());
                                        ui.close();
                                    }
                                    if let Some(link) = &item.web_view_link {
                                        if ui.button("Buka di Browser").clicked() {
                                            ctx.open_url(egui::OpenUrl::new_tab(link));
                                            ui.close();
                                        }
                                        if ui.button("Salin Link").clicked() {
                                            copied_link = Some(link.clone());
                                            ui.close();
                                        }
                                    }
                                    if ui.add_enabled(can_act, egui::Button::new("Rename")).clicked() {
                                        rename_req = Some(item.clone());
                                        ui.close();
                                    }
                                    if !item.is_folder
                                        && ui.add_enabled(can_act, egui::Button::new("Buat Salinan")).clicked()
                                    {
                                        copy_req = Some(item.clone());
                                        ui.close();
                                    }
                                    if ui.add_enabled(can_act, egui::Button::new("Cut (Ctrl+X)")).clicked() {
                                        self.clipboard_cut = vec![item.clone()];
                                        self.status_text = format!("Siap dipindah: {}", item.name);
                                        ui.close();
                                    }
                                    if ui.add_enabled(can_act, egui::Button::new("Pindah")).clicked() {
                                        move_req = Some(item.clone());
                                        ui.close();
                                    }
                                    ui.separator();
                                    if ui
                                        .add_enabled(
                                            can_act,
                                            egui::Button::new(
                                                egui::RichText::new("Hapus").color(pal.danger_fg),
                                            ),
                                        )
                                        .clicked()
                                    {
                                        delete_req = Some(item.clone());
                                        ui.close();
                                    }
                                });
                            }

                            if item.is_folder
                                && (self.tab == ViewTab::MyDrive || self.tab == ViewTab::SharedDrives)
                                && row_resp.interact(egui::Sense::click()).double_clicked()
                                && !self.busy
                            {
                                open_folder = Some((item.id.clone(), item.name.clone()));
                            }

                            ui.add_space(6.0);
                        }
                        }

                        if self.next_page_token.is_some() {
                            ui.add_space(6.0);
                            ui.vertical_centered(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.busy,
                                        egui::Button::new("Muat lebih banyak..."),
                                    )
                                    .clicked()
                                {
                                    load_more = true;
                                }
                            });
                        }
                    });

                if let Some(link) = copied_link {
                    ctx.copy_text(link);
                    self.status_is_error = false;
                    self.status_text = "Link Google Drive disalin ke clipboard".to_string();
                }
                if let Some((id, name)) = open_folder {
                    self.breadcrumbs.push((id, name));
                    self.search_query.clear();
                    self.refresh_current(ctx.clone(), None);
                }
                if let Some(item) = download_req {
                    self.download_items(vec![item], ctx.clone());
                }
                if let Some(item) = preview_req {
                    self.open_preview(item, ctx.clone());
                }
                if let Some(item) = rename_req {
                    let current = item.name.clone();
                    self.rename_target = Some((item, current));
                }
                if let Some(item) = copy_req {
                    self.copy_item(item, ctx.clone());
                }
                if let Some(item) = move_req {
                    self.open_move_modal(item, ctx.clone());
                }
                if let Some(item) = detail_req {
                    self.open_detail_modal(item, ctx.clone());
                }
                if let Some(item) = share_req {
                    self.open_share_modal(item, ctx.clone());
                }
                if let Some(item) = star_req {
                    self.toggle_star(item, ctx.clone());
                }
                if let Some(item) = restore_req {
                    self.restore_item(item, ctx.clone());
                }
                if let Some(item) = delete_req {
                    if self.tab == ViewTab::Trash {
                        self.remove_items(vec![item], true, ctx.clone());
                    } else {
                        self.confirm_delete = Some(item);
                    }
                }
                if load_more {
                    let token = self.next_page_token.clone();
                    self.refresh_current(ctx.clone(), token);
                }
            });

        // Modal: Share / Permissions
        if let Some(item) = self.share_target.clone() {
            let mut close_share = false;
            let mut make_public = false;
            let mut add_email: Option<(String, String)> = None;
            let mut revoke_id: Option<String> = None;

            egui::Window::new(format!("Bagikan \"{}\"", item.name))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!self.busy, egui::Button::new("Aktifkan Link Publik (Viewer)"))
                            .clicked()
                        {
                            make_public = true;
                        }
                        if let Some(link) = &item.web_view_link {
                            if ui.button("Salin Link").clicked() {
                                ctx.copy_text(link.clone());
                                self.status_text = "Link disalin ke clipboard".to_string();
                            }
                        }
                    });
                    ui.separator();
                    ui.label("Undang via Email:");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.share_email)
                                .hint_text("nama@gmail.com")
                                .desired_width(180.0),
                        );
                        let role_txt = if self.share_role == "writer" {
                            "Editor"
                        } else {
                            "Viewer"
                        };
                        if ui.button(role_txt).clicked() {
                            self.share_role = if self.share_role == "writer" {
                                "reader".to_string()
                            } else {
                                "writer".to_string()
                            };
                        }
                        let email_trim = self.share_email.trim().to_string();
                        if ui
                            .add_enabled(!self.busy && !email_trim.is_empty(), egui::Button::new("Undang"))
                            .clicked()
                        {
                            add_email = Some((email_trim, self.share_role.clone()));
                        }
                    });
                    ui.separator();
                    ui.label("Izin saat ini:");
                    egui::ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                        for p in &self.share_perms {
                            ui.horizontal(|ui| {
                                let who = match (&p.email, p.perm_type.as_str()) {
                                    (Some(e), _) => e.clone(),
                                    (None, "anyone") => "Siapa saja dengan link".to_string(),
                                    _ => p.perm_type.clone(),
                                };
                                ui.label(format!("{who} ({})", p.role));
                                if p.role != "owner"
                                    && ui.add_enabled(!self.busy, egui::Button::new("Cabut").small()).clicked()
                                {
                                    revoke_id = Some(p.id.clone());
                                }
                            });
                        }
                    });
                    ui.add_space(6.0);
                    if ui.button("Tutup").clicked() {
                        close_share = true;
                    }
                });

            if close_share {
                self.share_target = None;
            } else if make_public {
                self.add_share_permission(
                    item.id,
                    "anyone".to_string(),
                    "reader".to_string(),
                    None,
                    ctx.clone(),
                );
            } else if let Some((email, role)) = add_email {
                self.share_email.clear();
                self.add_share_permission(
                    item.id,
                    "user".to_string(),
                    role,
                    Some(email),
                    ctx.clone(),
                );
            } else if let Some(pid) = revoke_id {
                self.remove_share_permission(item.id, pid, ctx.clone());
            }
        }

        // Modal: Sync / Backup Folder Lokal (Multi-Profil)
        if self.show_sync_modal {
            let mut start_sync = false;
            let mut run_profile: Option<SyncProfile> = None;
            let mut delete_profile_idx: Option<usize> = None;
            let mut save_profile = false;
            let mut close_sync = false;
            let dest_id = self.current_folder_id();
            let dest_name = self
                .breadcrumbs
                .last()
                .map(|(_, n)| n.clone())
                .unwrap_or_else(|| "My Drive".to_string());

            egui::Window::new("Backup / Sync Folder Lokal")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label(format!("Tujuan di Google Drive: {dest_name}"));
                    ui.add_space(4.0);
                    let dir_label = self
                        .sync_local_dir
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "(Belum dipilih)".to_string());
                    ui.label(format!("Folder lokal: {dir_label}"));
                    ui.add_space(4.0);
                    let auto_label = match self.settings.auto_sync_minutes {
                        0 => "Auto-Sync: Nonaktif",
                        5 => "Auto-Sync: Tiap 5 menit",
                        15 => "Auto-Sync: Tiap 15 menit",
                        _ => "Auto-Sync: Tiap 30 menit",
                    };
                    if ui.button(auto_label).clicked() {
                        self.settings.auto_sync_minutes = match self.settings.auto_sync_minutes {
                            0 => 5,
                            5 => 15,
                            15 => 30,
                            _ => 0,
                        };
                        save_settings(&self.settings);
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Pilih Folder Lokal...").clicked() {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.sync_local_dir = Some(dir);
                            }
                        }
                        if ui
                            .add_enabled(
                                self.sync_local_dir.is_some() && !self.busy,
                                egui::Button::new("Mulai Backup Sekarang"),
                            )
                            .clicked()
                        {
                            start_sync = true;
                        }
                    });

                    ui.separator();
                    ui.label("Simpan sebagai Profil:");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.sync_profile_name)
                                .hint_text("Misal: Backup Kuliah")
                                .desired_width(180.0),
                        );
                        if ui
                            .add_enabled(
                                self.sync_local_dir.is_some()
                                    && !self.sync_profile_name.trim().is_empty(),
                                egui::Button::new("Simpan Profil"),
                            )
                            .clicked()
                        {
                            save_profile = true;
                        }
                    });

                    if !self.settings.sync_profiles.is_empty() {
                        ui.add_space(4.0);
                        ui.label("Profil Tersimpan:");
                        egui::ScrollArea::vertical().max_height(130.0).show(ui, |ui| {
                            for (idx, p) in self.settings.sync_profiles.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.label(format!("{} (→ {})", p.name, p.drive_folder_name));
                                    if ui
                                        .add_enabled(!self.busy, egui::Button::new("Sync").small())
                                        .clicked()
                                    {
                                        run_profile = Some(p.clone());
                                    }
                                    if ui.small_button("Hapus").clicked() {
                                        delete_profile_idx = Some(idx);
                                    }
                                });
                            }
                        });
                    }

                    ui.add_space(6.0);
                    if ui.button("Tutup").clicked() {
                        close_sync = true;
                    }
                });

            if save_profile {
                if let Some(dir) = &self.sync_local_dir {
                    self.settings.sync_profiles.push(SyncProfile {
                        name: self.sync_profile_name.trim().to_string(),
                        local_dir: dir.display().to_string(),
                        drive_folder_id: dest_id,
                        drive_folder_name: dest_name,
                    });
                    self.sync_profile_name.clear();
                    save_settings(&self.settings);
                }
            } else if let Some(idx) = delete_profile_idx {
                if idx < self.settings.sync_profiles.len() {
                    self.settings.sync_profiles.remove(idx);
                    save_settings(&self.settings);
                }
            } else if let Some(prof) = run_profile {
                self.show_sync_modal = false;
                self.sync_folder_to(
                    PathBuf::from(prof.local_dir),
                    prof.drive_folder_id,
                    prof.drive_folder_name,
                    ctx.clone(),
                );
            } else if close_sync {
                self.show_sync_modal = false;
            } else if start_sync {
                if let Some(dir) = self.sync_local_dir.clone() {
                    self.show_sync_modal = false;
                    self.sync_local_folder(dir, ctx.clone());
                }
            }
        }

        // Modal: Buat Folder Baru
        if self.show_new_folder {
            egui::Window::new("Buat Folder Baru")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label("Nama folder:");
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.new_folder_name)
                            .desired_width(260.0),
                    );
                    resp.request_focus();
                    let enter =
                        resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Batal").clicked() {
                            self.show_new_folder = false;
                        }
                        let name = self.new_folder_name.trim().to_string();
                        if !name.is_empty() && (ui.button("Buat").clicked() || enter) {
                            self.show_new_folder = false;
                            self.create_folder(name, ctx.clone());
                        }
                    });
                });
        }

        // Modal: Rename
        if let Some((item, mut new_name)) = self.rename_target.take() {
            let mut keep_open = true;
            egui::Window::new("Ubah Nama")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label("Nama baru:");
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut new_name).desired_width(260.0),
                    );
                    resp.request_focus();
                    let enter =
                        resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Batal").clicked() {
                            keep_open = false;
                        }
                        let trimmed = new_name.trim().to_string();
                        if !trimmed.is_empty() && (ui.button("Simpan").clicked() || enter) {
                            keep_open = false;
                            self.rename_item(item.clone(), trimmed, ctx.clone());
                        }
                    });
                });
            if keep_open {
                self.rename_target = Some((item, new_name));
            }
        }

        // Modal: Move to Folder
        if let Some(item) = self.move_target.clone() {
            let mut chosen: Option<(String, String)> = None;
            let mut cancel = false;
            egui::Window::new(format!("Pindahkan \"{}\"", item.name))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label("Pilih folder tujuan:");
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .show(ui, |ui| {
                            if ui.button("My Drive (Root)").clicked() {
                                chosen = Some(("root".to_string(), "My Drive".to_string()));
                            }
                            for f in &self.move_folders {
                                if f.id != item.id && ui.button(&f.name).clicked() {
                                    chosen = Some((f.id.clone(), f.name.clone()));
                                }
                            }
                        });
                    ui.add_space(6.0);
                    if ui.button("Batal").clicked() {
                        cancel = true;
                    }
                });
            if cancel {
                self.move_target = None;
            } else if let Some((dest_id, dest_name)) = chosen {
                self.move_target = None;
                self.move_item_to(item, dest_id, dest_name, ctx.clone());
            }
        }

        // Modal: Kelola Akun (Multi-Akun)
        if self.show_accounts_modal {
            let mut switch_to: Option<String> = None;
            let mut remove_id: Option<String> = None;
            let mut add_new = false;
            let mut close_modal = false;

            egui::Window::new("Kelola Akun Google Drive")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label(
                        egui::RichText::new("Daftar akun tersimpan:")
                            .size(13.0)
                            .color(pal.text_secondary),
                    );
                    ui.add_space(6.0);

                    for acc in &self.registry.accounts {
                        let is_active = self.registry.active_id.as_deref() == Some(&acc.id);
                        egui::Frame::new()
                            .fill(pal.card)
                            .corner_radius(6.0)
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .stroke(egui::Stroke::new(
                                1.0,
                                if is_active { pal.accent } else { pal.card_border },
                            ))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(&acc.email)
                                            .strong()
                                            .color(pal.text_primary),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add_enabled(!self.busy, egui::Button::new("Hapus"))
                                                .clicked()
                                            {
                                                remove_id = Some(acc.id.clone());
                                            }
                                            if is_active {
                                                ui.label(
                                                    egui::RichText::new("Aktif")
                                                        .size(12.0)
                                                        .strong()
                                                        .color(pal.link),
                                                );
                                            } else if ui
                                                .add_enabled(!self.busy, egui::Button::new("Pilih"))
                                                .clicked()
                                            {
                                                switch_to = Some(acc.id.clone());
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(4.0);
                    }

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let add_btn = egui::Button::new(
                            egui::RichText::new("+ Tambah Akun Baru")
                                .color(egui::Color32::WHITE)
                                .strong(),
                        )
                        .fill(pal.accent);
                        if ui.add_enabled(!self.busy, add_btn).clicked() {
                            add_new = true;
                        }
                        if ui.button("Tutup").clicked() {
                            close_modal = true;
                        }
                    });
                });

            if close_modal {
                self.show_accounts_modal = false;
            }
            if let Some(id) = switch_to {
                self.show_accounts_modal = false;
                self.switch_account(id, ctx.clone());
            } else if let Some(id) = remove_id {
                self.remove_account(&id, ctx.clone());
            } else if add_new {
                self.show_accounts_modal = false;
                self.add_new_account(ctx.clone());
            }
        }

        // Modal: Detail & Riwayat Versi
        if let Some(item) = self.detail_target.clone() {
            let mut close_det = false;
            let mut rev_download: Option<RevisionEntry> = None;
            egui::Window::new(format!("Detail: {}", item.name))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label(format!("ID: {}", item.id));
                    ui.label(format!("Tipe: {}", item.mime_type));
                    ui.label(format!("Ukuran: {}", format_size(item.size_bytes)));
                    ui.label(format!("Diubah: {}", item.modified_str));
                    ui.horizontal(|ui| {
                        if ui.small_button("Salin ID").clicked() {
                            ctx.copy_text(item.id.clone());
                            self.status_text = "ID disalin ke clipboard".to_string();
                        }
                        if let Some(link) = &item.web_view_link {
                            if ui.small_button("Buka di Browser").clicked() {
                                ctx.open_url(egui::OpenUrl::new_tab(link));
                            }
                        }
                    });
                    if !item.is_folder {
                        ui.separator();
                        ui.label(
                            egui::RichText::new("Riwayat Versi:")
                                .strong()
                                .color(pal.text_primary),
                        );
                        egui::ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                            if self.detail_revisions.is_empty() {
                                ui.label("Memuat / tidak ada riwayat versi.");
                            } else {
                                for r in &self.detail_revisions {
                                    ui.horizontal(|ui| {
                                        ui.label(format!(
                                            "v{} | {} | {} | {}",
                                            r.id,
                                            r.modified_str,
                                            format_size(r.size_bytes),
                                            r.author
                                        ));
                                        if ui
                                            .add_enabled(!self.busy, egui::Button::new("Download").small())
                                            .clicked()
                                        {
                                            rev_download = Some(r.clone());
                                        }
                                    });
                                }
                            }
                        });
                    }
                    ui.add_space(6.0);
                    if ui.button("Tutup").clicked() {
                        close_det = true;
                    }
                });
            if close_det {
                self.detail_target = None;
            } else if let Some(rev) = rev_download {
                self.detail_target = None;
                self.download_revision(item, rev, ctx.clone());
            }
        }

        // Modal: Log Aktivitas
        if self.show_log_modal {
            let mut close_log = false;
            egui::Window::new("Log Aktivitas")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .min_scrolled_height(140.0)
                        .show(ui, |ui| {
                            if self.activity_log.is_empty() {
                                ui.label("Belum ada aktivitas di sesi ini.");
                            } else {
                                for line in self.activity_log.iter().rev() {
                                    ui.label(line);
                                }
                            }
                        });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Bersihkan Log").clicked() {
                            self.activity_log.clear();
                        }
                        if ui.button("Tutup").clicked() {
                            close_log = true;
                        }
                    });
                });
            if close_log {
                self.show_log_modal = false;
            }
        }

        // Modal: Pengaturan
        if self.show_settings_modal {
            let mut close_set = false;
            let cur_dl = self.resolved_download_dir().display().to_string();
            egui::Window::new("Pengaturan")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label("Folder Download Default:");
                    ui.label(
                        egui::RichText::new(cur_dl)
                            .size(12.5)
                            .color(pal.text_secondary),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Ubah Folder Download...").clicked() {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.settings.download_dir = Some(dir.display().to_string());
                                save_settings(&self.settings);
                            }
                        }
                        if ui.button("Reset Default").clicked() {
                            self.settings.download_dir = None;
                            save_settings(&self.settings);
                        }
                    });
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label(self.tr("Bahasa Antarmuka:", "Interface Language:"));
                        let lang_btn = if self.is_en() { "English" } else { "Indonesia" };
                        if ui.button(lang_btn).clicked() {
                            self.settings.language = if self.is_en() {
                                "id".to_string()
                            } else {
                                "en".to_string()
                            };
                            save_settings(&self.settings);
                        }
                    });
                    ui.separator();
                    ui.label(
                        egui::RichText::new("Shortcut: F5 Refresh | Ctrl+F Cari | Ctrl+A Pilih Semua | Ctrl+X Cut | Ctrl+V Tempel | Del Hapus | Esc Tutup")
                            .size(12.0)
                            .color(pal.text_muted),
                    );
                    ui.add_space(6.0);
                    if ui.button("Tutup").clicked() {
                        close_set = true;
                    }
                });
            if close_set {
                self.show_settings_modal = false;
            }
        }

        // Modal: Konfirmasi Kosongkan Sampah
        if self.confirm_empty_trash {
            let mut do_empty = false;
            let mut cancel = false;
            egui::Window::new("Kosongkan Sampah")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label("Yakin ingin menghapus permanen SEMUA file di Sampah?");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Batal").clicked() {
                            cancel = true;
                        }
                        let btn = egui::Button::new(
                            egui::RichText::new("Ya, Kosongkan").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(220, 38, 38));
                        if ui.add(btn).clicked() {
                            do_empty = true;
                        }
                    });
                });
            if cancel {
                self.confirm_empty_trash = false;
            } else if do_empty {
                self.confirm_empty_trash = false;
                self.empty_trash(ctx.clone());
            }
        }

        // Modal: Konfirmasi Hapus (Trash / Permanen)
        if let Some(item) = self.confirm_delete.clone() {
            egui::Window::new("Hapus Item")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label(format!("Pilih tindakan untuk \"{}\":", item.name));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Batal").clicked() {
                            self.confirm_delete = None;
                        }
                        let trash_btn = egui::Button::new(
                            egui::RichText::new("Pindah ke Sampah").color(egui::Color32::WHITE),
                        )
                        .fill(pal.accent);
                        if ui.add(trash_btn).clicked() {
                            self.confirm_delete = None;
                            self.remove_items(vec![item.clone()], false, ctx.clone());
                        }
                        let perm_btn = egui::Button::new(
                            egui::RichText::new("Hapus Permanen").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(220, 38, 38));
                        if ui.add(perm_btn).clicked() {
                            self.confirm_delete = None;
                            self.remove_items(vec![item], true, ctx.clone());
                        }
                    });
                });
        }
    }
}

struct Palette {
    canvas: egui::Color32,
    panel: egui::Color32,
    border: egui::Color32,
    card: egui::Color32,
    card_border: egui::Color32,
    text_primary: egui::Color32,
    text_secondary: egui::Color32,
    text_muted: egui::Color32,
    accent: egui::Color32,
    link: egui::Color32,
    danger_bg: egui::Color32,
    danger_fg: egui::Color32,
    error_text: egui::Color32,
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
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

fn item_badge(item: &DriveItem) -> (&'static str, egui::Color32, egui::Color32) {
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

fn is_image_item(item: &DriveItem) -> bool {
    let lower = item.name.to_lowercase();
    item.mime_type.starts_with("image/")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
}

fn is_text_item(item: &DriveItem) -> bool {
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

fn apply_theme(ctx: &egui::Context, dark: bool) {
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

fn format_size(size: Option<i64>) -> String {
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

fn count_total_bytes(paths: &[PathBuf]) -> u64 {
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

struct GuiFlowDelegate {
    tx: mpsc::Sender<BgMessage>,
    ctx: egui::Context,
}

impl yup_oauth2::authenticator_delegate::InstalledFlowDelegate for GuiFlowDelegate {
    fn present_user_url<'a>(
        &'a self,
        url: &'a str,
        _need_code: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>> {
        let url_owned = url.to_string();
        let _ = self.tx.send(BgMessage::AuthUrl(url_owned.clone()));
        self.ctx.open_url(egui::OpenUrl::new_tab(&url_owned));
        self.ctx.request_repaint();
        Box::pin(async move { Ok(String::new()) })
    }
}

fn load_settings() -> AppSettings {
    let p = resolve_app_file("accounts/settings.json");
    if let Ok(raw) = std::fs::read_to_string(&p) {
        if let Ok(s) = serde_json::from_str::<AppSettings>(&raw) {
            return s;
        }
    }
    AppSettings::default()
}

fn save_settings(settings: &AppSettings) {
    let p = resolve_app_file("accounts/settings.json");
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(p, json);
    }
}

fn load_or_migrate_registry() -> AccountRegistry {
    let reg_path = resolve_app_file("accounts/registry.json");
    if let Ok(raw) = std::fs::read_to_string(&reg_path) {
        if let Ok(reg) = serde_json::from_str::<AccountRegistry>(&raw) {
            if !reg.accounts.is_empty() {
                return reg;
            }
        }
    }

    let acc_dir = resolve_app_file("accounts");
    let _ = std::fs::create_dir_all(&acc_dir);

    let legacy = resolve_app_file("tokencache.json");
    let first_token = resolve_app_file("accounts/acc_1.json");
    if legacy.exists() && !first_token.exists() {
        let _ = std::fs::rename(&legacy, &first_token);
    }

    let reg = AccountRegistry {
        active_id: Some("acc_1".to_string()),
        accounts: vec![AccountEntry {
            id: "acc_1".to_string(),
            email: "Akun Utama".to_string(),
            token_file: "accounts/acc_1.json".to_string(),
        }],
    };
    save_registry(&reg);
    reg
}

fn save_registry(reg: &AccountRegistry) {
    let reg_path = resolve_app_file("accounts/registry.json");
    if let Some(parent) = reg_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(reg) {
        let _ = std::fs::write(reg_path, json);
    }
}

fn resolve_app_file(name: &str) -> PathBuf {
    let direct = PathBuf::from(name);
    if direct.exists() {
        return direct;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let next_to_exe = dir.join(name);
            if next_to_exe.exists() {
                return next_to_exe;
            }
            if let Some(repo_root) = dir.parent().and_then(|p| p.parent()) {
                let in_root = repo_root.join(name);
                if in_root.exists() {
                    return in_root;
                }
            }
            if dir.join("client_secret.json").exists() {
                return next_to_exe;
            }
        }
    }
    direct
}

async fn init_hub(
    tx: mpsc::Sender<BgMessage>,
    ctx: egui::Context,
    token_rel_path: &str,
) -> Result<Hub, Box<dyn std::error::Error + Send + Sync>> {
    let secret_path = resolve_app_file("client_secret.json");
    if !secret_path.exists() {
        return Err(
            "File client_secret.json tidak ditemukan. Salin client_secret.example.json menjadi client_secret.json dan isi kredensial OAuth Anda."
                .into(),
        );
    }

    let secret = yup_oauth2::read_application_secret(&secret_path).await?;
    let token_path = resolve_app_file(token_rel_path);
    if let Some(parent) = token_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let auth_connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()?
        .https_only()
        .enable_http2()
        .build();
    let auth_client = hyper_util::client::legacy::Client::builder(
        hyper_util::rt::TokioExecutor::new(),
    )
    .build(auth_connector);

    let auth = yup_oauth2::InstalledFlowAuthenticator::with_client(
        secret,
        yup_oauth2::InstalledFlowReturnMethod::HTTPRedirect,
        yup_oauth2::client::CustomHyperClientBuilder::from(auth_client),
    )
    .flow_delegate(Box::new(GuiFlowDelegate { tx, ctx }))
    .persist_tokens_to_disk(token_path)
    .build()
    .await?;

    let hub_connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()?
        .https_only()
        .enable_http2()
        .build();
    let hub_client = hyper_util::client::legacy::Client::builder(
        hyper_util::rt::TokioExecutor::new(),
    )
    .build(hub_connector);

    Ok(DriveHub::new(hub_client, auth))
}

async fn fetch_quota(hub: &Hub) -> Result<QuotaInfo, Box<dyn std::error::Error + Send + Sync>> {
    let (_, about) = hub
        .about()
        .get()
        .add_scope(Scope::Full)
        .param("fields", "storageQuota,user(emailAddress)")
        .doit()
        .await?;

    let email = about
        .user
        .and_then(|u| u.email_address)
        .unwrap_or_else(|| "Google Drive".to_string());
    let quota = about.storage_quota.unwrap_or_default();
    Ok(QuotaInfo {
        email,
        used_bytes: quota.usage.unwrap_or(0),
        limit_bytes: quota.limit,
    })
}

async fn fetch_shared_drives(
    hub: &Hub,
) -> Result<(Vec<DriveItem>, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    let (_, dlist) = hub.drives().list().page_size(50).add_scope(Scope::Full).doit().await?;
    let mut items = Vec::new();
    for d in dlist.drives.unwrap_or_default() {
        items.push(DriveItem {
            id: d.id.unwrap_or_default(),
            name: d.name.unwrap_or_else(|| "Drive Bersama".to_string()),
            mime_type: "application/vnd.google-apps.folder".to_string(),
            is_folder: true,
            starred: false,
            size_bytes: None,
            modified_str: "Drive Bersama".to_string(),
            web_view_link: None,
            parents: Vec::new(),
        });
    }
    Ok((items, dlist.next_page_token))
}

fn rfc3339_days_ago(days: u64) -> String {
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

async fn fetch_files(
    hub: &Hub,
    tab: ViewTab,
    folder_id: Option<&str>,
    search: Option<&str>,
    order_by: &str,
    page_token: Option<&str>,
) -> Result<(Vec<DriveItem>, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    fetch_files_filtered(hub, tab, folder_id, search, None, order_by, page_token).await
}

async fn fetch_files_filtered(
    hub: &Hub,
    tab: ViewTab,
    folder_id: Option<&str>,
    search: Option<&str>,
    modified_after: Option<&str>,
    order_by: &str,
    page_token: Option<&str>,
) -> Result<(Vec<DriveItem>, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    let mut parts: Vec<String> = Vec::new();
    match (tab, search, folder_id) {
        (ViewTab::Trash, Some(s), _) => {
            parts.push(format!("name contains '{}' and trashed = true", s.replace('\'', "\\'")));
        }
        (ViewTab::Trash, None, _) => parts.push("trashed = true".to_string()),
        (ViewTab::Starred, Some(s), _) => {
            parts.push(format!(
                "starred = true and name contains '{}' and trashed = false",
                s.replace('\'', "\\'")
            ));
        }
        (ViewTab::Starred, None, _) => parts.push("starred = true and trashed = false".to_string()),
        (ViewTab::Shared, Some(s), _) => {
            parts.push(format!(
                "sharedWithMe = true and name contains '{}' and trashed = false",
                s.replace('\'', "\\'")
            ));
        }
        (ViewTab::Shared, None, _) => {
            parts.push("sharedWithMe = true and trashed = false".to_string())
        }
        (ViewTab::MyDrive | ViewTab::SharedDrives, Some(s), Some(fid)) => {
            parts.push(format!(
                "'{fid}' in parents and name contains '{}' and trashed = false",
                s.replace('\'', "\\'")
            ));
        }
        (ViewTab::MyDrive | ViewTab::SharedDrives, Some(s), None) => {
            parts.push(format!(
                "name contains '{}' and trashed = false",
                s.replace('\'', "\\'")
            ));
        }
        (ViewTab::MyDrive | ViewTab::SharedDrives, None, Some(fid)) => {
            parts.push(format!("'{fid}' in parents and trashed = false"));
        }
        (ViewTab::MyDrive | ViewTab::SharedDrives, None, None) => {
            parts.push("trashed = false".to_string());
        }
    }
    if let Some(after) = modified_after {
        parts.push(format!("modifiedTime > '{after}'"));
    }
    let q = parts.join(" and ");

    let mut req = hub
        .files()
        .list()
        .add_scope(Scope::Full)
        .supports_all_drives(true)
        .include_items_from_all_drives(true)
        .q(&q)
        .order_by(order_by)
        .page_size(50)
        .param(
            "fields",
            "nextPageToken, files(id, name, mimeType, size, modifiedTime, webViewLink, parents, starred)",
        );

    if let Some(tok) = page_token {
        req = req.page_token(tok);
    }

    let (_, file_list) = req.doit().await?;

    let mut items = Vec::new();
    for f in file_list.files.unwrap_or_default() {
        let mime_type = f.mime_type.unwrap_or_default();
        let is_folder = mime_type == "application/vnd.google-apps.folder";
        let modified_str = f
            .modified_time
            .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "-".to_string());
        items.push(DriveItem {
            id: f.id.unwrap_or_default(),
            name: f.name.unwrap_or_else(|| "(tanpa nama)".to_string()),
            mime_type,
            is_folder,
            starred: f.starred.unwrap_or(false),
            size_bytes: f.size,
            modified_str,
            web_view_link: f.web_view_link,
            parents: f.parents.unwrap_or_default(),
        });
    }
    Ok((items, file_list.next_page_token))
}

async fn upload_folder_recursive(
    hub: &Hub,
    root_dir: &Path,
    root_parent_id: &str,
    progress: Arc<TransferProgress>,
    ctx: egui::Context,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    let mut queue: Vec<(PathBuf, String)> = vec![(root_dir.to_path_buf(), root_parent_id.to_string())];
    let mut count = 0usize;

    while let Some((dir, parent_id)) = queue.pop() {
        let folder_name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Folder")
            .to_string();
        let new_folder_id = do_create_folder_returning_id(hub, &folder_name, &parent_id).await?;

        for entry in std::fs::read_dir(&dir)?.flatten() {
            let p = entry.path();
            if p.is_dir() {
                queue.push((p, new_folder_id.clone()));
            } else if p.is_file() {
                do_upload_resumable(hub, &p, &new_folder_id, progress.clone(), ctx.clone()).await?;
                count += 1;
            }
        }
    }
    Ok(count)
}

async fn do_upload_resumable(
    hub: &Hub,
    path: &Path,
    parent_id: &str,
    progress: Arc<TransferProgress>,
    ctx: egui::Context,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("uploaded_file")
        .to_string();

    let meta = File {
        name: Some(file_name.clone()),
        parents: Some(vec![parent_id.to_string()]),
        ..Default::default()
    };

    let file = std::fs::File::open(path)?;
    let reader = ProgressReader {
        inner: file,
        progress,
        ctx,
    };

    let (_, uploaded) = hub
        .files()
        .create(meta)
        .add_scope(Scope::Full)
        .upload_resumable(reader, "application/octet-stream".parse()?)
        .await?;

    Ok(uploaded.name.unwrap_or(file_name))
}

async fn do_update_resumable(
    hub: &Hub,
    path: &Path,
    file_id: &str,
    progress: Arc<TransferProgress>,
    ctx: egui::Context,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("uploaded_file")
        .to_string();

    let file = std::fs::File::open(path)?;
    let reader = ProgressReader {
        inner: file,
        progress,
        ctx,
    };

    let (_, updated) = hub
        .files()
        .update(File::default(), file_id)
        .add_scope(Scope::Full)
        .upload_resumable(reader, "application/octet-stream".parse()?)
        .await?;

    Ok(updated.name.unwrap_or(file_name))
}

async fn download_folder_recursive(
    hub: &Hub,
    root_folder: &DriveItem,
    dest_root: &Path,
    progress: Arc<TransferProgress>,
    ctx: egui::Context,
) -> Result<(PathBuf, usize), Box<dyn std::error::Error + Send + Sync>> {
    let top_local = dest_root.join(&root_folder.name);
    std::fs::create_dir_all(&top_local)?;

    let mut queue: Vec<(String, PathBuf)> = vec![(root_folder.id.clone(), top_local.clone())];
    let mut file_count = 0usize;

    while let Some((drive_folder_id, local_dir)) = queue.pop() {
        if progress.is_cancelled() {
            return Err("Transfer dibatalkan".into());
        }
        std::fs::create_dir_all(&local_dir)?;
        let mut page_tok: Option<String> = None;
        loop {
            let (children, next_tok) = fetch_files(
                hub,
                ViewTab::MyDrive,
                Some(&drive_folder_id),
                None,
                "folder,name",
                page_tok.as_deref(),
            )
            .await?;

            for child in children {
                if progress.is_cancelled() {
                    return Err("Transfer dibatalkan".into());
                }
                if child.is_folder {
                    let sub_local = local_dir.join(&child.name);
                    queue.push((child.id, sub_local));
                } else {
                    do_download_streaming(hub, &child, &local_dir, progress.clone(), ctx.clone())
                        .await?;
                    file_count += 1;
                }
            }
            if next_tok.is_none() {
                break;
            }
            page_tok = next_tok;
        }
    }
    Ok((top_local, file_count))
}

async fn download_bytes_for_preview(
    hub: &Hub,
    item: &DriveItem,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let (response, _) = hub
        .files()
        .get(&item.id)
        .add_scope(Scope::Full)
        .param("alt", "media")
        .doit()
        .await?;
    let bytes = response.into_body().collect().await?.to_bytes();
    Ok(bytes.to_vec())
}

fn unique_download_path(dir: &Path, filename: &str) -> PathBuf {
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

async fn do_download_streaming(
    hub: &Hub,
    item: &DriveItem,
    dest_dir: &Path,
    progress: Arc<TransferProgress>,
    ctx: egui::Context,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    let (response, export_ext) = match item.mime_type.as_str() {
        "application/vnd.google-apps.document" => (
            hub.files()
                .export(&item.id, "application/pdf")
                .add_scope(Scope::Full)
                .doit()
                .await?,
            Some("pdf"),
        ),
        "application/vnd.google-apps.spreadsheet" => (
            hub.files()
                .export(
                    &item.id,
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                )
                .add_scope(Scope::Full)
                .doit()
                .await?,
            Some("xlsx"),
        ),
        "application/vnd.google-apps.presentation" => (
            hub.files()
                .export(
                    &item.id,
                    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                )
                .add_scope(Scope::Full)
                .doit()
                .await?,
            Some("pptx"),
        ),
        _ => (
            hub.files()
                .get(&item.id)
                .add_scope(Scope::Full)
                .param("alt", "media")
                .doit()
                .await?
                .0,
            None,
        ),
    };

    std::fs::create_dir_all(dest_dir)?;
    let filename = match export_ext {
        Some(ext) if !item.name.ends_with(&format!(".{ext}")) => format!("{}.{ext}", item.name),
        _ => item.name.clone(),
    };
    let out_path = unique_download_path(dest_dir, &filename);

    let mut out_file = io::BufWriter::new(std::fs::File::create(&out_path)?);
    let mut body = response.into_body();
    while let Some(frame_res) = body.frame().await {
        if progress.is_cancelled() {
            drop(out_file);
            let _ = std::fs::remove_file(&out_path);
            return Err("Transfer dibatalkan".into());
        }
        let frame = frame_res?;
        if let Some(chunk) = frame.data_ref() {
            out_file.write_all(chunk)?;
            progress
                .done
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            ctx.request_repaint();
        }
    }
    out_file.flush()?;
    Ok(out_path)
}

async fn do_create_folder(
    hub: &Hub,
    name: &str,
    parent_id: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let folder = File {
        name: Some(name.to_string()),
        mime_type: Some("application/vnd.google-apps.folder".to_string()),
        parents: Some(vec![parent_id.to_string()]),
        ..Default::default()
    };

    let (_, created) = hub
        .files()
        .create(folder)
        .add_scope(Scope::Full)
        .upload(
            std::io::Cursor::new(Vec::<u8>::new()),
            "application/vnd.google-apps.folder".parse()?,
        )
        .await?;

    Ok(created.name.unwrap_or_else(|| name.to_string()))
}

async fn do_create_folder_returning_id(
    hub: &Hub,
    name: &str,
    parent_id: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let folder = File {
        name: Some(name.to_string()),
        mime_type: Some("application/vnd.google-apps.folder".to_string()),
        parents: Some(vec![parent_id.to_string()]),
        ..Default::default()
    };

    let (_, created) = hub
        .files()
        .create(folder)
        .add_scope(Scope::Full)
        .upload(
            std::io::Cursor::new(Vec::<u8>::new()),
            "application/vnd.google-apps.folder".parse()?,
        )
        .await?;

    Ok(created.id.unwrap_or_default())
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 660.0])
            .with_min_inner_size([860.0, 520.0])
            .with_title("Google Drive Desktop"),
        ..Default::default()
    };

    eframe::run_native(
        "Google Drive Desktop",
        options,
        Box::new(|cc| Ok(Box::new(GDriveApp::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(mime: &str, is_folder: bool) -> DriveItem {
        DriveItem {
            id: "1".to_string(),
            name: "sample".to_string(),
            mime_type: mime.to_string(),
            is_folder,
            starred: false,
            size_bytes: Some(1024),
            modified_str: "2026-01-01 00:00".to_string(),
            web_view_link: None,
            parents: Vec::new(),
        }
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(None), "-");
        assert_eq!(format_size(Some(512)), "512 B");
        assert_eq!(format_size(Some(1536)), "1.5 KB");
        assert_eq!(format_size(Some(2 * 1024 * 1024)), "2.0 MB");
        assert_eq!(format_size(Some(3 * 1024 * 1024 * 1024)), "3.00 GB");
    }

    #[test]
    fn test_type_filter_matches() {
        let folder = sample_item("application/vnd.google-apps.folder", true);
        let image = sample_item("image/png", false);
        let doc = sample_item("application/vnd.google-apps.document", false);
        let video = sample_item("video/mp4", false);

        assert!(TypeFilter::All.matches(&folder));
        assert!(TypeFilter::Folders.matches(&folder));
        assert!(!TypeFilter::Folders.matches(&image));

        assert!(TypeFilter::Images.matches(&image));
        assert!(!TypeFilter::Images.matches(&doc));

        assert!(TypeFilter::Docs.matches(&doc));
        assert!(!TypeFilter::Docs.matches(&video));

        assert!(TypeFilter::Videos.matches(&video));
        assert!(!TypeFilter::Videos.matches(&folder));
    }

    #[test]
    fn test_unique_download_path() {
        let dir = std::env::temp_dir().join("gdrive_rust_unit_test_dl");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p1 = unique_download_path(&dir, "report.pdf");
        assert_eq!(p1, dir.join("report.pdf"));

        std::fs::write(&p1, b"test").unwrap();
        let p2 = unique_download_path(&dir, "report.pdf");
        assert_eq!(p2, dir.join("report (1).pdf"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rfc3339_days_ago_format() {
        let ts = rfc3339_days_ago(7);
        assert_eq!(ts.len(), 20);
        assert!(ts.ends_with('Z'));
        assert_eq!(&ts[10..11], "T");
    }
}
