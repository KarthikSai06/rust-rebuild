use anyhow::{bail, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::MonitorInfo;

const SAMPLE_GRID: i32 = 8;
const REFRESH_INTERVAL: Duration = Duration::from_millis(1500);

pub fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

// ── Monitor enumeration ───────────────────────────────────────────────────────

unsafe extern "system" fn monitor_enum_proc(
    h_monitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        szDevice: [0u16; 32],
    };
    if GetMonitorInfoW(h_monitor, &mut info.monitorInfo).as_bool() {
        let r = info.monitorInfo.rcMonitor;
        let name: String = info
            .szDevice
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| char::from_u32(c as u32).unwrap_or('?'))
            .collect();
        let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
        let id = list.len();
        list.push(MonitorInfo {
            id,
            name,
            width: r.right - r.left,
            height: r.bottom - r.top,
            x: r.left,
            y: r.top,
            is_primary,
        });
    }
    TRUE
}

pub fn list_monitors() -> Vec<MonitorInfo> {
    let mut list = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(monitor_enum_proc),
            LPARAM(&mut list as *mut Vec<MonitorInfo> as isize),
        );
    }
    list
}

pub fn primary_screen_size() -> (i32, i32) {
    let monitors = list_monitors();
    if let Some(m) = monitors.iter().find(|m| m.is_primary).or_else(|| monitors.first()) {
        if m.width > 0 && m.height > 0 {
            return (m.width, m.height);
        }
    }
    unsafe {
        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        (w.max(1920), h.max(1080))
    }
}

fn monitor_bounds(monitor_idx: usize) -> Result<(i32, i32, i32, i32)> {
    let monitors = list_monitors();
    let (x, y, w, h) = if monitors.is_empty() {
        unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        }
    } else {
        let m = &monitors[monitor_idx.min(monitors.len() - 1)];
        (m.x, m.y, m.width, m.height)
    };

    if w <= 0 || h <= 0 {
        bail!("Invalid monitor dimensions: {}x{}", w, h);
    }
    Ok((x, y, w, h))
}

// ── Streaming capture session (reusable buffers + frame-change check) ─────────

pub struct CaptureSession {
    rgb_buf: Vec<u8>,
    last_sample: Vec<u32>,
    last_monitor: usize,
    last_quality: u32,
    last_sent_at: Instant,
}

impl CaptureSession {
    pub fn new() -> Self {
        Self {
            rgb_buf: Vec::new(),
            last_sample: Vec::new(),
            last_monitor: usize::MAX,
            last_quality: 0,
            last_sent_at: Instant::now() - Duration::from_secs(10),
        }
    }

    /// Capture the screen as JPEG bytes. Returns `Ok(None)` when `force == false`
    /// and the sampled frame grid hasn't changed recently (saves CPU & bandwidth).
    pub fn capture_frame(
        &mut self,
        monitor_idx: usize,
        quality: u32,
        force: bool,
    ) -> Result<Option<Vec<u8>>> {
        let (x, y, w, h) = monitor_bounds(monitor_idx)?;
        let need_send = force
            || monitor_idx != self.last_monitor
            || quality != self.last_quality
            || self.last_sent_at.elapsed() >= REFRESH_INTERVAL;

        let mut sample_buf = Vec::with_capacity((SAMPLE_GRID * SAMPLE_GRID) as usize);
        let mut changed = false;

        unsafe {
            capture_raw_bgra_into(x, y, w, h, |bgra_bytes| {
                sample_bgra_grid(bgra_bytes, w, h, &mut sample_buf);
                changed = sample_buf != self.last_sample;
                if !changed && !need_send {
                    return;
                }
                bgra_to_rgb(bgra_bytes, &mut self.rgb_buf);
            })?;
        }

        if !changed && !need_send {
            return Ok(None);
        }

        self.last_sample = sample_buf;
        self.last_monitor = monitor_idx;
        self.last_quality = quality;

        let jpeg = encode_rgb_jpeg(&self.rgb_buf, w as u32, h as u32, quality)?;
        self.last_sent_at = Instant::now();
        Ok(Some(jpeg))
    }
}

/// One-shot JPEG capture (used by GET /screenshot).
pub fn capture_jpeg(monitor_idx: usize, quality: u32) -> Result<Vec<u8>> {
    let (x, y, w, h) = monitor_bounds(monitor_idx)?;
    let mut rgb_buf = Vec::with_capacity((w * h * 3) as usize);
    unsafe {
        capture_raw_bgra_into(x, y, w, h, |bgra_bytes| {
            bgra_to_rgb(bgra_bytes, &mut rgb_buf);
        })?;
    }
    encode_rgb_jpeg(&rgb_buf, w as u32, h as u32, quality)
}

