pub mod wda;
pub mod windows_list;
pub mod cursor;
pub mod clipboard;
pub mod ocr;
pub mod uia;

pub use wda::{disable_wda, get_protected_windows};
pub use windows_list::list_visible_windows;
pub use cursor::get_cursor_pos;
pub use clipboard::{get_clipboard_text, set_clipboard_text};
pub use ocr::extract_screen_text;
pub use uia::{extract_ui_tree, extract_ui_texts};

/// Query HKCU Run autostart status for RemoteAI background tray startup.
pub fn is_autostart_enabled() -> bool {
    use windows::core::w;
    use windows::Win32::System::Registry::*;
    unsafe {
        let mut hkey = HKEY::default();
        let subkey = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey, 0, KEY_READ, &mut hkey).is_err() {
            return false;
        }
        let exists = RegQueryValueExW(hkey, w!("RemoteAI"), None, None, None, None).is_ok();
        let _ = RegCloseKey(hkey);
        exists
    }
}

/// Enable or disable Windows startup entry (`HKCU\...\Run\RemoteAI --minimized`).
pub fn set_autostart(enabled: bool) -> anyhow::Result<()> {
    use windows::core::{w, HSTRING};
    use windows::Win32::System::Registry::*;
    unsafe {
        let mut hkey = HKEY::default();
        let subkey = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        let st = RegOpenKeyExW(HKEY_CURRENT_USER, subkey, 0, KEY_SET_VALUE, &mut hkey);
        if st.is_err() {
            anyhow::bail!("RegOpenKeyExW failed: {:?}", st);
        }
        if enabled {
            let exe = std::env::current_exe()?;
            let val = format!("\"{}\" --minimized", exe.display());
            let wide: Vec<u16> = HSTRING::from(&val).as_wide().iter().copied().chain(Some(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let res = RegSetValueExW(hkey, w!("RemoteAI"), 0, REG_SZ, Some(bytes));
            let _ = RegCloseKey(hkey);
            if res.is_err() {
                anyhow::bail!("RegSetValueExW failed: {:?}", res);
            }
        } else {
            let _ = RegDeleteValueW(hkey, w!("RemoteAI"));
            let _ = RegCloseKey(hkey);
        }
    }
    Ok(())
}
