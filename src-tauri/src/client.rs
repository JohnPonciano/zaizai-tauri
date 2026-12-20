use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Request as HttpRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::tools::{self, RpcError, R};
use crate::Shared;

fn paused_allowed(method: &str) -> bool {
    matches!(method, "computer_info" | "profile_status" | "agent_finish" | "agent_control" | "agent_status")
}

async fn dispatch(shared: &std::sync::Arc<Shared>, method: &str, params: Value) -> R<Value> {
    let settings = {
        let s = shared.settings.lock().await;
        s.clone()
    };
    let generation = shared.pause_gen.load(std::sync::atomic::Ordering::SeqCst);
    if settings.paused && !paused_allowed(method) {
        return Err(RpcError::new("Computador pausado pela pessoa. Os bots estão usando a nuvem.", 503));
    }
    let bot_id = params.get("bot_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let browsers = &shared.browsers;
    let result: R<Value> = match method {
        "profile_status" => browsers.profile_status(&bot_id).await,
        "delete_profile" => browsers.delete_profile(&bot_id).await,
        "agent_start" => browsers.agent_start(&params).await,
        "agent_status" => browsers.agent_status(&bot_id).await,
        "agent_control" => browsers.agent_control(&bot_id, &params).await,
        "agent_finish" => browsers.agent_finish(&bot_id).await,
        "agent_snapshot" => browsers.agent_snapshot(&bot_id).await,
        "snapshot" => browsers.snapshot_page(&bot_id).await,
        "agent_screenshot" => browsers.agent_screenshot(&bot_id).await,
        "agent_act" => browsers.agent_act(&bot_id, &params).await,
        "check" => browsers.check(&params).await,
        "open_system" => browsers.open_system(&params).await,
        "computer_info" => Ok(tools::computer_info(&settings)),
        "fs_list" => tools::fs_list(&settings, &params),
        "fs_read" => tools::fs_read(&settings, &params),
        "fs_write" => tools::fs_write(&settings, &params),
        "fs_search" => tools::fs_search(&settings, &params),
        "shell_exec" => tools::shell_exec(settings.clone(), params.clone()).await,
        "clipboard_read" => tools::clipboard_read(&settings),
        "clipboard_write" => tools::clipboard_write(&params),
        "app_open" => tools::app_open(&params),
        _ => Err(RpcError::new(format!("Método desconhecido do computador: {method}"), 400)),
    };
    if !paused_allowed(method) {
        let now_paused = shared.settings.lock().await.paused;
        if now_paused || generation != shared.pause_gen.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(RpcError::new("O computador foi pausado durante a operação. O resultado foi descartado.", 409));
        }
    }
    result
}

fn ws_url(server_url: &str) -> String {
    let trimmed = server_url.trim_end_matches('/');
    let ws = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("wss://{trimmed}")
    };
    format!("{ws}/api/desktop/connect")
}

