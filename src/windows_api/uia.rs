use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::HashSet;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const MAX_NODES: usize = 2500;
const WM_GETOBJECT_MSG: u32 = 0x003D;
const UIA_ROOT_OBJECT_ID: isize = -25;

#[derive(Debug, Clone, Serialize)]
pub struct UiRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiNode {
    pub name: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub automation_id: String,
    pub class_name: String,
    pub value: String,
    pub help_text: String,
    pub is_enabled: bool,
    pub is_offscreen: bool,
    pub toggle_state: Option<&'static str>,
    pub is_selected: Option<bool>,
    pub expand_state: Option<&'static str>,
    pub rect: Option<UiRect>,
    pub children: Vec<UiNode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UiTextItem {
    pub text: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub rect: Option<UiRect>,
}

fn clean_text(raw: &str) -> String {
    raw.replace(['\u{200b}', '\u{200c}', '\u{200d}', '\u{feff}'], "")
        .trim()
        .to_string()
}

fn control_type_name(id: UIA_CONTROLTYPE_ID) -> &'static str {
    match id.0 {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Link",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "Control",
    }
}

unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<HWND>);
    list.push(hwnd);
    TRUE
}

/// Wake Chromium / Electron virtual accessibility tree if present (same signal as uia_extractor.py).
fn trigger_chromium_accessibility(top_hwnd: HWND) -> bool {
    let mut found_render = false;
    unsafe {
        let _ = SendMessageTimeoutW(
            top_hwnd,
            WM_GETOBJECT_MSG,
            WPARAM(0),
            LPARAM(UIA_ROOT_OBJECT_ID),
            SMTO_ABORTIFHUNG,
            300,
            None,
        );

        let mut children = Vec::new();
        let _ = EnumChildWindows(
            top_hwnd,
            Some(enum_child_proc),
            LPARAM(&mut children as *mut Vec<HWND> as isize),
        );

        let mut cls = [0u16; 256];
        for child in children {
            let len = GetClassNameW(child, &mut cls);
            let name = String::from_utf16_lossy(&cls[..len as usize]);
            if name == "Chrome_RenderWidgetHostHWND" {
                let _ = SendMessageTimeoutW(
                    child,
                    WM_GETOBJECT_MSG,
                    WPARAM(0),
                    LPARAM(UIA_ROOT_OBJECT_ID),
                    SMTO_ABORTIFHUNG,
                    300,
                    None,
                );
                found_render = true;
            }
        }
    }
    found_render
}

fn resolve_target_hwnd(hwnd_opt: Option<u64>) -> Result<HWND> {
    let hwnd = match hwnd_opt {
        Some(v) if v != 0 => HWND(v as *mut std::ffi::c_void),
        _ => unsafe { GetForegroundWindow() },
    };
    if hwnd.0.is_null() {
        bail!("No active foreground window found");
    }
    Ok(hwnd)
}

unsafe fn get_element_value_and_text(el: &IUIAutomationElement, name: &str) -> (String, Vec<String>) {
    let mut texts = Vec::new();
    let mut primary_value = String::new();

    if !name.is_empty() {
        texts.push(name.to_string());
    }

    if let Ok(vp) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
        if let Ok(val) = vp.CurrentValue() {
            let v = clean_text(&val.to_string());
            if !v.is_empty() {
                primary_value = v.clone();
                texts.push(v);
            }
        }
    }

    if let Ok(tp) = el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
        if let Ok(range) = tp.DocumentRange() {
            if let Ok(t) = range.GetText(-1) {
                let txt = clean_text(&t.to_string());
                if !txt.is_empty() {
                    if primary_value.is_empty() {
                        primary_value = txt.chars().take(1000).collect();
                    }
                    texts.push(txt);
                }
            }
        }
    }

    if let Ok(lp) =
        el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
    {
        if let Ok(n) = lp.CurrentName() {
            let s = clean_text(&n.to_string());
            if !s.is_empty() {
                texts.push(s);
            }
        }
        if let Ok(v) = lp.CurrentValue() {
            let s = clean_text(&v.to_string());
            if !s.is_empty() {
                if primary_value.is_empty() {
                    primary_value = s.clone();
                }
                texts.push(s);
            }
        }
        if let Ok(d) = lp.CurrentDescription() {
            let s = clean_text(&d.to_string());
            if !s.is_empty() {
                texts.push(s);
            }
        }
    }

    let mut deduped = Vec::new();
    for t in texts {
        if !t.is_empty() && !deduped.contains(&t) {
            deduped.push(t);
        }
    }

    (primary_value, deduped)
}

