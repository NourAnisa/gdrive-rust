#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod drive_api;
mod models;

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};

use eframe::egui;
use google_drive3::api::{File, Permission, Scope};
use http_body_util::BodyExt;

use crate::config::*;
use crate::drive_api::*;
use crate::models::*;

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
    size_filter: SizeFilter,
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
    transfer_history: Vec<TransferRecord>,
    thumb_cache: HashMap<String, egui::TextureHandle>,
    thumb_order: Vec<String>,
    thumb_inflight: HashSet<String>,
    thumb_failed: HashSet<String>,
    show_storage_analyzer: bool,
    storage_scan_busy: bool,
    storage_scan_result: Option<StorageScanResult>,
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
        let cached_items = registry
            .active_id
            .as_deref()
            .map(load_instant_cache)
            .unwrap_or_default();

        let mut app = Self {
            rt,
            hub: None,
            quota: None,
            tx,
            rx,
            tab: ViewTab::MyDrive,
            items: cached_items,
            selected_ids: HashSet::new(),
            next_page_token: None,
            breadcrumbs: vec![("root".to_string(), "My Drive".to_string())],
            search_query: String::new(),
            search_in_folder_only: false,
            search_time_filter: SearchTimeFilter::Anytime,
            sort_mode,
            type_filter: TypeFilter::All,
            size_filter: SizeFilter::All,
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
            transfer_history: Vec::new(),
            thumb_cache: HashMap::new(),
            thumb_order: Vec::new(),
            thumb_inflight: HashSet::new(),
            thumb_failed: HashSet::new(),
            show_storage_analyzer: false,
            storage_scan_busy: false,
            storage_scan_result: None,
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
        progress.set_items_total(files.len() as u64);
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
        progress.set_items_total(files.len() as u64);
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
                None,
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
        progress.set_items_total(paths.len() as u64);
        progress.set_bandwidth_limit_kbps(self.settings.bandwidth_limit_kbps);
        self.progress = Some(progress.clone());

        let parent_id = self.current_folder_id();
        let conflict_mode = UploadConflictMode::from_str(&self.settings.upload_conflict_mode);
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Mengupload {} item...", paths.len());

        self.rt.spawn(async move {
            let mut existing_by_name: HashMap<String, String> = HashMap::new();
            if conflict_mode != UploadConflictMode::Rename && paths.iter().any(|p| p.is_file()) {
                if let Ok((existing, _)) = fetch_files(
                    &hub,
                    ViewTab::MyDrive,
                    Some(&parent_id),
                    None,
                    "name",
                    None,
                )
                .await
                {
                    for it in existing {
                        if !it.is_folder {
                            existing_by_name.insert(it.name, it.id);
                        }
                    }
                }
            }

            let mut uploaded_files = 0usize;
            let mut skipped_files = 0usize;
            if paths.len() > 1 && paths.iter().all(|p| p.is_file()) {
                let sem = Arc::new(tokio::sync::Semaphore::new(3));
                let mut set = tokio::task::JoinSet::new();
                for path in paths {
                    let fname = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("uploaded_file")
                        .to_string();
                    let existing_id = existing_by_name.get(&fname).cloned();
                    if conflict_mode == UploadConflictMode::Skip && existing_id.is_some() {
                        skipped_files += 1;
                        progress.inc_items_done();
                        continue;
                    }
                    let hub = hub.clone();
                    let parent_id = parent_id.clone();
                    let progress = progress.clone();
                    let ctx = ctx.clone();
                    let sem = sem.clone();
                    set.spawn(async move {
                        let _permit = sem.acquire().await.map_err(|e| e.to_string())?;
                        let res = match (conflict_mode, existing_id) {
                            (UploadConflictMode::Overwrite, Some(fid)) => {
                                do_update_resumable(&hub, &path, &fid, progress.clone(), ctx)
                                    .await
                            }
                            _ => {
                                do_upload_resumable(&hub, &path, &parent_id, progress.clone(), ctx)
                                    .await
                            }
                        };
                        progress.inc_items_done();
                        res.map_err(|e| e.to_string())
                    });
                }
                while let Some(joined) = set.join_next().await {
                    match joined {
                        Ok(Ok(_)) => uploaded_files += 1,
                        Ok(Err(e)) => {
                            let _ = tx.send(BgMessage::Error(format!(
                                "Gagal upload ({uploaded_files} file selesai): {e}"
                            )));
                            ctx.request_repaint();
                            return;
                        }
                        Err(e) => {
                            let _ = tx.send(BgMessage::Error(format!("Task upload gagal: {e}")));
                            ctx.request_repaint();
                            return;
                        }
                    }
                }
            } else {
                for path in &paths {
                    let res = if path.is_dir() {
                        upload_folder_recursive(&hub, path, &parent_id, progress.clone(), ctx.clone())
                            .await
                    } else if path.is_file() {
                        let fname = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("uploaded_file");
                        match (conflict_mode, existing_by_name.get(fname)) {
                            (UploadConflictMode::Skip, Some(_)) => {
                                skipped_files += 1;
                                Ok(0)
                            }
                            (UploadConflictMode::Overwrite, Some(file_id)) => {
                                do_update_resumable(&hub, path, file_id, progress.clone(), ctx.clone())
                                    .await
                                    .map(|_| 1)
                            }
                            _ => do_upload_resumable(&hub, path, &parent_id, progress.clone(), ctx.clone())
                                .await
                                .map(|_| 1),
                        }
                    } else {
                        Ok(0)
                    };

                    match res {
                        Ok(n) => {
                            uploaded_files += n;
                            progress.inc_items_done();
                        }
                        Err(e) => {
                            let _ = tx.send(BgMessage::Error(format!(
                                "Gagal upload ({uploaded_files} file selesai): {e}"
                            )));
                            ctx.request_repaint();
                            return;
                        }
                    }
                }
            }
            let summary = if skipped_files > 0 {
                format!("Berhasil upload {uploaded_files} file ({skipped_files} dilewati)")
            } else {
                format!("Berhasil mengupload {uploaded_files} file")
            };
            let _ = tx.send(BgMessage::ActionDone(summary, true));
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
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home).join("Downloads")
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
        progress.set_items_total(items.len() as u64);
        progress.set_bandwidth_limit_kbps(self.settings.bandwidth_limit_kbps);
        self.progress = Some(progress.clone());
        self.busy = true;
        self.status_is_error = false;
        self.status_text = if items.len() == 1 {
            format!("Mendownload {}...", items[0].name)
        } else {
            format!("Mendownload {} item...", items.len())
        };

        let settings = self.settings.clone();
        let first_retry = if items.len() == 1 {
            Some(items[0].clone())
        } else {
            None
        };
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let mut last_path = dest_root.clone();
            let mut file_count = 0usize;
            if items.len() > 1 && items.iter().all(|i| !i.is_folder) {
                let sem = Arc::new(tokio::sync::Semaphore::new(3));
                let mut set = tokio::task::JoinSet::new();
                for item in &items {
                    let hub = hub.clone();
                    let item = item.clone();
                    let dest_root = dest_root.clone();
                    let settings = settings.clone();
                    let progress = progress.clone();
                    let ctx = ctx.clone();
                    let sem = sem.clone();
                    set.spawn(async move {
                        let _permit = sem
                            .acquire()
                            .await
                            .map_err(|e| (e.to_string(), item.clone()))?;
                        let res = do_download_streaming(
                            &hub,
                            &item,
                            &dest_root,
                            &settings,
                            None,
                            progress.clone(),
                            ctx,
                        )
                        .await
                        .map_err(|e| (format!("Gagal download {}: {e}", item.name), item));
                        progress.inc_items_done();
                        res
                    });
                }
                while let Some(joined) = set.join_next().await {
                    match joined {
                        Ok(Ok(saved)) => {
                            last_path = saved;
                            file_count += 1;
                        }
                        Ok(Err((err, item))) => {
                            let _ = tx.send(BgMessage::DownloadFailed(err, Some(item)));
                            ctx.request_repaint();
                            return;
                        }
                        Err(e) => {
                            let _ = tx.send(BgMessage::Error(format!("Task download gagal: {e}")));
                            ctx.request_repaint();
                            return;
                        }
                    }
                }
            } else {
                for item in &items {
                    if item.is_folder {
                        match download_folder_recursive(
                            &hub,
                            item,
                            &dest_root,
                            &settings,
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
                                let _ = tx.send(BgMessage::DownloadFailed(
                                    format!("Gagal download folder {}: {e}", item.name),
                                    Some(item.clone()),
                                ));
                                ctx.request_repaint();
                                return;
                            }
                        }
                    } else {
                        match do_download_streaming(
                            &hub,
                            item,
                            &dest_root,
                            &settings,
                            None,
                            progress.clone(),
                            ctx.clone(),
                        )
                        .await
                        {
                            Ok(saved) => {
                                last_path = saved;
                                file_count += 1;
                                progress.inc_items_done();
                            }
                            Err(e) => {
                                let _ = tx.send(BgMessage::DownloadFailed(
                                    format!("Gagal download {}: {e}", item.name),
                                    Some(item.clone()),
                                ));
                                ctx.request_repaint();
                                return;
                            }
                        }
                    }
                }
            }
            let msg = if items.len() == 1 && !items[0].is_folder {
                format!("Tersimpan di: {}", last_path.display())
            } else {
                format!("Berhasil mendownload {file_count} file ke {}", dest_root.display())
            };
            let _ = tx.send(BgMessage::DownloadDone(msg, dest_root, first_retry));
            ctx.request_repaint();
        });
    }

    fn export_item_as(
        &mut self,
        item: DriveItem,
        mime: &'static str,
        ext: &'static str,
        ctx: egui::Context,
    ) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let dest_root = self.resolved_download_dir();
        let progress = Arc::new(TransferProgress::new(0));
        self.progress = Some(progress.clone());
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Mengekspor {} (.{ext})...", item.name);

        let settings = self.settings.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match do_download_streaming(
                &hub,
                &item,
                &dest_root,
                &settings,
                Some((mime, ext)),
                progress,
                ctx.clone(),
            )
            .await
            {
                Ok(saved) => {
                    let _ = tx.send(BgMessage::DownloadDone(
                        format!("Diekspor ke: {}", saved.display()),
                        dest_root,
                        Some(item),
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::DownloadFailed(
                        format!("Gagal export {}: {e}", item.name),
                        Some(item),
                    ));
                }
            }
            ctx.request_repaint();
        });
    }

    fn push_transfer_record(&mut self, rec: TransferRecord) {
        self.transfer_history.push(rec);
        if self.transfer_history.len() > MAX_TRANSFER_HISTORY {
            let drain = self.transfer_history.len() - MAX_TRANSFER_HISTORY;
            self.transfer_history.drain(0..drain);
        }
    }

    fn request_thumbnail(&mut self, item: &DriveItem, ctx: egui::Context) {
        let Some(url) = item.thumbnail_link.clone() else {
            return;
        };
        if self.thumb_cache.contains_key(&item.id)
            || self.thumb_inflight.contains(&item.id)
            || self.thumb_failed.contains(&item.id)
            || self.thumb_inflight.len() >= 3
        {
            return;
        }
        let item_id = item.id.clone();
        self.thumb_inflight.insert(item_id.clone());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match fetch_thumbnail_bytes(&url).await {
                Ok(bytes) => {
                    let _ = tx.send(BgMessage::ThumbnailLoaded { item_id, bytes });
                }
                Err(_) => {
                    let _ = tx.send(BgMessage::ThumbnailLoaded {
                        item_id,
                        bytes: Vec::new(),
                    });
                }
            }
            ctx.request_repaint();
        });
    }

    fn start_storage_scan(&mut self, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        if self.storage_scan_busy {
            return;
        }
        self.storage_scan_busy = true;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match scan_storage_and_duplicates(&hub).await {
                Ok(res) => {
                    let _ = tx.send(BgMessage::StorageScanDone(res));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal scan penyimpanan: {e}")));
                }
            }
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
        progress.set_bandwidth_limit_kbps(self.settings.bandwidth_limit_kbps);
        self.progress = Some(progress.clone());
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Menyinkronkan subfolder & file ke {target_name}...");

        let settings_clone = self.settings.clone();
        let two_way = self.settings.sync_two_way;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let mut queue: Vec<(PathBuf, String)> = vec![(local_dir, target_folder_id)];
            let mut uploaded = 0usize;
            let mut updated = 0usize;
            let mut downloaded = 0usize;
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
                let mut remote_items_for_dl: Vec<DriveItem> = Vec::new();
                for r in remote {
                    if r.is_folder {
                        existing_folders.insert(r.name, r.id);
                    } else {
                        existing_files.insert(r.name.clone(), (r.id.clone(), r.size_bytes));
                        if two_way {
                            remote_items_for_dl.push(r);
                        }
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
                if two_way {
                    for rit in remote_items_for_dl {
                        if progress.is_cancelled() {
                            let _ = tx.send(BgMessage::Error("Sync dibatalkan".to_string()));
                            ctx.request_repaint();
                            return;
                        }
                        if !cur_dir.join(&rit.name).exists() {
                            if do_download_streaming(
                                &hub,
                                &rit,
                                &cur_dir,
                                &settings_clone,
                                None,
                                progress.clone(),
                                ctx.clone(),
                            )
                            .await
                            .is_ok()
                            {
                                downloaded += 1;
                            }
                        }
                    }
                }
            }

            let _ = tx.send(BgMessage::ActionDone(
                format!(
                    "Sync selesai: {uploaded} baru, {updated} diperbarui, {downloaded} didownload, {skipped} sama"
                ),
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
        progress.set_items_total(1);
        progress.set_current_file(&item.name);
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
                None,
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
                        if self.tab == ViewTab::MyDrive
                            && self.current_folder_id() == "root"
                            && self.search_query.trim().is_empty()
                        {
                            if let Some(acc_id) = self.registry.active_id.as_deref() {
                                save_instant_cache(acc_id, &self.items);
                            }
                        }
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
                        if item_name.to_lowercase().ends_with(".csv") {
                            PreviewContent::CsvTable(parse_csv_preview(&bytes))
                        } else {
                            let text = String::from_utf8_lossy(&bytes);
                            let clipped: String = text.chars().take(20_000).collect();
                            PreviewContent::Text(clipped)
                        }
                    } else {
                        PreviewContent::Unsupported("Format tidak didukung.".to_string())
                    };
                    self.preview = Some(PreviewState { item_name, content });
                }
                BgMessage::ThumbnailLoaded { item_id, bytes } => {
                    self.thumb_inflight.remove(&item_id);
                    if bytes.is_empty() {
                        self.thumb_failed.insert(item_id);
                    } else if let Ok(img) = image::load_from_memory(&bytes) {
                        let thumb = img.thumbnail(160, 160).to_rgba8();
                        let size = [thumb.width() as usize, thumb.height() as usize];
                        let color_img =
                            egui::ColorImage::from_rgba_unmultiplied(size, thumb.as_raw());
                        let tex = ctx.load_texture(
                            format!("thumb_{item_id}"),
                            color_img,
                            egui::TextureOptions::LINEAR,
                        );
                        if !self.thumb_cache.contains_key(&item_id) {
                            while self.thumb_order.len() >= MAX_THUMBNAIL_CACHE {
                                let oldest = self.thumb_order.remove(0);
                                self.thumb_cache.remove(&oldest);
                            }
                            self.thumb_order.push(item_id.clone());
                        }
                        self.thumb_cache.insert(item_id, tex);
                    } else {
                        self.thumb_failed.insert(item_id);
                    }
                }
                BgMessage::StorageScanDone(res) => {
                    self.storage_scan_busy = false;
                    self.storage_scan_result = Some(res);
                }
                BgMessage::ActionDone(s, refresh) => {
                    self.busy = false;
                    self.progress = None;
                    self.status_is_error = false;
                    self.push_log(&s);
                    let kind = if s.to_lowercase().contains("sync") {
                        TransferKind::Sync
                    } else {
                        TransferKind::Upload
                    };
                    if s.contains("Upload") || s.contains("Sync") || s.contains("upload") {
                        self.push_transfer_record(TransferRecord {
                            kind,
                            status: TransferStatus::Success,
                            summary: s.clone(),
                            local_path: None,
                            retry_item: None,
                        });
                    }
                    self.status_text = s;
                    if refresh {
                        need_refresh = true;
                    }
                }
                BgMessage::DownloadDone(s, dir, retry_item) => {
                    self.busy = false;
                    self.progress = None;
                    self.status_is_error = false;
                    self.push_log(&s);
                    self.push_transfer_record(TransferRecord {
                        kind: TransferKind::Download,
                        status: TransferStatus::Success,
                        summary: s.clone(),
                        local_path: Some(dir.clone()),
                        retry_item,
                    });
                    self.status_text = s;
                    self.last_download_dir = Some(dir);
                }
                BgMessage::DownloadFailed(e, retry_item) => {
                    self.busy = false;
                    self.progress = None;
                    self.status_is_error = true;
                    self.push_log(&format!("ERROR: {e}"));
                    self.push_transfer_record(TransferRecord {
                        kind: TransferKind::Download,
                        status: TransferStatus::Failed,
                        summary: e.clone(),
                        local_path: None,
                        retry_item,
                    });
                    self.status_text = e;
                }
                BgMessage::Error(e) => {
                    self.busy = false;
                    self.progress = None;
                    self.storage_scan_busy = false;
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
            self.show_storage_analyzer = false;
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

        let compact = ctx.content_rect().width() < 640.0;
        if compact {
            egui::Panel::top("compact_nav")
                .frame(
                    egui::Frame::new()
                        .fill(pal.panel)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .stroke(egui::Stroke::new(1.0, pal.border)),
                )
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let can_act = self.hub.is_some() && !self.busy;
                        if ui.add_enabled(can_act, egui::Button::new("+ Upload").small()).clicked() {
                            if let Some(paths) = rfd::FileDialog::new().pick_files() {
                                self.upload_paths(paths, ctx.clone());
                            }
                        }
                        for (t, lbl) in [
                            (ViewTab::MyDrive, "My Drive"),
                            (ViewTab::Starred, "Bintang"),
                            (ViewTab::Shared, "Dibagikan"),
                            (ViewTab::Trash, "Sampah"),
                        ] {
                            if ui.selectable_label(self.tab == t, lbl).clicked() && self.tab != t {
                                self.tab = t;
                                self.breadcrumbs = vec![("root".to_string(), "My Drive".to_string())];
                                self.search_query.clear();
                                self.preview = None;
                                self.refresh_current(ctx.clone(), None);
                            }
                        }
                        if ui.add_enabled(self.hub.is_some(), egui::Button::new("Analisis").small()).clicked() {
                            self.show_storage_analyzer = true;
                            if self.storage_scan_result.is_none() {
                                self.start_storage_scan(ctx.clone());
                            }
                        }
                    });
                });
        } else {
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

                if !self.settings.pinned_folders.is_empty() {
                    ui.add_space(6.0);
                    ui.separator();
                    ui.label(
                        egui::RichText::new(self.tr("Pin Cepat", "Pinned"))
                            .size(11.5)
                            .strong()
                            .color(pal.text_muted),
                    );
                    let mut jump_pin: Option<(String, String)> = None;
                    for pf in self.settings.pinned_folders.iter().take(8) {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new(format!("* {}", pf.name))
                                        .size(12.5)
                                        .color(pal.text_primary),
                                )
                                .fill(egui::Color32::TRANSPARENT)
                                .min_size(egui::vec2(inner_w, 24.0)),
                            )
                            .clicked()
                        {
                            jump_pin = Some((pf.id.clone(), pf.name.clone()));
                        }
                    }
                    if let Some((pid, pname)) = jump_pin {
                        self.tab = ViewTab::MyDrive;
                        self.breadcrumbs = vec![
                            ("root".to_string(), "My Drive".to_string()),
                            (pid, pname),
                        ];
                        self.search_query.clear();
                        self.preview = None;
                        self.refresh_current(ctx.clone(), None);
                    }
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
                        if ui
                            .add_enabled(
                                self.hub.is_some(),
                                egui::Button::new(self.tr("Analisis & Duplikat", "Analyze & Duplicates"))
                                    .small(),
                            )
                            .clicked()
                        {
                            self.show_storage_analyzer = true;
                            if self.storage_scan_result.is_none() {
                                self.start_storage_scan(ctx.clone());
                            }
                        }
                        ui.separator();
                    }
                });
            });
        }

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
                    if ui.button(self.size_filter.label_i18n(self.is_en())).clicked() {
                        self.size_filter = self.size_filter.next();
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
                    egui::Frame::new()
                        .fill(pal.card)
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .stroke(egui::Stroke::new(1.0, pal.card_border))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(prog.detail_line())
                                            .size(12.0)
                                            .strong()
                                            .color(pal.text_primary),
                                    )
                                    .truncate(),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Batal").clicked() {
                                            prog.cancel();
                                            self.status_text =
                                                "Membatalkan transfer...".to_string();
                                        }
                                        let pause_lbl = if prog.is_paused() {
                                            "Lanjut"
                                        } else {
                                            "Jeda"
                                        };
                                        if ui.small_button(pause_lbl).clicked() {
                                            prog.toggle_pause();
                                        }
                                    },
                                );
                            });
                            ui.add_space(3.0);
                            let frac = prog.fraction().unwrap_or(0.0);
                            let mut bar = egui::ProgressBar::new(frac)
                                .text(prog.summary())
                                .desired_width(ui.available_width())
                                .desired_height(14.0);
                            if prog.fraction().is_none() {
                                bar = bar.animate(true);
                            }
                            ui.add(bar);
                        });
                    ui.add_space(5.0);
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
                            open_local_folder(dir);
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
                        PreviewContent::CsvTable(rows) => {
                            egui::ScrollArea::horizontal().show(ui, |ui| {
                                egui::Grid::new("csv_preview_grid")
                                    .striped(true)
                                    .spacing([12.0, 4.0])
                                    .show(ui, |ui| {
                                        for (r_idx, row) in rows.iter().enumerate() {
                                            for cell in row {
                                                let txt = if r_idx == 0 {
                                                    egui::RichText::new(cell).strong()
                                                } else {
                                                    egui::RichText::new(cell)
                                                };
                                                ui.label(txt);
                                            }
                                            ui.end_row();
                                        }
                                    });
                            });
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
                let mut pin_req: Option<DriveItem> = None;
                let mut export_req: Option<(DriveItem, &'static str, &'static str)> = None;
                let mut copied_link: Option<String> = None;
                let mut load_more = false;

                let q_local = self.search_query.trim().to_lowercase();
                let filtered_items: Vec<DriveItem> = self
                    .items
                    .iter()
                    .filter(|i| self.type_filter.matches(i) && self.size_filter.matches(i))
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
                                                if !item.is_folder && item.thumbnail_link.is_some() {
                                                    self.request_thumbnail(item, ctx.clone());
                                                    if let Some(tex) = self.thumb_cache.get(&item.id) {
                                                        ui.centered_and_justified(|ui| {
                                                            ui.add(
                                                                egui::Image::new(tex)
                                                                    .fit_to_exact_size(egui::vec2(
                                                                        (card_w - 34.0).max(80.0),
                                                                        88.0,
                                                                    ))
                                                                    .corner_radius(6.0),
                                                            );
                                                        });
                                                        ui.add_space(4.0);
                                                    }
                                                }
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
                                                    let exp_opts = export_options_for_mime(&item.mime_type);
                                                    if !exp_opts.is_empty() {
                                                        ui.menu_button("Export As...", |ui| {
                                                            for &(label, mime, ext) in exp_opts {
                                                                if ui.add_enabled(can_act, egui::Button::new(label)).clicked() {
                                                                    export_req = Some((item.clone(), mime, ext));
                                                                    ui.close();
                                                                }
                                                            }
                                                        });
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
                                                    if item.is_folder {
                                                        let is_pinned = self
                                                            .settings
                                                            .pinned_folders
                                                            .iter()
                                                            .any(|p| p.id == item.id);
                                                        let pin_lbl = if is_pinned {
                                                            "Lepas Pin"
                                                        } else {
                                                            "Pin ke Sidebar"
                                                        };
                                                        if ui.button(pin_lbl).clicked() {
                                                            pin_req = Some(item.clone());
                                                            ui.close();
                                                        }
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
                if let Some((item, mime, ext)) = export_req {
                    self.export_item_as(item, mime, ext, ctx.clone());
                }
                if let Some(item) = pin_req {
                    if let Some(pos) = self
                        .settings
                        .pinned_folders
                        .iter()
                        .position(|p| p.id == item.id)
                    {
                        self.settings.pinned_folders.remove(pos);
                    } else {
                        self.settings.pinned_folders.push(PinnedFolder {
                            id: item.id,
                            name: item.name,
                        });
                    }
                    save_settings(&self.settings);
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
                    if ui
                        .checkbox(
                            &mut self.settings.sync_two_way,
                            "Sync 2-Arah (Download file baru dari Drive ke lokal)",
                        )
                        .changed()
                    {
                        save_settings(&self.settings);
                    }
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

        // Modal: Riwayat Transfer & Log Aktivitas
        if self.show_log_modal {
            let mut close_log = false;
            let mut retry_download: Option<DriveItem> = None;
            egui::Window::new("Riwayat Transfer & Log")
                .collapsible(false)
                .resizable(true)
                .default_size([520.0, 360.0])
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "Riwayat Transfer ({})",
                            self.transfer_history.len()
                        ))
                        .strong(),
                    );
                    egui::ScrollArea::vertical()
                        .id_salt("transfer_history_scroll")
                        .max_height(150.0)
                        .show(ui, |ui| {
                            if self.transfer_history.is_empty() {
                                ui.label("Belum ada transfer di sesi ini.");
                            } else {
                                for rec in self.transfer_history.iter().rev() {
                                    ui.horizontal(|ui| {
                                        let kind_lbl = match rec.kind {
                                            TransferKind::Upload => "UP",
                                            TransferKind::Download => "DL",
                                            TransferKind::Sync => "SYNC",
                                        };
                                        let (st_lbl, st_col) = match rec.status {
                                            TransferStatus::Success => ("OK", pal.accent),
                                            TransferStatus::Failed => ("GAGAL", pal.error_text),
                                        };
                                        ui.label(egui::RichText::new(format!("[{kind_lbl} {st_lbl}]")).color(st_col).strong().size(11.0));
                                        ui.add(egui::Label::new(egui::RichText::new(&rec.summary).size(12.0)).truncate());
                                        if let Some(dir) = &rec.local_path {
                                            if ui.small_button("Folder").clicked() {
                                                open_local_folder(dir);
                                            }
                                        }
                                        if rec.status == TransferStatus::Failed {
                                            if let Some(item) = &rec.retry_item {
                                                if ui.small_button("Retry").clicked() {
                                                    retry_download = Some(item.clone());
                                                }
                                            }
                                        }
                                    });
                                }
                            }
                        });
                    ui.separator();
                    ui.label(egui::RichText::new("Log Aktivitas").strong());
                    egui::ScrollArea::vertical()
                        .id_salt("activity_log_scroll")
                        .max_height(120.0)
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
                            self.transfer_history.clear();
                        }
                        if ui.button("Tutup").clicked() {
                            close_log = true;
                        }
                    });
                });
            if let Some(item) = retry_download {
                self.download_items(vec![item], ctx.clone());
            }
            if close_log {
                self.show_log_modal = false;
            }
        }

        // Modal: Analisis Penyimpanan & Cari Duplikat
        if self.show_storage_analyzer {
            let mut close_scan = false;
            let mut rescan = false;
            let mut trash_item: Option<DriveItem> = None;
            egui::Window::new("Analisis Penyimpanan & Duplikat")
                .collapsible(false)
                .resizable(true)
                .default_size([580.0, 420.0])
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!self.storage_scan_busy, egui::Button::new("Scan Ulang"))
                            .clicked()
                        {
                            rescan = true;
                        }
                        if self.storage_scan_busy {
                            ui.spinner();
                            ui.label("Memindai metadata file (hemat RAM & tanpa download)...");
                        } else if let Some(res) = &self.storage_scan_result {
                            ui.label(format!(
                                "{} file dipindai | {} grup duplikat | Hemat: {}",
                                res.total_scanned,
                                res.duplicates.len(),
                                format_size(Some(res.duplicate_waste_bytes))
                            ));
                        }
                    });
                    ui.separator();
                    if let Some(res) = self.storage_scan_result.clone() {
                        egui::ScrollArea::vertical()
                            .max_height(300.0)
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new("File Duplikat (MD5 & Ukuran Sama)").strong());
                                if res.duplicates.is_empty() {
                                    ui.label(egui::RichText::new("Tidak ada file duplikat ditemukan.").color(pal.text_muted));
                                } else {
                                    for (idx, grp) in res.duplicates.iter().enumerate() {
                                        ui.group(|ui| {
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "Grup #{} — {} salinan x {}",
                                                    idx + 1,
                                                    grp.items.len(),
                                                    format_size(Some(grp.size_bytes))
                                                ))
                                                .strong()
                                                .size(12.5),
                                            );
                                            for (i_idx, it) in grp.items.iter().enumerate() {
                                                ui.horizontal(|ui| {
                                                    ui.add(egui::Label::new(&it.name).truncate());
                                                    ui.label(egui::RichText::new(&it.modified_str).size(11.0).color(pal.text_muted));
                                                    if i_idx > 0
                                                        && ui
                                                            .add_enabled(
                                                                !self.busy,
                                                                egui::Button::new(
                                                                    egui::RichText::new("Buang ke Sampah")
                                                                        .color(pal.danger_fg)
                                                                        .size(11.5),
                                                                )
                                                                .small(),
                                                            )
                                                            .clicked()
                                                    {
                                                        trash_item = Some(it.clone());
                                                    }
                                                });
                                            }
                                        });
                                    }
                                }
                                ui.add_space(8.0);
                                ui.separator();
                                ui.label(egui::RichText::new("Top 20 File Terbesar").strong());
                                for it in &res.largest_files {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(format_size(it.size_bytes))
                                                .strong()
                                                .color(pal.link),
                                        );
                                        ui.add(egui::Label::new(&it.name).truncate());
                                        if let Some(link) = &it.web_view_link {
                                            if ui.small_button("Buka").clicked() {
                                                ctx.open_url(egui::OpenUrl::new_tab(link));
                                            }
                                        }
                                        if ui
                                            .add_enabled(
                                                !self.busy,
                                                egui::Button::new(
                                                    egui::RichText::new("Sampah").color(pal.danger_fg).size(11.5),
                                                )
                                                .small(),
                                            )
                                            .clicked()
                                        {
                                            trash_item = Some(it.clone());
                                        }
                                    });
                                }
                            });
                    }
                    ui.add_space(6.0);
                    if ui.button("Tutup").clicked() {
                        close_scan = true;
                    }
                });
            if rescan {
                self.start_storage_scan(ctx.clone());
            }
            if let Some(it) = trash_item {
                self.remove_items(vec![it], false, ctx.clone());
            }
            if close_scan {
                self.show_storage_analyzer = false;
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
                    ui.horizontal(|ui| {
                        ui.label(self.tr("Konflik Upload:", "Upload Conflict:"));
                        let cur_mode = UploadConflictMode::from_str(&self.settings.upload_conflict_mode);
                        if ui.button(cur_mode.label_i18n(self.is_en())).clicked() {
                            self.settings.upload_conflict_mode = cur_mode.next().as_str().to_string();
                            save_settings(&self.settings);
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(self.tr("Batas Kecepatan:", "Speed Limit:"));
                        let bw_lbl = match self.settings.bandwidth_limit_kbps {
                            0 => "Tanpa Batas",
                            1024 => "1 MB/s",
                            3072 => "3 MB/s",
                            _ => "5 MB/s",
                        };
                        if ui.button(bw_lbl).clicked() {
                            self.settings.bandwidth_limit_kbps =
                                match self.settings.bandwidth_limit_kbps {
                                    0 => 1024,
                                    1024 => 3072,
                                    3072 => 5120,
                                    _ => 0,
                                };
                            save_settings(&self.settings);
                        }
                    });
                    ui.separator();
                    ui.label("Format Export Default:");
                    ui.horizontal(|ui| {
                        ui.label("Docs:");
                        if ui.button(self.settings.export_docs_fmt.to_uppercase()).clicked() {
                            self.settings.export_docs_fmt = match self.settings.export_docs_fmt.as_str() {
                                "pdf" => "docx",
                                "docx" => "txt",
                                "txt" => "md",
                                _ => "pdf",
                            }
                            .to_string();
                            save_settings(&self.settings);
                        }
                        ui.label("Sheets:");
                        if ui.button(self.settings.export_sheets_fmt.to_uppercase()).clicked() {
                            self.settings.export_sheets_fmt = match self.settings.export_sheets_fmt.as_str() {
                                "xlsx" => "csv",
                                "csv" => "pdf",
                                _ => "xlsx",
                            }
                            .to_string();
                            save_settings(&self.settings);
                        }
                        ui.label("Slides:");
                        if ui.button(self.settings.export_slides_fmt.to_uppercase()).clicked() {
                            self.settings.export_slides_fmt = if self.settings.export_slides_fmt == "pptx" {
                                "pdf".to_string()
                            } else {
                                "pptx".to_string()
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

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 660.0])
            .with_min_inner_size([360.0, 520.0])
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
            md5_checksum: None,
            thumbnail_link: None,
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

    #[test]
    fn test_export_mime_and_ext() {
        let mut s = AppSettings::default();
        assert_eq!(
            export_mime_and_ext("application/vnd.google-apps.document", &s),
            Some(("application/pdf", "pdf"))
        );
        s.export_docs_fmt = "md".to_string();
        assert_eq!(
            export_mime_and_ext("application/vnd.google-apps.document", &s),
            Some(("text/markdown", "md"))
        );
        s.export_sheets_fmt = "csv".to_string();
        assert_eq!(
            export_mime_and_ext("application/vnd.google-apps.spreadsheet", &s),
            Some(("text/csv", "csv"))
        );
    }

    #[test]
    fn test_size_filter_and_conflict_mode() {
        let mut small = sample_item("text/plain", false);
        small.size_bytes = Some(512);
        let mut big = sample_item("application/zip", false);
        big.size_bytes = Some(25 * 1024 * 1024);

        assert!(SizeFilter::All.matches(&small));
        assert!(!SizeFilter::Over10MB.matches(&small));
        assert!(SizeFilter::Over10MB.matches(&big));
        assert!(!SizeFilter::Over100MB.matches(&big));

        let m = UploadConflictMode::from_str("overwrite");
        assert_eq!(m.next().as_str(), "skip");
        assert_eq!(m.next().next().as_str(), "rename");
    }

    #[test]
    fn test_transfer_progress_metrics() {
        let p = TransferProgress::new(10_000);
        p.set_items_total(3);
        p.set_current_file("video.mp4");
        assert!(!p.is_paused());
        p.toggle_pause();
        assert!(p.is_paused());
        assert!(p.detail_line().contains("video.mp4 (1/3) [Dijeda]"));
        assert_eq!(p.fraction(), Some(0.0));
        p.done.store(5_000, Ordering::Relaxed);
        assert_eq!(p.fraction(), Some(0.5));
        p.set_bandwidth_limit_kbps(1024);
        assert_eq!(p.max_bytes_per_sec.load(Ordering::Relaxed), 1024 * 1024);

        let rows = parse_csv_preview(b"name,size\n\"doc.pdf\",1024\nimg.png,2048");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1], vec!["doc.pdf", "1024"]);
    }
}
