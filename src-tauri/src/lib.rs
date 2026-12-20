mod browser;
mod client;
mod settings;
mod tools;

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{
    command, menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Manager, State,
};
use tokio::sync::Mutex as AsyncMutex;

pub struct Shared {
    pub dir: PathBuf,
    pub settings: Arc<AsyncMutex<settings::Settings>>,
    pub token: Arc<AsyncMutex<Option<String>>>,
    pub status: Arc<AsyncMutex<String>>,
    pub server_message: Arc<AsyncMutex<String>>,
    pub device_login: Arc<AsyncMutex<Value>>,
    pub pause_gen: Arc<AtomicU64>,
    pub login_cancel: Arc<AtomicBool>,
    pub outbound: Arc<AsyncMutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>>,
    pub publish: Arc<AsyncMutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>>,
    pub browsers: Arc<browser::BrowserManager>,
    pub ws_handle: Arc<AsyncMutex<Option<tokio::task::AbortHandle>>>,
}

impl Shared {
    fn persist(&self, s: &settings::Settings) {
        settings::save(&self.dir, s);
    }

    async fn authorized(&self) -> bool {
        let s = self.settings.lock().await;
        s.authorized(self.token.lock().await.is_some())
    }

    async fn sync_connection(self: &Arc<Self>) {
        if self.settings.lock().await.paused {
            self.pause_gen.fetch_add(1, Ordering::SeqCst);
            self.browsers.set_all_agents_paused().await;
        }
        let should_run = self.authorized().await;
        let mut handle = self.ws_handle.lock().await;
        if should_run && handle.is_none() {
            let shared = self.clone_shared();
            let h = tokio::spawn(async move {
                client::run(shared).await;
            });
            *handle = Some(h.abort_handle());
        } else if !should_run {
            if let Some(h) = handle.take() {
                h.abort();
            }
            *self.status.lock().await = "disconnected".to_string();
        }
    }

    fn clone_shared(self: &Arc<Self>) -> Arc<Self> {
        self.clone()
    }
}

fn machine_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Este PC".to_string())
}

async fn app_state(shared: &Shared) -> Value {
    let s = shared.settings.lock().await;
    let has_token = shared.token.lock().await.is_some();
    json!({
        "serverUrl": s.server_url,
        "paired": has_token,
        "status": shared.status.lock().await.clone(),
        "browser": browser::browser_name(),
        "version": env!("CARGO_PKG_VERSION"),
        "workspaces": s.workspaces,
        "allowShell": s.allow_shell,
        "allowScreen": false,
        "allowClipboardRead": s.allow_clipboard_read,
        "deviceLogin": shared.device_login.lock().await.clone(),
        "serverMessage": shared.server_message.lock().await.clone(),
        "updateReady": false,
        "paused": s.paused,
        "setupReviewed": s.setup_reviewed(),
        "computerAccessGranted": s.authorized(has_token),
        "platform": platform_label(),
        "machineName": machine_name(),
        "autoStart": s.auto_start,
    })
}

fn platform_label() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    }
}

fn apply_autostart(s: &settings::Settings) -> Result<(), String> {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key = hkcu.open_subkey_with_flags("Software\\Microsoft\\Windows\\CurrentVersion\\Run", winreg::enums::KEY_WRITE)
            .map_err(|e| e.to_string())?;
        if s.auto_start {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            key.set_value("ZaiZai", &exe.to_string_lossy().to_string()).map_err(|e| e.to_string())?;
        } else {
            let _ = key.delete_value("ZaiZai");
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let home = dirs::home_dir().ok_or("sem pasta pessoal")?;
        let dir = home.join(".config/autostart");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let file = dir.join("zaizai.desktop");
        if s.auto_start {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let content = format!("[Desktop Entry]\nType=Application\nName=ZaiZai\nExec={}\nX-GNOME-Autostart-enabled=true\nNoDisplay=false\n", exe.display());
            std::fs::write(&file, content).map_err(|e| e.to_string())?;
        } else {
            let _ = std::fs::remove_file(&file);
        }
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = s;
        Ok(())
    }
}