unsafe fn read_rect(el: &IUIAutomationElement) -> Option<UiRect> {
    if let Ok(r) = el.CurrentBoundingRectangle() {
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        if w > 0 && h > 0 {
            return Some(UiRect {
                x: r.left,
                y: r.top,
                w,
                h,
            });
        }
    }
    None
}

unsafe fn walk_tree(
    walker: &IUIAutomationTreeWalker,
    el: &IUIAutomationElement,
    depth: usize,
    max_depth: usize,
    node_count: &mut usize,
) -> UiNode {
    *node_count += 1;

    let name = el
        .CurrentName()
        .map(|s| clean_text(&s.to_string()))
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect::<String>();

    let node_type = el
        .CurrentControlType()
        .map(control_type_name)
        .unwrap_or("Control")
        .to_string();

    let automation_id = el
        .CurrentAutomationId()
        .map(|s| s.to_string())
        .unwrap_or_default();

    let class_name = el
        .CurrentClassName()
        .map(|s| s.to_string())
        .unwrap_or_default();

    let help_text = el
        .CurrentHelpText()
        .map(|s| s.to_string())
        .unwrap_or_default();

    let is_enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
    let is_offscreen = el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);

    let (value, _) = get_element_value_and_text(el, &name);
    let value: String = value.chars().take(1000).collect();

    let toggle_state = el
        .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
        .ok()
        .and_then(|p| p.CurrentToggleState().ok())
        .map(|s| match s.0 {
            1 => "On",
            2 => "Indeterminate",
            _ => "Off",
        });

    let is_selected = el
        .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        .ok()
        .and_then(|p| p.CurrentIsSelected().ok())
        .map(|b| b.as_bool());

    let expand_state = el
        .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
        .ok()
        .and_then(|p| p.CurrentExpandCollapseState().ok())
        .and_then(|s| match s.0 {
            0 => Some("Collapsed"),
            1 => Some("Expanded"),
            2 => Some("PartiallyExpanded"),
            _ => None,
        });

    let rect = read_rect(el);
    let mut children = Vec::new();

    if depth < max_depth && *node_count < MAX_NODES {
        if let Ok(mut child) = walker.GetFirstChildElement(el) {
            loop {
                children.push(walk_tree(walker, &child, depth + 1, max_depth, node_count));
                if *node_count >= MAX_NODES {
                    break;
                }
                match walker.GetNextSiblingElement(&child) {
                    Ok(next) => child = next,
                    Err(_) => break,
                }
            }
        }
    }

    UiNode {
        name,
        node_type,
        automation_id,
        class_name,
        value,
        help_text,
        is_enabled,
        is_offscreen,
        toggle_state,
        is_selected,
        expand_state,
        rect,
        children,
    }
}

