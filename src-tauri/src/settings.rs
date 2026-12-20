use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const SETUP_VERSION: u32 = 1;
const KEYRING_SERVICE: &str = "com.xunseen.zaizai.desktop";
const KEYRING_USER: &str = "desktop-token";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub server_url: String,
    pub workspaces: Vec<String>,
    pub allow_shell: bool,
    pub allow_clipboard_read: bool,
    pub auto_start: bool,
    pub paused: bool,
    pub setup_version: u32,
    pub computer_access_granted: bool,
    pub device_code: String,
    pub device_user_code: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server_url: "https://zaizai.xunseen.com".to_string(),
            workspaces: Vec::new(),
            allow_shell: false,
            allow_clipboard_read: false,
            auto_start: true,
            paused: false,
            setup_version: 0,
            computer_access_granted: false,
            device_code: String::new(),
            device_user_code: String::new(),
        }
    }
}

impl Settings {
    pub fn setup_reviewed(&self) -> bool {
        self.setup_version == SETUP_VERSION
    }
    pub fn authorized(&self, has_token: bool) -> bool {
        self.setup_reviewed() && self.computer_access_granted && has_token
    }
}

fn settings_path(dir: &Path) -> PathBuf {
    dir.join("settings.json")
}

pub fn load(dir: &Path) -> Settings {
    let path = settings_path(dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Settings::default(),
    }
}

pub fn save(dir: &Path, settings: &Settings) {
    if std::fs::create_dir_all(dir).is_ok() {
        let path = settings_path(dir);
        if let Ok(text) = serde_json::to_string_pretty(settings) {
            let _ = std::fs::write(&path, text);
        }
    }
}

fn entry() -> Option<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).ok()
}

pub fn token_get() -> Option<String> {
    let e = entry()?;
    match e.get_password() {
        Ok(t) if !t.trim().is_empty() => Some(t),
        _ => None,
    }
}

pub fn token_set(token: &str) {
    if let Some(e) = entry() {
        if token.is_empty() {
            let _ = e.delete_credential();
        } else {
            let _ = e.set_password(token);
        }
    }
}
