# RemoteAI PC Server (Native Rust)

Single native Windows executable (`remoteai.exe`) implementing the RemoteAI PC server — zero Node.js, Python, or C# runtime dependencies.

## Features

- Dual-protocol HTTP/1.1 + HTTPS/TLS listener on port `8762` (`http://`, `https://`, `ws://`, `wss://`) + fallback HTTP on `8763`
- Android WebSocket screen streaming (`/stream` and `/ws`) using GDI `BitBlt` (WDA bypass) with Per-Monitor V2 DPI awareness and frame-change diffing
- Input injection via the **Interception** kernel driver (`interception.dll`) with automatic `SendInput` fallback
- Remote WDA inspection & bypass (`CreateRemoteThread` + shellcode)
- Clipboard sync (`GET/POST /clipboard`), live `WH_KEYBOARD_LL` keylogger streaming, window/monitor listing
- Built-in **Cloudflare Quick Tunnel** (`cf-tunnel.exe`) with automatic restart & Telegram startup notifications

## Setup

1. Copy `config.example.json` to `config.json` next to `remoteai.exe` and configure your `pin`, `fps`, `jpegQuality`, and optional Telegram credentials.
2. Place `cf-tunnel.exe` and `interception.dll` next to `remoteai.exe` (or run `assets/InterceptionInstaller.exe` as Administrator to install the kernel driver).
3. Build with Cargo:
   ```sh
   cargo build --release
   ```
