#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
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
}

enum BgMessage {
    Connected(Arc<Hub>),
    FilesLoaded(Vec<DriveItem>),
    ActionDone(String, bool),
    Error(String),
}

struct GDriveApp {
    rt: tokio::runtime::Runtime,
    hub: Option<Arc<Hub>>,
    tx: mpsc::Sender<BgMessage>,
    rx: mpsc::Receiver<BgMessage>,

    items: Vec<DriveItem>,
    breadcrumbs: Vec<(String, String)>,
    search_query: String,
    busy: bool,
    status_text: String,
    status_is_error: bool,

    show_new_folder: bool,
    new_folder_name: String,
    confirm_delete: Option<DriveItem>,
}

impl GDriveApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_comfortable_theme(&cc.egui_ctx);

        let rt = tokio::runtime::Runtime::new().expect("Failed to create Tokio runtime");
        let (tx, rx) = mpsc::channel();

        let mut app = Self {
            rt,
            hub: None,
            tx,
            rx,
            items: Vec::new(),
            breadcrumbs: vec![("root".to_string(), "My Drive".to_string())],
            search_query: String::new(),
            busy: true,
            status_text: "Menghubungkan ke Google Drive...".to_string(),
            status_is_error: false,
            show_new_folder: false,
            new_folder_name: String::new(),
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
        self.rt.spawn(async move {
            match init_hub().await {
                Ok(hub) => {
                    let hub = Arc::new(hub);
                    let _ = tx.send(BgMessage::Connected(hub.clone()));
                    match fetch_files(&hub, Some("root"), None).await {
                        Ok(items) => {
                            let _ = tx.send(BgMessage::FilesLoaded(items));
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

    fn refresh_current(&mut self, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        self.busy = true;
        self.status_is_error = false;
        self.status_text = "Memuat daftar file...".to_string();

        let folder_id = self.current_folder_id();
        let search = self.search_query.trim().to_string();
        let tx = self.tx.clone();

        self.rt.spawn(async move {
            let res = if search.is_empty() {
                fetch_files(&hub, Some(&folder_id), None).await
            } else {
                fetch_files(&hub, None, Some(&search)).await
            };
            match res {
                Ok(items) => {
                    let _ = tx.send(BgMessage::FilesLoaded(items));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal memuat file: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn upload_path(&mut self, path: PathBuf, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let parent_id = self.current_folder_id();
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        self.status_text = format!("Mengupload {fname}...");

        self.rt.spawn(async move {
            match do_upload(&hub, &path, &parent_id).await {
                Ok(name) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        format!("Berhasil upload: {name}"),
                        true,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BgMessage::Error(format!("Gagal upload: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn download_item(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Mendownload {}...", item.name);

        self.rt.spawn(async move {
            match do_download(&hub, &item).await {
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

    fn delete_item(&mut self, item: DriveItem, ctx: egui::Context) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.busy = true;
        self.status_is_error = false;
        self.status_text = format!("Menghapus {}...", item.name);

        self.rt.spawn(async move {
            match hub
                .files()
                .delete(&item.id)
                .add_scope(Scope::Full)
                .doit()
                .await
            {
                Ok(_) => {
                    let _ = tx.send(BgMessage::ActionDone(
                        format!("Berhasil dihapus: {}", item.name),
                        true,
                    ));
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

        let mut need_refresh = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BgMessage::Connected(hub) => {
                    self.hub = Some(hub);
                }
                BgMessage::FilesLoaded(items) => {
                    self.items = items;
                    self.busy = false;
                    self.status_is_error = false;
                    self.status_text = format!("Terhubung • {} item", self.items.len());
                }
                BgMessage::ActionDone(s, refresh) => {
                    self.busy = false;
                    self.status_is_error = false;
                    self.status_text = s;
                    if refresh {
                        need_refresh = true;
                    }
                }
                BgMessage::Error(e) => {
                    self.busy = false;
                    self.status_is_error = true;
                    self.status_text = e;
                }
            }
        }
        if need_refresh {
            self.refresh_current(ctx.clone());
        }

        // Drag & drop upload
        let is_hovering_file = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if let Some(path) = dropped.into_iter().next() {
            if path.is_file() && !self.busy {
                self.upload_path(path, ctx.clone());
            }
        }

        // Top Header + Navigation
        egui::Panel::top("top_bar")
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(17, 24, 39))
                    .inner_margin(egui::Margin::symmetric(16, 12))
                    .stroke(egui::Stroke::new(
                        1.0,
                        egui::Color32::from_rgb(30, 41, 59),
                    )),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // Brand badge
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgb(37, 99, 235))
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
                            .color(egui::Color32::from_rgb(248, 250, 252)),
                    );

                    ui.add_space(16.0);

                    let search_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .hint_text("Cari nama file...")
                            .desired_width(230.0),
                    );
                    let enter_pressed = search_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    if (ui.button("Cari").clicked() || enter_pressed) && !self.busy {
                        self.refresh_current(ctx.clone());
                    }
                    if !self.search_query.is_empty() && ui.button("Reset").clicked() && !self.busy
                    {
                        self.search_query.clear();
                        self.refresh_current(ctx.clone());
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let can_act = self.hub.is_some() && !self.busy;

                        if ui
                            .add_enabled(can_act, egui::Button::new("Refresh"))
                            .clicked()
                        {
                            self.refresh_current(ctx.clone());
                        }

                        if ui
                            .add_enabled(can_act, egui::Button::new("+ Folder Baru"))
                            .clicked()
                        {
                            self.new_folder_name.clear();
                            self.show_new_folder = true;
                        }

                        let upload_btn = egui::Button::new(
                            egui::RichText::new("+ Upload File")
                                .color(egui::Color32::WHITE)
                                .strong(),
                        )
                        .fill(egui::Color32::from_rgb(37, 99, 235));
                        if ui.add_enabled(can_act, upload_btn).clicked() {
                            if let Some(path) = rfd::FileDialog::new().pick_file() {
                                self.upload_path(path, ctx.clone());
                            }
                        }
                    });
                });

                ui.add_space(8.0);

                // Breadcrumb bar
                ui.horizontal(|ui| {
                    if self.breadcrumbs.len() > 1 {
                        if ui.small_button("← Kembali").clicked() && !self.busy {
                            self.breadcrumbs.pop();
                            self.search_query.clear();
                            self.refresh_current(ctx.clone());
                        }
                        ui.add_space(6.0);
                    }

                    let mut jump_to: Option<usize> = None;
                    for (idx, (_, name)) in self.breadcrumbs.iter().enumerate() {
                        if idx > 0 {
                            ui.label(
                                egui::RichText::new("›")
                                    .color(egui::Color32::from_rgb(100, 116, 139)),
                            );
                        }
                        let is_last = idx + 1 == self.breadcrumbs.len();
                        let label = if is_last {
                            egui::RichText::new(name)
                                .strong()
                                .color(egui::Color32::from_rgb(241, 245, 249))
                        } else {
                            egui::RichText::new(name)
                                .color(egui::Color32::from_rgb(96, 165, 250))
                        };
                        if ui.link(label).clicked() && !is_last && !self.busy {
                            jump_to = Some(idx);
                        }
                    }
                    if let Some(idx) = jump_to {
                        self.breadcrumbs.truncate(idx + 1);
                        self.search_query.clear();
                        self.refresh_current(ctx.clone());
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("{} item", self.items.len()))
                                .size(12.0)
                                .color(egui::Color32::from_rgb(100, 116, 139)),
                        );
                    });
                });
            });

        // Bottom Status Bar
        egui::Panel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(17, 24, 39))
                    .inner_margin(egui::Margin::symmetric(16, 8))
                    .stroke(egui::Stroke::new(
                        1.0,
                        egui::Color32::from_rgb(30, 41, 59),
                    )),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if self.busy {
                        ui.spinner();
                    }
                    let color = if self.status_is_error {
                        egui::Color32::from_rgb(248, 113, 113)
                    } else {
                        egui::Color32::from_rgb(148, 163, 184)
                    };
                    ui.label(egui::RichText::new(&self.status_text).size(12.5).color(color));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new("Drag & drop file ke jendela ini untuk upload")
                                .size(12.0)
                                .color(egui::Color32::from_rgb(100, 116, 139)),
                        );
                    });
                });
            });

        // Main File List Area
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(11, 17, 32))
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| {
                if is_hovering_file {
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgba_unmultiplied(37, 99, 235, 30))
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::symmetric(16, 12))
                        .stroke(egui::Stroke::new(
                            1.5,
                            egui::Color32::from_rgb(59, 130, 246),
                        ))
                        .show(ui, |ui| {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    egui::RichText::new("Lepaskan file di sini untuk mengupload ke folder ini")
                                        .size(15.0)
                                        .strong()
                                        .color(egui::Color32::from_rgb(147, 197, 253)),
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
                                    .color(egui::Color32::from_rgb(148, 163, 184)),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(
                                    "Klik \"+ Upload File\" atau seret file ke jendela ini.",
                                )
                                .size(13.0)
                                .color(egui::Color32::from_rgb(100, 116, 139)),
                            );
                        });
                    });
                    return;
                }

                let mut open_folder: Option<(String, String)> = None;
                let mut download_req: Option<DriveItem> = None;
                let mut delete_req: Option<DriveItem> = None;

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for item in &self.items {
                            let row_resp = egui::Frame::new()
                                .fill(egui::Color32::from_rgb(23, 33, 52))
                                .corner_radius(8.0)
                                .inner_margin(egui::Margin::symmetric(14, 10))
                                .stroke(egui::Stroke::new(
                                    1.0,
                                    egui::Color32::from_rgb(38, 52, 77),
                                ))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let (badge_text, badge_bg, badge_fg) =
                                            item_badge(item);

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
                                                    .color(egui::Color32::from_rgb(241, 245, 249)),
                                            );
                                            let sub = if item.is_folder {
                                                "Folder • klik dua kali untuk membuka".to_string()
                                            } else if is_google_workspace_doc(&item.mime_type) {
                                                "Google Workspace • export otomatis saat download"
                                                    .to_string()
                                            } else {
                                                format!("Ukuran: {}", format_size(item.size_bytes))
                                            };
                                            ui.label(
                                                egui::RichText::new(sub)
                                                    .size(11.5)
                                                    .color(egui::Color32::from_rgb(148, 163, 184)),
                                            );
                                        });

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let can_act = self.hub.is_some() && !self.busy;
                                                let del_btn = egui::Button::new(
                                                    egui::RichText::new("Hapus").color(
                                                        egui::Color32::from_rgb(252, 165, 165),
                                                    ),
                                                )
                                                .fill(egui::Color32::from_rgb(69, 26, 26));
                                                if ui.add_enabled(can_act, del_btn).clicked() {
                                                    delete_req = Some(item.clone());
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

                            if item.is_folder && row_resp.interact(egui::Sense::click()).double_clicked() && !self.busy {
                                open_folder = Some((item.id.clone(), item.name.clone()));
                            }

                            ui.add_space(6.0);
                        }
                    });

                if let Some((id, name)) = open_folder {
                    self.breadcrumbs.push((id, name));
                    self.search_query.clear();
                    self.refresh_current(ctx.clone());
                }
                if let Some(item) = download_req {
                    self.download_item(item, ctx.clone());
                }
                if let Some(item) = delete_req {
                    self.confirm_delete = Some(item);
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

        // Modal: Konfirmasi Hapus
        if let Some(item) = self.confirm_delete.clone() {
            egui::Window::new("Konfirmasi Hapus")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label(format!(
                        "Yakin ingin menghapus permanen \"{}\"?",
                        item.name
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Batal").clicked() {
                            self.confirm_delete = None;
                        }
                        let yes_btn = egui::Button::new(
                            egui::RichText::new("Ya, Hapus").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(220, 38, 38));
                        if ui.add(yes_btn).clicked() {
                            self.confirm_delete = None;
                            self.delete_item(item, ctx.clone());
                        }
                    });
                });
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
            egui::Color32::from_rgb(148, 163, 184),
        ),
    }
}

