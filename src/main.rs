#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

use eframe::egui;
use google_drive3::api::{File, Scope};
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
    size_bytes: Option<i64>,
    modified_str: String,
    web_view_link: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMode {
    Name,
    Newest,
    Size,
}

impl SortMode {
    fn label(self) -> &'static str {
        match self {
            SortMode::Name => "Urut: Nama",
            SortMode::Newest => "Urut: Terbaru",
            SortMode::Size => "Urut: Ukuran",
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

struct TransferProgress {
    done: AtomicU64,
    total: AtomicU64,
}

impl TransferProgress {
    fn new(total: u64) -> Self {
        Self {
            done: AtomicU64::new(0),
            total: AtomicU64::new(total),
        }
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
    Connected(Arc<Hub>),
    FilesLoaded {
        items: Vec<DriveItem>,
        next_page_token: Option<String>,
        append: bool,
    },
    ActionDone(String, bool),
    Error(String),
}

struct GDriveApp {
    rt: tokio::runtime::Runtime,
    hub: Option<Arc<Hub>>,
    tx: mpsc::Sender<BgMessage>,
    rx: mpsc::Receiver<BgMessage>,

    items: Vec<DriveItem>,
    next_page_token: Option<String>,
    breadcrumbs: Vec<(String, String)>,
    search_query: String,
    sort_mode: SortMode,
    dark_mode: bool,

    busy: bool,
    progress: Option<Arc<TransferProgress>>,
    status_text: String,
    status_is_error: bool,

    show_new_folder: bool,
    new_folder_name: String,
    rename_target: Option<(DriveItem, String)>,
    confirm_delete: Option<DriveItem>,
}

impl GDriveApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx, true);

        let rt = tokio::runtime::Runtime::new().expect("Failed to create Tokio runtime");
        let (tx, rx) = mpsc::channel();

        let mut app = Self {
            rt,
            hub: None,
            tx,
            rx,
            items: Vec::new(),
            next_page_token: None,
            breadcrumbs: vec![("root".to_string(), "My Drive".to_string())],
            search_query: String::new(),
            sort_mode: SortMode::Name,
            dark_mode: true,
            busy: true,
            progress: None,
            status_text: "Menghubungkan ke Google Drive...".to_string(),
            status_is_error: false,
            show_new_folder: false,
            new_folder_name: String::new(),
            rename_target: None,
            confirm_delete: None,
        };

        app.connect_drive(cc.egui_ctx.clone());
        app
    }

