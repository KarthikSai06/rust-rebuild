use anyhow::Result;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::Arc;
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Icon as WindowIcon, WindowBuilder},
};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon as TrayIconImg, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
};
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
};
use wry::{http, PageLoadEvent, WebViewBuilder};

use crate::{server, telegram, windows_api};

const WINDOW_TITLE: &str = "RemoteAI Control Center";
const UI_HTML: &str = include_str!("gui.html");

#[derive(Debug)]
enum GuiEvent {
    RefreshState,
    Toast(String),
    WdaWindows(Value),
    ToolOutput(String),
    Tray(TrayIconEvent),
    Menu(MenuEvent),
}

pub struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Prevent duplicate servers when user double-clicks remoteai.exe while it is already running in tray.
/// Brings the existing hidden/minimized dashboard window back to front and returns `Ok(None)`.
pub fn acquire_single_instance() -> Result<Option<SingleInstanceGuard>> {
    unsafe {
        let handle = CreateMutexW(None, true, w!("Local\\RemoteAI_PC_Server_SingleInstance_v2"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            if let Ok(hwnd) = FindWindowW(None, w!("RemoteAI Control Center")) {
                if !hwnd.0.is_null() {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
            return Ok(None);
        }
        Ok(Some(SingleInstanceGuard(handle)))
    }
}

fn generate_brand_icon() -> Vec<u8> {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let idx = (y * size + x) * 4;
            // Rounded squircle mask
            let cx = (x as f32 - 15.5).abs();
            let cy = (y as f32 - 15.5).abs();
            let inside = cx < 13.5 && cy < 13.5 && (cx < 9.5 || cy < 9.5 || ((cx - 9.5).powi(2) + (cy - 9.5).powi(2)).sqrt() <= 4.0);
            if !inside {
                continue;
            }
            // Crisp monitor frame in white inside #2563EB squircle
            let monitor_border = (x >= 6 && x <= 25 && (y == 8 || y == 20))
                || ((y >= 8 && y <= 20) && (x == 6 || x == 7 || x == 24 || x == 25));
            let stand = (y == 21 || y == 22) && x >= 14 && x <= 17
                || y == 23 && x >= 11 && x <= 20;
            let signal_dot = x >= 14 && x <= 17 && y >= 13 && y <= 15;

            if monitor_border || stand || signal_dot {
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 255;
            } else {
                // Royal blue vertical subtle gradient (#2563EB -> #1D4ED8)
                let t = y as f32 / size as f32;
                rgba[idx] = (37.0 - t * 8.0) as u8;
                rgba[idx + 1] = (99.0 - t * 21.0) as u8;
                rgba[idx + 2] = (235.0 - t * 19.0) as u8;
                rgba[idx + 3] = 255;
            }
        }
    }
    rgba
}

fn eval_json_call(webview: &wry::WebView, fn_name: &str, json_str: &str) {
    let safe = json_str
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let script = format!(
        "try {{ window.{} && window.{}({}); }} catch (e) {{ console.error(e); }}",
        fn_name, fn_name, safe
    );
    if let Err(e) = webview.evaluate_script(&script) {
        tracing::warn!("evaluate_script({}) failed: {}", fn_name, e);
    }
}

fn handle_gui_action(
    body: &str,
    state: &server::AppState,
    proxy: &EventLoopProxy<GuiEvent>,
    rt_handle: &tokio::runtime::Handle,
) {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let action = val["action"].as_str().unwrap_or("");
    match action {
        "init" => {
            let _ = proxy.send_event(GuiEvent::RefreshState);
        }
        "hide_to_tray" => {
            let _ = proxy.send_event(GuiEvent::Menu(MenuEvent {
                id: tray_icon::menu::MenuId::new("__hide_window"),
            }));
        }
        "save_config" => {
            if let Ok(patch) = serde_json::from_value::<server::GuiConfigPatch>(val["patch"].clone()) {
                match state.apply_gui_config(patch) {
                    Ok(true) => {
                        let _ = proxy.send_event(GuiEvent::Toast(
                            "Saved! Restart app to apply new port.".into(),
                        ));
                    }
                    Ok(false) => {
                        let _ = proxy.send_event(GuiEvent::Toast("Settings saved & applied".into()));
                    }
                    Err(e) => {
                        let _ = proxy.send_event(GuiEvent::Toast(format!("Save error: {}", e)));
                    }
                }
                let _ = proxy.send_event(GuiEvent::RefreshState);
            }
        }
        "select_monitor" => {
            let id = val["id"].as_u64().unwrap_or(0) as usize;
            state.current_monitor.store(id, std::sync::atomic::Ordering::SeqCst);
            state.force_frame.store(true, std::sync::atomic::Ordering::SeqCst);
            state.capture_notify.notify_one();
            let _ = proxy.send_event(GuiEvent::RefreshState);
        }
        "restart_tunnel" => {
            state.tunnel_restart_notify.notify_one();
            let _ = proxy.send_event(GuiEvent::Toast("Restarting Cloudflare tunnel...".into()));
        }
        "copy_text" => {
            if let Some(txt) = val["text"].as_str() {
                let txt = txt.to_string();
                let toast = val["toast"].as_str().unwrap_or("Copied").to_string();
                let px = proxy.clone();
                std::thread::spawn(move || {
                    if windows_api::set_clipboard_text(&txt).is_ok() {
                        let _ = px.send_event(GuiEvent::Toast(toast));
                    }
                });
            }
        }
        "set_autostart" => {
            let enabled = val["enabled"].as_bool().unwrap_or(false);
            match windows_api::set_autostart(enabled) {
                Ok(()) => {
                    let _ = proxy.send_event(GuiEvent::Toast(if enabled {
                        "Windows startup enabled (tray mode)".into()
                    } else {
                        "Windows startup disabled".into()
                    }));
                    let _ = proxy.send_event(GuiEvent::RefreshState);
                }
                Err(e) => {
                    let _ = proxy.send_event(GuiEvent::Toast(format!("Startup update failed: {}", e)));
                }
            }
        }
        "test_telegram" => {
            let cfg = state.config.read().unwrap().clone();
            let px = proxy.clone();
            rt_handle.spawn(async move {
                if cfg.telegram_bot_token.is_empty() || cfg.telegram_chat_id.is_empty() {
                    let _ = px.send_event(GuiEvent::Toast("Enter Bot Token and Chat ID first".into()));
                    return;
                }
                match telegram::send_message(
                    &cfg.telegram_bot_token,
                    &cfg.telegram_chat_id,
                    "RemoteAI test notification succeeded.",
                )
                .await
                {
                    Ok(()) => {
                        let _ = px.send_event(GuiEvent::Toast("Telegram test sent!".into()));
                    }
                    Err(e) => {
                        let _ = px.send_event(GuiEvent::Toast(format!("Telegram error: {}", e)));
                    }
                }
            });
        }
        "fetch_wda_windows" => {
            let px = proxy.clone();
            std::thread::spawn(move || {
                let wins = windows_api::get_protected_windows();
                let _ = px.send_event(GuiEvent::WdaWindows(serde_json::json!(wins)));
            });
        }
        "disable_wda" => {
            let hwnd = val["hwnd"].as_u64().unwrap_or(0);
            let px = proxy.clone();
            let st = state.clone();
            std::thread::spawn(move || {
                match windows_api::disable_wda(hwnd) {
                    Ok(msg) => {
                        st.push_log("INFO", msg.clone());
                        let _ = px.send_event(GuiEvent::Toast(msg));
                    }
                    Err(e) => {
                        let _ = px.send_event(GuiEvent::Toast(format!("WDA bypass failed: {}", e)));
                    }
                }
                let wins = windows_api::get_protected_windows();
                let _ = px.send_event(GuiEvent::WdaWindows(serde_json::json!(wins)));
            });
        }
        "test_ocr" => {
            let monitor = state.current_monitor.load(std::sync::atomic::Ordering::Relaxed);
            let px = proxy.clone();
            std::thread::spawn(move || match windows_api::extract_screen_text(monitor) {
                Ok(items) => {
                    let preview: String = items
                        .iter()
                        .take(25)
                        .map(|i| i.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let msg = format!("OCR OK: {} word(s)\n\n{}", items.len(), preview);
                    let _ = px.send_event(GuiEvent::ToolOutput(msg));
                }
                Err(e) => {
                    let _ = px.send_event(GuiEvent::ToolOutput(format!("OCR failed: {}", e)));
                }
            });
        }
        "test_uia" => {
            let px = proxy.clone();
            std::thread::spawn(move || match windows_api::extract_ui_texts(None) {
                Ok(items) => {
                    let preview: String = items
                        .iter()
                        .take(12)
                        .map(|i| format!("[{}] {}", i.node_type, i.text))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let msg = format!("UIA OK: {} element(s)\n\n{}", items.len(), preview);
                    let _ = px.send_event(GuiEvent::ToolOutput(msg));
                }
                Err(e) => {
                    let _ = px.send_event(GuiEvent::ToolOutput(format!("UIA failed: {}", e)));
                }
            });
        }
        _ => {}
    }
}

pub fn run_gui(
    state: server::AppState,
    rt_handle: tokio::runtime::Handle,
    start_minimized: bool,
) -> Result<()> {
    let event_loop = EventLoopBuilder::<GuiEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Wire backend UI notifications -> wakes GUI loop without polling
    {
        let proxy_ui = proxy.clone();
        *state.ui_notify.lock().unwrap() = Some(Arc::new(move || {
            let _ = proxy_ui.send_event(GuiEvent::RefreshState);
        }));
    }

    // Wire tray events -> wakes GUI loop
    {
        let proxy_tray = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            let _ = proxy_tray.send_event(GuiEvent::Tray(event));
        }));
    }
    {
        let proxy_menu = proxy.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            let _ = proxy_menu.send_event(GuiEvent::Menu(event));
        })));
    }

    let icon_rgba = generate_brand_icon();
    let win_icon = WindowIcon::from_rgba(icon_rgba.clone(), 32, 32).ok();
    let tray_icon_img = TrayIconImg::from_rgba(icon_rgba, 32, 32)?;

    let window = WindowBuilder::new()
        .with_title(WINDOW_TITLE)
        .with_inner_size(LogicalSize::new(960.0, 680.0))
        .with_min_inner_size(LogicalSize::new(800.0, 560.0))
        .with_visible(!start_minimized)
        .with_window_icon(win_icon)
        .build(&event_loop)?;

    // Build tray menu items
    let tray_menu = Menu::new();
    let mi_open = MenuItem::new("Open RemoteAI Dashboard", true, None);
    let mi_copy_lan = MenuItem::new("Copy Local URL", true, None);
    let mi_copy_cf = MenuItem::new("Copy Cloudflare URL", true, None);
    let mi_restart_cf = MenuItem::new("Restart Cloudflare Tunnel", true, None);
    let mi_quit = MenuItem::new("Quit RemoteAI", true, None);

    let id_open = mi_open.id().clone();
    let id_copy_lan = mi_copy_lan.id().clone();
    let id_copy_cf = mi_copy_cf.id().clone();
    let id_restart_cf = mi_restart_cf.id().clone();
    let id_quit = mi_quit.id().clone();

    let _ = tray_menu.append_items(&[
        &mi_open,
        &PredefinedMenuItem::separator(),
        &mi_copy_lan,
        &mi_copy_cf,
        &mi_restart_cf,
        &PredefinedMenuItem::separator(),
        &mi_quit,
    ]);

    let _tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu))
        .with_tooltip("RemoteAI PC Server — Running in background")
        .with_icon(tray_icon_img)
        .build()?;

    let state_proto = state.clone();
    let proxy_proto = proxy.clone();
    let rt_proto = rt_handle.clone();

    let state_ipc = state.clone();
    let proxy_ipc = proxy.clone();
    let rt_ipc = rt_handle.clone();

    let proxy_load = proxy.clone();
    let win_for_ipc = &window;

    let webview = WebViewBuilder::new()
        .with_custom_protocol("remoteai".into(), move |_id, req| {
            let path = req.uri().path();
            if path == "/api/state" {
                let bytes = serde_json::to_vec(&state_proto.snapshot()).unwrap_or_else(|_| b"{}".to_vec());
                return http::Response::builder()
                    .status(200)
                    .header("Content-Type", "application/json; charset=utf-8")
                    .header("Cache-Control", "no-store")
                    .header("Access-Control-Allow-Origin", "*")
                    .body(Cow::Owned(bytes))
                    .unwrap_or_else(|_| http::Response::new(Cow::Borrowed(b"{}" as &[u8])));
            }
            if path == "/api/action" {
                let body = String::from_utf8_lossy(req.body());
                handle_gui_action(&body, &state_proto, &proxy_proto, &rt_proto);
                return http::Response::builder()
                    .status(200)
                    .header("Content-Type", "application/json; charset=utf-8")
                    .header("Cache-Control", "no-store")
                    .header("Access-Control-Allow-Origin", "*")
                    .body(Cow::Borrowed(b"{\"ok\":true}" as &[u8]))
                    .unwrap_or_else(|_| http::Response::new(Cow::Borrowed(b"{}" as &[u8])));
            }
            http::Response::builder()
                .status(200)
                .header("Content-Type", "text/html; charset=utf-8")
                .header("Cache-Control", "no-store")
                .body(Cow::Borrowed(UI_HTML.as_bytes()))
                .unwrap_or_else(|_| http::Response::new(Cow::Borrowed(b"" as &[u8])))
        })
        .with_url("remoteai://localhost/")
        .with_on_page_load_handler(move |event, _url| {
            if matches!(event, PageLoadEvent::Finished) {
                let _ = proxy_load.send_event(GuiEvent::RefreshState);
            }
        })
        .with_ipc_handler(move |req| {
            handle_gui_action(req.body(), &state_ipc, &proxy_ipc, &rt_ipc);
        })
        .build(win_for_ipc)?;

    // Ensure initial snapshot renders cleanly
    let _ = proxy.send_event(GuiEvent::RefreshState);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // Close button hides to background tray instead of killing the server!
                window.set_visible(false);
            }
            Event::UserEvent(GuiEvent::RefreshState) => {
                let snap = state.snapshot();
                if let Ok(json_str) = serde_json::to_string(&snap) {
                    eval_json_call(&webview, "__onServerState", &json_str);
                }
            }
            Event::UserEvent(GuiEvent::Toast(msg)) => {
                if let Ok(json_str) = serde_json::to_string(&msg) {
                    eval_json_call(&webview, "__onToast", &json_str);
                }
            }
            Event::UserEvent(GuiEvent::WdaWindows(val)) => {
                if let Ok(json_str) = serde_json::to_string(&val) {
                    eval_json_call(&webview, "__onWdaWindows", &json_str);
                }
            }
            Event::UserEvent(GuiEvent::ToolOutput(msg)) => {
                if let Ok(json_str) = serde_json::to_string(&msg) {
                    eval_json_call(&webview, "__onToolOutput", &json_str);
                }
            }
            Event::UserEvent(GuiEvent::Tray(tray_ev)) => {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } = tray_ev
                {
                    window.set_visible(true);
                    window.set_minimized(false);
                    window.set_focus();
                    let _ = proxy.send_event(GuiEvent::RefreshState);
                }
            }
            Event::UserEvent(GuiEvent::Menu(menu_ev)) => {
                if menu_ev.id.as_ref() == "__hide_window" {
                    window.set_visible(false);
                } else if menu_ev.id == id_open {
                    window.set_visible(true);
                    window.set_minimized(false);
                    window.set_focus();
                    let _ = proxy.send_event(GuiEvent::RefreshState);
                } else if menu_ev.id == id_copy_lan {
                    let snap = state.snapshot();
                    let _ = windows_api::set_clipboard_text(&snap.local_http_url);
                } else if menu_ev.id == id_copy_cf {
                    if let Some(url) = state.cloudflare_url.read().unwrap().clone() {
                        let _ = windows_api::set_clipboard_text(&url);
                    }
                } else if menu_ev.id == id_restart_cf {
                    state.tunnel_restart_notify.notify_one();
                } else if menu_ev.id == id_quit {
                    crate::tunnel::kill_tunnel();
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}
