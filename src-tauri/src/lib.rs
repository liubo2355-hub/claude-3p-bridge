mod config;
mod gateway;
mod openai_compat;
mod pdf;

use config::{
    apply_to_claude_desktop, is_autostart_enabled, is_claude_desktop_running, load_config,
    restart_claude_desktop, save_config, set_autostart, BridgeConfig,
};
use gateway::{
    instance_port_file, is_port_available, pick_free_local_port, restart_gateway, start_gateway,
    stop_gateway, GatewayRuntime, LogEntry,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, State, WindowEvent};

struct AppState {
    rt: Arc<GatewayRuntime>,
}

#[derive(Serialize)]
struct UiStateSnapshot {
    config: BridgeConfig,
    gateway_running: bool,
    active_port: u16,
    claude_running: bool,
    autostart: bool,
    total_requests: u64,
    total_input_tokens: u64,
    total_output_tokens: u64,
    logs: Vec<LogEntry>,
}

#[tauri::command]
fn get_state(state: State<AppState>) -> UiStateSnapshot {
    let cfg = state.rt.config.read().unwrap().clone();
    let active_port = *state.rt.active_port.read().unwrap();
    UiStateSnapshot {
        config: cfg,
        gateway_running: state.rt.running.load(Ordering::SeqCst),
        active_port,
        claude_running: is_claude_desktop_running(),
        autostart: is_autostart_enabled(),
        total_requests: state.rt.total_requests.load(Ordering::Relaxed),
        total_input_tokens: state.rt.total_input_tokens.load(Ordering::Relaxed),
        total_output_tokens: state.rt.total_output_tokens.load(Ordering::Relaxed),
        logs: state.rt.get_logs(),
    }
}

#[tauri::command]
async fn save_and_reload(
    state: State<'_, AppState>,
    new_config: BridgeConfig,
) -> Result<String, String> {
    let old_port = state.rt.config.read().unwrap().listen_port;
    save_config(&new_config)?;
    {
        let mut guard = state.rt.config.write().unwrap();
        *guard = new_config.clone();
    }
    if old_port != new_config.listen_port || !state.rt.running.load(Ordering::SeqCst) {
        let p = restart_gateway(state.rt.clone()).await?;
        Ok(format!("配置已保存，Rust 网关已重启在端口 {p}"))
    } else {
        Ok("配置已保存并热生效（无需重启网关）".to_string())
    }
}

#[tauri::command]
async fn apply_to_claude(
    state: State<'_, AppState>,
    new_config: BridgeConfig,
    restart_app: bool,
) -> Result<String, String> {
    save_config(&new_config)?;
    {
        let mut guard = state.rt.config.write().unwrap();
        *guard = new_config.clone();
    }
    let _ = restart_gateway(state.rt.clone()).await?;
    let mut msg = apply_to_claude_desktop(&new_config)?;
    if restart_app {
        let r = restart_claude_desktop()?;
        msg = format!("{msg}；{r}");
    }
    Ok(msg)
}

#[tauri::command]
fn restart_claude_only() -> Result<String, String> {
    restart_claude_desktop()
}

#[tauri::command]
async fn toggle_gateway(state: State<'_, AppState>, enable: bool) -> Result<bool, String> {
    if enable {
        start_gateway(state.rt.clone()).await?;
        Ok(true)
    } else {
        stop_gateway(state.rt.clone()).await;
        Ok(false)
    }
}

#[tauri::command]
fn toggle_autostart(enable: bool) -> Result<bool, String> {
    set_autostart(enable)
}

#[tauri::command]
fn clear_logs(state: State<AppState>) {
    state.rt.clear_logs();
}

#[tauri::command]
fn pick_free_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("无法获取空闲端口: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取端口失败: {e}"))?
        .port();
    Ok(port)
}

