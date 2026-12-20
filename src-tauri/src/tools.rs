use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::settings::Settings;

#[derive(Debug, Clone)]
pub struct RpcError {
    pub message: String,
    pub status: u16,
}
impl RpcError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        Self { message: message.into(), status }
    }
}
impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for RpcError {}

pub type R<T> = Result<T, RpcError>;

const SKIP_DIRS: &[&str] = &["node_modules", ".git", "dist", "release", "target", "__pycache__", ".venv"];
const MAX_TEXT: usize = 256 * 1024;
const MAX_WRITE: usize = 1024 * 1024;

fn roots(settings: &Settings) -> Vec<PathBuf> {
    settings
        .workspaces
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect()
}

fn is_inside(child: &Path, root: &Path) -> bool {
    // Comparação por componentes: sem prefixo textual frágil.
    let mut c = child.components();
    let mut r = root.components();
    loop {
        match (c.next(), r.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) => {
                if a != b {
                    return false;
                }
            }
            (Some(_), None) => return true,
            (None, Some(_)) => return false,
        }
    }
}

/// Resolve o caminho dentro das pastas liberadas. Espelha a semântica do app
/// Electron anterior: alias explícito da pasta escolhida é traduzido para a
/// raiz canônica; links internos que saem do destino são rejeitados.
pub fn resolve_in_workspace(settings: &Settings, path_arg: Option<&str>) -> R<PathBuf> {
    let roots = roots(settings);
    if roots.is_empty() {
        return Err(RpcError::new(
            "Nenhuma pasta liberada neste computador. Escolha uma no app ZaiZai.",
            403,
        ));
    }
    let raw = path_arg.filter(|s| !s.trim().is_empty()).unwrap_or("");
    let mut candidate: PathBuf = if raw.is_empty() {
        roots[0].clone()
    } else {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            roots[0].join(p)
        }
    };
    // Normaliza "." e ".." sem tocar o disco.
    candidate = normalize(&candidate);

    // Traduz apenas o alias da pasta explicitamente escolhida pela pessoa.
    for selected in &settings.workspaces {
        let alias = normalize(&PathBuf::from(selected));
        if !is_inside(&candidate, &alias) {
            continue;
        }
        if let Ok(root) = std::fs::canonicalize(selected) {
            if roots.contains(&root) {
                if let Ok(rel) = candidate.strip_prefix(&alias) {
                    candidate = root.join(rel);
                }
            }
        }
        break;
    }
    if !roots.iter().any(|root| is_inside(&candidate, root)) {
        return Err(RpcError::new("Caminho fora das pastas liberadas neste computador.", 403));
    }
    // Ancestral existente mais próximo -> caminho real (detecta junction/link).
    let mut probe = candidate.clone();
    loop {
        if probe.exists() || probe.symlink_metadata().is_ok() {
            break;
        }
        match probe.parent() {
            Some(parent) => probe = parent.to_path_buf(),
            None => break,
        }
    }
    let real_probe = std::fs::canonicalize(&probe)
        .map_err(|_| RpcError::new("Não foi possível validar o caminho da pasta liberada.", 403))?;
    let rel = probe.strip_prefix(&probe).unwrap_or(Path::new(""));
    let suffix = candidate.strip_prefix(&probe).unwrap_or(rel);
    let canonical = normalize(&real_probe.join(suffix));
    if !roots.iter().any(|root| is_inside(&canonical, root)) {
        return Err(RpcError::new("Caminho fora das pastas liberadas neste computador.", 403));
    }
    Ok(canonical)
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

pub fn activity_target(args: &Value) -> String {
    for key in ["path", "command", "target", "url", "query"] {
        if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
            let t = v.trim();
            if !t.is_empty() {
                return t.chars().take(160).collect();
            }
        }
    }
    String::new()
}

pub fn computer_info(settings: &Settings) -> Value {
    json!({
        "platform": std::env::consts::OS,
        "workspaces": roots(settings),
        "allowShell": settings.allow_shell,
        "allowClipboardRead": settings.allow_clipboard_read,
    })
}

pub fn capabilities(settings: &Settings) -> Value {
    json!({
        "shell": settings.allow_shell,
        "screen": false,
        "clipboardRead": settings.allow_clipboard_read,
        "workspaceCount": roots(settings).len(),
        "paused": settings.paused,
    })
}

