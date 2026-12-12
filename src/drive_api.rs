use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, mpsc};

use eframe::egui;
use google_drive3::api::{File, Scope};
use google_drive3::{DriveHub, hyper_rustls, hyper_util, yup_oauth2};
use http_body_util::{BodyExt, Empty};

use crate::config::{GuiFlowDelegate, resolve_app_file};
use crate::models::{
    AppSettings, BgMessage, DriveItem, DuplicateGroup, Hub, ProgressReader, QuotaInfo,
    StorageScanResult, TransferProgress, ViewTab, export_mime_and_ext, unique_download_path,
};

type ThumbHttpClient = hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    Empty<google_drive3::hyper::body::Bytes>,
>;

static THUMB_CLIENT: OnceLock<Option<ThumbHttpClient>> = OnceLock::new();

fn get_thumb_client() -> Option<&'static ThumbHttpClient> {
    THUMB_CLIENT
        .get_or_init(|| {
            let connector = hyper_rustls::HttpsConnectorBuilder::new()
                .with_native_roots()
                .ok()?
                .https_only()
                .enable_http2()
                .build();
            Some(
                hyper_util::client::legacy::Client::builder(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .build(connector),
            )
        })
        .as_ref()
}

pub async fn fetch_thumbnail_bytes(
    url: &str,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let client = get_thumb_client().ok_or("TLS client tidak tersedia")?;
    let req = google_drive3::hyper::Request::builder()
        .method("GET")
        .uri(url)
        .body(Empty::new())?;
    let resp = client.request(req).await?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()).into());
    }
    let mut body = resp.into_body();
    let mut out = Vec::new();
    const MAX_THUMB_BYTES: usize = 512 * 1024;
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res?;
        if let Some(chunk) = frame.data_ref() {
            if out.len() + chunk.len() > MAX_THUMB_BYTES {
                return Err("Thumbnail terlalu besar".into());
            }
            out.extend_from_slice(chunk);
        }
    }
    Ok(out)
}

pub async fn init_hub(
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

pub async fn fetch_quota(hub: &Hub) -> Result<QuotaInfo, Box<dyn std::error::Error + Send + Sync>> {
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

pub async fn fetch_shared_drives(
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
            md5_checksum: None,
            thumbnail_link: None,
            modified_str: "Drive Bersama".to_string(),
            web_view_link: None,
            parents: Vec::new(),
        });
    }
    Ok((items, dlist.next_page_token))
}

pub async fn fetch_files(
    hub: &Hub,
    tab: ViewTab,
    folder_id: Option<&str>,
    search: Option<&str>,
    order_by: &str,
    page_token: Option<&str>,
) -> Result<(Vec<DriveItem>, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    fetch_files_filtered(hub, tab, folder_id, search, None, order_by, page_token).await
}

pub async fn fetch_files_filtered(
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
            "nextPageToken, files(id, name, mimeType, size, md5Checksum, thumbnailLink, modifiedTime, webViewLink, parents, starred)",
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
            md5_checksum: f.md5_checksum,
            thumbnail_link: f.thumbnail_link,
            modified_str,
            web_view_link: f.web_view_link,
            parents: f.parents.unwrap_or_default(),
        });
    }
    Ok((items, file_list.next_page_token))
}

