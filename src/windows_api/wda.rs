use anyhow::{bail, Result};
use serde::Serialize;
use windows::Win32::Foundation::*;
use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const WDA_NONE: u32 = 0;

#[derive(Debug, Clone, Serialize)]
pub struct ProtectedWindow {
    pub hwnd: u64,
    pub title: String,
    #[serde(rename = "class")]
    pub class_name: String,
    pub pid: u32,
    pub affinity: u32,
}

/// Get all visible windows that have WDA protection set.
pub fn get_protected_windows() -> Vec<ProtectedWindow> {
    let mut result = Vec::new();

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let list = &mut *(lparam.0 as *mut Vec<ProtectedWindow>);
        let mut affinity = 0u32;
        if GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() && affinity != 0 {
            let mut buf = [0u16; 512];
            let len = GetWindowTextW(hwnd, &mut buf);
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            let mut class_buf = [0u16; 256];
            let clen = GetClassNameW(hwnd, &mut class_buf);
            let class_name = String::from_utf16_lossy(&class_buf[..clen as usize]);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            list.push(ProtectedWindow {
                hwnd: hwnd.0 as u64,
                title,
                class_name,
                pid,
                affinity,
            });
        }
        TRUE
    }

    unsafe {
        EnumWindows(Some(cb), LPARAM(&mut result as *mut _ as isize)).ok();
    }
    result
}

/// Disable WDA on a window owned by another process.
/// Uses CreateRemoteThread to call SetWindowDisplayAffinity(hwnd, WDA_NONE)
/// from inside the target process (only the owner process can change its own WDA).
pub fn disable_wda(hwnd_val: u64) -> Result<String> {
    // windows 0.58: HWND wraps *mut c_void
    let hwnd = HWND(hwnd_val as *mut std::ffi::c_void);

    let mut affinity = 0u32;
    unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity)?; }

    if affinity == WDA_NONE {
        return Ok(format!("[WDA] HWND 0x{:X} already WDA_NONE — nothing to do", hwnd_val));
    }

    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)); }
    if pid == 0 { bail!("Could not get PID from HWND 0x{:X}", hwnd_val); }

    // Resolve SetWindowDisplayAffinity in user32.dll (same ASLR base in every process)
    let (fn_addr, hwnd_i64) = unsafe {
        let user32 = GetModuleHandleW(w!("user32.dll"))?;
        let addr = GetProcAddress(user32, s!("SetWindowDisplayAffinity"))
            .ok_or_else(|| anyhow::anyhow!("GetProcAddress failed"))?;
        (addr as i64, hwnd_val as i64)
    };

    // 36-byte x64 shellcode:
    //   sub rsp, 28h
    //   mov rcx, <hwnd>
    //   mov edx, 0            ; WDA_NONE
    //   mov rax, <fn_addr>
    //   call rax
    //   add rsp, 28h
    //   ret
    let mut sc = [0u8; 36];
    let mut p = 0usize;
    sc[p..p+4].copy_from_slice(&[0x48, 0x83, 0xEC, 0x28]); p += 4; // sub rsp,28h
    sc[p] = 0x48; sc[p+1] = 0xB9; p += 2;                          // mov rcx, imm64
    sc[p..p+8].copy_from_slice(&hwnd_i64.to_le_bytes()); p += 8;
    sc[p] = 0xBA; p += 1;                                           // mov edx, imm32
    sc[p..p+4].copy_from_slice(&0u32.to_le_bytes()); p += 4;
    sc[p] = 0x48; sc[p+1] = 0xB8; p += 2;                          // mov rax, imm64
    sc[p..p+8].copy_from_slice(&fn_addr.to_le_bytes()); p += 8;
    sc[p] = 0xFF; sc[p+1] = 0xD0; p += 2;                          // call rax
    sc[p..p+4].copy_from_slice(&[0x48, 0x83, 0xC4, 0x28]); p += 4; // add rsp,28h
    sc[p] = 0xC3;                                                   // ret

    unsafe {
        let hproc = OpenProcess(PROCESS_ALL_ACCESS, false, pid)?;

        let remote_mem = VirtualAllocEx(
            hproc, None, p + 1,
            MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE,
        );
        if remote_mem.is_null() {
            CloseHandle(hproc)?;
            bail!("VirtualAllocEx failed");
        }

        WriteProcessMemory(hproc, remote_mem, sc.as_ptr().cast(), p, None)?;

        let hthread = CreateRemoteThread(
            hproc, None, 0,
            Some(std::mem::transmute(remote_mem)),
            None, 0, None,
        )?;

        WaitForSingleObject(hthread, 3000);
        CloseHandle(hthread)?;
        VirtualFreeEx(hproc, remote_mem, 0, MEM_RELEASE)?;
        CloseHandle(hproc)?;
    }

    let mut new_aff = 0u32;
    unsafe { GetWindowDisplayAffinity(hwnd, &mut new_aff).ok(); }

    let status = if new_aff == WDA_NONE {
        "[WDA] SUCCESS — window is now capturable"
    } else {
        "[WDA] Remote thread ran but affinity unchanged"
    };

    Ok(format!("{} (HWND=0x{:X} PID={})", status, hwnd_val, pid))
}
