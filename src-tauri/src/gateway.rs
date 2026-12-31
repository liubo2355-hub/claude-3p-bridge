use crate::config::BridgeConfig;
use crate::openai_compat::{anthropic_to_openai_request, openai_to_anthropic_response, sse_event};
use crate::pdf::convert_pdf_document_block;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use chrono::Local;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tauri::{AppHandle, Manager};
use tokio::sync::{oneshot, Mutex};

const MAX_LOGS: usize = 150;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub time: String,
    pub method: String,
    pub path: String,
    pub requested_model: String,
    pub target_model: String,
    pub status: u16,
    pub latency_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub note: String,
}

pub struct GatewayRuntime {
    pub config: RwLock<BridgeConfig>,
    pub logs: RwLock<VecDeque<LogEntry>>,
    pub client: reqwest::Client,
    pub running: AtomicBool,
    pub manually_stopped: AtomicBool,
    pub active_port: RwLock<u16>,
    pub total_requests: AtomicU64,
    pub total_input_tokens: AtomicU64,
    pub total_output_tokens: AtomicU64,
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
            total_requests: AtomicU64::new(0),
            total_input_tokens: AtomicU64::new(0),
            total_output_tokens: AtomicU64::new(0),
            shutdown_tx: Mutex::new(None),
            app_handle: RwLock::new(None),
        })
    }

    pub fn set_app_handle(&self, handle: AppHandle) {
        if let Ok(mut g) = self.app_handle.write() {
            *g = Some(handle);
        }
    }

    pub fn record_tokens(&self, in_tok: u64, out_tok: u64) {
        if in_tok > 0 {
            self.total_input_tokens.fetch_add(in_tok, Ordering::Relaxed);
        }
        if out_tok > 0 {
            self.total_output_tokens.fetch_add(out_tok, Ordering::Relaxed);
        }
    }

    pub fn push_log(&self, entry: LogEntry) {
        if entry.method != "SYS" {
            self.total_requests.fetch_add(1, Ordering::Relaxed);
        }
        self.record_tokens(entry.input_tokens, entry.output_tokens);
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
        self.total_requests.store(0, Ordering::Relaxed);
        self.total_input_tokens.store(0, Ordering::Relaxed);
        self.total_output_tokens.store(0, Ordering::Relaxed);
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

pub fn is_port_available(port: u16) -> bool {
    if port < 1024 {
        return false;
    }
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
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
                .route("/__focus", post(focus_handler))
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
        input_tokens: 0,
        output_tokens: 0,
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

pub async fn restart_gateway(rt: Arc<GatewayRuntime>) -> Result<u16, String> {
    stop_gateway(rt.clone()).await;
    start_gateway(rt).await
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

async fn health_handler(State(rt): State<Arc<GatewayRuntime>>) -> Json<Value> {
    let cfg = rt.config.read().unwrap().clone();
    Json(json!({
        "ok": true,
        "engine": "rust-axum",
        "upstream": cfg.upstream_base_url,
        "port": cfg.listen_port,
        "pdf_mode": cfg.pdf_mode,
        "routes": cfg.routes.iter().filter(|r| r.enabled).count(),
        "total_requests": rt.total_requests.load(Ordering::Relaxed),
        "total_input_tokens": rt.total_input_tokens.load(Ordering::Relaxed),
        "total_output_tokens": rt.total_output_tokens.load(Ordering::Relaxed),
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
    api_format: String, // "anthropic" | "openai"
    provider_label: String,
}

fn resolve_route(cfg: &BridgeConfig, requested: &str) -> ResolvedRoute {
    let req_low = requested.trim().to_lowercase();
    let mut matched: Option<&crate::config::ModelRoute> = None;

    if let Some(found) = cfg
        .routes
        .iter()
        .find(|r| r.enabled && r.claude_route.trim().eq_ignore_ascii_case(&req_low))
    {
        matched = Some(found);
    }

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
                api_format: if p.api_format.trim().is_empty() {
                    "anthropic".to_string()
                } else {
                    p.api_format.trim().to_lowercase()
                },
                provider_label: p.name.clone(),
            };
        }
    }

    ResolvedRoute {
        target_model: requested.to_string(),
        upstream_base_url: cfg.upstream_base_url.trim().to_string(),
        api_key: cfg.api_key.trim().to_string(),
        auth_scheme: cfg.auth_scheme.trim().to_string(),
        api_format: "anthropic".to_string(),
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
    let mut resolved_format = "anthropic".to_string();
    let mut pdf_note = String::new();
    let mut parsed_json: Option<Value> = None;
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
                    resolved_format = resolved.api_format;
                    obj.insert("model".to_string(), Value::String(target_model.clone()));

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
            parsed_json = Some(json_val);
        }
    }

    // OpenAI-compatible protocol bridge for `/v1/messages`
    if resolved_format == "openai" && path_and_query.starts_with("/v1/messages") {
        if path_and_query.contains("count_tokens") {
            let est = (final_body.len() / 4).max(1);
            return Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/json")
                .body(Body::from(json!({ "input_tokens": est }).to_string()))
                .unwrap();
        }
        if let Some(anth_req) = parsed_json {
            return handle_openai_compat(
                rt,
                anth_req,
                &resolved_upstream,
                &resolved_key,
                &requested_model,
                &target_model,
                &path_and_query,
                &pdf_note,
                started,
            )
            .await;
        }
    }

    // Standard Anthropic passthrough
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

    if use_cfg_key {
        if resolved_scheme == "x-api-key" {
            builder = builder.header("x-api-key", resolved_key.as_str());
        } else {
            builder = builder.header("authorization", format!("Bearer {}", resolved_key));
        }
    }

    if !final_body.is_empty() {
        builder = builder.body(final_body.clone());
    }

    let mut resp_res = builder.send().await;

    // Auto-fallback: if upstream returns 400 and request had `thinking` or `output_config`
    // (e.g. Claude Desktop's health probe sending `thinking: {type: "disabled"}` to kimi-k2.7-code),
    // strip those optional fields and retry once transparently.
    if let Ok(ref r) = resp_res {
        if r.status() == reqwest::StatusCode::BAD_REQUEST {
            if let Some(mut retry_val) = parsed_json.clone() {
                if let Some(obj) = retry_val.as_object_mut() {
                    let had_opt = obj.remove("thinking").is_some()
                        | obj.remove("output_config").is_some();
                    if had_opt {
                        if let Ok(retry_bytes) = serde_json::to_vec(&retry_val) {
                            let rm = reqwest::Method::from_bytes(method.as_str().as_bytes())
                                .unwrap_or(reqwest::Method::POST);
                            let mut rb = rt.client.request(rm, &upstream_url);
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
                                    rb = rb.header(k.as_str(), val_str);
                                }
                            }
                            if use_cfg_key {
                                if resolved_scheme == "x-api-key" {
                                    rb = rb.header("x-api-key", resolved_key.as_str());
                                } else {
                                    rb = rb.header("authorization", format!("Bearer {}", resolved_key));
                                }
                            }
                            resp_res = rb.body(retry_bytes).send().await;
                        }
                    }
                }
            }
        }
    }

    match resp_res {
        Ok(resp) => {
            let status_code = resp.status().as_u16();
            let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::BAD_GATEWAY);
            let is_sse = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_lowercase().contains("text/event-stream"))
                .unwrap_or(false);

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

            if !is_sse {
                let bytes = resp.bytes().await.unwrap_or_default();
                let (in_tok, out_tok) = extract_anthropic_usage(&bytes);
                let elapsed = started.elapsed().as_millis() as u64;
                rt.push_log(LogEntry {
                    time: Local::now().format("%H:%M:%S").to_string(),
                    method: method.to_string(),
                    path: path_and_query,
                    requested_model,
                    target_model,
                    status: status_code,
                    latency_ms: elapsed,
                    input_tokens: in_tok,
                    output_tokens: out_tok,
                    note: if pdf_note.is_empty() { "OK".into() } else { pdf_note },
                });
                let mut res = Response::builder().status(status);
                for (k, v) in out_headers.iter() {
                    res = res.header(k, v);
                }
                return res.body(Body::from(bytes)).unwrap();
            }

            // Streaming SSE: zero-buffering tap to record token usage asynchronously
            let elapsed = started.elapsed().as_millis() as u64;
            rt.push_log(LogEntry {
                time: Local::now().format("%H:%M:%S").to_string(),
                method: method.to_string(),
                path: path_and_query,
                requested_model,
                target_model,
                status: status_code,
                latency_ms: elapsed,
                input_tokens: 0,
                output_tokens: 0,
                note: if pdf_note.is_empty() { "SSE".into() } else { pdf_note },
            });

            let rt_tap = rt.clone();
            let tapped = resp.bytes_stream().map(move |chunk_res| {
                if let Ok(ref b) = chunk_res {
                    let (it, ot) = scan_sse_usage_chunk(b);
                    if it > 0 || ot > 0 {
                        rt_tap.record_tokens(it, ot);
                    }
                }
                chunk_res
            });

            let mut res = Response::builder().status(status);
            for (k, v) in out_headers.iter() {
                res = res.header(k, v);
            }
            res.body(Body::from_stream(tapped)).unwrap()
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
                input_tokens: 0,
                output_tokens: 0,
                note: format!("上游请求失败: {e}"),
            });
            error_json(StatusCode::BAD_GATEWAY, &format!("上游请求失败: {e}"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_openai_compat(
    rt: Arc<GatewayRuntime>,
    anth_req: Value,
    upstream_base: &str,
    api_key: &str,
    requested_model: &str,
    target_model: &str,
    path_and_query: &str,
    pdf_note: &str,
    started: Instant,
) -> Response<Body> {
    let is_stream = anth_req
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let oai_req = anthropic_to_openai_request(&anth_req, target_model);

    let base = upstream_base.trim_end_matches('/');
    let url = if base.ends_with("/chat/completions") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    };

    let mut req = rt
        .client
        .post(&url)
        .header("content-type", "application/json")
        .json(&oai_req);
    if !api_key.is_empty() {
        req = req.header("authorization", format!("Bearer {api_key}"));
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            let elapsed = started.elapsed().as_millis() as u64;
            rt.push_log(LogEntry {
                time: Local::now().format("%H:%M:%S").to_string(),
                method: "POST".into(),
                path: path_and_query.to_string(),
                requested_model: requested_model.to_string(),
                target_model: target_model.to_string(),
                status: 502,
                latency_ms: elapsed,
                input_tokens: 0,
                output_tokens: 0,
                note: format!("OpenAI 上游失败: {e}"),
            });
            return error_json(StatusCode::BAD_GATEWAY, &format!("OpenAI 上游失败: {e}"));
        }
    };

    let status_code = resp.status().as_u16();
    if !resp.status().is_success() {
        let err_txt = resp.text().await.unwrap_or_default();
        let elapsed = started.elapsed().as_millis() as u64;
        rt.push_log(LogEntry {
            time: Local::now().format("%H:%M:%S").to_string(),
            method: "POST".into(),
            path: path_and_query.to_string(),
            requested_model: requested_model.to_string(),
            target_model: target_model.to_string(),
            status: status_code,
            latency_ms: elapsed,
            input_tokens: 0,
            output_tokens: 0,
            note: "OpenAI 上游错误".into(),
        });
        return error_json(
            StatusCode::from_u16(status_code).unwrap_or(StatusCode::BAD_GATEWAY),
            &err_txt[..err_txt.len().min(400)],
        );
    }

    if !is_stream {
        let oai_val: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => return error_json(StatusCode::BAD_GATEWAY, &format!("解析 OpenAI 响应失败: {e}")),
        };
        let (anth_val, in_tok, out_tok) = openai_to_anthropic_response(&oai_val, target_model);
        let elapsed = started.elapsed().as_millis() as u64;
        rt.push_log(LogEntry {
            time: Local::now().format("%H:%M:%S").to_string(),
            method: "POST".into(),
            path: path_and_query.to_string(),
            requested_model: requested_model.to_string(),
            target_model: target_model.to_string(),
            status: 200,
            latency_ms: elapsed,
            input_tokens: in_tok,
            output_tokens: out_tok,
            note: if pdf_note.is_empty() { "OpenAI→Anthropic".into() } else { format!("OAI|{pdf_note}") },
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json; charset=utf-8")
            .body(Body::from(anth_val.to_string()))
            .unwrap();
    }

    // Streaming OpenAI SSE -> Anthropic SSE
    let elapsed = started.elapsed().as_millis() as u64;
    rt.push_log(LogEntry {
        time: Local::now().format("%H:%M:%S").to_string(),
        method: "POST".into(),
        path: path_and_query.to_string(),
        requested_model: requested_model.to_string(),
        target_model: target_model.to_string(),
        status: 200,
        latency_ms: elapsed,
        input_tokens: 0,
        output_tokens: 0,
        note: if pdf_note.is_empty() { "OAI-SSE".into() } else { format!("OAI-SSE|{pdf_note}") },
    });

    let model_name = target_model.to_string();
    let rt_tap = rt.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<String, std::io::Error>>(32);

    tokio::spawn(async move {
        let mut upstream = resp.bytes_stream();
        let mut buf = String::new();
        let mut started_msg = false;
        let mut cur_block_idx: usize = 0;
        let mut cur_block_type: Option<&'static str> = None; // "thinking" | "text"
        let mut total_in: u64 = 0;
        let mut total_out: u64 = 0;

        let send_ev = |tx: &tokio::sync::mpsc::Sender<Result<String, std::io::Error>>,
                       name: &str,
                       val: Value| {
            let s = sse_event(name, &val);
            let tx_c = tx.clone();
            async move {
                let _ = tx_c.send(Ok(s)).await;
            }
        };

        while let Some(chunk_res) = upstream.next().await {
            let bytes = match chunk_res {
                Ok(b) => b,
                Err(_) => break,
            };
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(nl) = buf.find('\n') {
                let line = buf[..nl].trim().to_string();
                buf.drain(..=nl);
                if !line.starts_with("data:") {
                    continue;
                }
                let data_str = line["data:".len()..].trim();
                if data_str == "[DONE]" {
                    continue;
                }
                let v: Value = match serde_json::from_str(data_str) {
                    Ok(val) => val,
                    Err(_) => continue,
                };

                if let Some(u) = v.get("usage") {
                    if let Some(pt) = u.get("prompt_tokens").and_then(|x| x.as_u64()) {
                        total_in = pt;
                    }
                    if let Some(ct) = u.get("completion_tokens").and_then(|x| x.as_u64()) {
                        total_out = ct;
                    }
                }

                if !started_msg {
                    started_msg = true;
                    let msg_id = v.get("id").and_then(|x| x.as_str()).unwrap_or("msg_oai_stream");
                    send_ev(
                        &tx,
                        "message_start",
                        json!({
                            "type": "message_start",
                            "message": {
                                "id": msg_id,
                                "type": "message",
                                "role": "assistant",
                                "model": model_name,
                                "content": [],
                                "stop_reason": null,
                                "stop_sequence": null,
                                "usage": { "input_tokens": total_in, "output_tokens": 0 }
                            }
                        }),
                    )
                    .await;
                }

                let delta = v
                    .get("choices")
                    .and_then(|c| c.as_array())
                    .and_then(|a| a.first())
                    .and_then(|c| c.get("delta"));

                if let Some(d) = delta {
                    if let Some(reasoning) = d.get("reasoning_content").and_then(|x| x.as_str()) {
                        if !reasoning.is_empty() {
                            if cur_block_type != Some("thinking") {
                                if cur_block_type.is_some() {
                                    send_ev(&tx, "content_block_stop", json!({"type":"content_block_stop","index": cur_block_idx})).await;
                                    cur_block_idx += 1;
                                }
                                cur_block_type = Some("thinking");
                                send_ev(&tx, "content_block_start", json!({"type":"content_block_start","index": cur_block_idx,"content_block":{"type":"thinking","thinking":""}})).await;
                            }
                            send_ev(&tx, "content_block_delta", json!({"type":"content_block_delta","index": cur_block_idx,"delta":{"type":"thinking_delta","thinking": reasoning}})).await;
                        }
                    }
                    if let Some(text) = d.get("content").and_then(|x| x.as_str()) {
                        if !text.is_empty() {
                            if cur_block_type != Some("text") {
                                if cur_block_type.is_some() {
                                    send_ev(&tx, "content_block_stop", json!({"type":"content_block_stop","index": cur_block_idx})).await;
                                    cur_block_idx += 1;
                                }
                                cur_block_type = Some("text");
                                send_ev(&tx, "content_block_start", json!({"type":"content_block_start","index": cur_block_idx,"content_block":{"type":"text","text":""}})).await;
                            }
                            send_ev(&tx, "content_block_delta", json!({"type":"content_block_delta","index": cur_block_idx,"delta":{"type":"text_delta","text": text}})).await;
                        }
                    }
                }
            }
        }

        if cur_block_type.is_some() {
            send_ev(&tx, "content_block_stop", json!({"type":"content_block_stop","index": cur_block_idx})).await;
        }
        send_ev(
            &tx,
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn", "stop_sequence": null },
                "usage": { "output_tokens": total_out }
            }),
        )
        .await;
        send_ev(&tx, "message_stop", json!({ "type": "message_stop" })).await;
        rt_tap.record_tokens(total_in, total_out);
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|item| (item, rx))
    });

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream; charset=utf-8")
        .header("Cache-Control", "no-cache")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn extract_anthropic_usage(bytes: &[u8]) -> (u64, u64) {
    if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
        if let Some(u) = v.get("usage") {
            let i = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let o = u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            return (i, o);
        }
    }
    (0, 0)
}

fn scan_sse_usage_chunk(bytes: &[u8]) -> (u64, u64) {
    let s = String::from_utf8_lossy(bytes);
    let mut in_t = 0u64;
    let mut out_t = 0u64;
    for line in s.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("data:") {
            continue;
        }
        let payload = trimmed["data:".len()..].trim();
        if !payload.contains("usage") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(payload) {
            if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                in_t += u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            }
            if let Some(u) = v.get("usage") {
                out_t += u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            }
        }
    }
    (in_t, out_t)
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
