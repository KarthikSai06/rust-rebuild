use serde::Serialize;
use windows::Win32::Foundation::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Debug, Clone, Serialize)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub title: String,
    #[serde(rename = "class")]
    pub class_name: String,
    pub process_name: String,
    pub pid: u32,
    pub visible: bool,
    pub wda_protected: bool,
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if !IsWindowVisible(hwnd).as_bool() {
        return TRUE;
    }

    let mut title_buf = [0u16; 512];
    let len = GetWindowTextW(hwnd, &mut title_buf);
    if len == 0 {
        return TRUE;
    }
    let title = String::from_utf16_lossy(&title_buf[..len as usize]);

    let mut class_buf = [0u16; 256];
    let clen = GetClassNameW(hwnd, &mut class_buf);
    let class_name = String::from_utf16_lossy(&class_buf[..clen as usize]);
    if class_name == "Progman" {
        return TRUE;
    }

    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let process_name = get_process_name(pid);

    let mut affinity = 0u32;
    GetWindowDisplayAffinity(hwnd, &mut affinity).ok();
    let wda_protected = affinity != 0;

    let list = &mut *(lparam.0 as *mut Vec<WindowInfo>);
    list.push(WindowInfo {
        hwnd: hwnd.0 as usize as u64,
        title,
        class_name,
        process_name,
        pid,
        visible: true,
        wda_protected,
    });

    TRUE
}

pub fn list_visible_windows() -> Vec<WindowInfo> {
    let mut list = Vec::new();
    unsafe {
        EnumWindows(
            Some(enum_proc),
            LPARAM(&mut list as *mut Vec<WindowInfo> as isize),
        )
        .ok();
    }
    list
}

fn get_process_name(pid: u32) -> String {
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    unsafe {
        let snap = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(h) => h,
            Err(_) => return "unknown".to_string(),
        };
        if snap == INVALID_HANDLE_VALUE {
            return "unknown".to_string();
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                if entry.th32ProcessID == pid {
                    let _ = CloseHandle(snap);
                    let name: String = entry
                        .szExeFile
                        .iter()
                        .take_while(|&&c| c != 0)
                        .map(|&c| char::from_u32(c as u32).unwrap_or('?'))
                        .collect();
                    return name;
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        "unknown".to_string()
    }
}
