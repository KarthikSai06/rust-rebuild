#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod capture;
mod config;
mod gui;
mod input;
mod server;
mod telegram;
mod tls;
mod tunnel;
mod windows_api;

use anyhow::Result;

#[cfg(windows)]
fn init_windows_runtime(headless: bool) {
    use windows::Win32::System::Console::{
        AttachConsole, GetConsoleMode, GetStdHandle, SetConsoleCP, SetConsoleMode,
        SetConsoleOutputCP, ATTACH_PARENT_PROCESS, CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        STD_OUTPUT_HANDLE,
    };
    unsafe {
        if headless {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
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
fn init_windows_runtime(_headless: bool) {}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let headless = args.iter().any(|a| a == "--headless" || a == "--cli");
    let start_minimized = args.iter().any(|a| a == "--minimized" || a == "--background");

    init_windows_runtime(headless);

    // Single-instance check — focuses existing dashboard window if already running in background
    let _instance_guard = match gui::acquire_single_instance()? {
        Some(g) => g,
        None => return Ok(()),
    };

    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls ring crypto provider");

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "remoteai=info".parse().unwrap()),
        )
        .init();

    let state = server::create_state()?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    if headless {
        rt.block_on(server::run_server_tasks(state, true))?;
        return Ok(());
    }

    // Run server tasks cleanly on background Tokio thread while GUI + System Tray own the main UI thread
    let state_bg = state.clone();
    let rt_handle = rt.handle().clone();
    std::thread::spawn(move || {
        let _ = rt.block_on(server::run_server_tasks(state_bg, false));
    });

    gui::run_gui(state, rt_handle, start_minimized)
}