#[command]
async fn get_state(shared: State<'_, Arc<Shared>>) -> Result<Value, String> {
    Ok(app_state(&shared).await)
}

#[command]
async fn save_pairing(shared: State<'_, Arc<Shared>>, server_url: String, token: String) -> Result<Value, String> {
    let url = server_url.trim().trim_end_matches('/').to_string();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("Informe um endereço válido do servidor (https://…).".into());
    }
    let code = token.trim().to_string();
    if code.is_empty() {
        return Err("Cole o código de pareamento gerado no ZaiZai.".into());
    }
    settings::token_set(&code);
    *shared.token.lock().await = Some(code);
    {
        let mut s = shared.settings.lock().await;
        s.server_url = url;
        s.setup_version = 0;
        s.computer_access_granted = false;
        shared.persist(&s);
    }
    shared.sync_connection().await;
    Ok(app_state(&shared).await)
}

fn poll_device_login(shared: Arc<Shared>, device_code: String, user_code: String, resume_only: bool) {
    let cancel = shared.login_cancel.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().ok();
        let Some(rt) = rt else { return };
        rt.block_on(async move {
            *shared.device_login.lock().await = json!({ "waiting": true, "userCode": user_code, "error": null });
            let server = shared.settings.lock().await.server_url.trim_end_matches('/').to_string();
            let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build();
            let client = match client {
                Ok(c) => c,
                Err(_) => return,
            };
            let mut code = device_code;
            let mut user = user_code;
            if !resume_only {
                let name = format!("{} ({})", machine_name(), platform_label());
                let res = client.post(format!("{server}/api/desktop/device/start"))
                    .json(&json!({ "name": name, "platform": platform_label().to_lowercase(), "app_version": env!("CARGO_PKG_VERSION") }))
                    .send().await;
                match res {
                    Ok(r) if r.status().is_success() => {
                        if let Ok(v) = r.json::<Value>().await {
                            code = v.get("device_code").and_then(|x| x.as_str()).unwrap_or("").to_string();
                            user = v.get("user_code").and_then(|x| x.as_str()).unwrap_or("").to_string();
                            let verification = v.get("verification_url").and_then(|x| x.as_str()).unwrap_or("");
                            if !verification.is_empty() {
                                let _ = opener::open(verification);
                            }
                            let mut s = shared.settings.lock().await;
                            s.device_code = code.clone();
                            s.device_user_code = user.clone();
                            shared.persist(&s);
                            *shared.device_login.lock().await = json!({ "waiting": true, "userCode": user.clone(), "error": null });
                        }
                    }
                    Ok(r) => {
                        *shared.device_login.lock().await = json!({ "waiting": false, "userCode": user, "error": format!("O servidor respondeu {} ao iniciar o login.", r.status()) });
                        return;
                    }
                    Err(e) => {
                        *shared.device_login.lock().await = json!({ "waiting": false, "userCode": user, "error": format!("Sem conexão com o servidor: {e}") });
                        return;
                    }
                }
            }
            for _ in 0..100 {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                let url = format!("{server}/api/desktop/device/token?device_code={code}");
                let res = client.get(&url).send().await;
                let Ok(res) = res else { continue };
                if res.status().as_u16() == 410 {
                    *shared.device_login.lock().await = json!({ "waiting": false, "userCode": user, "error": "O código expirou. Tente entrar de novo." });
                    return;
                }
                let Ok(v) = res.json::<Value>().await else { continue };
                match v.get("status").and_then(|s| s.as_str()) {
                    Some("authorized") => {
                        if let Some(tok) = v.get("token").and_then(|t| t.as_str()) {
                            settings::token_set(tok);
                            *shared.token.lock().await = Some(tok.to_string());
                            {
                                let mut s = shared.settings.lock().await;
                                s.device_code = String::new();
                                s.device_user_code = String::new();
                                s.setup_version = 0;
                                s.computer_access_granted = false;
                                shared.persist(&s);
                            }
                            shared.sync_connection().await;
                        }
                        break;
                    }
                    Some("expired") => {
                        *shared.device_login.lock().await = json!({ "waiting": false, "userCode": user, "error": "O código expirou. Tente entrar de novo." });
                        return;
                    }
                    _ => {}
                }
            }
            *shared.device_login.lock().await = json!({ "waiting": false, "userCode": user, "error": null });
        });
    });
}

