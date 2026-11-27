use anyhow::Result;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use qrcode::render::svg;
use qrcode::{EcLevel, QrCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Notify};
use tokio_rustls::TlsAcceptor;
use tower_http::cors::CorsLayer;

use crate::{capture, config, input, telegram, tls, tunnel, windows_api};

// ── Live Snapshot / Log Types for Desktop GUI ────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub ts: String,
    pub level: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSnapshot {
    pub hostname: String,
    pub local_ip: String,
    pub port: u16,
    pub local_http_url: String,
    pub local_https_url: String,
    pub cloudflare_url: Option<String>,
    pub cloudflare_status: String,
    pub pin: String,
    pub fps: u32,
    pub jpeg_quality: u32,
    pub typing_speed_factor: f64,
    pub keyboard_profile: String,
    pub telegram_bot_token: String,
    pub telegram_chat_id: String,
    pub interception_ok: bool,
    pub ws_clients: usize,
    pub streaming: bool,
    pub keylog_active: bool,
    pub current_monitor: usize,
    pub monitors: Vec<capture::MonitorInfo>,
    pub screen_width: i32,
    pub screen_height: i32,
    pub qr_lan_svg: String,
    pub qr_wan_svg: Option<String>,
    pub autostart: bool,
    pub logs: Vec<LogEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuiConfigPatch {
    pub port: Option<u16>,
    pub pin: Option<String>,
    pub fps: Option<u32>,
    pub jpeg_quality: Option<u32>,
    pub typing_speed_factor: Option<f64>,
    pub keyboard_profile: Option<String>,
    pub telegram_bot_token: Option<String>,
    pub telegram_chat_id: Option<String>,
}

// ── Shared application state ─────────────────────────────────────────────────

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<config::Config>>,
    pub config_path: PathBuf,
    pub base_dir: PathBuf,
    pub current_monitor: Arc<AtomicUsize>,
    pub last_frame: Arc<Mutex<Option<Arc<Vec<u8>>>>>,
    pub frame_tx: watch::Sender<(u64, Option<Arc<Vec<u8>>>)>,
    pub frame_seq: Arc<AtomicU64>,
    pub streaming: Arc<AtomicBool>,
    pub force_frame: Arc<AtomicBool>,
    pub ws_clients: Arc<AtomicUsize>,
    pub capture_notify: Arc<Notify>,
    pub stream_notify: Arc<Notify>,
    pub tunnel_restart_notify: Arc<Notify>,
    pub ws_senders: Arc<Mutex<Vec<(u64, mpsc::UnboundedSender<Message>)>>>,
    pub next_client_id: Arc<AtomicU64>,
    pub local_ip: String,
    pub cloudflare_url: Arc<RwLock<Option<String>>>,
    pub cloudflare_status: Arc<RwLock<String>>,
    pub interception_ok: bool,
    pub logs: Arc<Mutex<VecDeque<LogEntry>>>,
    pub ui_notify: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl AppState {
    pub fn push_log(&self, level: &'static str, msg: impl Into<String>) {
        let message = msg.into();
        match level {
            "WARN" => tracing::warn!("{}", message),
            "ERROR" => tracing::error!("{}", message),
            _ => tracing::info!("{}", message),
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let h = (secs / 3600) % 24;
        let m = (secs / 60) % 60;
        let s = secs % 60;
        let ts = format!("{:02}:{:02}:{:02}", h, m, s);

        {
            let mut logs = self.logs.lock().unwrap();
            if logs.len() >= 120 {
                logs.pop_front();
            }
            logs.push_back(LogEntry { ts, level, message });
        }
        self.notify_ui();
    }

    pub fn notify_ui(&self) {
        if let Ok(guard) = self.ui_notify.lock() {
            if let Some(ref cb) = *guard {
                cb();
            }
        }
    }

    fn broadcast_json(&self, val: &Value) {
        let text = val.to_string();
        let mut senders = self.ws_senders.lock().unwrap();
        senders.retain(|(_, tx)| tx.send(Message::Text(text.clone())).is_ok());
    }

    fn send_json_to(&self, client_id: u64, val: &Value) {
        let text = val.to_string();
        let senders = self.ws_senders.lock().unwrap();
        if let Some((_, tx)) = senders.iter().find(|(id, _)| *id == client_id) {
            let _ = tx.send(Message::Text(text));
        }
    }

    pub fn snapshot(&self) -> ServerSnapshot {
        let cfg = self.config.read().unwrap().clone();
        let monitors = capture::list_monitors();
        let (screen_w, screen_h) = capture::primary_screen_size();
        let local_http_url = format!("http://{}:{}", self.local_ip, cfg.port);
        let local_https_url = format!("https://{}:{}", self.local_ip, cfg.port);
        let cf_url = self.cloudflare_url.read().unwrap().clone();
        let cf_status = self.cloudflare_status.read().unwrap().clone();

        let qr_lan_svg = build_qr_svg(&local_http_url, &cfg.pin);
        let qr_wan_svg = cf_url.as_ref().map(|u| build_qr_svg(u, &cfg.pin));
        let logs = self.logs.lock().unwrap().iter().cloned().collect();

        ServerSnapshot {
            hostname: hostname(),
            local_ip: self.local_ip.clone(),
            port: cfg.port,
            local_http_url,
            local_https_url,
            cloudflare_url: cf_url,
            cloudflare_status: cf_status,
            pin: cfg.pin,
            fps: cfg.fps,
            jpeg_quality: cfg.jpeg_quality,
            typing_speed_factor: cfg.typing_speed_factor,
            keyboard_profile: cfg.keyboard_profile,
            telegram_bot_token: cfg.telegram_bot_token,
            telegram_chat_id: cfg.telegram_chat_id,
            interception_ok: self.interception_ok,
            ws_clients: self.ws_clients.load(Ordering::Relaxed),
            streaming: self.streaming.load(Ordering::Relaxed),
            keylog_active: input::is_keylogger_active(),
            current_monitor: self.current_monitor.load(Ordering::Relaxed),
            monitors,
            screen_width: screen_w,
            screen_height: screen_h,
            qr_lan_svg,
            qr_wan_svg,
            autostart: windows_api::is_autostart_enabled(),
            logs,
        }
    }

    pub fn apply_gui_config(&self, patch: GuiConfigPatch) -> Result<bool> {
        let mut port_changed = false;
        {
            let mut cfg = self.config.write().unwrap();
            if let Some(p) = patch.port {
                let p = p.clamp(1024, 65534);
                if p != cfg.port {
                    cfg.port = p;
                    port_changed = true;
                }
            }
            if let Some(pin) = patch.pin {
                let trimmed = pin.trim().to_string();
                if !trimmed.is_empty() {
                    cfg.pin = trimmed;
                }
            }
            if let Some(fps) = patch.fps {
                cfg.fps = fps.clamp(1, 60);
            }
            if let Some(q) = patch.jpeg_quality {
                cfg.jpeg_quality = q.clamp(1, 100);
            }
            if let Some(spd) = patch.typing_speed_factor {
                cfg.typing_speed_factor = spd.clamp(0.1, 5.0);
            }
            if let Some(prof) = patch.keyboard_profile {
                cfg.keyboard_profile = prof;
            }
            if let Some(tok) = patch.telegram_bot_token {
                cfg.telegram_bot_token = tok.trim().to_string();
            }
            if let Some(chat) = patch.telegram_chat_id {
                cfg.telegram_chat_id = chat.trim().to_string();
            }
            config::save_config(&self.config_path, &*cfg)?;
        }
        self.force_frame.store(true, Ordering::SeqCst);
        self.capture_notify.notify_one();
        self.push_log("INFO", "Configuration updated and saved to config.json");
        Ok(port_changed)
    }
}

// ── URL Encoding & QR Helpers ────────────────────────────────────────────────

pub fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn build_connect_uri(base_url: &str, pin: &str) -> String {
    format!(
        "remoteai://connect?url={}&pin={}",
        url_encode_component(base_url),
        url_encode_component(pin)
    )
}

pub fn build_qr_svg(base_url: &str, pin: &str) -> String {
    let payload = build_connect_uri(base_url, pin);
    match QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::L) {
        Ok(code) => {
            let raw = code
                .render::<svg::Color>()
                .min_dimensions(220, 220)
                .quiet_zone(true)
                .dark_color(svg::Color("#0F172A"))
                .light_color(svg::Color("#FFFFFF"))
                .build();
            if let Some(pos) = raw.find("<svg") {
                raw[pos..].to_string()
            } else {
                raw
            }
        }
        Err(_) => String::new(),
    }
}

/// Terminal-only scannable QR display (used when running with `--headless`).
pub fn print_qr_terminal(label: &str, base_url: &str, pin: &str) {
    let qr_payload = build_connect_uri(base_url, pin);
    println!("\n============================================================");
    println!("  {}", label);
    println!("============================================================");
    println!("  URL : {}", base_url);
    println!("  PIN : {}", pin);
    println!("  APP : {}", qr_payload);
    println!("============================================================\n");

    let code = match QrCode::with_error_correction_level(qr_payload.as_bytes(), EcLevel::L) {
        Ok(c) => c,
        Err(e) => {
            println!("  [QR error: {}]\n", e);
            return;
        }
    };

    let colors = code.to_colors();
    let n = code.width();
    let quiet = 2usize;
    let total_w = n + quiet * 2;
    let total_h = n + quiet * 2;
    let padded_h = if total_h % 2 == 1 { total_h + 1 } else { total_h };

    let is_dark = |r: usize, c: usize| -> bool {
        if r < quiet || c < quiet || r >= quiet + n || c >= quiet + n {
            false
        } else {
            matches!(colors[(r - quiet) * n + (c - quiet)], qrcode::Color::Dark)
        }
    };

    for r in (0..padded_h).step_by(2) {
        let mut line = String::with_capacity(total_w * 3);
        for c in 0..total_w {
            match (is_dark(r, c), is_dark(r + 1, c)) {
                (false, false) => line.push('█'),
                (false, true) => line.push('▀'),
                (true, false) => line.push('▄'),
                (true, true) => line.push(' '),
            }
        }
        println!("    \x1b[97;40m{}\x1b[0m", line);
    }
    println!();
}

// ── PIN Auth Helpers ──────────────────────────────────────────────────────────

fn check_pin(state: &AppState, provided: Option<&str>) -> bool {
    let cfg = state.config.read().unwrap();
    provided.map(|p| p == cfg.pin).unwrap_or(false)
}

fn pin_from_headers(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers.get("x-pin").and_then(|v| v.to_str().ok())
}

struct AuthError;
impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        (StatusCode::UNAUTHORIZED, Json(json!({"error": "Invalid PIN"}))).into_response()
    }
}

