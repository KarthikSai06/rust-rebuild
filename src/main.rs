mod config;
mod tls;
mod capture;
mod input;
mod windows_api;
mod tunnel;
mod telegram;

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
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    time::Duration,
};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Notify};
use tokio_rustls::TlsAcceptor;
use tower_http::cors::CorsLayer;

// ── Shared application state ─────────────────────────────────────────────────

#[derive(Clone)]
struct AppState {
    config: Arc<RwLock<config::Config>>,
    config_path: PathBuf,
    current_monitor: Arc<AtomicUsize>,
    last_frame: Arc<Mutex<Option<Arc<Vec<u8>>>>>,
    /// Watch channel always holding the newest encoded JPEG frame (never overflows or lags out)
    frame_tx: watch::Sender<(u64, Option<Arc<Vec<u8>>>)>,
    frame_seq: Arc<AtomicU64>,
    streaming: Arc<AtomicBool>,
    force_frame: Arc<AtomicBool>,
    ws_clients: Arc<AtomicUsize>,
    capture_notify: Arc<Notify>,
    stream_notify: Arc<Notify>,
    ws_senders: Arc<Mutex<Vec<(u64, mpsc::UnboundedSender<Message>)>>>,
    next_client_id: Arc<AtomicU64>,
}

impl AppState {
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
}

// ── Windows Console UTF-8 / ANSI + DPI setup ─────────────────────────────────

#[cfg(windows)]
fn init_windows_runtime() {
    use windows::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleCP, SetConsoleMode, SetConsoleOutputCP,
        CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_OUTPUT_HANDLE,
    };
    unsafe {
        let _ = SetConsoleOutputCP(65001);
        let _ = SetConsoleCP(65001);
        if let Ok(handle) = GetStdHandle(STD_OUTPUT_HANDLE) {
            let mut mode = CONSOLE_MODE(0);
            if GetConsoleMode(handle, &mut mode).is_ok() {
                let _ = SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
    capture::enable_dpi_awareness();
}

#[cfg(not(windows))]
fn init_windows_runtime() {}

// ── PIN auth helpers ──────────────────────────────────────────────────────────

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

// ── REST route handlers (matching Android RemoteDesktopService.kt) ────────────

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
    Json(json!({"success": true})).into_response()
}

/// GET /monitors — top-level JSON array matching Android `Response<List<MonitorInfo>>`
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
        Ok(Ok(msg)) => Json(json!({"success": true, "message": msg})).into_response(),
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

/// GET /info — exact fields expected by Android `PcInfo` DTO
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
    Json(json!({"success": true, "factor": factor})).into_response()
}

async fn ui_tree_stub(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    Json(json!({"success": false, "tree": null})).into_response()
}