#[command]
async fn start_login(shared: State<'_, Arc<Shared>>) -> Result<Value, String> {
    let waiting = shared.device_login.lock().await.get("waiting").and_then(|v| v.as_bool()).unwrap_or(false);
    if !waiting {
        shared.login_cancel.store(false, Ordering::SeqCst);
        poll_device_login(shared.inner().clone(), String::new(), String::new(), false);
    }
    Ok(app_state(&shared).await)
}

#[command]
async fn cancel_login(shared: State<'_, Arc<Shared>>) -> Result<Value, String> {
    shared.login_cancel.store(true, Ordering::SeqCst);
    {
        let mut s = shared.settings.lock().await;
        s.device_code = String::new();
        s.device_user_code = String::new();
        shared.persist(&s);
    }
    *shared.device_login.lock().await = json!({ "waiting": false, "userCode": "", "error": null });
    Ok(app_state(&shared).await)
}

#[command]
async fn logout(shared: State<'_, Arc<Shared>>) -> Result<Value, String> {
    shared.login_cancel.store(true, Ordering::SeqCst);
    let token = shared.token.lock().await.take();
    settings::token_set("");
    {
        let mut s = shared.settings.lock().await;
        s.device_code = String::new();
        s.device_user_code = String::new();
        s.setup_version = 0;
        s.computer_access_granted = false;
        shared.persist(&s);
    }
    shared.sync_connection().await;
    if let Some(tok) = token {
        let server = shared.settings.lock().await.server_url.trim_end_matches('/').to_string();
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            let _ = client.delete(format!("{server}/api/desktop/me"))
                .header("X-Desktop-Token", tok)
                .header("X-Dot-Request", "1")
                .send().await;
        });
    }
    Ok(app_state(&shared).await)
}

#[command]
async fn pick_workspace(shared: State<'_, Arc<Shared>>, location: Option<String>) -> Result<Value, String> {
    let preset = match location.as_deref() {
        Some("documents") => dirs::document_dir(),
        Some("downloads") => dirs::download_dir(),
        Some("desktop") => dirs::desktop_dir(),
        _ => None,
    };
    let picked = tokio::task::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new().set_title("Escolha uma pasta que os bots poderão acessar");
        if let Some(p) = preset {
            dialog = dialog.set_directory(p);
        }
        dialog.pick_folder()
    }).await.ok().flatten();
    if let Some(folder) = picked {
        let path = folder.to_string_lossy().to_string();
        let mut s = shared.settings.lock().await;
        if !s.workspaces.contains(&path) {
            s.workspaces.push(path);
            shared.persist(&s);
        }
    }
    Ok(app_state(&shared).await)
}

#[command]
async fn remove_workspace(shared: State<'_, Arc<Shared>>, path: String) -> Result<Value, String> {
    {
        let mut s = shared.settings.lock().await;
        s.workspaces.retain(|w| w != &path);
        shared.persist(&s);
    }
    shared.sync_connection().await;
    Ok(app_state(&shared).await)
}

#[command]
async fn save_permissions(shared: State<'_, Arc<Shared>>, value: Value) -> Result<Value, String> {
    {
        let mut s = shared.settings.lock().await;
        s.allow_shell = value.get("allowShell").and_then(|v| v.as_bool()).unwrap_or(false);
        s.allow_clipboard_read = value.get("allowClipboardRead").and_then(|v| v.as_bool()).unwrap_or(false);
        shared.persist(&s);
        if let Some(tx) = shared.outbound.lock().await.clone() {
            let packet = json!({ "kind": "capabilities", "capabilities": tools::capabilities(&s) });
            let _ = tx.send(packet.to_string());
        }
    }
    Ok(app_state(&shared).await)
}

