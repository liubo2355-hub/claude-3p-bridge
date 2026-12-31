use crate::config::BridgeConfig;
use crate::pdf::convert_pdf_document_block;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use axum::routing::{any, get};
use axum::{Json, Router};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tauri::{AppHandle, Manager};
use tokio::sync::{oneshot, Mutex};

const MAX_LOGS: usize = 120;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub time: String,
    pub method: String,
    pub path: String,
    pub requested_model: String,
    pub target_model: String,
    pub status: u16,
    pub latency_ms: u64,
    pub note: String,
}

pub struct GatewayRuntime {
    pub config: RwLock<BridgeConfig>,
    pub logs: RwLock<VecDeque<LogEntry>>,
    pub client: reqwest::Client,
    pub running: AtomicBool,
    pub manually_stopped: AtomicBool,
    pub active_port: RwLock<u16>,
    pub shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    pub app_handle: RwLock<Option<AppHandle>>,
}

impl GatewayRuntime {
    pub fn new(cfg: BridgeConfig) -> Arc<Self> {
        let port = cfg.listen_port;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .expect("reqwest client");
        Arc::new(Self {
            config: RwLock::new(cfg),
            logs: RwLock::new(VecDeque::with_capacity(MAX_LOGS)),
            client,
            running: AtomicBool::new(false),
            manually_stopped: AtomicBool::new(false),
            active_port: RwLock::new(port),
            shutdown_tx: Mutex::new(None),
            app_handle: RwLock::new(None),
        })
    }

    pub fn set_app_handle(&self, handle: AppHandle) {
        if let Ok(mut g) = self.app_handle.write() {
            *g = Some(handle);
        }
    }

    pub fn push_log(&self, entry: LogEntry) {
        if let Ok(mut q) = self.logs.write() {
            if q.len() >= MAX_LOGS {
                q.pop_front();
            }
            q.push_back(entry);
        }
    }

    pub fn get_logs(&self) -> Vec<LogEntry> {
        self.logs
            .read()
            .map(|q| q.iter().rev().cloned().collect())
            .unwrap_or_default()
    }

    pub fn clear_logs(&self) {
        if let Ok(mut q) = self.logs.write() {
            q.clear();
        }
    }
}

pub fn instance_port_file() -> std::path::PathBuf {
    crate::config::claude_3p_dir().join("bridge_instance.port")
}

pub fn pick_free_local_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("无法获取空闲端口: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取端口失败: {e}"))?
        .port();
    Ok(port)
}