// ── REST Route Handlers ──────────────────────────────────────────────────────

async fn screenshot_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }

    let quality = state.config.read().unwrap().jpeg_quality;
    let monitor = state.current_monitor.load(Ordering::Relaxed);

    match tokio::task::spawn_blocking(move || capture::capture_jpeg(monitor, quality)).await {
        Ok(Ok(jpeg)) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "image/jpeg")],
            jpeg,
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn keylog_start(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    if input::is_keylogger_active() {
        return Json(json!({"success": true, "alreadyActive": true})).into_response();
    }
    input::start_keylogger().ok();
    state.push_log("INFO", "Keylogger started");
    Json(json!({"success": true})).into_response()
}

async fn keylog_stop(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    if !input::is_keylogger_active() {
        return Json(json!({"success": true, "alreadyInactive": true})).into_response();
    }
    input::stop_keylogger();
    state.push_log("INFO", "Keylogger stopped");
    Json(json!({"success": true})).into_response()
}

async fn list_monitors_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let monitors = tokio::task::spawn_blocking(capture::list_monitors)
        .await
        .unwrap_or_default();
    Json(monitors).into_response()
}

async fn list_windows_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let windows = tokio::task::spawn_blocking(windows_api::list_visible_windows)
        .await
        .unwrap_or_default();
    Json(json!({"success": true, "windows": windows})).into_response()
}

