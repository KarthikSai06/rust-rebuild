// Interception kernel-driver FFI — dynamic DLL loading.
// interception.dll must sit next to the exe.
//
// Driver devices:
//   Keyboards : 1..=10
//   Mice      : 11..=20
//
// We always inject on device 1 (keyboard) and device 11 (mouse).

use anyhow::{bail, Result};
use once_cell::sync::OnceCell;
use std::ffi::c_void;
use windows::core::s;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

// ── Interception constants ────────────────────────────────────────────────────

pub const KEYBOARD_DEVICE: i32 = 1;
pub const MOUSE_DEVICE: i32 = 11;

// Key states
pub const KEY_DOWN: u16 = 0x00;
pub const KEY_UP: u16 = 0x01;
pub const KEY_E0: u16 = 0x02; // extended key prefix

// Mouse state bits
pub const MOUSE_LEFT_DOWN: u16 = 0x001;
pub const MOUSE_LEFT_UP: u16 = 0x002;
pub const MOUSE_RIGHT_DOWN: u16 = 0x004;
pub const MOUSE_RIGHT_UP: u16 = 0x008;
pub const MOUSE_MIDDLE_DOWN: u16 = 0x010;
pub const MOUSE_MIDDLE_UP: u16 = 0x020;
pub const MOUSE_WHEEL: u16 = 0x400;
pub const MOUSE_MOVE: u16 = 0x1000; // has x/y data

// Mouse flag bits
pub const MOUSE_RELATIVE: u16 = 0x000;
pub const MOUSE_ABSOLUTE: u16 = 0x001;
pub const MOUSE_VIRTUAL_DESKTOP: u16 = 0x002;

// ── Wire types ────────────────────────────────────────────────────────────────

pub type ICtx = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KeyStroke {
    pub code: u16,
    pub state: u16,
    pub information: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MouseStroke {
    pub state: u16,
    pub flags: u16,
    pub rolling: i16,
    pub x: i32,
    pub y: i32,
    pub information: u32,
}

// Generic stroke union — we pass raw bytes, 20 bytes max (MouseStroke)
// KeyStroke is 8 bytes, MouseStroke is 16 bytes.
// interception_send takes *const u8 (opaque) + nstroke count.

// ── Function-pointer types ────────────────────────────────────────────────────

type FnCreateCtx = unsafe extern "C" fn() -> ICtx;
type FnDestroyCtx = unsafe extern "C" fn(ctx: ICtx);
type FnSend = unsafe extern "C" fn(ctx: ICtx, device: i32, stroke: *const u8, nstroke: u32) -> i32;

struct InterceptionLib {
    _lib: windows::Win32::Foundation::HMODULE, // keep alive
    #[allow(dead_code)]
    create_ctx: FnCreateCtx,
    destroy_ctx: FnDestroyCtx,
    send: FnSend,
    ctx: ICtx,
}

unsafe impl Send for InterceptionLib {}
unsafe impl Sync for InterceptionLib {}

impl Drop for InterceptionLib {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            unsafe { (self.destroy_ctx)(self.ctx) };
        }
    }
}

// ── Global singleton ──────────────────────────────────────────────────────────

static ILIB: OnceCell<Result<InterceptionLib, String>> = OnceCell::new();

fn get_lib() -> Result<&'static InterceptionLib> {
    let r = ILIB.get_or_init(|| unsafe { load_interception() });
    match r {
        Ok(lib) => Ok(lib),
        Err(e) => bail!("Interception not available: {}", e),
    }
}

unsafe fn load_interception() -> std::result::Result<InterceptionLib, String> {
    // Try loading from same directory as exe first, then PATH
    let lib = LoadLibraryA(s!("interception.dll"))
        .map_err(|e| format!("LoadLibrary(interception.dll) failed: {e}"))?;

    macro_rules! get_fn {
        ($name:expr, $ty:ty) => {{
            let proc = GetProcAddress(lib, windows::core::PCSTR::from_raw(
                concat!($name, "\0").as_ptr()
            ))
            .ok_or_else(|| format!("GetProcAddress({}) failed", $name))?;
            std::mem::transmute::<_, $ty>(proc)
        }};
    }

    let create_ctx: FnCreateCtx = get_fn!("interception_create_context", FnCreateCtx);
    let destroy_ctx: FnDestroyCtx = get_fn!("interception_destroy_context", FnDestroyCtx);
    let send: FnSend = get_fn!("interception_send", FnSend);

    let ctx = create_ctx();
    if ctx.is_null() {
        return Err(
            "interception_create_context() returned NULL — is the driver installed?".into(),
        );
    }

    tracing::info!("[interception] Driver loaded and context created ✓");
    Ok(InterceptionLib {
        _lib: lib,
        create_ctx,
        destroy_ctx,
        send,
        ctx,
    })
}

// ── Public send functions ─────────────────────────────────────────────────────

/// Send one or more keyboard strokes through the kernel driver.
pub fn send_key(strokes: &[KeyStroke]) -> Result<()> {
    let lib = get_lib()?;
    for s in strokes {
        unsafe {
            (lib.send)(lib.ctx, KEYBOARD_DEVICE, s as *const _ as *const u8, 1);
        }
    }
    Ok(())
}

/// Send one or more mouse strokes through the kernel driver.
pub fn send_mouse(strokes: &[MouseStroke]) -> Result<()> {
    let lib = get_lib()?;
    for s in strokes {
        unsafe {
            (lib.send)(lib.ctx, MOUSE_DEVICE, s as *const _ as *const u8, 1);
        }
    }
    Ok(())
}

/// Returns true if the Interception driver is loaded and context is valid.
pub fn is_available() -> bool {
    get_lib().is_ok()
}