fn is_google_workspace_doc(mime: &str) -> bool {
    mime.starts_with("application/vnd.google-apps.")
        && mime != "application/vnd.google-apps.folder"
}

fn apply_comfortable_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = egui::Color32::from_rgb(17, 24, 39);
    visuals.panel_fill = egui::Color32::from_rgb(11, 17, 32);
    visuals.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(23, 33, 52);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(38, 52, 77);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(51, 65, 85);
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(37, 99, 235);
    ctx.set_visuals_of(egui::Theme::Dark, visuals);

    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    ctx.set_style_of(egui::Theme::Dark, style);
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
) -> Result<Vec<DriveItem>, Box<dyn std::error::Error + Send + Sync>> {
    let q = if let Some(s) = search {
        format!("name contains '{}' and trashed = false", s.replace('\'', "\\'"))
    } else if let Some(fid) = folder_id {
        format!("'{fid}' in parents and trashed = false")
    } else {
        "trashed = false".to_string()
    };

    let (_, file_list) = hub
        .files()
        .list()
        .add_scope(Scope::Full)
        .q(&q)
        .order_by("folder,name")
        .page_size(50)
        .param("fields", "files(id, name, mimeType, size)")
        .doit()
        .await?;

    let mut items = Vec::new();
    for f in file_list.files.unwrap_or_default() {
        let mime_type = f.mime_type.unwrap_or_default();
        let is_folder = mime_type == "application/vnd.google-apps.folder";
        items.push(DriveItem {
            id: f.id.unwrap_or_default(),
            name: f.name.unwrap_or_else(|| "(tanpa nama)".to_string()),
            mime_type,
            is_folder,
            size_bytes: f.size,
        });
    }
    Ok(items)
}

async fn do_upload(
    hub: &Hub,
    path: &Path,
    parent_id: &str,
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
    let (_, uploaded) = hub
        .files()
        .create(meta)
        .add_scope(Scope::Full)
        .upload(file, "application/octet-stream".parse()?)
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

async fn do_download(
    hub: &Hub,
    item: &DriveItem,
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

    let bytes = response.into_body().collect().await?.to_bytes();
    let user_profile = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
    let downloads_dir = Path::new(&user_profile).join("Downloads");
    let filename = match export_ext {
        Some(ext) if !item.name.ends_with(&format!(".{ext}")) => format!("{}.{ext}", item.name),
        _ => item.name.clone(),
    };
    let out_path = unique_download_path(&downloads_dir, &filename);
    std::fs::write(&out_path, &bytes)?;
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
            .with_inner_size([900.0, 600.0])
            .with_min_inner_size([680.0, 440.0])
            .with_title("Google Drive Desktop"),
        ..Default::default()
    };

    eframe::run_native(
        "Google Drive Desktop",
        options,
        Box::new(|cc| Ok(Box::new(GDriveApp::new(cc)))),
    )
}