#[command]
async fn check_access(shared: State<'_, Arc<Shared>>) -> Result<Value, String> {
    let s = shared.settings.lock().await.clone();
    let mut folders = Vec::new();
    for path in &s.workspaces {
        let ok = tools::fs_list(&s, &json!({ "path": path })).is_ok();
        folders.push(json!({ "path": path, "ok": ok }));
    }
    Ok(json!({
        "browser": browser::browser_name(),
        "folders": folders,
        "paired": shared.token.lock().await.is_some(),
    }))
}

#[command]
async fn complete_setup(shared: State<'_, Arc<Shared>>, value: Value) -> Result<Value, String> {
    if shared.token.lock().await.is_none() {
        return Err("Entre na sua conta antes de autorizar este computador.".into());
    }
    if value.get("browserAccepted").and_then(|v| v.as_bool()) != Some(true) {
        return Err("Confirme os acessos antes de concluir.".into());
    }
    {
        let mut s = shared.settings.lock().await;
        s.setup_version = settings::SETUP_VERSION;
        s.computer_access_granted = true;
        shared.persist(&s);
    }
    shared.sync_connection().await;
    Ok(app_state(&shared).await)
}

#[command]
async fn cloud_only(shared: State<'_, Arc<Shared>>) -> Result<Value, String> {
    if shared.token.lock().await.is_none() {
        return Err("Entre na sua conta primeiro.".into());
    }
    {
        let mut s = shared.settings.lock().await;
        s.setup_version = settings::SETUP_VERSION;
        s.computer_access_granted = false;
        shared.persist(&s);
    }
    shared.sync_connection().await;
    Ok(app_state(&shared).await)
}

#[command]
async fn set_paused(shared: State<'_, Arc<Shared>>, value: bool) -> Result<Value, String> {
    if !shared.authorized().await {
        return Err("Autorize este computador antes de pausar.".into());
    }
    {
        let mut s = shared.settings.lock().await;
        s.paused = value;
        if value {
            shared.pause_gen.fetch_add(1, Ordering::SeqCst);
        }
        shared.persist(&s);
    }
    if value {
        shared.browsers.set_all_agents_paused().await;
    }
    // Reanuncia capacidades (paused) sem derrubar a conexão.
    {
        let s = shared.settings.lock().await;
        if let Some(tx) = shared.outbound.lock().await.clone() {
            let packet = json!({ "kind": "capabilities", "capabilities": tools::capabilities(&s) });
            let _ = tx.send(packet.to_string());
        }
    }
    Ok(app_state(&shared).await)
}

#[command]
async fn set_autostart(shared: State<'_, Arc<Shared>>, value: bool) -> Result<Value, String> {
    {
        let mut s = shared.settings.lock().await;
        s.auto_start = value;
        shared.persist(&s);
        let _ = apply_autostart(&s);
    }
    Ok(app_state(&shared).await)
}

#[command]
async fn open_workspace(shared: State<'_, Arc<Shared>>, path: String) -> Result<Value, String> {
    let s = shared.settings.lock().await;
    if !s.workspaces.contains(&path) {
        return Err("Essa pasta não está liberada neste computador.".into());
    }
    drop(s);
    opener::open(&path).map_err(|e| format!("Não consegui abrir a pasta: {e}"))?;
    Ok(app_state(&shared).await)
}

#[command]
async fn open_web(shared: State<'_, Arc<Shared>>) -> Result<Value, String> {
    let (server, token) = {
        let s = shared.settings.lock().await;
        (s.server_url.trim_end_matches('/').to_string(), shared.token.lock().await.clone())
    };
    if let Some(tok) = token {
        let url = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let client = reqwest::blocking::Client::new();
            let resp = client.post(format!("{server}/api/desktop/session-code"))
                .header("X-Desktop-Token", &tok)
                .header("X-Dot-Request", "1")
                .send()
                .map_err(|e| e.to_string())?;
            let v: Value = resp.json().map_err(|e| e.to_string())?;
            let code = v.get("code").and_then(|x| x.as_str()).ok_or("sem código")?;
            Ok(format!("{server}/api/desktop/session?code={code}"))
        }).await.map_err(|e| e.to_string())??;
        opener::open(&url).map_err(|e| e.to_string())?;
    } else {
        opener::open(&server).map_err(|e| e.to_string())?;
    }
    Ok(app_state(&shared).await)
}