async fn protected_windows_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let windows = tokio::task::spawn_blocking(windows_api::get_protected_windows)
        .await
        .unwrap_or_default();
    Json(json!({"windows": windows})).into_response()
}

#[derive(Deserialize)]
struct DisableWdaBody {
    hwnd: u64,
}

async fn disable_wda_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<DisableWdaBody>,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let hwnd = body.hwnd;
    match tokio::task::spawn_blocking(move || windows_api::disable_wda(hwnd)).await {
        Ok(Ok(msg)) => {
            state.push_log("INFO", format!("WDA bypass on 0x{:X}: {}", hwnd, msg));
            Json(json!({"success": true, "message": msg})).into_response()
        }
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"success": false, "error": e.to_string()})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn get_config_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let cfg = state.config.read().unwrap().clone();
    Json(json!({
        "fps": cfg.fps,
        "jpegQuality": cfg.jpeg_quality,
        "port": cfg.port,
        "typingSpeedFactor": cfg.typing_speed_factor,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct UpdateConfigBody {
    fps: Option<u32>,
    #[serde(rename = "jpegQuality", alias = "jpeg_quality")]
    jpeg_quality: Option<u32>,
    #[serde(rename = "typingSpeedFactor", alias = "typing_speed_factor")]
    typing_speed_factor: Option<f64>,
}

async fn update_config_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<UpdateConfigBody>,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let cfg_snapshot = {
        let mut cfg = state.config.write().unwrap();
        if let Some(fps) = body.fps {
            cfg.fps = fps.clamp(1, 60);
        }
        if let Some(q) = body.jpeg_quality {
            cfg.jpeg_quality = q.clamp(1, 100);
        }
        if let Some(spd) = body.typing_speed_factor {
            cfg.typing_speed_factor = spd.clamp(0.1, 5.0);
        }
        config::save_config(&state.config_path, &*cfg).ok();
        cfg.clone()
    };
    state.force_frame.store(true, Ordering::SeqCst);
    state.capture_notify.notify_one();
    state.notify_ui();
    Json(json!({
        "success": true,
        "config": {
            "fps": cfg_snapshot.fps,
            "jpegQuality": cfg_snapshot.jpeg_quality,
            "port": cfg_snapshot.port,
        }
    }))
    .into_response()
}

async fn info_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let ((screen_w, screen_h), monitor_count) = tokio::task::spawn_blocking(|| {
        let mons = capture::list_monitors();
        let size = capture::primary_screen_size();
        (size, mons.len().max(1))
    })
    .await
    .unwrap_or(((1920, 1080), 1));

    let cfg = state.config.read().unwrap().clone();
    Json(json!({
        "hostname": hostname(),
        "os": "Windows",
        "screenWidth": screen_w,
        "screenHeight": screen_h,
        "monitorCount": monitor_count,
        "fps": cfg.fps,
        "jpegQuality": cfg.jpeg_quality,
        "port": cfg.port,
        "version": "2.0.0-rust"
    }))
    .into_response()
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "RemoteAI".to_string())
}

#[derive(Deserialize)]
struct MonitorSelectBody {
    id: Option<usize>,
}

async fn monitor_select_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<MonitorSelectBody>,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let id = body.id.unwrap_or(0);
    state.current_monitor.store(id, Ordering::SeqCst);
    state.force_frame.store(true, Ordering::SeqCst);
    state.capture_notify.notify_one();
    state.notify_ui();
    Json(json!({"success": true, "monitorId": id})).into_response()
}

async fn clipboard_get_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let text = tokio::task::spawn_blocking(windows_api::get_clipboard_text)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    Json(json!({"text": text})).into_response()
}

#[derive(Deserialize)]
struct ClipboardSetBody {
    text: Option<String>,
}

async fn clipboard_post_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<ClipboardSetBody>,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let text = body.text.unwrap_or_default();
    if !text.is_empty() {
        let _ = tokio::task::spawn_blocking(move || windows_api::set_clipboard_text(&text)).await;
    }
    Json(json!({"success": true})).into_response()
}

async fn typing_speed_get(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let factor = state.config.read().unwrap().typing_speed_factor;
    Json(json!({"factor": factor})).into_response()
}

#[derive(Deserialize)]
struct TypingSpeedBody {
    factor: Option<f64>,
}