#[tauri::command]
async fn fetch_upstream_models(
    upstream_base_url: String,
    api_key: String,
) -> Result<Vec<String>, String> {
    let base = upstream_base_url.trim().trim_end_matches('/');
    // Convert .../anthropic -> .../v1/models
    let root = base.strip_suffix("/anthropic").unwrap_or(base);
    let url = format!("{root}/v1/models");

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()
        .map_err(|e| e.to_string())?;

    let resp = client
        .get(&url)
        .header("Authorization", format!("Bearer {}", api_key.trim()))
        .send()
        .await
        .map_err(|e| format!("拉取模型列表失败: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("HTTP {}（请检查 Base URL 或 API Key）", resp.status()));
    }

    let val: Value = resp.json().await.map_err(|e| format!("解析响应失败: {e}"))?;
    let mut ids: Vec<String> = val
        .get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("id").and_then(|i| i.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    Ok(ids)
}

#[tauri::command]
async fn test_connection(
    upstream_base_url: String,
    api_key: String,
    auth_scheme: String,
    target_model: String,
    api_format: Option<String>,
) -> Result<String, String> {
    let started = std::time::Instant::now();
    let base = upstream_base_url.trim().trim_end_matches('/');
    let fmt = api_format
        .unwrap_or_else(|| "anthropic".to_string())
        .to_lowercase();

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;

    if fmt == "openai" {
        let url = if base.ends_with("/chat/completions") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/chat/completions")
        } else {
            format!("{base}/v1/chat/completions")
        };
        let body = json!({
            "model": target_model.trim(),
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "Reply OK"}]
        });
        let mut req = client.post(&url).header("content-type", "application/json").json(&body);
        if !api_key.trim().is_empty() {
            req = req.header("Authorization", format!("Bearer {}", api_key.trim()));
        }
        let resp = req.send().await.map_err(|e| format!("连接失败: {e}"))?;
        let status = resp.status();
        let ms = started.elapsed().as_millis();
        if !status.is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("HTTP {status} ({ms}ms): {}", &txt[..txt.len().min(200)]));
        }
        let val: Value = resp.json().await.map_err(|e| format!("JSON 解析失败: {e}"))?;
        let model_ret = val.get("model").and_then(|v| v.as_str()).unwrap_or(target_model.as_str());
        return Ok(format!("OpenAI 接口连通成功！模型：{model_ret}（{ms}ms）"));
    }

    let url = format!("{base}/v1/messages");
    let body = json!({
        "model": target_model.trim(),
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "Reply OK"}]
    });

    let mut req = client
        .post(&url)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .json(&body);

    if auth_scheme == "x-api-key" {
        req = req.header("x-api-key", api_key.trim());
    } else {
        req = req.header("Authorization", format!("Bearer {}", api_key.trim()));
    }

    let resp = req.send().await.map_err(|e| format!("连接失败: {e}"))?;
    let status = resp.status();
    let ms = started.elapsed().as_millis();
    if !status.is_success() {
        let txt = resp.text().await.unwrap_or_default();
        return Err(format!("HTTP {status} ({ms}ms): {}", &txt[..txt.len().min(200)]));
    }
    let val: Value = resp.json().await.map_err(|e| format!("JSON 解析失败: {e}"))?;
    let model_ret = val
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or(target_model.as_str());
    Ok(format!("连通成功！返回模型：{model_ret}（耗时 {ms}ms）"))
}

fn try_focus_existing_instance() -> bool {
    let port_str = match std::fs::read_to_string(instance_port_file()) {
        Ok(s) => s.trim().to_string(),
        Err(_) => return false,
    };
    let port: u16 = match port_str.parse() {
        Ok(p) if p >= 1024 => p,
        _ => return false,
    };
    // Quick synchronous HTTP POST to /__focus on the already-running instance
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(350)) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let req = format!(
        "POST /__focus HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 128];
    if let Ok(n) = stream.read(&mut buf) {
        let resp = String::from_utf8_lossy(&buf[..n]);
        return resp.contains("200");
    }
    false
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 1. Single-instance guard: if already running, wake up existing window and exit immediately
    if try_focus_existing_instance() {
        return;
    }

    // 2. Smart port reuse: keep previous port if free (zero Claude Desktop disconnect);
    //    only pick a new free port if occupied, and auto-sync + restart Claude Desktop if changed.
    let mut cfg = load_config();
    if !is_port_available(cfg.listen_port) {
        if let Ok(free_port) = pick_free_local_port() {
            cfg.listen_port = free_port;
            let _ = save_config(&cfg);
            let _ = apply_to_claude_desktop(&cfg);
            if is_claude_desktop_running() {
                let _ = restart_claude_desktop();
            }
        }
    }

    let tray_port = cfg.listen_port;
    let tray_provider = cfg.provider_name.clone();
    let rt = GatewayRuntime::new(cfg);
    let rt_boot = rt.clone();
    let start_minimized = std::env::args().any(|a| a == "--minimized");

    tauri::Builder::default()
        .manage(AppState { rt })
        .setup(move |app| {
            rt_boot.set_app_handle(app.handle().clone());
            // Start Rust Axum gateway immediately on app boot
            let rt_bg = rt_boot.clone();
            tauri::async_runtime::spawn(async move {
                let _ = start_gateway(rt_bg).await;
            });

            // Build native system tray with live port & provider status
            let status_i = MenuItem::with_id(
                app,
                "status_info",
                format!("网关 127.0.0.1:{tray_port} · {tray_provider}"),
                false,
                None::<&str>,
            )?;
            let show_i = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let restart_i =
                MenuItem::with_id(app, "restart_claude", "重启 Claude Desktop", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "彻底退出（停止网关）", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&status_i, &show_i, &restart_i, &quit_i])?;

            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("Claude 3P Bridge (Rust 内核运行中)")
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "restart_claude" => {
                        let _ = restart_claude_desktop();
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        if let Some(w) = tray.app_handle().get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                })
                .build(app)?;

            if start_minimized {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // Minimize to system tray on close so the local gateway keeps serving Claude Desktop
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            save_and_reload,
            apply_to_claude,
            restart_claude_only,
            toggle_gateway,
            toggle_autostart,
            clear_logs,
            pick_free_port,
            fetch_upstream_models,
            test_connection
        ])
        .run(tauri::generate_context!())
        .expect("error while running Claude 3P Bridge");
}