pub fn fs_list(settings: &Settings, params: &Value) -> R<Value> {
    let dir = resolve_in_workspace(settings, params.get("path").and_then(|v| v.as_str()))?;
    let meta = std::fs::metadata(&dir).map_err(|_| RpcError::new("Não é uma pasta.", 400))?;
    if !meta.is_dir() {
        return Err(RpcError::new("Não é uma pasta.", 400));
    }
    let mut entries = Vec::new();
    let rd = std::fs::read_dir(&dir).map_err(|e| RpcError::new(format!("Não consegui listar: {e}"), 502))?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        let ft = match entry.file_type() {
            Ok(f) => f,
            Err(_) => continue,
        };
        if ft.is_symlink() {
            continue;
        }
        let (size, modified) = match entry.metadata() {
            Ok(m) => (
                if ft.is_file() { Some(m.len()) } else { None },
                m.modified().ok().map(rfc3339),
            ),
            Err(_) => (None, None),
        };
        entries.push(json!({
            "name": name,
            "type": if ft.is_dir() { "dir" } else { "file" },
            "size": size,
            "modified": modified.unwrap_or_default(),
        }));
        if entries.len() >= 200 {
            break;
        }
    }
    Ok(json!({ "path": dir, "entries": entries }))
}

fn rfc3339(t: std::time::SystemTime) -> String {
    // Formato simples UTC suficiente para exibição ao bot.
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let (y, mo, dd) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{dd:02}T{h:02}:{mi:02}:{s:02}Z")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn fs_read(settings: &Settings, params: &Value) -> R<Value> {
    let file = resolve_in_workspace(settings, params.get("path").and_then(|v| v.as_str()))?;
    let meta = std::fs::metadata(&file).map_err(|_| RpcError::new("Não é um arquivo.", 400))?;
    if !meta.is_file() {
        return Err(RpcError::new("Não é um arquivo.", 400));
    }
    let mut buf = vec![0u8; MAX_TEXT];
    use std::io::Read;
    let mut f = std::fs::File::open(&file).map_err(|e| RpcError::new(format!("Não consegui ler: {e}"), 502))?;
    let mut n = 0usize;
    while n < MAX_TEXT {
        let read = f.read(&mut buf[n..]).map_err(|e| RpcError::new(format!("Não consegui ler: {e}"), 502))?;
        if read == 0 {
            break;
        }
        n += read;
    }
    buf.truncate(n);
    if buf.contains(&0) {
        return Err(RpcError::new("O arquivo parece binário; só leio texto.", 400));
    }
    Ok(json!({
        "path": file,
        "text": String::from_utf8_lossy(&buf).to_string(),
        "truncated": meta.len() as usize > MAX_TEXT,
        "size": meta.len(),
    }))
}

pub fn fs_write(settings: &Settings, params: &Value) -> R<Value> {
    let file = resolve_in_workspace(settings, params.get("path").and_then(|v| v.as_str()))?;
    let content = params.get("content").and_then(|v| v.as_str()).unwrap_or("");
    if content.len() > MAX_WRITE {
        return Err(RpcError::new("Texto grande demais (máx. 1 MB).", 400));
    }
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| RpcError::new(format!("Não consegui criar a pasta: {e}"), 502))?;
    }
    std::fs::write(&file, content).map_err(|e| RpcError::new(format!("Não consegui escrever: {e}"), 502))?;
    Ok(json!({ "path": file, "bytes": content.len() }))
}

