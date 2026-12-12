use std::path::PathBuf;
use std::sync::mpsc;

use eframe::egui;
use google_drive3::yup_oauth2;

use crate::models::{AccountEntry, AccountRegistry, AppSettings, BgMessage, DriveItem};

pub struct GuiFlowDelegate {
    pub tx: mpsc::Sender<BgMessage>,
    pub ctx: egui::Context,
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

pub fn load_settings() -> AppSettings {
    let p = resolve_app_file("accounts/settings.json");
    if let Ok(raw) = std::fs::read_to_string(&p) {
        if let Ok(s) = serde_json::from_str::<AppSettings>(&raw) {
            return s;
        }
    }
    AppSettings::default()
}

pub fn save_settings(settings: &AppSettings) {
    let p = resolve_app_file("accounts/settings.json");
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(p, json);
    }
}

pub fn load_or_migrate_registry() -> AccountRegistry {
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

pub fn save_registry(reg: &AccountRegistry) {
    let reg_path = resolve_app_file("accounts/registry.json");
    if let Some(parent) = reg_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(reg) {
        let _ = std::fs::write(reg_path, json);
    }
}

pub fn load_instant_cache(account_id: &str) -> Vec<DriveItem> {
    let p = resolve_app_file(&format!("accounts/cache_{account_id}.json"));
    if let Ok(raw) = std::fs::read_to_string(p) {
        if let Ok(items) = serde_json::from_str::<Vec<DriveItem>>(&raw) {
            return items;
        }
    }
    Vec::new()
}

pub fn save_instant_cache(account_id: &str, items: &[DriveItem]) {
    let p = resolve_app_file(&format!("accounts/cache_{account_id}.json"));
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let slice = &items[..items.len().min(60)];
    if let Ok(json) = serde_json::to_string(slice) {
        let _ = std::fs::write(p, json);
    }
}

pub fn resolve_app_file(name: &str) -> PathBuf {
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
