pub mod gdi;

use anyhow::Result;

/// Enable Per-Monitor V2 DPI awareness so capture dimensions, cursor coords,
/// and mouse normalization all operate in crisp native physical pixels.
pub fn enable_dpi_awareness() {
    gdi::enable_dpi_awareness();
}

/// Capture the full desktop (or a specific monitor index) as JPEG bytes.
/// Uses GDI BitBlt — bypasses WDA (Window Display Affinity).
pub fn capture_jpeg(monitor_idx: usize, quality: u32) -> Result<Vec<u8>> {
    gdi::capture_jpeg(monitor_idx, quality)
}

/// Capture raw BGRA32 pixels (width, height, bgra_bytes) for in-memory OCR.
pub fn capture_raw_bgra(monitor_idx: usize) -> Result<(u32, u32, Vec<u8>)> {
    gdi::capture_raw_bgra(monitor_idx)
}

/// List all monitors with their bounds (field names match Android MonitorInfo DTO).
pub fn list_monitors() -> Vec<MonitorInfo> {
    gdi::list_monitors()
}

/// Return primary monitor dimensions (width, height), guaranteed > 0.
pub fn primary_screen_size() -> (i32, i32) {
    gdi::primary_screen_size()
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MonitorInfo {
    pub id: usize,
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    #[serde(rename = "isPrimary")]
    pub is_primary: bool,
}