async fn typing_speed_post(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<TypingSpeedBody>,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let factor = body.factor.unwrap_or(1.0).clamp(0.1, 5.0);
    {
        let mut cfg = state.config.write().unwrap();
        cfg.typing_speed_factor = factor;
        config::save_config(&state.config_path, &*cfg).ok();
    }
    state.notify_ui();
    Json(json!({"success": true, "factor": factor})).into_response()
}

// ── Native Rust UI Automation & Windows OCR Handlers ──────────────────────────

#[derive(Deserialize)]
struct UiQuery {
    depth: Option<usize>,
    hwnd: Option<u64>,
}

async fn ui_tree_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(query): Query<UiQuery>,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let depth = query.depth.unwrap_or(6);
    let hwnd = query.hwnd;
    match tokio::task::spawn_blocking(move || windows_api::extract_ui_tree(hwnd, depth)).await {
        Ok(Ok(tree)) => {
            state.push_log("INFO", format!("UI Tree extracted (name=\"{}\")", tree.name));
            Json(json!({"success": true, "tree": tree})).into_response()
        }
        Ok(Err(e)) => {
            state.push_log("WARN", format!("UI Tree failed: {}", e));
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"success": false, "error": e.to_string()})),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"success": false, "error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn ui_texts_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(query): Query<UiQuery>,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let hwnd = query.hwnd;
    match tokio::task::spawn_blocking(move || windows_api::extract_ui_texts(hwnd)).await {
        Ok(Ok(items)) => {
            let count = items.len();
            state.push_log("INFO", format!("UIA Text extracted: {} element(s)", count));
            Json(json!({"success": true, "count": count, "items": items})).into_response()
        }
        Ok(Err(e)) => {
            state.push_log("WARN", format!("UIA Text failed: {}", e));
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"success": false, "count": 0, "items": [], "error": e.to_string()})),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"success": false, "error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn screen_text_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    let monitor = state.current_monitor.load(Ordering::Relaxed);
    match tokio::task::spawn_blocking(move || windows_api::extract_screen_text(monitor)).await {
        Ok(Ok(items)) => {
            state.push_log("INFO", format!("Windows OCR extracted {} word(s)", items.len()));
            Json(json!({"success": true, "items": items})).into_response()
        }
        Ok(Err(e)) => {
            state.push_log("WARN", format!("Windows OCR failed: {}", e));
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"success": false, "items": [], "error": e.to_string()})),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"success": false, "error": e.to_string()})),
        )
            .into_response(),
    }
}

// ── Simple fallback HTML page ────────────────────────────────────────────────