unsafe fn walk_texts(
    walker: &IUIAutomationTreeWalker,
    el: &IUIAutomationElement,
    depth: usize,
    max_depth: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<UiTextItem>,
    node_count: &mut usize,
) {
    if depth > max_depth || *node_count >= MAX_NODES {
        return;
    }
    *node_count += 1;

    let name = el
        .CurrentName()
        .map(|s| clean_text(&s.to_string()))
        .unwrap_or_default();
    let (_, deduped_texts) = get_element_value_and_text(el, &name);

    if !deduped_texts.is_empty() {
        let joined: String = deduped_texts.join(" | ").chars().take(2000).collect();
        let rect = read_rect(el);
        let sig = match &rect {
            Some(r) => format!("{}@{},{},{},{}", joined, r.x, r.y, r.w, r.h),
            None => joined.clone(),
        };
        if seen.insert(sig) {
            let node_type = el
                .CurrentControlType()
                .map(control_type_name)
                .unwrap_or("Control")
                .to_string();
            out.push(UiTextItem {
                text: joined,
                node_type,
                rect,
            });
        }
    }

    if let Ok(mut child) = walker.GetFirstChildElement(el) {
        loop {
            walk_texts(walker, &child, depth + 1, max_depth, seen, out, node_count);
            if *node_count >= MAX_NODES {
                break;
            }
            match walker.GetNextSiblingElement(&child) {
                Ok(next) => child = next,
                Err(_) => break,
            }
        }
    }
}

unsafe fn open_uia_root(hwnd: HWND) -> Result<(IUIAutomation, IUIAutomationTreeWalker, IUIAutomationElement)> {
    let found_render = trigger_chromium_accessibility(hwnd);
    if found_render {
        std::thread::sleep(std::time::Duration::from_millis(650));
    }

    let automation: IUIAutomation =
        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            .context("Creating CUIAutomation COM instance")?;
    let walker = automation
        .ControlViewWalker()
        .context("Getting ControlViewWalker")?;

    let mut root = automation
        .ElementFromHandle(hwnd)
        .context("ElementFromHandle failed")?;

    if found_render && walker.GetFirstChildElement(&root).is_err() {
        trigger_chromium_accessibility(hwnd);
        std::thread::sleep(std::time::Duration::from_millis(900));
        if let Ok(r2) = automation.ElementFromHandle(hwnd) {
            root = r2;
        }
    }

    Ok((automation, walker, root))
}

pub fn extract_ui_tree(hwnd_opt: Option<u64>, max_depth: usize) -> Result<UiNode> {
    let hwnd = resolve_target_hwnd(hwnd_opt)?;
    let depth = max_depth.clamp(1, 16);

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let did_init = hr.is_ok();
        let res = (|| {
            let (_auto, walker, root) = open_uia_root(hwnd)?;
            let mut count = 0usize;
            Ok(walk_tree(&walker, &root, 0, depth, &mut count))
        })();
        if did_init {
            CoUninitialize();
        }
        res
    }
}

pub fn extract_ui_texts(hwnd_opt: Option<u64>) -> Result<Vec<UiTextItem>> {
    let hwnd = resolve_target_hwnd(hwnd_opt)?;

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let did_init = hr.is_ok();
        let res = (|| {
            let (_auto, walker, root) = open_uia_root(hwnd)?;
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            let mut count = 0usize;
            walk_texts(&walker, &root, 0, 24, &mut seen, &mut out, &mut count);
            Ok(out)
        })();
        if did_init {
            CoUninitialize();
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uia_com_walk_root_smoke_test() {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let did_init = hr.is_ok();
            let res: Result<UiNode> = (|| {
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                        .context("Creating CUIAutomation COM instance")?;
                let walker = automation
                    .ControlViewWalker()
                    .context("Getting ControlViewWalker")?;
                let root = automation
                    .GetRootElement()
                    .context("Getting UIA RootElement")?;
                let mut count = 0usize;
                Ok(walk_tree(&walker, &root, 0, 1, &mut count))
            })();
            if did_init {
                CoUninitialize();
            }
            let node = res.expect("UIA COM walk should succeed cleanly");
            println!(
                "UIA root node type={}, name={:?}, children={}",
                node.node_type,
                node.name,
                node.children.len()
            );
            assert!(!node.node_type.is_empty());
        }
    }
}