pub fn fs_search(settings: &Settings, params: &Value) -> R<Value> {
    let start = resolve_in_workspace(settings, params.get("path").and_then(|v| v.as_str()))?;
    let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("").trim().to_lowercase();
    if query.is_empty() {
        return Err(RpcError::new("Informe o que procurar.", 400));
    }
    let want_content = params.get("content").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut results = Vec::new();
    let mut visited = 0usize;
    fn walk(dir: &Path, query: &str, want_content: bool, results: &mut Vec<Value>, visited: &mut usize) {
        if results.len() >= 50 || *visited > 3000 {
            return;
        }
        let rd = match std::fs::read_dir(dir) {
            Ok(r) => r,
            Err(_) => return,
        };
        for entry in rd.flatten() {
            if results.len() >= 50 || *visited > 3000 {
                return;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let ft = match entry.file_type() {
                Ok(f) => f,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                continue;
            }
            *visited += 1;
            let full = entry.path();
            if ft.is_dir() {
                walk(&full, query, want_content, results, visited);
            } else if ft.is_file() {
                if name.to_lowercase().contains(query) {
                    results.push(json!({ "path": full, "name": name }));
                } else if want_content {
                    if let Ok(meta) = entry.metadata() {
                        if meta.len() <= MAX_TEXT as u64 {
                            if let Ok(text) = std::fs::read_to_string(&full) {
                                for (i, line) in text.lines().enumerate() {
                                    if line.to_lowercase().contains(query) {
                                        results.push(json!({
                                            "path": full, "name": name, "line": i + 1,
                                            "snippet": line.chars().take(200).collect::<String>(),
                                        }));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    walk(&start, &query, want_content, &mut results, &mut visited);
    Ok(json!({ "results": results }))
}

pub async fn shell_exec(settings: Settings, params: Value) -> R<Value> {
    if !settings.allow_shell {
        return Err(RpcError::new(
            "A pessoa não permitiu comandos de terminal nas configurações do app desktop.",
            403,
        ));
    }
    let command = params.get("command").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let command = command.chars().take(4000).collect::<String>();
    if command.is_empty() {
        return Err(RpcError::new("Informe o comando.", 400));
    }
    let cwd = resolve_in_workspace(&settings, params.get("cwd").and_then(|v| v.as_str()))?;
    let (prog, args): (&str, Vec<String>) = if cfg!(windows) {
        ("powershell.exe", vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), command])
    } else {
        ("/bin/bash", vec!["-lc".into(), command])
    };
    let fut = tokio::process::Command::new(prog)
        .args(&args)
        .current_dir(&cwd)
        .output();
    let out = match tokio::time::timeout(Duration::from_secs(120), fut).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(RpcError::new(format!("Não consegui rodar o comando: {e}"), 502)),
        Err(_) => {
            return Ok(json!({
                "cwd": cwd, "exitCode": null, "stdout": "", "stderr": "",
                "timedOut": true,
            }))
        }
    };
    let stdout: String = String::from_utf8_lossy(&out.stdout).chars().take(8000).collect();
    let stderr: String = String::from_utf8_lossy(&out.stderr).chars().take(8000).collect();
    Ok(json!({
        "cwd": cwd,
        "exitCode": out.status.code(),
        "stdout": stdout,
        "stderr": stderr,
        "timedOut": false,
    }))
}

pub fn clipboard_read(settings: &Settings) -> R<Value> {
    if !settings.allow_clipboard_read {
        return Err(RpcError::new(
            "A pessoa não permitiu ler a área de transferência nas configurações do app desktop.",
            403,
        ));
    }
    let mut board = arboard::Clipboard::new().map_err(|e| RpcError::new(format!("Não consegui acessar a área de transferência: {e}"), 502))?;
    let text: String = board.get_text().map_err(|e| RpcError::new(format!("Não consegui ler: {e}"), 502))?;
    Ok(json!({ "text": text.chars().take(20_000).collect::<String>() }))
}

pub fn clipboard_write(params: &Value) -> R<Value> {
    let text = params.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let mut board = arboard::Clipboard::new().map_err(|e| RpcError::new(format!("Não consegui acessar a área de transferência: {e}"), 502))?;
    board.set_text(text.chars().take(20_000).collect::<String>()).map_err(|e| RpcError::new(format!("Não consegui escrever: {e}"), 502))?;
    Ok(json!({ "ok": true }))
}

pub fn app_open(params: &Value) -> R<Value> {
    let target = params.get("target").and_then(|v| v.as_str()).unwrap_or("").trim();
    if target.is_empty() {
        return Err(RpcError::new("Informe o que abrir.", 400));
    }
    if let Ok(url) = url::Url::parse(target) {
        if matches!(url.scheme(), "http" | "https") {
            opener::open(target).map_err(|e| RpcError::new(format!("Não consegui abrir: {e}"), 502))?;
            return Ok(json!({ "ok": true, "opened": target }));
        }
    }
    let full = PathBuf::from(target);
    if !full.exists() {
        return Err(RpcError::new("Nada encontrado nesse caminho.", 404));
    }
    opener::open(&full).map_err(|e| RpcError::new(format!("Não consegui abrir: {e}"), 502))?;
    Ok(json!({ "ok": true, "opened": full }))
}

pub fn normalize_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = url::Url::parse(&with_scheme).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    // Preserva HTTP em rede local/intranet (mesma regra do app anterior).
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    let bare = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let is_local = bare == "localhost"
        || bare.rsplit('.').next().map(|l| l.len() == 1).unwrap_or(false) && !bare.contains('.')
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || bare.parse::<std::net::IpAddr>().map(ip_is_local).unwrap_or(false);
    if is_local && parsed.scheme() == "https" {
        let mut http = parsed.clone();
        let _ = http.set_scheme("http");
        return Some(http.to_string());
    }
    Some(parsed.to_string())
}

fn ip_is_local(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback() || v4.is_unspecified()
                || o[0] == 10
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 169 && o[1] == 254)
        }
        std::net::IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_loopback() || v6.is_unspecified()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
        }
    }
}

pub fn seen_dirs(v: &HashSet<String>) -> Vec<String> {
    v.iter().cloned().collect()
}
