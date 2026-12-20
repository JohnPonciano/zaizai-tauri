use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;

use crate::tools::{normalize_http_url, RpcError, R};

pub type OutboundTx = mpsc::UnboundedSender<String>;

const SNAPSHOT_JS: &str = r#"(() => {
  const clearZz = (root) => {
    for (const old of root.querySelectorAll('[data-zz]')) old.removeAttribute('data-zz')
    for (const el of root.querySelectorAll('*')) if (el.shadowRoot) clearZz(el.shadowRoot)
  }
  clearZz(document)
  const selector = 'a[href],button,input:not([type=hidden]),textarea,select,summary,' +
    '[role=button],[role=link],[role=textbox],[role=tab],[role=menuitem],[role=option],' +
    '[role=checkbox],[role=combobox],[role=searchbox],[contenteditable=""],[contenteditable=true],' +
    '[role=listitem],[role=row],[role=gridcell],[role=treeitem],[role=article]'
  const elements = []
  let index = 0
  const nodes = []
  const collect = (root) => {
    for (const el of root.querySelectorAll('*')) {
      if (el.shadowRoot) collect(el.shadowRoot)
      if (el.matches(selector)) nodes.push(el)
    }
  }
  collect(document)
  for (const el of nodes) {
    if (elements.length >= 60) break
    const box = el.getBoundingClientRect()
    if (box.width < 2 || box.height < 2 || box.bottom < 0 || box.top > innerHeight * 2) continue
    const style = getComputedStyle(el)
    if (style.visibility === 'hidden' || style.display === 'none' || el.disabled) continue
    const type = (el.getAttribute('type') || '').toLowerCase()
    const secret = type === 'password'
    const raw = el.getAttribute('aria-label') || (secret ? '' : el.innerText || el.value) ||
      el.getAttribute('placeholder') || el.getAttribute('title') || el.getAttribute('alt') ||
      el.getAttribute('name') || (secret ? 'senha' : '')
    index += 1
    el.setAttribute('data-zz', String(index))
    elements.push({
      index, tag: el.tagName.toLowerCase(), kind: type || el.getAttribute('role') || null,
      label: String(raw).replace(/\s+/g, ' ').trim().slice(0, 80),
      visible: box.top >= 0 && box.bottom <= innerHeight,
      cx: Math.round((box.left + box.width / 2) / Math.max(1, innerWidth) * 1000) / 1000,
      cy: Math.round((box.top + box.height / 2) / Math.max(1, innerHeight) * 1000) / 1000,
    })
  }
  let text = (document.body ? document.body.innerText : '')
  text = text.replace(/\n{3,}/g, '\n\n')
  return {
    url: location.href, title: document.title,
    text: text.slice(0, 12000), text_truncated: text.length > 12000,
    elements,
  }
})()"#;

enum Cmd {
    Snapshot,
    Navigate(String),
    Act(Value),
    Screenshot,
    Cookies,
    Watch(bool),
    Eval(String),
    Close(oneshot::Sender<()>),
}

#[derive(Clone)]
struct Session {
    tx: mpsc::UnboundedSender<(Cmd, oneshot::Sender<R<Value>>)>,
    child: Arc<Mutex<std::process::Child>>,
}

#[derive(Default)]
struct AgentInfo {
    value: Value,
}

pub struct BrowserManager {
    profiles_root: PathBuf,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    agents: Arc<Mutex<HashMap<String, AgentInfo>>>,
    publish: Arc<Mutex<Option<OutboundTx>>>,
}