    fn current_folder_id(&self) -> String {
        self.breadcrumbs
            .last()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| "root".to_string())
    }

    fn connect_drive(&mut self, ctx: egui::Context) {
        let tx = self.tx.clone();
        let order_by = self.sort_mode.order_by().to_string();
        self.rt.spawn(async move {
            match init_hub().await {
                Ok(hub) => {
                    let hub = Arc::new(hub);
                    let _ = tx.send(BgMessage::Connected(hub.clone()));
                    match fetch_files(&hub, Some("root"), None, &order_by, None).await {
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

    fn refresh_current(&mut self, ctx: egui::Context, page_token: Option<String>) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let append = page_token.is_some();
        self.busy = true;
        self.progress = None;
        self.status_is_error = false;
        self.status_text = if append {
            "Memuat halaman berikutnya...".to_string()
        } else {
            "Memuat daftar file...".to_string()
        };

        let folder_id = self.current_folder_id();
        let search = self.search_query.trim().to_string();
        let order_by = self.sort_mode.order_by().to_string();
        let tx = self.tx.clone();

        self.rt.spawn(async move {
            let res = if search.is_empty() {
                fetch_files(&hub, Some(&folder_id), None, &order_by, page_token.as_deref()).await
            } else {
                fetch_files(&hub, None, Some(&search), &order_by, page_token.as_deref()).await
            };
            match res {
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

    fn upload_paths(&mut self, paths: Vec<PathBuf>, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() {
            return;
        }

        let total_bytes: u64 = files
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len()))
            .sum();
        let progress = Arc::new(TransferProgress::new(total_bytes));
        self.progress = Some(progress.clone());

        let parent_id = self.current_folder_id();
        let tx = self.tx.clone();
        let count = files.len();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = if count == 1 {
            let fname = files[0]
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file");
            format!("Mengupload {fname}...")
        } else {
            format!("Mengupload {count} file...")
        };

        self.rt.spawn(async move {
            let mut uploaded_count = 0usize;
            for path in &files {
                match do_upload_resumable(&hub, path, &parent_id, progress.clone(), ctx.clone())
                    .await
                {
                    Ok(_) => uploaded_count += 1,
                    Err(e) => {
                        let _ = tx.send(BgMessage::Error(format!(
                            "Gagal upload ({uploaded_count}/{count} selesai): {e}"
                        )));
                        ctx.request_repaint();
                        return;
                    }
                }
            }
            let _ = tx.send(BgMessage::ActionDone(
                format!("Berhasil mengupload {uploaded_count} file"),
                true,
            ));
            ctx.request_repaint();
        });
    }

    fn download_item(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let total = item.size_bytes.unwrap_or(0).max(0) as u64;
        let progress = Arc::new(TransferProgress::new(total));
        self.progress = Some(progress.clone());
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Mendownload {}...", item.name);

        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match do_download_streaming(&hub, &item, progress, ctx.clone()).await {
                Ok(saved_path) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        format!("Tersimpan di: {}", saved_path.display()),
                        false,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal download: {e}")));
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

    fn remove_item(&mut self, item: DriveItem, permanent: bool, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.progress = None;
        self.status_is_error = false;
        self.status_text = if permanent {
            format!("Menghapus permanen {}...", item.name)
        } else {
            format!("Memindahkan {} ke Sampah...", item.name)
        };

        self.rt.spawn(async move {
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

            match res {
                Ok(_) => {
                    let msg = if permanent {
                        format!("Dihapus permanen: {}", item.name)
                    } else {
                        format!("Dipindah ke Sampah: {}", item.name)
                    };
                    let _ = tx.send(BgMessage::ActionDone(msg, true));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal menghapus: {e}")));
                }
            }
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
                BgMessage::Connected(hub) => {
                    self.hub = Some(hub);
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
                    self.status_text = format!("Terhubung • {} item", self.items.len());
                }
                BgMessage::ActionDone(s, refresh) => {
                    self.busy = false;
                    self.progress = None;
                    self.status_is_error = false;
                    self.status_text = s;
                    if refresh {
                        need_refresh = true;
                    }
                }
                BgMessage::Error(e) => {
                    self.busy = false;
                    self.progress = None;
                    self.status_is_error = true;
                    self.status_text = e;
                }
            }
        }
        if need_refresh {
            self.refresh_current(ctx.clone(), None);
        }

        // Multi-file drag & drop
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

        // Top Header + Navigation
        egui::Panel::top("top_bar")
            .frame(
                egui::Frame::new()
                    .fill(pal.panel)
                    .inner_margin(egui::Margin::symmetric(16, 12))
                    .stroke(egui::Stroke::new(1.0, pal.border)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    egui::Frame::new()
                        .fill(pal.accent)
                        .corner_radius(6.0)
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
                        egui::RichText::new("Google Drive Desktop")
                            .size(19.0)
                            .strong()
                            .color(pal.text_primary),
                    );

                    ui.add_space(12.0);

                    let search_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .hint_text("Cari nama file...")
                            .desired_width(210.0),
                    );
                    let enter_pressed = search_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    if (ui.button("Cari").clicked() || enter_pressed) && !self.busy {
                        self.refresh_current(ctx.clone(), None);
                    }
                    if !self.search_query.is_empty() && ui.button("Reset").clicked() && !self.busy
                    {
                        self.search_query.clear();
                        self.refresh_current(ctx.clone(), None);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let theme_label = if self.dark_mode { "Terang" } else { "Gelap" };
                        if ui.button(theme_label).clicked() {
                            self.dark_mode = !self.dark_mode;
                            apply_theme(&ctx, self.dark_mode);
                        }

                        let can_act = self.hub.is_some() && !self.busy;

                        if ui
                            .add_enabled(can_act, egui::Button::new("Refresh"))
                            .clicked()
                        {
                            self.refresh_current(ctx.clone(), None);
                        }

                        if ui
                            .add_enabled(can_act, egui::Button::new("+ Folder"))
                            .clicked()
                        {
                            self.new_folder_name.clear();
                            self.show_new_folder = true;
                        }

                        let upload_btn = egui::Button::new(
                            egui::RichText::new("+ Upload")
                                .color(egui::Color32::WHITE)
                                .strong(),
                        )
                        .fill(pal.accent);
                        if ui.add_enabled(can_act, upload_btn).clicked() {
                            if let Some(paths) = rfd::FileDialog::new().pick_files() {
                                self.upload_paths(paths, ctx.clone());
                            }
                        }
                    });
                });

                ui.add_space(8.0);

                // Breadcrumb + Sort bar
                ui.horizontal(|ui| {
                    if self.breadcrumbs.len() > 1 {
                        if ui.small_button("← Kembali").clicked() && !self.busy {
                            self.breadcrumbs.pop();
                            self.search_query.clear();
                            self.refresh_current(ctx.clone(), None);
                        }
                        ui.add_space(6.0);
                    }

                    let mut jump_to: Option<usize> = None;
                    for (idx, (_, name)) in self.breadcrumbs.iter().enumerate() {
                        if idx > 0 {
                            ui.label(egui::RichText::new("›").color(pal.text_muted));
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

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let can_act = self.hub.is_some() && !self.busy;
                        if ui
                            .add_enabled(can_act, egui::Button::new(self.sort_mode.label()).small())
                            .clicked()
                        {
                            self.sort_mode = self.sort_mode.next();
                            self.refresh_current(ctx.clone(), None);
                        }
                        ui.label(
                            egui::RichText::new(format!("{} item", self.items.len()))
                                .size(12.0)
                                .color(pal.text_muted),
                        );
                    });
                });
            });

        // Bottom Status Bar + Progress Bar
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
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .text(prog.summary())
                                .desired_height(14.0),
                        );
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

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new("Drag & drop multi-file didukung")
                                .size(12.0)
                                .color(pal.text_muted),
                        );
                    });
                });
            });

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
                                        "Lepaskan file di sini untuk mengupload ke folder ini",
                                    )
                                    .size(15.0)
                                    .strong()
                                    .color(pal.link),
                                );
                            });
                        });
                    return;
                }

                if self.items.is_empty() && !self.busy {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(60.0);
                            ui.label(
                                egui::RichText::new("Tidak ada file di sini")
                                    .size(16.0)
                                    .strong()
                                    .color(pal.text_secondary),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(
                                    "Klik \"+ Upload\" atau seret file ke jendela ini.",
                                )
                                .size(13.0)
                                .color(pal.text_muted),
                            );
                        });
                    });
                    return;
                }

                let mut open_folder: Option<(String, String)> = None;
                let mut download_req: Option<DriveItem> = None;
                let mut rename_req: Option<DriveItem> = None;
                let mut delete_req: Option<DriveItem> = None;
                let mut copied_link: Option<String> = None;
                let mut load_more = false;

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for item in &self.items {
                            let row_resp = egui::Frame::new()
                                .fill(pal.card)
                                .corner_radius(8.0)
                                .inner_margin(egui::Margin::symmetric(14, 10))
                                .stroke(egui::Stroke::new(1.0, pal.card_border))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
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

                                        ui.vertical(|ui| {
                                            ui.label(
                                                egui::RichText::new(&item.name)
                                                    .size(14.0)
                                                    .strong()
                                                    .color(pal.text_primary),
                                            );
                                            let sub = if item.is_folder {
                                                format!(
                                                    "Folder • Diubah: {}",
                                                    item.modified_str
                                                )
                                            } else if is_google_workspace_doc(&item.mime_type) {
                                                format!(
                                                    "Google Workspace • Diubah: {}",
                                                    item.modified_str
                                                )
                                            } else {
                                                format!(
                                                    "{} • Diubah: {}",
                                                    format_size(item.size_bytes),
                                                    item.modified_str
                                                )
                                            };
                                            ui.label(
                                                egui::RichText::new(sub)
                                                    .size(11.5)
                                                    .color(pal.text_secondary),
                                            );
                                        });

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let can_act = self.hub.is_some() && !self.busy;

                                                let del_btn = egui::Button::new(
                                                    egui::RichText::new("Hapus")
                                                        .color(pal.danger_fg),
                                                )
                                                .fill(pal.danger_bg);
                                                if ui.add_enabled(can_act, del_btn).clicked() {
                                                    delete_req = Some(item.clone());
                                                }

                                                if ui
                                                    .add_enabled(can_act, egui::Button::new("Rename"))
                                                    .clicked()
                                                {
                                                    rename_req = Some(item.clone());
                                                }

                                                if let Some(link) = &item.web_view_link {
                                                    if ui.button("Link").clicked() {
                                                        copied_link = Some(link.clone());
                                                    }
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
                                                        egui::Button::new("Download"),
                                                    )
                                                    .clicked()
                                                {
                                                    download_req = Some(item.clone());
                                                }
                                            },
                                        );
                                    });
                                })
                                .response;

                            if item.is_folder
                                && row_resp.interact(egui::Sense::click()).double_clicked()
                                && !self.busy
                            {
                                open_folder = Some((item.id.clone(), item.name.clone()));
                            }

                            ui.add_space(6.0);
                        }

                        if self.next_page_token.is_some() {
                            ui.add_space(6.0);
                            ui.vertical_centered(|ui| {
                                if ui
                                    .add_enabled(!self.busy, egui::Button::new("Muat lebih banyak..."))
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
                    self.download_item(item, ctx.clone());
                }
                if let Some(item) = rename_req {
                    let current = item.name.clone();
                    self.rename_target = Some((item, current));
                }
                if let Some(item) = delete_req {
                    self.confirm_delete = Some(item);
                }
                if load_more {
                    let token = self.next_page_token.clone();
                    self.refresh_current(ctx.clone(), token);
                }
            });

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
                            self.remove_item(item.clone(), false, ctx.clone());
                        }
                        let perm_btn = egui::Button::new(
                            egui::RichText::new("Hapus Permanen").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(220, 38, 38));
                        if ui.add(perm_btn).clicked() {
                            self.confirm_delete = None;
                            self.remove_item(item, true, ctx.clone());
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

fn is_google_workspace_doc(mime: &str) -> bool {
    mime.starts_with("application/vnd.google-apps.")
        && mime != "application/vnd.google-apps.folder"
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

async fn init_hub() -> Result<Hub, Box<dyn std::error::Error + Send + Sync>> {
    if !Path::new("client_secret.json").exists() {
        return Err(
            "File client_secret.json tidak ditemukan. Salin client_secret.example.json menjadi client_secret.json dan isi kredensial OAuth Anda."
                .into(),
        );
    }

    let secret = yup_oauth2::read_application_secret("client_secret.json").await?;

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
    .persist_tokens_to_disk("tokencache.json")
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

async fn fetch_files(
    hub: &Hub,
    folder_id: Option<&str>,
    search: Option<&str>,
    order_by: &str,
    page_token: Option<&str>,
) -> Result<(Vec<DriveItem>, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    let q = if let Some(s) = search {
        format!("name contains '{}' and trashed = false", s.replace('\'', "\\'"))
    } else if let Some(fid) = folder_id {
        format!("'{fid}' in parents and trashed = false")
    } else {
        "trashed = false".to_string()
    };

    let mut req = hub
        .files()
        .list()
        .add_scope(Scope::Full)
        .q(&q)
        .order_by(order_by)
        .page_size(50)
        .param(
            "fields",
            "nextPageToken, files(id, name, mimeType, size, modifiedTime, webViewLink)",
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
            size_bytes: f.size,
            modified_str,
            web_view_link: f.web_view_link,
        });
    }
    Ok((items, file_list.next_page_token))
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

    let user_profile = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
    let downloads_dir = Path::new(&user_profile).join("Downloads");
    let filename = match export_ext {
        Some(ext) if !item.name.ends_with(&format!(".{ext}")) => format!("{}.{ext}", item.name),
        _ => item.name.clone(),
    };
    let out_path = unique_download_path(&downloads_dir, &filename);

    let mut out_file = io::BufWriter::new(std::fs::File::create(&out_path)?);
    let mut body = response.into_body();
    while let Some(frame_res) = body.frame().await {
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

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([940.0, 620.0])
            .with_min_inner_size([720.0, 460.0])
            .with_title("Google Drive Desktop"),
        ..Default::default()
    };

    eframe::run_native(
        "Google Drive Desktop",
        options,
        Box::new(|cc| Ok(Box::new(GDriveApp::new(cc)))),
    )
}