pub async fn run(shared: std::sync::Arc<Shared>) {
    let mut attempt: u32 = 0;
    loop {
        let authorized = {
            let s = shared.settings.lock().await;
            s.authorized(shared.token.lock().await.is_some())
        };
        if !authorized {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let token = match shared.token.lock().await.clone() {
            Some(t) => t,
            None => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let server_url = shared.settings.lock().await.server_url.clone();
        *shared.status.lock().await = "connecting".to_string();
        let request = HttpRequest::builder()
            .uri(ws_url(&server_url))
            .header("X-Desktop-Token", &token)
            .header("X-Desktop-Version", env!("CARGO_PKG_VERSION"))
            .body(());
        let connect_result = match request {
            Ok(req) => tokio_tungstenite::connect_async(req.into_client_request()).await,
            Err(e) => Err(tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))),
        };
        let (mut ws, _) = match connect_result {
            Ok(pair) => pair,
            Err(e) => {
                *shared.status.lock().await = "error".to_string();
                let delay = Duration::from_millis((1000u64 << attempt.min(5)).min(30_000));
                attempt += 1;
                tokio::time::sleep(delay).await;
                continue;
            }
        };
        attempt = 0;
        *shared.status.lock().await = "connected".to_string();
        *shared.server_message.lock().await = String::new();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        *shared.outbound.lock().await = Some(out_tx.clone());
        *shared.publish.lock().await = Some(out_tx.clone());
        // Capabilities iniciais.
        {
            let s = shared.settings.lock().await;
            let packet = json!({ "kind": "capabilities", "capabilities": tools::capabilities(&s) });
            let _ = out_tx.send(packet.to_string());
        }
        let mut disconnected = false;
        while !disconnected {
            tokio::select! {
                outgoing = out_rx.recv() => {
                    match outgoing {
                        Some(text) => {
                            if ws.send(Message::Text(text)).await.is_err() { disconnected = true; }
                        }
                        None => { disconnected = true; }
                    }
                }
                incoming = ws.next() => {
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            handle_packet(&shared, &out_tx, &text).await;
                        }
                        Some(Ok(Message::Ping(p))) => {
                            let _ = ws.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Close(frame))) => {
                            if let Some(f) = frame {
                                let reason = f.reason.to_string();
                                if !reason.is_empty() {
                                    *shared.server_message.lock().await = reason;
                                }
                            }
                            disconnected = true;
                        }
                        Some(Ok(_)) => {}
                        _ => { disconnected = true; }
                    }
                }
            }
        }
        *shared.status.lock().await = "disconnected".to_string();
        *shared.outbound.lock().await = None;
        *shared.publish.lock().await = None;
        let delay = Duration::from_millis((1000u64 << attempt.min(5)).min(30_000));
        attempt += 1;
        tokio::time::sleep(delay).await;
    }
}

async fn handle_packet(shared: &std::sync::Arc<Shared>, out_tx: &tokio::sync::mpsc::UnboundedSender<String>, text: &str) {
    let packet: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return,
    };
    let kind = packet.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "hello" | "pong" => {
            *shared.status.lock().await = "connected".to_string();
        }
        "ping" => {
            let _ = out_tx.send(json!({ "kind": "pong" }).to_string());
        }
        "rpc" => {
            let id = packet.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let method = packet.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let params = packet.get("params").cloned().unwrap_or(json!({}));
            let shared2 = shared.clone();
            let out2 = out_tx.clone();
            tokio::spawn(async move {
                let response = match dispatch(&shared2, &method, params).await {
                    Ok(result) => json!({ "kind": "rpc_result", "id": id, "ok": true, "result": result }),
                    Err(e) => json!({
                        "kind": "rpc_result", "id": id, "ok": false,
                        "error": { "message": e.message.chars().take(300).collect::<String>(), "status": e.status },
                    }),
                };
                let _ = out2.send(response.to_string());
            });
        }
        "event" => {
            if shared.settings.lock().await.paused {
                return;
            }
            let bot_id = packet.get("bot_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let event = packet.get("event").cloned().unwrap_or(json!({}));
            let browsers = shared.browsers.clone();
            tokio::spawn(async move {
                let _ = browsers.handle_event(&bot_id, &event).await;
            });
        }
        "watch" => {
            let bot_id = packet.get("bot_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let on = packet.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
            let generation = shared.pause_gen.load(std::sync::atomic::Ordering::SeqCst);
            let paused = shared.settings.lock().await.paused;
            if on && paused {
                return;
            }
            let browsers = shared.browsers.clone();
            let shared3 = shared.clone();
            tokio::spawn(async move {
                if on {
                    let paused_now = shared3.settings.lock().await.paused;
                    let gen_now = shared3.pause_gen.load(std::sync::atomic::Ordering::SeqCst);
                    if paused_now || gen_now != generation {
                        return;
                    }
                }
                let _ = browsers.watch(&bot_id, on).await;
            });
        }
        _ => {}
    }
}
