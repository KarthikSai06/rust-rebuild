use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CursorPos { pub x: i32, pub y: i32 }

pub fn get_cursor_pos() -> CursorPos {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt).ok(); }
    CursorPos { x: pt.x, y: pt.y }
}
