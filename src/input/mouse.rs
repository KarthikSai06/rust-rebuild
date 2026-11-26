// Mouse input injection via Interception kernel driver.
// Falls back to SendInput if driver unavailable.

use anyhow::Result;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use super::interception::{
    self, MouseStroke,
    MOUSE_LEFT_DOWN, MOUSE_LEFT_UP,
    MOUSE_RIGHT_DOWN, MOUSE_RIGHT_UP,
    MOUSE_MIDDLE_DOWN, MOUSE_MIDDLE_UP,
    MOUSE_WHEEL, MOUSE_MOVE,
    MOUSE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP, MOUSE_RELATIVE,
};

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Convert pixel coordinates to 0–65535 normalized range (whole virtual desktop).
fn to_normalized(x: i32, y: i32) -> (i32, i32) {
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if vw <= 0 || vh <= 0 {
        return (0, 0);
    }
    let nx = (((x - vx) as f64 / vw as f64) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;
    let ny = (((y - vy) as f64 / vh as f64) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;
    (nx, ny)
}

// ── Public API ────────────────────────────────────────────────────────────────

pub fn mouse_move(x: i32, y: i32) -> Result<()> {
    if interception::is_available() {
        let (nx, ny) = to_normalized(x, y);
        let stroke = MouseStroke {
            state: MOUSE_MOVE,
            flags: MOUSE_ABSOLUTE | MOUSE_VIRTUAL_DESKTOP,
            rolling: 0,
            x: nx,
            y: ny,
            information: 0,
        };
        interception::send_mouse(&[stroke])?;
    } else {
        tracing::warn!("[mouse] Interception unavailable — using SendInput fallback");
        send_input_move(x, y);
    }
    Ok(())
}

pub fn mouse_click(x: i32, y: i32, button: &str, click_type: &str) -> Result<()> {
    mouse_move(x, y)?;
    std::thread::sleep(std::time::Duration::from_millis(10));

    let clicks = if click_type == "double" { 2 } else { 1 };

    if interception::is_available() {
        let (down, up) = match button {
            "right"  => (MOUSE_RIGHT_DOWN,  MOUSE_RIGHT_UP),
            "middle" => (MOUSE_MIDDLE_DOWN, MOUSE_MIDDLE_UP),
            _        => (MOUSE_LEFT_DOWN,   MOUSE_LEFT_UP),
        };
        for i in 0..clicks {
            let strokes = [
                MouseStroke { state: down, flags: MOUSE_RELATIVE, rolling: 0, x: 0, y: 0, information: 0 },
                MouseStroke { state: up,   flags: MOUSE_RELATIVE, rolling: 0, x: 0, y: 0, information: 0 },
            ];
            interception::send_mouse(&strokes)?;
            if i < clicks - 1 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    } else {
        let (down_flag, up_flag) = match button {
            "right"  => (MOUSEEVENTF_RIGHTDOWN,  MOUSEEVENTF_RIGHTUP),
            "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            _        => (MOUSEEVENTF_LEFTDOWN,   MOUSEEVENTF_LEFTUP),
        };
        unsafe {
            for i in 0..clicks {
                let inputs = [make_mouse_input(down_flag), make_mouse_input(up_flag)];
                SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                if i < clicks - 1 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
    }
    Ok(())
}

pub fn mouse_scroll(x: i32, y: i32, delta: i32) -> Result<()> {
    mouse_move(x, y)?;

    if interception::is_available() {
        let stroke = MouseStroke {
            state: MOUSE_WHEEL,
            flags: MOUSE_RELATIVE,
            rolling: (delta * 120) as i16,
            x: 0,
            y: 0,
            information: 0,
        };
        interception::send_mouse(&[stroke])?;
    } else {
        unsafe {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (delta * 120) as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }
    Ok(())
}

// ── SendInput helpers (fallback) ──────────────────────────────────────────────

fn send_input_move(x: i32, y: i32) {
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let nx = ((x - vx) as f64 / vw as f64 * 65535.0) as i32;
    let ny = ((y - vy) as f64 / vh as f64 * 65535.0) as i32;
    unsafe {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

unsafe fn make_mouse_input(flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0, dy: 0, mouseData: 0,
                dwFlags: flags, time: 0, dwExtraInfo: 0,
            },
        },
    }
}