async fn view_page(State(state): State<AppState>) -> impl IntoResponse {
    let pin = state.config.read().unwrap().pin.clone();
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no">
<title>RemoteAI</title>
<style>
*{{margin:0;padding:0;box-sizing:border-box}}
html,body{{height:100%;background:#f6f7fb;color:#0f172a;font-family:Inter,system-ui,sans-serif;overflow:hidden}}
#overlay{{position:fixed;inset:0;display:flex;align-items:center;justify-content:center;z-index:10;background:#f6f7fb}}
.card{{background:#fff;border:1px solid #e5e7eb;border-radius:16px;padding:28px 32px;display:flex;flex-direction:column;gap:14px;width:min(340px,90vw);box-shadow:0 8px 30px rgba(15,23,42,.08)}}
.logo{{font-size:20px;font-weight:700;color:#2563eb;text-align:center}}
input{{background:#f8fafc;border:1px solid #cbd5e1;border-radius:10px;color:#0f172a;font-size:14px;padding:10px 14px;width:100%;outline:none}}
button{{background:#2563eb;border:none;border-radius:10px;color:#fff;cursor:pointer;font-size:15px;font-weight:600;padding:12px;width:100%}}
#screen{{display:none;position:fixed;inset:0;background:#000}}
#img{{width:100%;height:100%;object-fit:contain}}
</style>
</head>
<body>
<div id="overlay">
  <div class="card">
    <div class="logo">RemoteAI</div>
    <input id="pin" type="password" placeholder="PIN" value="{pin}">
    <button onclick="connect()">Connect</button>
  </div>
</div>
<div id="screen"><img id="img" draggable="false"></div>
<script>
function connect(){{
  const pin=document.getElementById('pin').value;
  const proto=location.protocol==='https:'?'wss':'ws';
  const ws=new WebSocket(`${{proto}}://${{location.host}}/stream?pin=${{encodeURIComponent(pin)}}`);
  ws.binaryType='blob';
  ws.onopen=()=>{{document.getElementById('overlay').style.display='none';document.getElementById('screen').style.display='block';}};
  ws.onmessage=e=>{{
    if(e.data instanceof Blob){{
      const url=URL.createObjectURL(e.data);
      const img=document.getElementById('img');
      const old=img.src;
      img.src=url;
      img.onload=()=>{{if(old&&old.startsWith('blob:'))URL.revokeObjectURL(old);}};
    }}
  }};
  ws.onerror=()=>alert('Connection error');
  ws.onclose=()=>{{document.getElementById('overlay').style.display='flex';document.getElementById('screen').style.display='none';}};
}}
</script>
</body>
</html>"#
    );
    axum::response::Html(html)
}

// ── WebSocket Handler ────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct WsQuery {
    pin: Option<String>,
}

async fn ws_upgrade_handler(
    State(state): State<AppState>,
    Query(query): Query<WsQuery>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    if !check_pin(&state, query.pin.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "Invalid PIN").into_response();
    }
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(socket: WebSocket, state: AppState) {
    let (mut sender, mut receiver) = socket.split();

    let client_id = state.next_client_id.fetch_add(1, Ordering::Relaxed);
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<Message>();

    {
        let mut list = state.ws_senders.lock().unwrap();
        list.push((client_id, ctrl_tx.clone()));
    }

    let mut frame_rx = state.frame_tx.subscribe();
    frame_rx.mark_unchanged();

    if let Some(cached) = state.last_frame.lock().unwrap().clone() {
        let _ = ctrl_tx.send(Message::Binary((*cached).clone()));
    }

    if input::is_keylogger_active() {
        let _ = ctrl_tx.send(Message::Text(json!({"type": "keylog_started"}).to_string()));
        let buf = input::get_keylog_buffer();
        if !buf.is_empty() {
            let _ = ctrl_tx.send(Message::Text(
                json!({"type": "keylog_data", "key": buf}).to_string(),
            ));
        }
    }

    let total = state.ws_clients.fetch_add(1, Ordering::SeqCst) + 1;
    state.streaming.store(true, Ordering::SeqCst);
    state.force_frame.store(true, Ordering::SeqCst);
    state.capture_notify.notify_one();
    state.stream_notify.notify_waiters();
    state.push_log("INFO", format!("Client #{} connected (total: {})", client_id, total));

    let streaming_flag = state.streaming.clone();
    let stream_notify = state.stream_notify.clone();
    let send_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                msg_opt = ctrl_rx.recv() => {
                    match msg_opt {
                        Some(msg) => {
                            if sender.send(msg).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                changed = frame_rx.changed(), if streaming_flag.load(Ordering::Acquire) => {
                    if changed.is_err() {
                        break;
                    }
                    let maybe_frame = { frame_rx.borrow_and_update().1.clone() };
                    if let Some(frame_arc) = maybe_frame {
                        if sender.send(Message::Binary((*frame_arc).clone())).await.is_err() {
                            break;
                        }
                    }
                }
                _ = stream_notify.notified(), if !streaming_flag.load(Ordering::Acquire) => {}
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        match msg {
            Message::Text(text) => {
                if let Ok(val) = serde_json::from_str::<Value>(&text) {
                    handle_ws_message(val, &state, client_id).await;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    send_task.abort();

    {
        let mut list = state.ws_senders.lock().unwrap();
        list.retain(|(id, _)| *id != client_id);
    }

    let prev = state.ws_clients.fetch_sub(1, Ordering::SeqCst);
    let remaining = prev.saturating_sub(1);

    if remaining == 0 {
        state.streaming.store(false, Ordering::SeqCst);
        state.stream_notify.notify_waiters();
    }
    state.push_log(
        "INFO",
        format!("Client #{} disconnected (remaining: {})", client_id, remaining),
    );
}

fn monitor_offset(monitor_idx: usize) -> (i32, i32) {
    let mons = capture::list_monitors();
    if let Some(m) = mons.get(monitor_idx.min(mons.len().saturating_sub(1))) {
        (m.x, m.y)
    } else {
        (0, 0)
    }
}

async fn handle_ws_message(msg: Value, state: &AppState, client_id: u64) {
    let msg_type = msg.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let monitor_idx = state.current_monitor.load(Ordering::Relaxed);

    match msg_type {
        "mouse_move" => {
            let x = msg["x"].as_i64().unwrap_or_else(|| msg["x"].as_f64().unwrap_or(0.0).round() as i64) as i32;
            let y = msg["y"].as_i64().unwrap_or_else(|| msg["y"].as_f64().unwrap_or(0.0).round() as i64) as i32;
            tokio::task::spawn_blocking(move || {
                let (ox, oy) = if monitor_idx == 0 { (0, 0) } else { monitor_offset(monitor_idx) };
                let _ = input::mouse_move(ox + x, oy + y);
            });
        }
        "mouse_click" => {
            let x = msg["x"].as_i64().unwrap_or_else(|| msg["x"].as_f64().unwrap_or(0.0).round() as i64) as i32;
            let y = msg["y"].as_i64().unwrap_or_else(|| msg["y"].as_f64().unwrap_or(0.0).round() as i64) as i32;
            let button = msg["button"].as_str().unwrap_or("left").to_string();
            let ctype = msg["clickType"].as_str().unwrap_or("single").to_string();
            tokio::task::spawn_blocking(move || {
                let (ox, oy) = if monitor_idx == 0 { (0, 0) } else { monitor_offset(monitor_idx) };
                let _ = input::mouse_click(ox + x, oy + y, &button, &ctype);
            });
        }
        "mouse_scroll" => {
            let x = msg["x"].as_i64().unwrap_or(0) as i32;
            let y = msg["y"].as_i64().unwrap_or(0) as i32;
            let delta = msg["delta"].as_i64().unwrap_or(0) as i32;
            tokio::task::spawn_blocking(move || {
                let (ox, oy) = if monitor_idx == 0 { (0, 0) } else { monitor_offset(monitor_idx) };
                let _ = input::mouse_scroll(ox + x, oy + y, delta);
            });
        }
        "key_combo" => {
            let combo = msg["combo"].as_str().unwrap_or("").to_string();
            tokio::task::spawn_blocking(move || {
                let _ = input::keyboard::send_key_combo(&combo);
            });
        }
        "type_text" => {
            let text = msg["text"].as_str().unwrap_or("").to_string();
            let speed = state.config.read().unwrap().typing_speed_factor;
            tokio::task::spawn_blocking(move || {
                let _ = input::keyboard::type_text(&text, speed);
            });
        }
        "set_typing_speed" => {
            if let Some(factor) = msg["factor"].as_f64() {
                let clamped = factor.clamp(0.1, 5.0);
                {
                    let mut cfg = state.config.write().unwrap();
                    cfg.typing_speed_factor = clamped;
                    config::save_config(&state.config_path, &*cfg).ok();
                }
                state.notify_ui();
            }
        }
        "switch_monitor" => {
            let id = msg["monitorId"].as_u64().unwrap_or(0) as usize;
            state.current_monitor.store(id, Ordering::SeqCst);
            state.force_frame.store(true, Ordering::SeqCst);
            state.capture_notify.notify_one();
            state.notify_ui();
        }
        "get_protected_windows" => {
            let st = state.clone();
            tokio::task::spawn_blocking(move || {
                let windows = windows_api::get_protected_windows();
                st.send_json_to(
                    client_id,
                    &json!({
                        "type": "protected_windows_list",
                        "windows": windows,
                    }),
                );
            });
        }
        "disable_wda_protection" => {
            if let Some(hwnd) = msg["hwnd"].as_u64() {
                let st = state.clone();
                tokio::task::spawn_blocking(move || match windows_api::disable_wda(hwnd) {
                    Ok(output) => {
                        let success = output.contains("SUCCESS") || output.contains("WDA_NONE");
                        st.push_log("INFO", format!("WDA bypass 0x{:X}: {}", hwnd, output));
                        st.send_json_to(
                            client_id,
                            &json!({
                                "type": "wda_disable_result",
                                "hwnd": hwnd,
                                "success": success,
                                "output": output,
                            }),
                        );
                    }
                    Err(e) => {
                        st.send_json_to(
                            client_id,
                            &json!({
                                "type": "wda_disable_result",
                                "hwnd": hwnd,
                                "success": false,
                                "output": e.to_string(),
                            }),
                        );
                    }
                });
            }
        }
        "keylog_start" => {
            input::start_keylogger().ok();
            state.notify_ui();
        }
        "keylog_stop" => {
            input::stop_keylogger();
            state.notify_ui();
        }
        "pause_stream" => {
            state.streaming.store(false, Ordering::SeqCst);
            state.stream_notify.notify_waiters();
            state.notify_ui();
        }
        "resume_stream" => {
            if state.ws_clients.load(Ordering::SeqCst) > 0 {
                state.streaming.store(true, Ordering::SeqCst);
                state.force_frame.store(true, Ordering::SeqCst);
                state.stream_notify.notify_waiters();
                state.capture_notify.notify_one();
                state.notify_ui();
            }
        }
        _ => {}
    }
}

// ── Streaming & Cursor Loops ──────────────────────────────────────────────────

async fn run_capture_loop(state: AppState) {
    let session = Arc::new(Mutex::new(capture::gdi::CaptureSession::new()));
    let mut consecutive_errors = 0u32;

    loop {
        let is_streaming = state.streaming.load(Ordering::Acquire);
        let clients = state.ws_clients.load(Ordering::Acquire);

        if !is_streaming || clients == 0 {
            consecutive_errors = 0;
            tokio::select! {
                _ = state.capture_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
            continue;
        }

        let start = std::time::Instant::now();
        let (fps, quality) = {
            let cfg = state.config.read().unwrap();
            (cfg.fps, cfg.jpeg_quality)
        };
        let monitor = state.current_monitor.load(Ordering::Relaxed);
        let force = state.force_frame.swap(false, Ordering::AcqRel);
        let sess = session.clone();

        let frame_res = tokio::task::spawn_blocking(move || {
            let mut guard = sess.lock().unwrap();
            guard.capture_frame(monitor, quality, force)
        })
        .await;

        match frame_res {
            Ok(Ok(Some(jpeg))) => {
                consecutive_errors = 0;
                let arc_jpeg = Arc::new(jpeg);
                *state.last_frame.lock().unwrap() = Some(arc_jpeg.clone());
                let seq = state.frame_seq.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = state.frame_tx.send((seq, Some(arc_jpeg)));
            }
            Ok(Ok(None)) => {
                consecutive_errors = 0;
            }
            Ok(Err(e)) => {
                consecutive_errors += 1;
                if consecutive_errors == 1 || consecutive_errors % 120 == 0 {
                    state.push_log("WARN", format!("Capture error: {} (count={})", e, consecutive_errors));
                }
                if consecutive_errors >= 5 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
            }
            Err(e) => {
                tracing::warn!("[capture] task join error: {}", e);
            }
        }

        let target_ms = 1000 / fps.clamp(1, 60) as u64;
        let elapsed = start.elapsed();
        let delay = Duration::from_millis(target_ms).saturating_sub(elapsed);
        if !delay.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = state.capture_notify.notified() => {}
            }
        }
    }
}

async fn run_cursor_loop(state: AppState) {
    let mut last_rx = -1.0f64;
    let mut last_ry = -1.0f64;
    loop {
        if !state.streaming.load(Ordering::Acquire) || state.ws_clients.load(Ordering::Acquire) == 0 {
            last_rx = -1.0;
            last_ry = -1.0;
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        let pos = windows_api::get_cursor_pos();
        let (sw, sh) = capture::primary_screen_size();
        let rx = if sw > 0 { pos.x as f64 / sw as f64 } else { 0.0 };
        let ry = if sh > 0 { pos.y as f64 / sh as f64 } else { 0.0 };
        if (rx - last_rx).abs() > 0.0005 || (ry - last_ry).abs() > 0.0005 {
            last_rx = rx;
            last_ry = ry;
            state.broadcast_json(&json!({
                "type": "cursor_pos",
                "rx": rx,
                "ry": ry,
            }));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ── Dual HTTP + HTTPS TCP Multiplexer ────────────────────────────────────────

async fn serve_tcp_port(
    addr: SocketAddr,
    app: Router,
    tls_acceptor: Option<TlsAcceptor>,
) -> Result<()> {
    let listener = TcpListener::bind(addr).await?;
    loop {
        let (stream, _peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                tracing::warn!("[server] accept error on {}: {}", addr, e);
                continue;
            }
        };

        let _ = stream.set_nodelay(true);
        let app_clone = app.clone();
        let acceptor_clone = tls_acceptor.clone();

        tokio::spawn(async move {
            let service = TowerToHyperService::new(app_clone);

            if let Some(acceptor) = acceptor_clone {
                let mut first = [0u8; 1];
                let peeked =
                    tokio::time::timeout(Duration::from_secs(5), stream.peek(&mut first)).await;
                let n = match peeked {
                    Ok(Ok(n)) => n,
                    _ => return,
                };
                if n == 0 {
                    return;
                }

                if first[0] == 0x16 {
                    if let Ok(tls_stream) = acceptor.accept(stream).await {
                        let io = TokioIo::new(tls_stream);
                        if let Err(e) = http1::Builder::new()
                            .serve_connection(io, service)
                            .with_upgrades()
                            .await
                        {
                            tracing::debug!("[https] conn closed: {}", e);
                        }
                    }
                    return;
                }
            }

            let io = TokioIo::new(stream);
            if let Err(e) = http1::Builder::new()
                .serve_connection(io, service)
                .with_upgrades()
                .await
            {
                tracing::debug!("[http] conn closed: {}", e);
            }
        });
    }
}

// ── Server Initialization & Background Orchestration ─────────────────────────

pub fn create_state() -> Result<AppState> {
    let base_dir = std::env::current_exe()
        .unwrap_or_default()
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();

    let config_path = base_dir.join("config.json");
    let cfg = config::load_config(&config_path)?;

    let (frame_tx, _) = watch::channel::<(u64, Option<Arc<Vec<u8>>>)>((0, None));
    let local_ip = detect_local_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    let interception_ok = input::interception_available();

    let state = AppState {
        config: Arc::new(RwLock::new(cfg)),
        config_path,
        base_dir,
        current_monitor: Arc::new(AtomicUsize::new(0)),
        last_frame: Arc::new(Mutex::new(None)),
        frame_tx,
        frame_seq: Arc::new(AtomicU64::new(0)),
        streaming: Arc::new(AtomicBool::new(false)),
        force_frame: Arc::new(AtomicBool::new(false)),
        ws_clients: Arc::new(AtomicUsize::new(0)),
        capture_notify: Arc::new(Notify::new()),
        stream_notify: Arc::new(Notify::new()),
        tunnel_restart_notify: Arc::new(Notify::new()),
        ws_senders: Arc::new(Mutex::new(Vec::new())),
        next_client_id: Arc::new(AtomicU64::new(1)),
        local_ip,
        cloudflare_url: Arc::new(RwLock::new(None)),
        cloudflare_status: Arc::new(RwLock::new("Initializing...".to_string())),
        interception_ok,
        logs: Arc::new(Mutex::new(VecDeque::with_capacity(128))),
        ui_notify: Arc::new(Mutex::new(None)),
    };

    let state_for_keylog = state.clone();
    input::set_keylog_callback(move |ev| {
        state_for_keylog.broadcast_json(&ev);
        state_for_keylog.notify_ui();
    });

    Ok(state)
}

pub async fn run_server_tasks(state: AppState, print_terminal_qr: bool) -> Result<()> {
    let cfg = state.config.read().unwrap().clone();
    let port = cfg.port;

    let app = Router::new()
        .route("/", get(view_page))
        .route("/view", get(view_page))
        .route("/control", get(view_page))
        .route("/stream", get(ws_upgrade_handler))
        .route("/ws", get(ws_upgrade_handler))
        .route("/screenshot", get(screenshot_handler).post(screenshot_handler))
        .route("/config", get(get_config_handler).post(update_config_handler))
        .route("/monitors", get(list_monitors_handler))
        .route("/monitor/select", post(monitor_select_handler))
        .route("/info", get(info_handler))
        .route(
            "/clipboard",
            get(clipboard_get_handler).post(clipboard_post_handler),
        )
        .route("/keylog/start", post(keylog_start))
        .route("/keylog/stop", post(keylog_stop))
        .route("/typing/speed", get(typing_speed_get).post(typing_speed_post))
        .route("/windows", get(list_windows_handler))
        .route("/windows/protected", get(protected_windows_handler))
        .route("/wda/disable", post(disable_wda_handler))
        .route("/ui-tree", get(ui_tree_handler))
        .route("/ui-texts", get(ui_texts_handler))
        .route("/screen-text", get(screen_text_handler))
        .layer(CorsLayer::permissive())
        .with_state(state.clone());

    let certs_dir = state.base_dir.join("certs");
    let creds = tls::load_or_generate(&certs_dir)?;
    let tls_config = tls::build_rustls_config(&creds)?;
    let tls_acceptor = TlsAcceptor::from(tls_config);

    state.push_log(
        "INFO",
        format!(
            "Server listening on port {} (HTTP + HTTPS) and {}",
            port,
            port + 1
        ),
    );
    state.push_log(
        "INFO",
        if state.interception_ok {
            "Interception kernel driver active"
        } else {
            "Interception unavailable — using SendInput fallback"
        },
    );

    if print_terminal_qr {
        let local_http_url = format!("http://{}:{}", state.local_ip, port);
        println!("\n=======================================");
        println!("  RemoteAI PC Server (Native Rust)");
        println!("=======================================");
        println!("  IP      : {}", state.local_ip);
        println!("  Port    : {} (HTTP + HTTPS)", port);
        println!("  PIN     : {}", cfg.pin);
        println!("  FPS     : {}", cfg.fps);
        println!("  Quality : {}%", cfg.jpeg_quality);
        println!("=======================================");
        print_qr_terminal("WiFi / LAN (Android App — Scan in RemoteAI)", &local_http_url, &cfg.pin);
    }

    tokio::spawn(run_capture_loop(state.clone()));
    tokio::spawn(run_cursor_loop(state.clone()));

    let http_fallback_port = port + 1;
    let http_fallback_addr: SocketAddr = format!("0.0.0.0:{}", http_fallback_port).parse()?;
    let app_fallback = app.clone();
    tokio::spawn(async move {
        if let Err(e) = serve_tcp_port(http_fallback_addr, app_fallback, None).await {
            tracing::warn!("[server] Fallback HTTP port {} failed: {}", http_fallback_port, e);
        }
    });

    // Cloudflare tunnel lifecycle task (auto-restarts on exit OR manual restart trigger)
    let state_tunnel = state.clone();
    tokio::spawn(async move {
        let cf_exe = state_tunnel.base_dir.join("cf-tunnel.exe");
        if !cf_exe.exists() {
            *state_tunnel.cloudflare_status.write().unwrap() = "cf-tunnel.exe missing (LAN only)".into();
            state_tunnel.push_log("WARN", "cf-tunnel.exe not found — LAN mode only");
            return;
        }

        loop {
            *state_tunnel.cloudflare_url.write().unwrap() = None;
            *state_tunnel.cloudflare_status.write().unwrap() = "Connecting...".into();
            state_tunnel.push_log("INFO", "Starting Cloudflare quick tunnel...");

            let c_snapshot = state_tunnel.config.read().unwrap().clone();
            let local_http_url = format!("http://{}:{}", state_tunnel.local_ip, port);
            let local_https_url = format!("https://{}:{}", state_tunnel.local_ip, port);

            match tunnel::start_cloudflared(&cf_exe, port).await {
                Ok(cf_url) => {
                    *state_tunnel.cloudflare_url.write().unwrap() = Some(cf_url.clone());
                    *state_tunnel.cloudflare_status.write().unwrap() = "Connected".into();
                    state_tunnel.push_log("INFO", format!("Cloudflare WAN live: {}", cf_url));

                    if print_terminal_qr {
                        print_qr_terminal(
                            "Cloudflare WAN (Works from anywhere — Scan in RemoteAI)",
                            &cf_url,
                            &c_snapshot.pin,
                        );
                        println!("  Waiting for connections...\n");
                    }

                    state_tunnel.broadcast_json(&json!({
                        "type": "tunnel_url",
                        "url": cf_url,
                    }));

                    if !c_snapshot.telegram_bot_token.is_empty() {
                        telegram::send_message(
                            &c_snapshot.telegram_bot_token,
                            &c_snapshot.telegram_chat_id,
                            &format!(
                                "*RemoteAI Started*\n\nCloudflare: `{cf_url}`\nLocal: `{local_http_url}`\nHTTPS: `{local_https_url}`\nPIN: `{}`\n{} FPS | {}%",
                                c_snapshot.pin, c_snapshot.fps, c_snapshot.jpeg_quality
                            ),
                        )
                        .await
                        .ok();
                    }

                    // Wait for either unexpected exit or user clicking "Restart Tunnel"
                    tokio::select! {
                        _ = tunnel::wait_until_exit() => {
                            *state_tunnel.cloudflare_status.write().unwrap() = "Reconnecting...".into();
                            state_tunnel.push_log("WARN", "Cloudflare tunnel exited — restarting in 4s");
                            tokio::time::sleep(Duration::from_secs(4)).await;
                        }
                        _ = state_tunnel.tunnel_restart_notify.notified() => {
                            state_tunnel.push_log("INFO", "Restarting Cloudflare tunnel on request...");
                            tunnel::kill_tunnel();
                        }
                    }
                }
                Err(e) => {
                    *state_tunnel.cloudflare_url.write().unwrap() = None;
                    *state_tunnel.cloudflare_status.write().unwrap() = format!("Failed: {}", e);
                    state_tunnel.push_log("WARN", format!("Cloudflare tunnel failed: {}", e));

                    if !c_snapshot.telegram_bot_token.is_empty() {
                        telegram::send_message(
                            &c_snapshot.telegram_bot_token,
                            &c_snapshot.telegram_chat_id,
                            &format!(
                                "*RemoteAI Started* _(LAN only)_\n\nLocal: `{local_http_url}`\nPIN: `{}`\nCloudflare failed: {e}",
                                c_snapshot.pin
                            ),
                        )
                        .await
                        .ok();
                    }

                    // Sleep until retry or manual restart click
                    tokio::select! {
                        _ = state_tunnel.tunnel_restart_notify.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                    }
                }
            }
        }
    });

    let main_addr: SocketAddr = format!("0.0.0.0:{}", port).parse()?;
    serve_tcp_port(main_addr, app, Some(tls_acceptor)).await
}

fn detect_local_ip() -> Option<String> {
    use std::net::UdpSocket;
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}