fn find_browser() -> Option<(String, PathBuf)> {
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(p) = std::env::var("ZAIzai_BROWSER_PATH") {
        candidates.push(("Chrome/Edge".into(), PathBuf::from(p)));
    }
    #[cfg(windows)]
    {
        for base in [std::env::var("ProgramFiles").unwrap_or_default(), std::env::var("ProgramFiles(x86)").unwrap_or_default(), format!("{}\\AppData\\Local", std::env::var("USERPROFILE").unwrap_or_default())] {
            if base.is_empty() { continue; }
            candidates.push(("Google Chrome".into(), Path::new(&base).join(r"Google\Chrome\Application\chrome.exe")));
            candidates.push(("Microsoft Edge".into(), Path::new(&base).join(r"Microsoft\Edge\Application\msedge.exe")));
        }
    }
    #[cfg(target_os = "linux")]
    {
        for name in ["google-chrome", "google-chrome-stable", "microsoft-edge", "chromium", "chromium-browser"] {
            candidates.push((name.into(), PathBuf::from(name)));
        }
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(("Google Chrome".into(), PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")));
        candidates.push(("Microsoft Edge".into(), PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge")));
    }
    for (name, path) in candidates {
        if path.is_absolute() && path.exists() {
            return Some((name, path));
        }
        if !path.is_absolute() {
            // Linux: resolve via PATH.
            if let Some(dirs) = std::env::var_os("PATH") {
                for dir in std::env::split_paths(&dirs) {
                    let p = dir.join(&path);
                    if p.exists() {
                        return Some((name, p));
                    }
                }
            }
        }
    }
    None
}

pub fn browser_name() -> Option<String> {
    find_browser().map(|(n, _)| n)
}

struct Cdp {
    writer: mpsc::UnboundedSender<String>,
    rx: mpsc::UnboundedReceiver<String>,
    next_id: u64,
    session_id: String,
    bot_id: String,
    publish: Arc<Mutex<Option<OutboundTx>>>,
    watching: bool,
    want_look: bool,
    viewport: (f64, f64),
}

impl Cdp {
    async fn send_raw(&self, text: String) -> R<()> {
        self.writer.send(text).map_err(|_| RpcError::new("CDP caiu: canal fechado".to_string(), 502))
    }

    async fn handle_event(&mut self, text: &str) {
        let Ok(v) = serde_json::from_str::<Value>(text) else { return };
        if v.get("method").and_then(|m| m.as_str()) == Some("Page.screencastFrame") {
            let sid = v.get("params").and_then(|p| p.get("sessionId")).and_then(|s| s.as_i64()).unwrap_or(0);
            let ack = json!({ "id": self.next_id, "method": "Page.screencastFrameAck", "params": { "sessionId": sid } });
            self.next_id += 1;
            if self.session_id.is_empty() {
                let _ = self.send_raw(ack.to_string()).await;
            } else {
                let mut ack2 = ack.clone();
                ack2["sessionId"] = json!(self.session_id);
                let _ = self.send_raw(ack2.to_string()).await;
            }
            if self.watching {
                if let Some(data) = v.get("params").and_then(|p| p.get("data")).and_then(|d| d.as_str()) {
                    let packet = json!({
                        "kind": "publish", "bot_id": self.bot_id,
                        "message": { "type": "frame", "data": data },
                    });
                    let tx = self.publish.lock().await.clone();
                    if let Some(tx) = tx {
                        let _ = tx.send(packet.to_string());
                    }
                }
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> R<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if !self.session_id.is_empty() {
            msg["sessionId"] = json!(self.session_id);
        }
        self.send_raw(msg.to_string()).await?;
        loop {
            let text = match self.rx.recv().await {
                Some(t) => t,
                None => return Err(RpcError::new("O navegador fechou a conexão.", 502)),
            };
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if v.get("id").and_then(|i| i.as_u64()) == Some(id) {
                if let Some(err) = v.get("error") {
                    return Err(RpcError::new(format!("O navegador falhou: {err}"), 502));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            self.handle_event(&text).await;
        }
    }

    async fn evaluate(&mut self, expression: &str) -> R<Value> {
        let res = self.call("Runtime.evaluate", json!({ "expression": expression, "returnByValue": true })).await?;
        let remote = res.get("result").cloned().unwrap_or(Value::Null);
        if let Some(exc) = remote.get("exceptionDetails") {
            return Err(RpcError::new(format!("A página não respondeu ao comando: {exc}"), 502));
        }
        Ok(remote.get("value").cloned().unwrap_or(Value::Null))
    }

    async fn refresh_viewport(&mut self) {
        if let Ok(v) = self.evaluate("JSON.stringify({w: innerWidth, h: innerHeight})").await {
            if let Some(s) = v.as_str() {
                if let Ok(p) = serde_json::from_str::<Value>(s) {
                    self.viewport = (
                        p.get("w").and_then(|x| x.as_f64()).unwrap_or(1280.0),
                        p.get("h").and_then(|x| x.as_f64()).unwrap_or(800.0),
                    );
                }
            }
        }
    }

    async fn mouse(&mut self, kind: &str, x: f64, y: f64) -> R<()> {
        self.call("Input.dispatchMouseEvent", json!({
            "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1,
        })).await?;
        Ok(())
    }

    async fn act(&mut self, step: Value) -> R<Value> {
        self.refresh_viewport().await;
        let (vw, vh) = self.viewport;
        let kind = step.get("do").and_then(|v| v.as_str()).unwrap_or("");
        let err = |m: &str| RpcError::new(m.to_string(), 502);
        match kind {
            "navigate" => {
                let url = step.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let url = normalize_http_url(url).ok_or_else(|| err("Endereço não permitido."))?;
                self.call("Page.navigate", json!({ "url": url })).await?;
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            "mouse" => {
                let x = step.get("x").and_then(|v| v.as_f64()).unwrap_or(0.5).clamp(0.0, 1.0) * vw;
                let y = step.get("y").and_then(|v| v.as_f64()).unwrap_or(0.5).clamp(0.0, 1.0) * vh;
                self.mouse("mouseMoved", x, y).await?;
                match step.get("action").and_then(|v| v.as_str()).unwrap_or("") {
                    "down" => { self.mouse("mousePressed", x, y).await?; }
                    "up" => { self.mouse("mouseReleased", x, y).await?; }
                    _ => {}
                }
            }
            "click_xy" => {
                let x = step.get("x").and_then(|v| v.as_f64()).unwrap_or(0.5).clamp(0.0, 1.0) * vw;
                let y = step.get("y").and_then(|v| v.as_f64()).unwrap_or(0.5).clamp(0.0, 1.0) * vh;
                self.mouse("mouseMoved", x, y).await?;
                self.mouse("mousePressed", x, y).await?;
                tokio::time::sleep(Duration::from_millis(70)).await;
                self.mouse("mouseReleased", x, y).await?;
            }
            "click" => {
                let index = step.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
                let ok = self.evaluate(&format!("(()=>{{const el=document.querySelector('[data-zz=\"{index}\"]');if(!el)return false;el.scrollIntoView({{block:'center'}});el.click();return true}})()")).await?;
                if ok.as_bool() != Some(true) {
                    return Ok(json!({ "error": "Não encontrei o elemento na tela." }));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            "type" => {
                let index = step.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
                if index > 0 {
                    let _ = self.evaluate(&format!("document.querySelector('[data-zz=\"{index}\"]')?.focus()")).await;
                }
                let text = step.get("text").and_then(|v| v.as_str()).unwrap_or("");
                self.call("Input.insertText", json!({ "text": text })).await?;
                if step.get("submit").and_then(|v| v.as_bool()).unwrap_or(false) {
                    self.call("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "Enter" })).await?;
                    self.call("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": "Enter" })).await?;
                }
            }
            "key" => {
                let key = step.get("key").and_then(|v| v.as_str()).unwrap_or("");
                if key.len() > 40 || key.is_empty() {
                    return Ok(json!({ "error": "Tecla inválida." }));
                }
                self.call("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": key, "text": if key.chars().count() == 1 { key } else { "" } })).await?;
                self.call("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": key })).await?;
            }
            "scroll" => {
                let up = step.get("direction").and_then(|v| v.as_str()) == Some("up");
                let dy = if up { -650.0 } else { 650.0 };
                self.call("Input.dispatchMouseEvent", json!({
                    "type": "mouseWheel", "x": vw / 2.0, "y": vh / 2.0, "deltaX": 0, "deltaY": dy,
                })).await?;
            }
            "wait" => tokio::time::sleep(Duration::from_secs(2)).await,
            "look" => self.want_look = true,
            _ => return Ok(json!({ "error": "Passo desconhecido." })),
        }
        if self.want_look {
            self.want_look = false;
            if let Ok(shot) = self.call("Page.captureScreenshot", json!({ "format": "jpeg", "quality": 55 })).await {
                if let Some(data) = shot.get("data").and_then(|d| d.as_str()) {
                    return Ok(json!({ "error": null, "screenshot": data }));
                }
            }
        }
        Ok(json!({ "error": null }))
    }
}

async fn run_session(
    mut cmd_rx: mpsc::UnboundedReceiver<(Cmd, oneshot::Sender<R<Value>>)>,
    ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    bot_id: String,
    publish: Arc<Mutex<Option<OutboundTx>>>,
) {
    let (mut writer, mut reader) = ws.split();
    let (msg_tx, msg_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(Ok(msg)) = reader.next().await {
            if let Message::Text(t) = msg {
                if msg_tx.send(t).is_err() {
                    break;
                }
            }
        }
    });
    // Writer protegido para o Cdp poder enviar de dentro das chamadas.
    let writer_tx = {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(t) = rx.recv().await {
                if writer.send(Message::Text(t)).await.is_err() {
                    break;
                }
            }
        });
        tx
    };
    let mut cdp = Cdp {
        writer: writer_tx,
        rx: msg_rx,
        next_id: 1,
        session_id: String::new(),
        bot_id: bot_id.clone(),
        publish: publish.clone(),
        watching: false,
        want_look: false,
        viewport: (1280.0, 800.0),
    };
    // Cria alvo e anexa (flatten).
    let target = match cdp.call("Target.createTarget", json!({ "url": "about:blank" })).await {
        Ok(v) => v,
        Err(_) => return,
    };
    let target_id = target.get("targetId").and_then(|t| t.as_str()).unwrap_or("").to_string();
    let attached = cdp.call("Target.attachToTarget", json!({ "targetId": target_id, "flatten": true })).await;
    if let Ok(att) = attached {
        cdp.session_id = att.get("sessionId").and_then(|s| s.as_str()).unwrap_or("").to_string();
    }
    let _ = cdp.call("Page.enable", json!({})).await;
    let _ = cdp.call("Runtime.enable", json!({})).await;

    while let Some((cmd, reply)) = cmd_rx.recv().await {
        let result: R<Value> = match cmd {
            Cmd::Close(done) => {
                let _ = done.send(());
                break;
            }
            Cmd::Snapshot => cdp.evaluate(SNAPSHOT_JS).await,
            Cmd::Eval(expr) => cdp.evaluate(&expr).await,
            Cmd::Navigate(url) => match cdp.call("Page.navigate", json!({ "url": url })).await {
                Ok(_) => {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                    cdp.evaluate(SNAPSHOT_JS).await
                }
                Err(e) => Err(e),
            },
            Cmd::Act(step) => cdp.act(step).await,
            Cmd::Screenshot => {
                match cdp.call("Page.captureScreenshot", json!({ "format": "png" })).await {
                    Ok(v) => Ok(json!({ "png": v.get("data").and_then(|d| d.as_str()).unwrap_or("") })),
                    Err(e) => Err(e),
                }
            }
            Cmd::Cookies => {
                match cdp.call("Storage.getCookies", json!({})).await {
                    Ok(v) => {
                        let cookies: Vec<Value> = v.get("cookies").and_then(|c| c.as_array()).map(|arr| {
                            arr.iter().map(|c| json!({
                                "name": c.get("name").and_then(|n| n.as_str()).unwrap_or(""),
                                "domain": c.get("domain").and_then(|d| d.as_str()).unwrap_or(""),
                            })).collect()
                        }).unwrap_or_default();
                        Ok(json!({ "cookies": cookies }))
                    }
                    Err(e) => Err(e),
                }
            }
            Cmd::Watch(on) => {
                cdp.watching = on;
                let method = if on { "Page.startScreencast" } else { "Page.stopScreencast" };
                let params = if on {
                    json!({ "format": "jpeg", "quality": 62, "maxWidth": 1280, "maxHeight": 800 })
                } else {
                    json!({})
                };
                match cdp.call(method, params).await {
                    Ok(_) => Ok(json!({ "ok": true })),
                    Err(e) => Err(e),
                }
            }
        };
        let _ = reply.send(result);
    }
}

impl BrowserManager {
    pub fn new(profiles_root: PathBuf, publish: Arc<Mutex<Option<OutboundTx>>>) -> Self {
        Self {
            profiles_root,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            agents: Arc::new(Mutex::new(HashMap::new())),
            publish,
        }
    }

    fn profile_dir(&self, bot_id: &str) -> R<PathBuf> {
        if bot_id.is_empty() || !bot_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(RpcError::new("Bot inválido.", 400));
        }
        Ok(self.profiles_root.join(bot_id))
    }

    async fn publish(&self, bot_id: &str, message: Value) {
        let tx = self.publish.lock().await.clone();
        if let Some(tx) = tx {
            let packet = json!({ "kind": "publish", "bot_id": bot_id, "message": message });
            let _ = tx.send(packet.to_string());
        }
    }

    async fn ensure(&self, bot_id: &str) -> R<Session> {
        {
            let sessions = self.sessions.lock().await;
            if let Some(s) = sessions.get(bot_id) {
                return Ok(s.clone());
            }
        }
        let (_, exe) = find_browser().ok_or_else(|| {
            RpcError::new(
                "Nenhum Chrome ou Edge encontrado neste computador. Instale o Google Chrome ou o Microsoft Edge e tente de novo.",
                502,
            )
        })?;
        let profile = self.profile_dir(bot_id)?;
        std::fs::create_dir_all(&profile).map_err(|e| RpcError::new(format!("Não consegui criar o perfil do bot: {e}"), 502))?;
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| RpcError::new(format!("Sem porta local livre: {e}"), 502))?;
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(9231);
        drop(listener);
        let mut child = std::process::Command::new(&exe)
            .arg(format!("--remote-debugging-port={port}"))
            .arg(format!("--user-data-dir={}", profile.display()))
            .args(["--no-first-run", "--no-default-browser-check", "--disable-features=Translate", "about:blank"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| RpcError::new(format!("Não consegui abrir o navegador: {e}"), 502))?;
        // Espera o endpoint de debug responder.
        let version_url = format!("http://127.0.0.1:{port}/json/version");
        let client = reqwest::Client::new();
        let mut ws_url = String::new();
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Ok(resp) = client.get(&version_url).send().await {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(u) = v.get("webSocketDebuggerUrl").and_then(|x| x.as_str()) {
                        ws_url = u.to_string();
                        break;
                    }
                }
            }
        }
        if ws_url.is_empty() {
            let _ = child.kill();
            return Err(RpcError::new("O navegador demorou para responder.", 502));
        }
        let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .map_err(|e| RpcError::new(format!("Não consegui conectar ao navegador: {e}"), 502))?;
        let (tx, rx) = mpsc::unbounded_channel::<(Cmd, oneshot::Sender<R<Value>>)>();
        let publish = self.publish.clone();
        let bot_owned = bot_id.to_string();
        tokio::spawn(run_session(rx, ws, bot_owned, publish));
        let session = Session { tx, child: Arc::new(Mutex::new(child)) };
        self.sessions.lock().await.insert(bot_id.to_string(), session.clone());
        Ok(session)
    }

    async fn call(&self, bot_id: &str, cmd: Cmd) -> R<Value> {
        let session = self.ensure(bot_id).await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        session.tx.send((cmd, reply_tx)).map_err(|_| RpcError::new("A sessão do navegador fechou.", 502))?;
        reply_rx.await.map_err(|_| RpcError::new("A sessão do navegador fechou.", 502))?
    }

    async fn snapshot_of(&self, bot_id: &str) -> R<Value> {
        self.call(bot_id, Cmd::Snapshot).await
    }

    async fn publish_state(&self, bot_id: &str) {
        let agent = {
            let agents = self.agents.lock().await;
            agents.get(bot_id).map(|a| a.value.clone())
        };
        let snap = self.snapshot_of(bot_id).await.unwrap_or_else(|_| json!({ "url": "", "title": "", "elements": [] }));
        let url = snap.get("url").and_then(|u| u.as_str()).unwrap_or("").to_string();
        let title = snap.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();
        self.publish(bot_id, json!({
            "type": "state",
            "url": url,
            "tabs": [{ "id": 1, "title": title, "url": url, "active": true }],
            "agent": agent,
        })).await;
    }

    pub async fn set_all_agents_paused(&self) {
        let mut agents = self.agents.lock().await;
        for a in agents.values_mut() {
            a.value["paused"] = json!(true);
        }
    }

    pub async fn handle_event(&self, bot_id: &str, event: &Value) -> R<()> {
        let kind = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "agent_pause" => { self.agent_control(bot_id, &json!({ "command": "pause" })).await?; return Ok(()); }
            "agent_resume" => { self.agent_control(bot_id, &json!({ "command": "resume" })).await?; return Ok(()); }
            "agent_stop" => { self.agent_control(bot_id, &json!({ "command": "stop" })).await?; return Ok(()); }
            _ => {}
        }
        if let Ok(agent) = self.require_agent(bot_id).await {
            let driving = agent.get("paused").and_then(|v| v.as_bool()) != Some(true)
                && agent.get("stopped").and_then(|v| v.as_bool()) != Some(true);
            if driving {
                return Ok(());
            }
        }
        self.ensure(bot_id).await?;
        let step = match kind {
            "mouse" => json!({ "do": "mouse", "action": event.get("action"), "x": event.get("x"), "y": event.get("y") }),
            "wheel" => json!({ "do": "scroll", "direction": if event.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0) < 0.0 { "up" } else { "down" } }),
            "text" => json!({ "do": "type", "text": event.get("text") }),
            "key" => json!({ "do": "key", "key": event.get("key") }),
            "navigate" => json!({ "do": "navigate", "url": event.get("url") }),
            "back" => { let _ = self.call(bot_id, Cmd::Eval("history.back()".into())).await; return Ok(()); }
            "forward" => { let _ = self.call(bot_id, Cmd::Eval("history.forward()".into())).await; return Ok(()); }
            "reload" => { let _ = self.call(bot_id, Cmd::Eval("location.reload()".into())).await; return Ok(()); }
            "new_tab" => {
                let url = event.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let url = normalize_http_url(url).unwrap_or_default();
                if !url.is_empty() {
                    let _ = self.call(bot_id, Cmd::Eval(format!("window.open({:?}, '_blank')", url))).await;
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        let _ = self.call(bot_id, Cmd::Act(step)).await;
        Ok(())
    }

    pub async fn profile_status(&self, bot_id: &str) -> R<Value> {
        let has_profile = self.profile_dir(bot_id).map(|p| p.exists()).unwrap_or(false);
        let running = {
            let sessions = self.sessions.lock().await;
            match sessions.get(bot_id) {
                Some(s) => {
                    let mut child = s.child.lock().await;
                    matches!(child.try_wait(), Ok(None))
                }
                None => false,
            }
        };
        let cookies = if running {
            self.call(bot_id, Cmd::Cookies).await
                .ok()
                .and_then(|v| v.get("cookies").cloned())
                .unwrap_or_else(|| json!([]))
        } else {
            json!([])
        };
        Ok(json!({ "running": running, "has_profile": has_profile, "cookies": cookies }))
    }

    pub async fn delete_profile(&self, bot_id: &str) -> R<Value> {
        self.close_session(bot_id).await;
        self.agents.lock().await.remove(bot_id);
        if let Ok(dir) = self.profile_dir(bot_id) {
            let _ = std::fs::remove_dir_all(&dir);
        }
        Ok(json!({}))
    }

    pub async fn close_session(&self, bot_id: &str) {
        let session = { self.sessions.lock().await.remove(bot_id) };
        if let Some(s) = session {
            let (tx, _rx) = oneshot::channel();
            let _ = s.tx.send((Cmd::Close(tx), oneshot::channel().0));
            let mut child = s.child.lock().await;
            let _ = child.kill();
        }
    }

    pub async fn close_all(&self) {
        let keys: Vec<String> = self.sessions.lock().await.keys().cloned().collect();
        for k in keys {
            self.close_session(&k).await;
        }
    }

    async fn require_agent(&self, bot_id: &str) -> R<Value> {
        let agents = self.agents.lock().await;
        match agents.get(bot_id) {
            Some(a) => Ok(a.value.clone()),
            None => Err(RpcError::new("O bot não está usando o navegador.", 404)),
        }
    }

    pub async fn agent_start(&self, params: &Value) -> R<Value> {
        let bot_id = params.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
        self.ensure(bot_id).await?;
        {
            let mut agents = self.agents.lock().await;
            if agents.contains_key(bot_id) {
                return Err(RpcError::new("O bot já está usando o navegador.", 409));
            }
            let agent = json!({
                "name": params.get("name").and_then(|v| v.as_str()).unwrap_or("Bot"),
                "goal": params.get("goal").and_then(|v| v.as_str()).unwrap_or(""),
                "run_id": params.get("run_id").cloned().unwrap_or(Value::Null),
                "step": "Começando…",
                "paused": false,
                "stopped": false,
            });
            agents.insert(bot_id.to_string(), AgentInfo { value: agent.clone() });
        }
        self.publish_state(bot_id).await;
        self.require_agent(bot_id).await
    }

    pub async fn agent_status(&self, bot_id: &str) -> R<Value> {
        self.require_agent(bot_id).await
    }

    pub async fn agent_control(&self, bot_id: &str, params: &Value) -> R<Value> {
        let command = params.get("command").and_then(|v| v.as_str()).unwrap_or("");
        let run_id = params.get("run_id").cloned();
        let mut agents = self.agents.lock().await;
        let info = agents.get_mut(bot_id).ok_or_else(|| RpcError::new("O bot não está usando o navegador.", 404))?;
        if let (Some(want), Some(got)) = (run_id.clone(), info.value.get("run_id").cloned()) {
            if want != got && !want.is_null() {
                return Ok(info.value.clone());
            }
        }
        match command {
            "pause" => { info.value["paused"] = json!(true); info.value["step"] = json!("Você está no controle"); }
            "resume" => { info.value["paused"] = json!(false); info.value["step"] = json!("Voltando ao trabalho…"); }
            "stop" => { info.value["stopped"] = json!(true); info.value["paused"] = json!(false); info.value["step"] = json!("Parando…"); }
            _ => {}
        }
        let out = info.value.clone();
        drop(agents);
        self.publish_state(bot_id).await;
        Ok(out)
    }

    pub async fn agent_finish(&self, bot_id: &str) -> R<Value> {
        let had = self.agents.lock().await.remove(bot_id).is_some();
        if had {
            self.publish_state(bot_id).await;
        }
        Ok(json!({}))
    }

    pub async fn agent_snapshot(&self, bot_id: &str) -> R<Value> {
        self.require_agent(bot_id).await?;
        self.snapshot_of(bot_id).await
    }

    pub async fn snapshot_page(&self, bot_id: &str) -> R<Value> {
        {
            let sessions = self.sessions.lock().await;
            if !sessions.contains_key(bot_id) {
                return Err(RpcError::new("O navegador do bot está fechado.", 404));
            }
        }
        self.snapshot_of(bot_id).await
    }

    pub async fn agent_screenshot(&self, bot_id: &str) -> R<Value> {
        let agent = self.require_agent(bot_id).await?;
        if agent.get("paused").and_then(|v| v.as_bool()).unwrap_or(false)
            || agent.get("stopped").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(RpcError::new("A navegação foi pausada ou interrompida.", 409));
        }
        let shot = self.call(bot_id, Cmd::Screenshot).await?;
        let png = shot.get("png").and_then(|v| v.as_str()).unwrap_or("");
        if png.is_empty() {
            return Err(RpcError::new("Não consegui capturar a página.", 502));
        }
        Ok(json!({ "png": png }))
    }

    pub async fn agent_act(&self, bot_id: &str, params: &Value) -> R<Value> {
        let agent = self.require_agent(bot_id).await?;
        if agent.get("stopped").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Ok(json!({ "ok": false, "stopped": true }));
        }
        if agent.get("paused").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Ok(json!({ "ok": false, "paused": true }));
        }
        {
            let mut agents = self.agents.lock().await;
            if let Some(info) = agents.get_mut(bot_id) {
                let label = params.get("label").and_then(|v| v.as_str()).unwrap_or("");
                info.value["step"] = json!(if label.is_empty() { "Trabalhando…" } else { label });
            }
        }
        self.publish_state(bot_id).await;
        let result = self.call(bot_id, Cmd::Act(params.clone())).await?;
        let error = result.get("error").cloned().unwrap_or(Value::Null);
        Ok(json!({ "ok": error.is_null(), "error": error }))
    }

    pub async fn watch(&self, bot_id: &str, on: bool) -> R<()> {
        if !on {
            let has = { self.sessions.lock().await.contains_key(bot_id) };
            if has {
                let _ = self.call(bot_id, Cmd::Watch(false)).await;
            }
            return Ok(());
        }
        self.ensure(bot_id).await?;
        self.call(bot_id, Cmd::Watch(true)).await?;
        self.publish_state(bot_id).await;
        Ok(())
    }

    pub async fn open_system(&self, params: &Value) -> R<Value> {
        let bot_id = params.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
        let url_raw = params.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let url = normalize_http_url(url_raw).ok_or_else(|| RpcError::new("Endereço não permitido.", 400))?;
        if let Ok(agent) = self.require_agent(bot_id).await {
            if agent.get("stopped").and_then(|v| v.as_bool()) != Some(true) {
                return Err(RpcError::new("O bot já está usando o navegador agora. Pare a navegação dele antes de abrir o sistema.", 409));
            }
        }
        let snap = self.call(bot_id, Cmd::Navigate(url)).await?;
        Ok(json!({ "ok": true, "url": snap.get("url").and_then(|u| u.as_str()).unwrap_or("") }))
    }

    pub async fn check(&self, params: &Value) -> R<Value> {
        let bot_id = params.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
        let was_open = { self.sessions.lock().await.contains_key(bot_id) };
        let url = if let Some(u) = params.get("url").and_then(|v| v.as_str()) {
            normalize_http_url(u).ok_or_else(|| RpcError::new("Endereço não permitido.", 400))?
        } else {
            let app = params.get("app").and_then(|v| v.as_str()).unwrap_or("");
            match app {
                "whatsapp" => "https://web.whatsapp.com/".to_string(),
                "instagram" => "https://www.instagram.com/direct/inbox/".to_string(),
                "linkedin" => "https://www.linkedin.com/messaging/".to_string(),
                "x" => "https://x.com/notifications".to_string(),
                "facebook" => "https://www.facebook.com/notifications".to_string(),
                "tiktok" => "https://www.tiktok.com/".to_string(),
                "gmail" => "https://mail.google.com/mail/u/0/#inbox".to_string(),
                _ => return Err(RpcError::new("App sem verificação.", 400)),
            }
        };
        let snap = self.call(bot_id, Cmd::Navigate(url)).await.unwrap_or_else(|_| json!({ "url": "", "text": "" }));
        let final_url = snap.get("url").and_then(|u| u.as_str()).unwrap_or("").to_lowercase();
        let text = snap.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
        let status = if final_url.contains("login") || final_url.contains("signin") {
            "needs_login"
        } else {
            "ok"
        };
        let mut out = json!({
            "status": status,
            "unread": 0,
            "text": text.chars().take(4000).collect::<String>(),
            "title": snap.get("title").and_then(|t| t.as_str()).unwrap_or(""),
        });
        let has_agent = { self.agents.lock().await.contains_key(bot_id) };
        if !was_open && !has_agent {
            self.close_session(bot_id).await;
        }
        out["closed"] = json!(!self.sessions.lock().await.contains_key(bot_id));
        Ok(out)
    }
}