pub async fn scan_storage_and_duplicates(
    hub: &Hub,
) -> Result<StorageScanResult, Box<dyn std::error::Error + Send + Sync>> {
    let mut by_hash: HashMap<(String, i64), Vec<DriveItem>> = HashMap::new();
    let mut largest: Vec<DriveItem> = Vec::new();
    let mut total_scanned = 0usize;
    let mut page_tok: Option<String> = None;

    for _page in 0..20 {
        let mut req = hub
            .files()
            .list()
            .add_scope(Scope::Full)
            .q("trashed = false and mimeType != 'application/vnd.google-apps.folder'")
            .page_size(200)
            .param(
                "fields",
                "nextPageToken, files(id, name, mimeType, size, md5Checksum, modifiedTime, webViewLink, parents, starred)",
            );
        if let Some(tok) = page_tok.as_deref() {
            req = req.page_token(tok);
        }
        let (_, file_list) = req.doit().await?;
        for f in file_list.files.unwrap_or_default() {
            total_scanned += 1;
            let mime_type = f.mime_type.unwrap_or_default();
            let modified_str = f
                .modified_time
                .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "-".to_string());
            let item = DriveItem {
                id: f.id.unwrap_or_default(),
                name: f.name.unwrap_or_else(|| "(tanpa nama)".to_string()),
                mime_type,
                is_folder: false,
                starred: f.starred.unwrap_or(false),
                size_bytes: f.size,
                md5_checksum: f.md5_checksum,
                thumbnail_link: None,
                modified_str,
                web_view_link: f.web_view_link,
                parents: f.parents.unwrap_or_default(),
            };
            if let Some(sz) = item.size_bytes {
                if sz > 0 {
                    if let Some(md5) = item.md5_checksum.clone() {
                        by_hash.entry((md5, sz)).or_default().push(item.clone());
                    }
                    largest.push(item);
                }
            }
        }
        if file_list.next_page_token.is_none() {
            break;
        }
        page_tok = file_list.next_page_token;
    }

    let mut duplicates = Vec::new();
    let mut waste = 0i64;
    for ((_, sz), items) in by_hash {
        if items.len() > 1 {
            waste += (items.len() as i64 - 1) * sz;
            duplicates.push(DuplicateGroup {
                size_bytes: sz,
                items,
            });
        }
    }
    duplicates.sort_by(|a, b| {
        let wa = (a.items.len() as i64 - 1) * a.size_bytes;
        let wb = (b.items.len() as i64 - 1) * b.size_bytes;
        wb.cmp(&wa)
    });
    duplicates.truncate(50);

    largest.sort_by(|a, b| b.size_bytes.unwrap_or(0).cmp(&a.size_bytes.unwrap_or(0)));
    largest.truncate(20);

    Ok(StorageScanResult {
        duplicates,
        largest_files: largest,
        total_scanned,
        duplicate_waste_bytes: waste,
    })
}

pub async fn upload_folder_recursive(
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

pub async fn do_upload_resumable(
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

    progress.set_current_file(&file_name);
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

pub async fn do_update_resumable(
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
    progress.set_current_file(&file_name);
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

pub async fn download_folder_recursive(
    hub: &Hub,
    root_folder: &DriveItem,
    dest_root: &Path,
    settings: &AppSettings,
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
                    do_download_streaming(
                        hub,
                        &child,
                        &local_dir,
                        settings,
                        None,
                        progress.clone(),
                        ctx.clone(),
                    )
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

pub async fn download_bytes_for_preview(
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

pub async fn do_download_streaming(
    hub: &Hub,
    item: &DriveItem,
    dest_dir: &Path,
    settings: &AppSettings,
    export_override: Option<(&str, &str)>,
    progress: Arc<TransferProgress>,
    ctx: egui::Context,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    let (response, export_ext) = if let Some((mime, ext)) = export_override {
        (
            hub.files()
                .export(&item.id, mime)
                .add_scope(Scope::Full)
                .doit()
                .await?,
            Some(ext),
        )
    } else if let Some((mime, ext)) = export_mime_and_ext(&item.mime_type, settings) {
        (
            hub.files()
                .export(&item.id, mime)
                .add_scope(Scope::Full)
                .doit()
                .await?,
            Some(ext),
        )
    } else {
        (
            hub.files()
                .get(&item.id)
                .add_scope(Scope::Full)
                .param("alt", "media")
                .doit()
                .await?
                .0,
            None,
        )
    };

    std::fs::create_dir_all(dest_dir)?;
    let filename = match export_ext {
        Some(ext) if !item.name.ends_with(&format!(".{ext}")) => format!("{}.{ext}", item.name),
        _ => item.name.clone(),
    };
    progress.set_current_file(&filename);
    let out_path = unique_download_path(dest_dir, &filename);

    let mut out_file = io::BufWriter::new(std::fs::File::create(&out_path)?);
    let mut body = response.into_body();
    while let Some(frame_res) = body.frame().await {
        while progress.is_paused() {
            if progress.is_cancelled() {
                drop(out_file);
                let _ = std::fs::remove_file(&out_path);
                return Err("Transfer dibatalkan".into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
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
            if progress.should_repaint() {
                ctx.request_repaint();
            }
            let delay = progress.excess_delay_ms();
            if delay > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
        }
    }
    out_file.flush()?;
    Ok(out_path)
}

pub async fn do_create_folder(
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

pub async fn do_create_folder_returning_id(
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