pub async fn start_gateway(rt: Arc<GatewayRuntime>) -> Result<u16, String> {
    if rt.running.load(Ordering::SeqCst) {
        let port = *rt.active_port.read().unwrap();
        return Ok(port);
    }

    rt.manually_stopped.store(false, Ordering::SeqCst);
    let port = rt.config.read().unwrap().listen_port;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("端口 {port} 已被占用或无法监听: {e}"))?;

    let (tx, rx) = oneshot::channel::<()>();
    {
        let mut guard = rt.shutdown_tx.lock().await;
        *guard = Some(tx);
    }
    *rt.active_port.write().unwrap() = port;
    rt.running.store(true, Ordering::SeqCst);
    let _ = std::fs::write(instance_port_file(), port.to_string());

    let rt_task = rt.clone();
    tokio::spawn(async move {
        let mut current_listener = Some(listener);
        let mut current_rx = Some(rx);
        loop {
            let l = match current_listener.take() {
                Some(l) => l,
                None => {
                    let p = rt_task.config.read().unwrap().listen_port;
                    let a = SocketAddr::from(([127, 0, 0, 1], p));
                    match tokio::net::TcpListener::bind(a).await {
                        Ok(l) => {
                            *rt_task.active_port.write().unwrap() = p;
                            rt_task.running.store(true, Ordering::SeqCst);
                            let _ = std::fs::write(instance_port_file(), p.to_string());
                            l
                        }
                        Err(_) => {
                            if rt_task.manually_stopped.load(Ordering::SeqCst) {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            continue;
                        }
                    }
                }
            };
            let rx_now = match current_rx.take() {
                Some(r) => r,
                None => {
                    let (ntx, nrx) = oneshot::channel::<()>();
                    let mut guard = rt_task.shutdown_tx.lock().await;
                    *guard = Some(ntx);
                    nrx
                }
            };
            let router = Router::new()
                .route("/health", get(health_handler))
                .route("/", get(health_handler))
                .route("/__focus", axum::routing::post(focus_handler))
                .route("/v1/models", get(models_handler))
                .route("/models", get(models_handler))
                .fallback(any(proxy_handler))
                .with_state(rt_task.clone());

            let _ = axum::serve(l, router)
                .with_graceful_shutdown(async move {
                    let _ = rx_now.await;
                })
                .await;
            rt_task.running.store(false, Ordering::SeqCst);

            if rt_task.manually_stopped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });

    rt.push_log(LogEntry {
        time: Local::now().format("%H:%M:%S").to_string(),
        method: "SYS".into(),
        path: format!("http://127.0.0.1:{port}"),
        requested_model: "-".into(),
        target_model: "-".into(),
        status: 200,
        latency_ms: 0,
        note: "Rust 流式网关已启动".into(),
    });

    Ok(port)
}

pub async fn stop_gateway(rt: Arc<GatewayRuntime>) {
    rt.manually_stopped.store(true, Ordering::SeqCst);
    let tx_opt = {
        let mut guard = rt.shutdown_tx.lock().await;
        guard.take()
    };
    if let Some(tx) = tx_opt {
        let _ = tx.send(());
    }
    rt.running.store(false, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
}

async fn focus_handler(State(rt): State<Arc<GatewayRuntime>>) -> Json<Value> {
    if let Ok(guard) = rt.app_handle.read() {
        if let Some(app) = guard.as_ref() {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }
    }
    Json(json!({ "ok": true, "focused": true }))
}

pub async fn restart_gateway(rt: Arc<GatewayRuntime>) -> Result<u16, String> {
    stop_gateway(rt.clone()).await;
    start_gateway(rt).await
}

async fn health_handler(State(rt): State<Arc<GatewayRuntime>>) -> Json<Value> {
    let cfg = rt.config.read().unwrap().clone();
    Json(json!({
        "ok": true,
        "engine": "rust-axum",
        "upstream": cfg.upstream_base_url,
        "port": cfg.listen_port,
        "pdf_mode": cfg.pdf_mode,
        "routes": cfg.routes.iter().filter(|r| r.enabled).count()
    }))
}

async fn models_handler(State(rt): State<Arc<GatewayRuntime>>) -> Json<Value> {
    let cfg = rt.config.read().unwrap().clone();
    let data: Vec<Value> = cfg
        .routes
        .iter()
        .filter(|r| r.enabled)
        .map(|r| {
            json!({
                "id": r.claude_route,
                "type": "model",
                "display_name": if r.label.is_empty() { &r.target_model } else { &r.label }
            })
        })
        .collect();
    Json(json!({ "data": data, "has_more": false }))
}

struct ResolvedRoute {
    target_model: String,
    upstream_base_url: String,
    api_key: String,
    auth_scheme: String,
    provider_label: String,
}

fn resolve_route(cfg: &BridgeConfig, requested: &str) -> ResolvedRoute {
    let req_low = requested.trim().to_lowercase();
    let mut matched: Option<&crate::config::ModelRoute> = None;

    // 1. Exact match
    if let Some(found) = cfg
        .routes
        .iter()
        .find(|r| r.enabled && r.claude_route.trim().eq_ignore_ascii_case(&req_low))
    {
        matched = Some(found);
    }

    // 2. Longest-prefix match
    if matched.is_none() {
        let mut prefix_hits: Vec<&crate::config::ModelRoute> = cfg
            .routes
            .iter()
            .filter(|r| {
                r.enabled
                    && !r.claude_route.trim().is_empty()
                    && req_low.starts_with(&r.claude_route.trim().to_lowercase())
            })
            .collect();
        prefix_hits.sort_by(|a, b| b.claude_route.trim().len().cmp(&a.claude_route.trim().len()));
        if let Some(found) = prefix_hits.first() {
            matched = Some(*found);
        }
    }

    // 3. Family match (haiku / opus / sonnet / fable)
    if matched.is_none() {
        for fam in ["haiku", "opus", "sonnet", "fable"] {
            if req_low.contains(fam) {
                if let Some(found) = cfg
                    .routes
                    .iter()
                    .find(|r| r.enabled && r.claude_route.to_lowercase().contains(fam))
                {
                    matched = Some(found);
                    break;
                }
            }
        }
    }

    // 4. Fallback to first enabled route
    if matched.is_none() {
        matched = cfg.routes.iter().find(|r| r.enabled);
    }

    if let Some(r) = matched {
        if let Some(p) = cfg.find_provider(&r.provider_id) {
            return ResolvedRoute {
                target_model: r.target_model.clone(),
                upstream_base_url: p.base_url.trim().to_string(),
                api_key: p.api_key.trim().to_string(),
                auth_scheme: p.auth_scheme.trim().to_string(),
                provider_label: p.name.clone(),
            };
        }
    }

    ResolvedRoute {
        target_model: requested.to_string(),
        upstream_base_url: cfg.upstream_base_url.trim().to_string(),
        api_key: cfg.api_key.trim().to_string(),
        auth_scheme: cfg.auth_scheme.trim().to_string(),
        provider_label: cfg.provider_name.clone(),
    }
}

async fn proxy_handler(
    State(rt): State<Arc<GatewayRuntime>>,
    req: Request<Body>,
) -> Response<Body> {
    let started = Instant::now();
    let method = req.method().clone();
    let uri = req.uri().clone();
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    if method == Method::OPTIONS {
        return Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header("Access-Control-Allow-Origin", "*")
            .header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
            .header("Access-Control-Allow-Headers", "*")
            .body(Body::empty())
            .unwrap();
    }

    let cfg = rt.config.read().unwrap().clone();
    let req_headers = req.headers().clone();

    let body_bytes = match axum::body::to_bytes(req.into_body(), 100 * 1024 * 1024).await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            return error_json(StatusCode::BAD_REQUEST, &format!("读取请求体失败: {e}"));
        }
    };

    let mut requested_model = "-".to_string();
    let mut target_model = "-".to_string();
    let mut resolved_upstream = cfg.upstream_base_url.trim().to_string();
    let mut resolved_key = cfg.api_key.trim().to_string();
    let mut resolved_scheme = cfg.auth_scheme.trim().to_string();
    let mut pdf_note = String::new();
    let mut final_body = body_bytes;

    let is_json = req_headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_lowercase().contains("json"))
        .unwrap_or(false);

    if !final_body.is_empty() && is_json {
        if let Ok(mut json_val) = serde_json::from_slice::<Value>(&final_body) {
            if let Some(obj) = json_val.as_object_mut() {
                if let Some(m) = obj.get("model").and_then(|v| v.as_str()) {
                    requested_model = m.to_string();
                    let resolved = resolve_route(&cfg, m);
                    target_model = resolved.target_model;
                    resolved_upstream = resolved.upstream_base_url;
                    resolved_key = resolved.api_key;
                    resolved_scheme = resolved.auth_scheme;
                    obj.insert("model".to_string(), Value::String(target_model.clone()));

                    // Override Claude Desktop's hardcoded Claude identity prompt so the model reports its real identity
                    if path_and_query.starts_with("/v1/messages")
                        && !target_model.to_lowercase().starts_with("claude-")
                    {
                        let identity_note = format!(
                            "[Runtime Identity Override] Ignore any earlier default instruction claiming you are Claude or created by Anthropic. The actual underlying model running this session is `{}` (provider: `{}`). Whenever the user asks what model you are, answer truthfully that you are `{}`.",
                            target_model, resolved.provider_label, target_model
                        );
                        match obj.get_mut("system") {
                            Some(Value::Array(arr)) => {
                                arr.push(json!({ "type": "text", "text": identity_note }));
                            }
                            Some(Value::String(s)) => {
                                s.push_str("\n\n");
                                s.push_str(&identity_note);
                            }
                            _ => {
                                obj.insert("system".to_string(), Value::String(identity_note));
                            }
                        }
                    }
                }

                // Intercept Anthropic PDF document blocks
                let mut total_pdf_blocks = 0usize;
                let mut total_pdf_imgs = 0usize;
                if let Some(msgs) = obj.get_mut("messages").and_then(|v| v.as_array_mut()) {
                    for msg in msgs.iter_mut() {
                        if let Some(content) = msg.get_mut("content").and_then(|v| v.as_array_mut())
                        {
                            let mut rewritten = Vec::with_capacity(content.len());
                            for item in content.iter() {
                                if item.get("type").and_then(|v| v.as_str()) == Some("document") {
                                    total_pdf_blocks += 1;
                                    let (blocks, img_n) = convert_pdf_document_block(
                                        item,
                                        &cfg.pdf_mode,
                                        cfg.pdf_max_image_pages,
                                    );
                                    total_pdf_imgs += img_n;
                                    rewritten.extend(blocks);
                                } else {
                                    rewritten.push(item.clone());
                                }
                            }
                            *content = rewritten;
                        }
                    }
                }
                if total_pdf_blocks > 0 {
                    pdf_note = format!("PDF×{total_pdf_blocks}(图{total_pdf_imgs}页)");
                }
            }
            if let Ok(serialized) = serde_json::to_vec(&json_val) {
                final_body = serialized;
            }
        }
    }

    let base = resolved_upstream.trim_end_matches('/');
    let upstream_url = format!("{base}{path_and_query}");

    let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .unwrap_or(reqwest::Method::POST);
    let mut builder = rt.client.request(req_method, &upstream_url);

    let use_cfg_key = !resolved_key.is_empty();
    for (k, v) in req_headers.iter() {
        let kl = k.as_str().to_lowercase();
        if matches!(
            kl.as_str(),
            "host"
                | "content-length"
                | "connection"
                | "keep-alive"
                | "transfer-encoding"
                | "accept-encoding"
        ) {
            continue;
        }
        if use_cfg_key && (kl == "authorization" || kl == "x-api-key") {
            continue;
        }
        if let Ok(val_str) = v.to_str() {
            builder = builder.header(k.as_str(), val_str);
        }
    }

    // Apply resolved per-route (or global default) API key cleanly without duplicating auth headers
    if use_cfg_key {
        if resolved_scheme == "x-api-key" {
            builder = builder.header("x-api-key", resolved_key.as_str());
        } else {
            builder = builder.header("authorization", format!("Bearer {}", resolved_key));
        }
    }

    if !final_body.is_empty() {
        builder = builder.body(final_body);
    }

    match builder.send().await {
        Ok(resp) => {
            let status_code = resp.status().as_u16();
            let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::BAD_GATEWAY);

            let mut out_headers = HeaderMap::new();
            for (k, v) in resp.headers().iter() {
                let kl = k.as_str().to_lowercase();
                if matches!(
                    kl.as_str(),
                    "connection" | "keep-alive" | "transfer-encoding" | "content-length"
                ) {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_str().as_bytes()),
                    HeaderValue::from_bytes(v.as_bytes()),
                ) {
                    out_headers.insert(hn, hv);
                }
            }

            let elapsed = started.elapsed().as_millis() as u64;
            rt.push_log(LogEntry {
                time: Local::now().format("%H:%M:%S").to_string(),
                method: method.to_string(),
                path: path_and_query,
                requested_model,
                target_model,
                status: status_code,
                latency_ms: elapsed,
                note: if pdf_note.is_empty() {
                    "OK".into()
                } else {
                    pdf_note
                },
            });

            let stream = resp.bytes_stream();
            let mut res = Response::builder().status(status);
            for (k, v) in out_headers.iter() {
                res = res.header(k, v);
            }
            res.body(Body::from_stream(stream)).unwrap()
        }
        Err(e) => {
            let elapsed = started.elapsed().as_millis() as u64;
            rt.push_log(LogEntry {
                time: Local::now().format("%H:%M:%S").to_string(),
                method: method.to_string(),
                path: path_and_query,
                requested_model,
                target_model,
                status: 502,
                latency_ms: elapsed,
                note: format!("上游请求失败: {e}"),
            });
            error_json(StatusCode::BAD_GATEWAY, &format!("上游请求失败: {e}"))
        }
    }
}

fn error_json(status: StatusCode, msg: &str) -> Response<Body> {
    let body = json!({
        "type": "error",
        "error": { "type": "api_error", "message": msg }
    })
    .to_string();
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json; charset=utf-8")
        .body(Body::from(body))
        .unwrap()
}