async fn ui_texts_stub(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !check_pin(&state, pin_from_headers(&headers)) {
        return AuthError.into_response();
    }
    Json(json!({"success": true, "count": 0, "items": []})).into_response()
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
html,body{{height:100%;background:#0a0a0f;color:#e8e8f0;font-family:Inter,sans-serif;overflow:hidden}}
#overlay{{position:fixed;inset:0;display:flex;align-items:center;justify-content:center;z-index:10;background:#0a0a0f}}
.card{{background:rgba(255,255,255,.06);border:1px solid rgba(255,255,255,.1);border-radius:20px;padding:28px 32px;display:flex;flex-direction:column;gap:14px;width:min(340px,90vw)}}
.logo{{font-size:20px;font-weight:700;background:linear-gradient(135deg,#6c63ff,#ff6584);-webkit-background-clip:text;-webkit-text-fill-color:transparent;text-align:center}}
input{{background:rgba(255,255,255,.07);border:1px solid rgba(255,255,255,.1);border-radius:10px;color:#e8e8f0;font-size:14px;padding:10px 14px;width:100%;outline:none}}
button{{background:#6c63ff;border:none;border-radius:10px;color:#fff;cursor:pointer;font-size:15px;font-weight:600;padding:12px;width:100%}}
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

// ── WebSocket handler ────────────────────────────────────────────────────────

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

    // Subscribe BEFORE waking capture loop so we don't miss the first frame
    let mut frame_rx = state.frame_tx.subscribe();
    frame_rx.mark_unchanged();

    // Send cached frame immediately if we already have one
    if let Some(cached) = state.last_frame.lock().unwrap().clone() {
        let _ = ctrl_tx.send(Message::Binary((*cached).clone()));
    }

    // Sync keylogger state if currently recording (matches server.js lines 715-721)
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
    tracing::info!("[ws] Client #{} connected (total: {})", client_id, total);

    // Outbound task: delivers latest frames via watch + JSON push events via ctrl_rx.
    // Never exits on slow client (watch skips stale frames automatically) and never
    // exits on pause_stream (simply waits for stream_notify when paused).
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
                _ = stream_notify.notified(), if !streaming_flag.load(Ordering::Acquire) => {
                    // Wait until streaming is resumed
                }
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
        tracing::info!("[ws] No clients — streaming paused");
    }
    tracing::info!(
        "[ws] Client #{} disconnected (remaining: {})",
        client_id,
        remaining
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
                let mut cfg = state.config.write().unwrap();
                cfg.typing_speed_factor = clamped;
                config::save_config(&state.config_path, &*cfg).ok();
            }
        }
        "switch_monitor" => {
            let id = msg["monitorId"].as_u64().unwrap_or(0) as usize;
            state.current_monitor.store(id, Ordering::SeqCst);
            state.force_frame.store(true, Ordering::SeqCst);
            state.capture_notify.notify_one();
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
        }
        "keylog_stop" => {
            input::stop_keylogger();
        }
        "pause_stream" => {
            state.streaming.store(false, Ordering::SeqCst);
            state.stream_notify.notify_waiters();
            tracing::info!("[stream] paused by client #{}", client_id);
        }
        "resume_stream" => {
            if state.ws_clients.load(Ordering::SeqCst) > 0 {
                state.streaming.store(true, Ordering::SeqCst);
                state.force_frame.store(true, Ordering::SeqCst);
                state.stream_notify.notify_waiters();
                state.capture_notify.notify_one();
                tracing::info!("[stream] resumed by client #{}", client_id);
            }
        }
        _ => {}
    }
}

// ── Streaming & Cursor loops ──────────────────────────────────────────────────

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
                // Screen unchanged — skip sending duplicate frame (saves CPU & bandwidth)
            }
            Ok(Err(e)) => {
                consecutive_errors += 1;
                if consecutive_errors <= 3 || consecutive_errors % 60 == 0 {
                    tracing::warn!("[capture] {} (count={})", e, consecutive_errors);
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
        if !state.streaming.load(Ordering::Acquire) || state.ws_clients.load(Ordering::Acquire) == 0
        {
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

// ── Terminal-ONLY QR display (exact Android remoteai://connect format) ────────

fn url_encode_component(s: &str) -> String {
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

/// Print a compact, non-inverted (black modules on bright white background) QR code
/// directly in the terminal window using UTF-8 half-blocks and a 2-module white quiet zone.
/// Encodes `remoteai://connect?url=<encoded>&pin=<pin>` so the Android scanner accepts it immediately.
fn print_qr(label: &str, base_url: &str, pin: &str) {
    let qr_payload = format!(
        "remoteai://connect?url={}&pin={}",
        url_encode_component(base_url),
        url_encode_component(pin)
    );

    println!("\n============================================================");
    println!("  {}", label);
    println!("============================================================");
    println!("  URL : {}", base_url);
    println!("  PIN : {}", pin);
    println!("  APP : {}", qr_payload);
    println!("============================================================\n");

    let code = match qrcode::QrCode::with_error_correction_level(
        qr_payload.as_bytes(),
        qrcode::EcLevel::L,
    ) {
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

    // true = Dark module (black), false = Light module (white)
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
            let top_dark = is_dark(r, c);
            let bot_dark = is_dark(r + 1, c);
            match (top_dark, bot_dark) {
                (false, false) => line.push('█'), // white / white
                (false, true) => line.push('▀'),  // white / black
                (true, false) => line.push('▄'),  // black / white
                (true, true) => line.push(' '),   // black / black
            }
        }
        // Bright pure white foreground on pure black background -> maximum camera contrast, zero inversion
        println!("    \x1b[97;40m{}\x1b[0m", line);
    }
    println!();
}

// ── Dual HTTP + HTTPS server helper ──────────────────────────────────────────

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
                let peeked = tokio::time::timeout(
                    Duration::from_secs(5),
                    stream.peek(&mut first),
                )
                .await;

                let n = match peeked {
                    Ok(Ok(n)) => n,
                    _ => return,
                };
                if n == 0 {
                    return;
                }

                if first[0] == 0x16 {
                    // TLS ClientHello -> serve HTTPS / WSS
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

            // Plain HTTP / WS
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

// ── Main ─────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    init_windows_runtime();

    // Install rustls crypto provider (required by rustls 0.23 — must be first)
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls ring crypto provider");

    // Init logging
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "remoteai=info".parse().unwrap()),
        )
        .init();

    // Determine base directory (next to our exe)
    let base_dir = std::env::current_exe()
        .unwrap_or_default()
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();

    let config_path = base_dir.join("config.json");
    let cfg = config::load_config(&config_path)?;
    let port = cfg.port;

    let (frame_tx, _) = watch::channel::<(u64, Option<Arc<Vec<u8>>>)>((0, None));

    let state = AppState {
        config: Arc::new(RwLock::new(cfg.clone())),
        config_path: config_path.clone(),
        current_monitor: Arc::new(AtomicUsize::new(0)),
        last_frame: Arc::new(Mutex::new(None)),
        frame_tx,
        frame_seq: Arc::new(AtomicU64::new(0)),
        streaming: Arc::new(AtomicBool::new(false)),
        force_frame: Arc::new(AtomicBool::new(false)),
        ws_clients: Arc::new(AtomicUsize::new(0)),
        capture_notify: Arc::new(Notify::new()),
        stream_notify: Arc::new(Notify::new()),
        ws_senders: Arc::new(Mutex::new(Vec::new())),
        next_client_id: Arc::new(AtomicU64::new(1)),
    };

    // Wire keylogger live callback -> broadcasts keylog_started/keylog_data/keylog_stopped to all WS clients
    let state_for_keylog = state.clone();
    input::set_keylog_callback(move |ev| {
        state_for_keylog.broadcast_json(&ev);
    });

    let app = Router::new()
        .route("/", get(view_page))
        .route("/view", get(view_page))
        .route("/control", get(view_page))
        // WebSocket: /stream (Android app), /ws (alias)
        .route("/stream", get(ws_upgrade_handler))
        .route("/ws", get(ws_upgrade_handler))
        // REST endpoints matching original server.js + Android app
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
        .route("/ui-tree", get(ui_tree_stub))
        .route("/ui-texts", get(ui_texts_stub))
        .layer(CorsLayer::permissive())
        .with_state(state.clone());

    // TLS
    let certs_dir = base_dir.join("certs");
    let creds = tls::load_or_generate(&certs_dir)?;
    let tls_config = tls::build_rustls_config(&creds)?;
    let tls_acceptor = TlsAcceptor::from(tls_config);

    let local_ip = local_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    let local_http_url = format!("http://{}:{}", local_ip, port);
    let local_https_url = format!("https://{}:{}", local_ip, port);

    println!("\n=======================================");
    println!("  RemoteAI PC Server (Native Rust)");
    println!("=======================================");
    println!("  IP      : {}", local_ip);
    println!("  Port    : {} (HTTP + HTTPS)", port);
    println!("  PIN     : {}", cfg.pin);
    println!("  FPS     : {}", cfg.fps);
    println!("  Quality : {}%", cfg.jpeg_quality);

    if input::interception_available() {
        println!("  Input   : Interception kernel driver OK");
    } else {
        println!("  Input   : SendInput fallback (install Interception for kernel mode)");
    }
    println!("=======================================");

    // Start streaming & cursor broadcast loops
    tokio::spawn(run_capture_loop(state.clone()));
    tokio::spawn(run_cursor_loop(state.clone()));

    // Keep port+1 (8763) open as plain HTTP alias for any client already pointed there
    let http_fallback_port = port + 1;
    let http_fallback_addr: SocketAddr = format!("0.0.0.0:{}", http_fallback_port).parse()?;
    let app_fallback = app.clone();
    tokio::spawn(async move {
        if let Err(e) = serve_tcp_port(http_fallback_addr, app_fallback, None).await {
            tracing::warn!("[server] Fallback HTTP port {} failed: {}", http_fallback_port, e);
        }
    });

    // Startup QR + Cloudflare quick tunnel + auto-restart
    let cf_exe = base_dir.join("cf-tunnel.exe");
    let (tg_token, tg_chat) = {
        let c = state.config.read().unwrap();
        (c.telegram_bot_token.clone(), c.telegram_chat_id.clone())
    };
    let pin_clone = cfg.pin.clone();
    let fps = cfg.fps;
    let quality = cfg.jpeg_quality;
    let state_tunnel = state.clone();

    tokio::spawn(async move {
        // Brief yield so listening socket binds cleanly before displaying QRs
        tokio::time::sleep(Duration::from_millis(150)).await;

        print_qr("WiFi / LAN (Android App — Scan in RemoteAI)", &local_http_url, &pin_clone);

        if cf_exe.exists() {
            println!("  Starting Cloudflare tunnel...");
            loop {
                match tunnel::start_cloudflared(&cf_exe, port).await {
                    Ok(cf_url) => {
                        print_qr(
                            "Cloudflare WAN (Works from anywhere — Scan in RemoteAI)",
                            &cf_url,
                            &pin_clone,
                        );
                        println!("  Waiting for connections...\n");
                        state_tunnel.broadcast_json(&json!({
                            "type": "tunnel_url",
                            "url": cf_url,
                        }));
                        if !tg_token.is_empty() {
                            telegram::send_message(
                                &tg_token,
                                &tg_chat,
                                &format!(
                                    "*RemoteAI Started*\n\nCloudflare: `{cf_url}`\nLocal: `{local_http_url}`\nHTTPS: `{local_https_url}`\nPIN: `{pin_clone}`\n{fps} FPS | {quality}%"
                                ),
                            )
                            .await
                            .ok();
                        }

                        // Wait until tunnel exits unexpectedly, then auto-restart cleanly
                        tunnel::wait_until_exit().await;
                        tracing::warn!("[cf-tunnel] Tunnel exited — restarting in 5s...");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    Err(e) => {
                        tracing::warn!("[cf-tunnel] Failed: {}", e);
                        if !tg_token.is_empty() {
                            telegram::send_message(
                                &tg_token,
                                &tg_chat,
                                &format!(
                                    "*RemoteAI Started* _(LAN only)_\n\nLocal: `{local_http_url}`\nPIN: `{pin_clone}`\nCloudflare failed: {e}"
                                ),
                            )
                            .await
                            .ok();
                        }
                        println!("\n  Waiting for connections (LAN only)...\n");
                        break;
                    }
                }
            }
        } else {
            println!("\n  Waiting for connections (LAN only — cf-tunnel.exe not found)...\n");
        }
    });

    // Bind main port (handles BOTH HTTP/WS and HTTPS/WSS simultaneously!)
    let main_addr: SocketAddr = format!("0.0.0.0:{}", port).parse()?;
    tracing::info!("[server] Listening on http(s)://0.0.0.0:{} (HTTP + HTTPS)", port);
    serve_tcp_port(main_addr, app, Some(tls_acceptor)).await?;

    Ok(())
}

fn local_ip() -> Option<String> {
    use std::net::UdpSocket;
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}
