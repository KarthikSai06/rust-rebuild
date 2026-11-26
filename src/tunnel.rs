use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const CREATE_NO_WINDOW: u32 = 0x08000000;

static CF_TUNNEL: Lazy<Mutex<Option<Child>>> = Lazy::new(|| Mutex::new(None));

/// Start a cloudflared quick tunnel (no login/token needed).
/// Connects over IPv4 loopback `http://127.0.0.1:{local_port}` (no IPv6 ::1 lookup stalls, no TLS verify issues).
/// Keeps draining both stdout and stderr continuously for the process lifetime so pipe writes never fail.
pub async fn start_cloudflared(exe_path: &std::path::Path, local_port: u16) -> Result<String> {
    if !exe_path.exists() {
        anyhow::bail!("cf-tunnel.exe not found at {}", exe_path.display());
    }

    kill_tunnel();

    // Always bind to IPv4 127.0.0.1 rather than "localhost" so Go never stalls/fails on IPv6 ::1.
    let local_url = format!("http://127.0.0.1:{}", local_port);
    let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
    let url_tx = Arc::new(Mutex::new(Some(url_tx)));
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let ready_tx = Arc::new(Mutex::new(Some(ready_tx)));

    let mut child = Command::new(exe_path)
        .args(["tunnel", "--no-autoupdate", "--url", &local_url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("Spawning cf-tunnel.exe")?;

    let stderr = child.stderr.take();
    let stdout = child.stdout.take();

    *CF_TUNNEL.lock().unwrap() = Some(child);

    if let Some(stderr) = stderr {
        let tx_clone = url_tx.clone();
        let ready_clone = ready_tx.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                tracing::debug!("[cf-tunnel stderr] {}", line);
                if let Some(url) = extract_tunnel_url(&line) {
                    if let Some(sender) = tx_clone.lock().unwrap().take() {
                        let _ = sender.send(url);
                    }
                    // Keep draining until EOF so cloudflared never hits ERROR_BROKEN_PIPE.
                }
                if line.contains("Registered tunnel connection") {
                    if let Some(r_sender) = ready_clone.lock().unwrap().take() {
                        let _ = r_sender.send(());
                    }
                }
            }
        });
    }

    if let Some(stdout) = stdout {
        let tx_clone = url_tx.clone();
        let ready_clone = ready_tx.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                tracing::debug!("[cf-tunnel stdout] {}", line);
                if let Some(url) = extract_tunnel_url(&line) {
                    if let Some(sender) = tx_clone.lock().unwrap().take() {
                        let _ = sender.send(url);
                    }
                }
                if line.contains("Registered tunnel connection") {
                    if let Some(r_sender) = ready_clone.lock().unwrap().take() {
                        let _ = r_sender.send(());
                    }
                }
            }
        });
    }

    match tokio::time::timeout(std::time::Duration::from_secs(30), url_rx).await {
        Ok(Ok(url)) => {
            // Wait up to 6s for first QUIC/HTTP2 edge connection registration + DNS propagation
            // before showing the QR so immediate scans don't fail or negative-cache DNS.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(6), ready_rx).await;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            Ok(url)
        }
        Ok(Err(_)) => anyhow::bail!("Cloudflare tunnel closed without producing a URL"),
        Err(_) => anyhow::bail!("Cloudflare tunnel timed out after 30 seconds"),
    }
}

/// Extract a valid quick-tunnel URL matching:
///   https://<subdomain>.trycloudflare.com
/// Excludes `api.trycloudflare.com` and non-tunnel Cloudflare links (e.g. website-terms).
fn extract_tunnel_url(line: &str) -> Option<String> {
    const SUFFIX: &str = ".trycloudflare.com";
    let mut search = line;

    while let Some(pos) = search.find("https://") {
        let after_scheme = &search[pos + "https://".len()..];
        let host_end = after_scheme
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'))
            .unwrap_or(after_scheme.len());
        let host = &after_scheme[..host_end];

        if let Some(sub) = host.strip_suffix(SUFFIX) {
            // Single-label subdomain (no dots), non-empty, not "api", doesn't start/end with '-'
            let valid_sub = !sub.is_empty()
                && sub != "api"
                && !sub.contains('.')
                && !sub.starts_with('-')
                && !sub.ends_with('-');
            if valid_sub {
                return Some(format!("https://{host}"));
            }
        }

        if host_end == 0 {
            search = &after_scheme[1..];
        } else {
            search = &after_scheme[host_end..];
        }
    }

    None
}

pub fn kill_tunnel() {
    if let Some(mut child) = CF_TUNNEL.lock().unwrap().take() {
        child.kill().ok();
        let _ = child.wait();
    }
}

/// Wait until the current tunnel process exits (used by auto-restart loop).
pub async fn wait_until_exit() {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let exited = {
            let mut guard = CF_TUNNEL.lock().unwrap();
            match guard.as_mut() {
                Some(child) => matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
                None => true,
            }
        };
        if exited {
            break;
        }
    }
}
