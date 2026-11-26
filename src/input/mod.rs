pub mod interception;
pub mod keyboard;
pub mod mouse;

pub use keyboard::{start_keylogger, stop_keylogger, is_keylogger_active, get_keylog_buffer, set_keylog_callback};
pub use mouse::{mouse_move, mouse_click, mouse_scroll};
pub use interception::is_available as interception_available;