/// One-shot raw BGRA32 capture (used by native Windows OCR).
pub fn capture_raw_bgra(monitor_idx: usize) -> Result<(u32, u32, Vec<u8>)> {
    let (x, y, w, h) = monitor_bounds(monitor_idx)?;
    let mut bgra = Vec::new();
    unsafe {
        capture_raw_bgra_into(x, y, w, h, |bgra_bytes| {
            bgra = bgra_bytes.to_vec();
        })?;
    }
    Ok((w as u32, h as u32, bgra))
}

fn encode_rgb_jpeg(rgb: &[u8], w: u32, h: u32, quality: u32) -> Result<Vec<u8>> {
    let mut jpeg_buf = Vec::with_capacity((w * h / 4) as usize);
    let q = quality.clamp(1, 100) as u8;
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, q);
    encoder
        .encode(rgb, w, h, ExtendedColorType::Rgb8)
        .context("JPEG encoding")?;
    Ok(jpeg_buf)
}

fn bgra_to_rgb(bgra: &[u8], rgb: &mut Vec<u8>) {
    let pixel_count = bgra.len() / 4;
    rgb.resize(pixel_count * 3, 0);
    for (src, dst) in bgra.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
        dst[0] = src[2]; // R
        dst[1] = src[1]; // G
        dst[2] = src[0]; // B
    }
}

fn sample_bgra_grid(bgra: &[u8], w: i32, h: i32, out: &mut Vec<u32>) {
    out.clear();
    if w <= 0 || h <= 0 || bgra.len() < 4 {
        return;
    }
    let px_words = unsafe {
        std::slice::from_raw_parts(bgra.as_ptr() as *const u32, bgra.len() / 4)
    };
    for gy in 0..SAMPLE_GRID {
        let py = (h * (2 * gy + 1) / (2 * SAMPLE_GRID)).clamp(0, h - 1);
        for gx in 0..SAMPLE_GRID {
            let px = (w * (2 * gx + 1) / (2 * SAMPLE_GRID)).clamp(0, w - 1);
            let idx = (py * w + px) as usize;
            if let Some(&val) = px_words.get(idx) {
                out.push(val);
            }
        }
    }
}

unsafe fn capture_raw_bgra_into<F>(x: i32, y: i32, w: i32, h: i32, mut on_pixels: F) -> Result<()>
where
    F: FnMut(&[u8]),
{
    // Prefer GetDC(NULL) (entire virtual desktop); fall back to GetWindowDC(GetDesktopWindow()).
    let (dc_hwnd, hdc_src) = {
        let dc = GetDC(HWND::default());
        if !dc.is_invalid() {
            (HWND::default(), dc)
        } else {
            let desktop = GetDesktopWindow();
            let wdc = GetWindowDC(desktop);
            if wdc.is_invalid() {
                let err = std::io::Error::last_os_error();
                bail!("GetDC(NULL) and GetWindowDC(desktop) failed: {}", err);
            }
            (desktop, wdc)
        }
    };

    let hdc_dst = CreateCompatibleDC(hdc_src);
    if hdc_dst.is_invalid() {
        let err = std::io::Error::last_os_error();
        let _ = ReleaseDC(dc_hwnd, hdc_src);
        bail!("CreateCompatibleDC failed: {}", err);
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD::default()],
    };

    let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    let hbmp = match CreateDIBSection(hdc_src, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) {
        Ok(h) => h,
        Err(e) => {
            let _ = DeleteDC(hdc_dst);
            let _ = ReleaseDC(dc_hwnd, hdc_src);
            bail!("CreateDIBSection failed: {}", e);
        }
    };

    if bits_ptr.is_null() {
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(hdc_dst);
        let _ = ReleaseDC(dc_hwnd, hdc_src);
        bail!("CreateDIBSection returned null pixel pointer");
    }

    let old = SelectObject(hdc_dst, hbmp);

    // GDI BitBlt with SRCCOPY — captures desktop directly and bypasses WDA_EXCLUDEFROMCAPTURE.
    let blt_res = BitBlt(hdc_dst, 0, 0, w, h, hdc_src, x, y, SRCCOPY);
    let last_err = std::io::Error::last_os_error();

    let _ = SelectObject(hdc_dst, old);

    let result = if blt_res.is_ok() {
        let size = (w as usize) * (h as usize) * 4;
        let slice = std::slice::from_raw_parts(bits_ptr as *const u8, size);
        on_pixels(slice);
        Ok(())
    } else {
        Err(anyhow::anyhow!("BitBlt failed ({}): {}", blt_res.unwrap_err(), last_err))
    };

    let _ = DeleteObject(hbmp);
    let _ = DeleteDC(hdc_dst);
    let _ = ReleaseDC(dc_hwnd, hdc_src);

    result
}