#[command]
async fn install_update() -> Result<Value, String> {
    Err("Atualização automática ainda não disponível nesta build; baixe a versão nova em zaiZai.xunseen.com (Integrações → App desktop).".into())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            let dir = app.path().app_data_dir().unwrap_or_else(|_| dirs::data_dir().unwrap_or_default().join("com.xunseen.zaizai.desktop"));
            let stored = settings::load(&dir);
            let token = settings::token_get();
            let publish: Arc<AsyncMutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>> = Arc::new(AsyncMutex::new(None));
            let browsers = Arc::new(browser::BrowserManager::new(dir.join("browser-profiles"), publish.clone()));
            let had_token = token.is_some();
            let shared = Arc::new(Shared {
                dir: dir.clone(),
                settings: Arc::new(AsyncMutex::new(stored.clone())),
                token: Arc::new(AsyncMutex::new(token)),
                status: Arc::new(AsyncMutex::new("disconnected".to_string())),
                server_message: Arc::new(AsyncMutex::new(String::new())),
                device_login: Arc::new(AsyncMutex::new(json!({ "waiting": false, "userCode": "", "error": null }))),
                pause_gen: Arc::new(AtomicU64::new(0)),
                login_cancel: Arc::new(AtomicBool::new(false)),
                outbound: Arc::new(AsyncMutex::new(None)),
                publish,
                browsers,
                ws_handle: Arc::new(AsyncMutex::new(None)),
            });
            if stored.paused {
                shared.pause_gen.fetch_add(1, Ordering::SeqCst);
            }
            let shared_for_sync = shared.clone();
            tokio::spawn(async move {
                shared_for_sync.sync_connection().await;
            });
            if !stored.device_code.is_empty() && !had_token {
                poll_device_login(shared.clone(), stored.device_code.clone(), stored.device_user_code.clone(), true);
            }
            app.manage(shared);

            // Bandeja mínima: abrir o painel, pausar/retomar, sair.
            let shared_tray = app.state::<Arc<Shared>>().inner().clone();
            let show_item = MenuItem::with_id(app, "show", "Abrir o ZaiZai", true, None::<&str>)?;
            let pause_item = MenuItem::with_id(app, "pause", "Pausar/retomar este computador", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Sair", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &pause_item, &quit_item])?;
            let mut tray_builder = TrayIconBuilder::new();
            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            let _tray = tray_builder
                .menu(&menu)
                .tooltip("ZaiZai")
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "pause" => {
                        let shared = shared_tray.clone();
                        tauri::async_runtime::spawn(async move {
                            let next = {
                                let mut s = shared.settings.lock().await;
                                if !s.authorized(shared.token.lock().await.is_some()) {
                                    return;
                                }
                                s.paused = !s.paused;
                                if s.paused {
                                    shared.pause_gen.fetch_add(1, Ordering::SeqCst);
                                }
                                shared.persist(&s);
                                s.paused
                            };
                            if next {
                                shared.browsers.set_all_agents_paused().await;
                            }
                            let s = shared.settings.lock().await;
                            if let Some(tx) = shared.outbound.lock().await.clone() {
                                let packet = json!({ "kind": "capabilities", "capabilities": tools::capabilities(&s) });
                                let _ = tx.send(packet.to_string());
                            }
                        });
                    }
                    "quit" => {
                        let shared = shared_tray.clone();
                        tauri::async_runtime::spawn(async move {
                            shared.browsers.close_all().await;
                        });
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::Click { .. } = event {
                        let app = tray.app_handle();
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                })
                .build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            save_pairing,
            start_login,
            cancel_login,
            logout,
            pick_workspace,
            remove_workspace,
            save_permissions,
            check_access,
            complete_setup,
            cloud_only,
            set_paused,
            set_autostart,
            open_workspace,
            open_web,
            install_update,
        ])
        .run(tauri::generate_context!())
        .expect("erro ao iniciar o ZaiZai");
}
