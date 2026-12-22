// Reading a window through Windows accessibility: one cached fetch of the whole tree, so a
// read costs one trip into the app however many controls it has.
use crate::lines::{self, Parts};
use crate::win::Hwnd;
use std::{
    sync::mpsc,
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
            Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData},
            Variant::VARIANT,
        },
        UI::Accessibility::*,
    },
    core::{BSTR, Interface},
};

/// A click that opens a modal dialog does not return until the dialog closes, so stop waiting.
const INVOKE_WAIT: Duration = Duration::from_millis(1500);
const MAX_TEXT: i32 = 200_000;
const MAX_DEPTH: usize = 64;
const MAX_LIVE_NODES: usize = 4000;
const MAX_LIVE_VISITED: usize = MAX_LIVE_NODES * 4;
const MAX_SAFEARRAY_ITEMS: usize = 65_536;

pub fn enter_com() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

#[derive(Clone)]
pub struct Element(pub IUIAutomationElement);

// Controls are only used from multithreaded COM, where these pointers are free to move.
unsafe impl Send for Element {}
unsafe impl Sync for Element {}

#[derive(Clone, Copy, Default)]
pub struct Can {
    pub invoke: bool,
    pub toggle: bool,
    pub select: bool,
    pub expand: bool,
    pub value: bool,
    pub range: bool,
    pub scroll: bool,
    pub scroll_item: bool,
    pub legacy: bool,
    /// True only when `LegacyIAccessible` advertises a non-empty `DefaultAction` string; WinUI
    /// elements often expose `LegacyIAccessible` with an empty default action that fails `DoDefaultAction`.
    pub legacy_default: bool,
}

#[derive(Clone)]
pub struct Node {
    pub runtime: Vec<i32>,
    pub identity: String,
    // The automation id as the app gave it, numbers included: common dialogs name their parts this way.
    pub control_id: String,
    pub parts: Parts,
    pub rect: (i32, i32, i32, i32),
    pub native: Hwnd,
    pub can: Can,
    pub element: Element,
    // Scrolled out of its list's box, though the app does not say so: kept to be found by name,
    // but not listed.
    pub outside: bool,
    // For a row of a list with a window of its own, and what is in it: where that list shows its rows.
    pub shows: Option<(i32, i32, i32, i32)>,
}

impl Node {
    /// Whether this control, with its box at `rect` now, cannot be pressed there: its row is out
    /// of its list's view, or so far cut off that its middle is.
    pub fn beyond(&self, rect: (i32, i32, i32, i32)) -> bool {
        let placed = rect.2 > 0 && rect.3 > 0;
        self.shows.is_some_and(|area| if placed { beyond(area, rect) } else { self.outside })
    }

    /// Where to press this control, with its box at `rect` now: all of it, or the part its list
    /// shows when its middle is not in that, as with a row wider than its list.
    pub fn pressed_at(&self, rect: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
        let (x, y) = (rect.0 + rect.2 / 2, rect.1 + rect.3 / 2);
        let middle_shows = self.shows.is_none_or(|area| (area.0..area.0 + area.2).contains(&x) && (area.1..area.1 + area.3).contains(&y));
        if middle_shows { rect } else { self.part_in_view(rect).unwrap_or(rect) }
    }

    /// The part of this control, with its box at `rect` now, that its list shows. None when its
    /// row is out of view.
    pub fn part_in_view(&self, rect: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
        self.shows.filter(|area| !out_of(*area, rect)).and_then(|area| cut(area, rect))
    }
}

pub struct Uia {
    auto: IUIAutomation,
    cache: IUIAutomationCacheRequest,
}

unsafe impl Send for Uia {}
unsafe impl Sync for Uia {}

fn text(result: windows::core::Result<BSTR>) -> String {
    result.map(|s| s.to_string()).unwrap_or_default()
}

/// A text box that takes no typing, marked so in `see` as `set` and `type` refuse it: an edit box
/// that says so, or a text box with a window of its own made read-only. A document's word is left
/// out: a web page reports itself read-only, yet keys typed there still reach it.
fn read_only_box(role: Option<&str>, enabled: bool, says_read_only: bool, native: Hwnd) -> bool {
    enabled && ((role == Some("edit") && says_read_only) || (matches!(role, Some("edit" | "document")) && crate::act::is_read_only_window(native)))
}

/// UIA control types of text boxes: an edit box and a document.
const EDIT_KIND: i32 = 50004;
const DOCUMENT_KIND: i32 = 50030;

/// What a control's text is, from its document `body`, its `value` (each None when it has none)
/// and its UIA control type: the first that holds text, else its name. An empty text box is
/// empty: its name is only its label.
fn pick_text(body: Option<String>, value: Option<String>, kind: i32, name: impl FnOnce() -> String) -> String {
    if let Some(body) = body.as_ref().filter(|b| !b.is_empty()) {
        return body.clone();
    }
    if let Some(value) = value.as_ref().filter(|v| !v.is_empty()) {
        return value.clone();
    }
    let text_box = matches!(kind, EDIT_KIND | DOCUMENT_KIND);
    if text_box && (body.is_some() || value.is_some()) { String::new() } else { name() }
}

fn flag(result: windows::core::Result<windows::core::BOOL>) -> bool {
    result.map(|b| b.as_bool()).unwrap_or(false)
}

unsafe fn cached_bool(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> bool {
    unsafe { el.GetCachedPropertyValue(id) }.ok().and_then(|v: VARIANT| bool::try_from(&v).ok()).unwrap_or(false)
}

unsafe fn cached_i32(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<i32> {
    unsafe { el.GetCachedPropertyValue(id) }.ok().and_then(|v: VARIANT| i32::try_from(&v).ok())
}

unsafe fn cached_f64(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<f64> {
    unsafe { el.GetCachedPropertyValue(id) }.ok().and_then(|v: VARIANT| f64::try_from(&v).ok())
}

unsafe fn cached_text(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> String {
    unsafe { el.GetCachedPropertyValue(id) }.ok().and_then(|v: VARIANT| BSTR::try_from(&v).ok()).map(|s| s.to_string()).unwrap_or_default()
}

fn safe_array_count(low: i32, high: i32) -> usize {
    (high as i64 - low as i64 + 1).clamp(0, MAX_SAFEARRAY_ITEMS as i64) as usize
}

fn walk_budget_exhausted(depth: usize, max_depth: usize, nodes: usize, max_nodes: usize, visited: usize, max_visited: usize) -> bool {
    depth > max_depth || nodes >= max_nodes || visited >= max_visited
}

unsafe fn runtime_id(el: &IUIAutomationElement) -> Vec<i32> {
    unsafe {
        let Ok(array) = el.GetRuntimeId() else { return Vec::new() };
        if array.is_null() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let (Ok(low), Ok(high)) = (SafeArrayGetLBound(array, 1), SafeArrayGetUBound(array, 1)) {
            let mut data = std::ptr::null_mut();
            if SafeArrayAccessData(array, &mut data).is_ok() {
                if !data.is_null() {
                    let count = safe_array_count(low, high);
                    out.extend_from_slice(std::slice::from_raw_parts(data as *const i32, count));
                }
                let _ = SafeArrayUnaccessData(array);
            }
        }
        let _ = SafeArrayDestroy(array);
        out
    }
}

/// The rectangles a text range covers on the screen, as left, top, width and height.
fn rects_of(range: &IUIAutomationTextRange) -> Vec<(i32, i32, i32, i32)> {
    unsafe {
        let Ok(array) = range.GetBoundingRectangles() else { return Vec::new() };
        if array.is_null() {
            return Vec::new();
        }
        let mut numbers: Vec<f64> = Vec::new();
        if let (Ok(low), Ok(high)) = (SafeArrayGetLBound(array, 1), SafeArrayGetUBound(array, 1)) {
            let mut data = std::ptr::null_mut();
            if SafeArrayAccessData(array, &mut data).is_ok() {
                if !data.is_null() {
                    let count = safe_array_count(low, high);
                    numbers.extend_from_slice(std::slice::from_raw_parts(data as *const f64, count));
                }
                let _ = SafeArrayUnaccessData(array);
            }
        }
        let _ = SafeArrayDestroy(array);
        numbers
            .as_chunks::<4>()
            .0
            .iter()
            .map(|r| (r[0].round() as i32, r[1].round() as i32, r[2].round() as i32, r[3].round() as i32))
            .filter(|r| r.3 > 0)
            .collect()
    }
}

fn rect_of(r: RECT) -> (i32, i32, i32, i32) {
    (r.left, r.top, r.right.saturating_sub(r.left), r.bottom.saturating_sub(r.top))
}

/// Whether a reply from `say` is Windows telling that the app's side of the call is gone: an app
/// closing a window mid-read throws, or drops, the call (RPC_E_SERVERFAULT, RPC_S_SERVER_UNAVAILABLE,
/// RPC_S_CALL_FAILED).
pub fn is_server_gone(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    ["0x80010105", "0x800706ba", "0x800706be"].iter().any(|code| message.contains(code))
}

fn say(error: windows::core::Error) -> String {
    let code = error.code().0 as u32;
    match code {
        0x8004_0201 | 0x8004_0200 => "that control is gone".into(),
        0x8007_0005 => "blocked: the window runs as administrator".into(),
        _ => format!("Windows refused: {code:#x} {}", error.message()),
    }
}

impl Uia {
    /// The control with keyboard focus, ONLY if it belongs to `hwnd` (or one of `surfaces`).
    /// `GetFocusedElement` returns the global OS foreground focus, so we require `hwnd` (or a
    /// surface) to be the foreground window and verify the element's ancestor root HWND matches,
    /// preventing cross-window corruption in single-process multi-window apps (Chrome/Edge/VS Code).
    pub fn focused_in(&self, hwnd: Hwnd, surfaces: &[Hwnd]) -> Option<Element> {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor};
        if !crate::win::front_is(hwnd, surfaces) {
            return None;
        }
        unsafe {
            let element = self.auto.GetFocusedElement().ok()?;
            let pid = element.CurrentProcessId().ok()? as u32;
            if !crate::win::app_pids(hwnd).contains(&pid) {
                return None;
            }
            // Walk up to the nearest native window handle and verify its top-level root matches.
            let walker = self.auto.ControlViewWalker().ok();
            let mut cur = element.clone();
            for _ in 0..32 {
                let native = cur.CurrentNativeWindowHandle().map(|h| h.0 as Hwnd).unwrap_or(0);
                if native != 0 {
                    let root = GetAncestor(native as HWND, GA_ROOT) as Hwnd;
                    let target_root = if root != 0 { root } else { native };
                    if target_root == hwnd || surfaces.contains(&target_root) {
                        return Some(Element(element));
                    }
                    return None;
                }
                let Some(ref w) = walker else { break };
                let Ok(parent) = w.GetParentElement(&cur) else { break };
                cur = parent;
            }
            Some(Element(element))
        }
    }

    pub fn new() -> Result<Uia, String> {
        unsafe {
            let auto: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).map_err(say)?;
            // A hung app must cost a timeout, not a hung agent.
            // AutoSetFocus defaults to true, which makes UI Automation try to foreground the
            // target window before pattern calls (causing flashing and focus steals on Qt/WPF/etc.).
            if let Ok(newer) = auto.cast::<IUIAutomation2>() {
                let _ = newer.SetAutoSetFocus(false);
                let _ = newer.SetConnectionTimeout(2000);
                let _ = newer.SetTransactionTimeout(8000);
            }
            let cache = auto.CreateCacheRequest().map_err(say)?;
            for id in [
                UIA_ControlTypePropertyId,
                UIA_NamePropertyId,
                UIA_HelpTextPropertyId,
                UIA_AutomationIdPropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_IsKeyboardFocusablePropertyId,
                UIA_NativeWindowHandlePropertyId,
                UIA_IsInvokePatternAvailablePropertyId,
                UIA_IsTogglePatternAvailablePropertyId,
                UIA_IsSelectionItemPatternAvailablePropertyId,
                UIA_IsExpandCollapsePatternAvailablePropertyId,
                UIA_IsValuePatternAvailablePropertyId,
                UIA_IsRangeValuePatternAvailablePropertyId,
                UIA_IsScrollPatternAvailablePropertyId,
                UIA_IsScrollItemPatternAvailablePropertyId,
                UIA_IsLegacyIAccessiblePatternAvailablePropertyId,
                UIA_IsTextPatternAvailablePropertyId,
                UIA_ValueValuePropertyId,
                UIA_ValueIsReadOnlyPropertyId,
                UIA_ToggleToggleStatePropertyId,
                UIA_SelectionItemIsSelectedPropertyId,
                UIA_ExpandCollapseExpandCollapseStatePropertyId,
                UIA_RangeValueValuePropertyId,
                UIA_ScrollVerticallyScrollablePropertyId,
                UIA_ScrollHorizontallyScrollablePropertyId,
                UIA_LegacyIAccessibleNamePropertyId,
                UIA_LegacyIAccessibleValuePropertyId,
                UIA_LegacyIAccessibleDefaultActionPropertyId,
            ] {
                cache.AddProperty(id).map_err(say)?;
            }
            cache.SetTreeScope(TreeScope_Subtree).map_err(say)?;
            cache.SetTreeFilter(&auto.ControlViewCondition().map_err(say)?).map_err(say)?;
            cache.SetAutomationElementMode(AutomationElementMode_Full).map_err(say)?;
            Ok(Uia { auto, cache })
        }
    }

    /// Every control worth a line in this window, in reading order. Off-screen ones are counted.
    /// `quiet` gets the bounds of controls left out because another line says the same.
    pub fn read(&self, hwnd: Hwnd, all: bool, nodes: &mut Vec<Node>, hidden: &mut usize, quiet: &mut Vec<(i32, i32, i32, i32)>) -> Result<(), String> {
        unsafe {
            let root = self.auto.ElementFromHandle(HWND(hwnd as _)).map_err(say)?;
            match root.BuildUpdatedCache(&self.cache) {
                Ok(tree) => {
                    let mut visited = 0usize;
                    walk(&tree, "", 0, None, all, nodes, hidden, Clip::default(), 0, &mut visited);
                }
                Err(error) => {
                    // Large or cross-process trees (e.g. Electron/Chromium) can occasionally fail
                    // a single subtree cache fetch; fall back to walking the control view live.
                    let Ok(walker) = self.auto.ControlViewWalker() else {
                        return Err(say(error));
                    };
                    let mut visited = 0usize;
                    let mut seen_ids = std::collections::HashSet::new();
                    walk_live(&walker, &root, "", 0, None, all, nodes, hidden, Clip::default(), 0, &mut visited, &mut seen_ids);
                }
            }
            if !all {
                drop_labels(nodes, quiet);
            }
            Ok(())
        }
    }

    /// Find an enabled menuitem with `wanted` name inside `hwnd` (even when `hwnd` is a hidden
    /// WinUI `PopupWindowSiteBridge`).
    pub fn find_menuitem(&self, hwnd: Hwnd, wanted: &str) -> Option<Element> {
        unsafe {
            let root = self.auto.ElementFromHandle(HWND(hwnd as _)).ok()?;
            let walker = self.auto.ControlViewWalker().ok()?;
            let mut stack = vec![root];
            let mut visited = 0usize;
            while let Some(el) = stack.pop() {
                if visited >= 256 {
                    break;
                }
                visited += 1;
                let kind = el.CurrentControlType().map(|k| k.0).unwrap_or(0);
                if kind == 50011 && flag(el.CurrentIsEnabled()) {
                    let name = text(el.CurrentName());
                    if name.eq_ignore_ascii_case(wanted) {
                        return Some(Element(el));
                    }
                }
                let Ok(mut child) = walker.GetFirstChildElement(&el) else { continue };
                for _ in 0..128 {
                    stack.push(child.clone());
                    let Ok(next) = walker.GetNextSiblingElement(&child) else { break };
                    child = next;
                }
            }
            None
        }
    }

    /// Find the first element in `hwnd`'s subtree with `AutomationId == automation_id` and return
    /// its bounding rectangle in physical screen pixels `(left, top, width, height)`.
    pub fn find_rect_by_id(&self, hwnd: Hwnd, automation_id: &str) -> Option<(i32, i32, i32, i32)> {
        unsafe {
            let root = self.auto.ElementFromHandle(HWND(hwnd as _)).ok()?;
            let cond = self.auto.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(automation_id)).ok()?;
            let found = root.FindFirst(TreeScope_Subtree, &cond).ok()?;
            let rect = rect_of(found.CurrentBoundingRectangle().ok()?);
            (rect.2 > 0 && rect.3 > 0).then_some(rect)
        }
    }
}

/// A caption read just before the control it names, or a shell around a control of the same name,
/// says nothing the control's own line does not.
fn drop_labels(nodes: &mut Vec<Node>, quiet: &mut Vec<(i32, i32, i32, i32)>) {
    let mut at = 0;
    while at + 1 < nodes.len() {
        let (label, next) = (&nodes[at].parts, &nodes[at + 1].parts);
        let shell = !label.role.is_empty() && encloses(nodes[at].rect, nodes[at + 1].rect);
        if (label.role.is_empty() || shell) && label.value.is_none() && !next.role.is_empty() && lines::same_label(&label.name, &next.name) {
            quiet.push(nodes.remove(at).rect);
        } else {
            at += 1;
        }
    }
}

/// What a cell says: its value, or its name when it has none.
unsafe fn cell_text(cell: &IUIAutomationElement) -> String {
    unsafe {
        let value = cached_text(cell, UIA_ValueValuePropertyId);
        if value.is_empty() { text(cell.CachedName()) } else { value }
    }
}

/// The texts of an element that holds only data cells, as a grid's row does when it has no row
/// type of its own (WinForms grids), with its first cell. None for anything else.
unsafe fn cells_of(el: &IUIAutomationElement) -> Option<(Vec<String>, IUIAutomationElement)> {
    unsafe {
        let children = el.GetCachedChildren().ok()?;
        let count = children.Length().unwrap_or(0).min(4096);
        if count < 2 {
            return None;
        }
        let mut cells = Vec::new();
        let first = children.GetElement(0).ok()?;
        for at in 0..count {
            let cell = children.GetElement(at).ok()?;
            if cell.CachedControlType().map(|k| k.0).unwrap_or(0) != 50029 {
                return None;
            }
            cells.push(cell_text(&cell));
        }
        Some((cells, first))
    }
}

/// The part two boxes share; None when they share none.
pub fn cut(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let (left, top) = (a.0.max(b.0), a.1.max(b.1));
    let right = (a.0 as i64 + a.2 as i64).min(b.0 as i64 + b.2 as i64);
    let bottom = (a.1 as i64 + a.3 as i64).min(b.1 as i64 + b.3 as i64);
    (right > left as i64 && bottom > top as i64).then(|| (left, top, (right - left as i64) as i32, (bottom - top as i64) as i32))
}

/// True if `outer` holds all of `inner`.
pub fn encloses(outer: (i32, i32, i32, i32), inner: (i32, i32, i32, i32)) -> bool {
    outer != inner
        && outer.0 <= inner.0
        && outer.1 <= inner.1
        && (outer.0 as i64) + (outer.2 as i64) >= (inner.0 as i64) + (inner.2 as i64)
        && (outer.1 as i64) + (outer.3 as i64) >= (inner.1 as i64) + (inner.3 as i64)
}

/// The column headers of a list, by the number Windows gives them.
const HEADER: i32 = 50034;

/// Where the rows of the list being read can show, when that list is a window of its own, and
/// whether the row being read lies outside it. Such a window draws nothing beyond its box, so a row
/// there is out of view even when the app calls every row on screen, as WinForms list views do.
#[derive(Clone, Copy, Default)]
struct Clip {
    area: Option<(i32, i32, i32, i32)>,
    row: bool,
    out: bool,
}

/// Where a control draws, when it is a window of its own. Only a list's rows are held to it.
fn draws_in(native: Hwnd, kind: i32, rect: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    (native != 0).then(|| if lines::is_list(kind) { crate::win::client_on_screen(native).unwrap_or(rect) } else { rect })
}

/// Whether a row with this box is out of view in a list showing its rows in `area`. The edge of a
/// row, left showing between the headers and the first row, is not a row in view.
fn out_of(area: (i32, i32, i32, i32), rect: (i32, i32, i32, i32)) -> bool {
    rect.2 > 0 && rect.3 > 0 && cut(area, rect).is_none_or(|part| part.3 < rect.3.min(area.3) / 4)
}

/// Whether the middle of this box is no place to press in a list showing its rows in `area`. A
/// row taller than the list has its middle out of view however it is scrolled.
fn beyond(area: (i32, i32, i32, i32), rect: (i32, i32, i32, i32)) -> bool {
    let middle = rect.1 + rect.3 / 2;
    out_of(area, rect) || rect.3 > 0 && rect.3 <= area.3 && !(area.1..area.1 + area.3).contains(&middle)
}

impl Clip {
    /// The clip for a control of this kind and box, and for what is inside it. `window` is where it
    /// draws when it is a window of its own. `header` gives the box of the column headers at a
    /// list's top, which cover the rows scrolled under them.
    fn enter(self, kind: i32, window: Option<(i32, i32, i32, i32)>, rect: (i32, i32, i32, i32), header: impl FnOnce() -> Option<(i32, i32, i32, i32)>) -> Clip {
        let placed = rect.2 > 0 && rect.3 > 0;
        if let Some(draws) = window {
            // Any window of its own may show elsewhere, as a dropdown's list does.
            let area = (lines::is_list(kind) && placed).then(|| match header().and_then(|header| cut(draws, header)) {
                Some(header) => {
                    let top = header.1 + header.3;
                    (draws.0, top, draws.2, draws.1 + draws.3 - top)
                }
                None => draws,
            });
            return Clip { area, row: false, out: false };
        }
        match self.area {
            Some(area) if lines::is_row(kind) && placed => Clip { row: true, out: out_of(area, rect), ..self },
            _ => self,
        }
    }

    /// Where a row being read, or what is in it, can show.
    fn shows(self) -> Option<(i32, i32, i32, i32)> {
        self.area.filter(|_| self.row)
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk(
    el: &IUIAutomationElement,
    parent: &str,
    parent_kind: i32,
    row: Option<usize>,
    all: bool,
    nodes: &mut Vec<Node>,
    hidden: &mut usize,
    clip: Clip,
    depth: usize,
    visited: &mut usize,
) {
    unsafe {
        if walk_budget_exhausted(depth, MAX_DEPTH, nodes.len(), MAX_LIVE_NODES, *visited, MAX_LIVE_VISITED) {
            return;
        }
        *visited += 1;
        let kind = el.CachedControlType().map(|k| k.0).unwrap_or(0);
        if lines::skipped(kind) {
            return;
        }
        let native = el.CachedNativeWindowHandle().map(|h| h.0 as Hwnd).unwrap_or(0);
        let rect = el.CachedBoundingRectangle().map(rect_of).unwrap_or_default();
        let clip = clip.enter(kind, draws_in(native, kind, rect), rect, || {
            let first = el.GetCachedChildren().and_then(|all| all.GetElement(0)).ok()?;
            (first.CachedControlType().ok()?.0 == HEADER).then(|| first.CachedBoundingRectangle().map(rect_of).ok())?
        });
        let name = {
            let primary = text(el.CachedName());
            if !primary.is_empty() {
                primary
            } else {
                let legacy = cached_text(el, UIA_LegacyIAccessibleNamePropertyId);
                if !legacy.is_empty() { legacy } else { cached_text(el, UIA_HelpTextPropertyId) }
            }
        };
        let legacy = cached_bool(el, UIA_IsLegacyIAccessiblePatternAvailablePropertyId);
        let legacy_default = legacy && !cached_text(el, UIA_LegacyIAccessibleDefaultActionPropertyId).is_empty();
        let can = Can {
            invoke: cached_bool(el, UIA_IsInvokePatternAvailablePropertyId),
            toggle: cached_bool(el, UIA_IsTogglePatternAvailablePropertyId),
            select: cached_bool(el, UIA_IsSelectionItemPatternAvailablePropertyId),
            expand: cached_bool(el, UIA_IsExpandCollapsePatternAvailablePropertyId),
            value: cached_bool(el, UIA_IsValuePatternAvailablePropertyId),
            range: cached_bool(el, UIA_IsRangeValuePatternAvailablePropertyId),
            scroll: cached_bool(el, UIA_IsScrollPatternAvailablePropertyId),
            scroll_item: cached_bool(el, UIA_IsScrollItemPatternAvailablePropertyId),
            legacy,
            legacy_default,
        };
        let off = flag(el.CachedIsOffscreen());
        let focusable = flag(el.CachedIsKeyboardFocusable());
        let scrollable = can.scroll
            && (cached_bool(el, UIA_ScrollVerticallyScrollablePropertyId) || cached_bool(el, UIA_ScrollHorizontallyScrollablePropertyId));
        let read_only = cached_bool(el, UIA_ValueIsReadOnlyPropertyId);
        let acts = can.invoke || can.toggle || can.select || can.expand || (can.value && !read_only) || can.range || (can.legacy && focusable);

        // Inside a row, plain text belongs to the row's own line.
        if let Some(at) = row
            && !acts && !focusable {
                let shown = if name.is_empty() { cached_text(el, UIA_ValueValuePropertyId) } else { name.clone() };
                if !shown.is_empty() && shown != parent && !nodes[at].parts.cells.contains(&shown) {
                    nodes[at].parts.cells.push(shown);
                }
                walk_children(el, &name, kind, row, all, nodes, hidden, clip, depth, visited);
                return;
            }

        let role = lines::role(kind);
        // The arrows of a spinner and the open button of a dropdown, and the shells that only hold
        // them: `set` and `select` do their work. `see -a` still lists them.
        let fitting = !all
            && ((role == Some("button") && matches!(parent_kind, 50003 | 50016))
                || (kind == 50016 && !can.value && !can.range)
                || (kind == 50003 && !can.value && !can.expand && !can.range));
        let listed = match role {
            Some("") => !name.is_empty() && name != parent,
            Some("image") => acts && !name.is_empty(),
            Some(_) => true,
            // Tables and grids get a line even when idle, so `table` has something to name.
            None => acts || scrollable || matches!(kind, 50028 | 50036),
        } && !fitting;
        // A row made only of data cells reads as one line, as the rows of other grids do.
        let cells = if !listed && row.is_none() && !all { cells_of(el) } else { None };
        // The row acts through its first cell, which a click selects as a person's would.
        if let Some((cells, first)) = cells {
            if off {
                *hidden += 1;
            } else {
                nodes.push(Node {
                    runtime: runtime_id(el),
                    identity: format!("{kind}|row|{name}"),
                    control_id: text(el.CachedAutomationId()),
                    parts: Parts { role: "row".into(), name: name.clone(), value: None, states: Vec::new(), cells },
                    rect,
                    native: first.CachedNativeWindowHandle().map(|h| h.0 as Hwnd).unwrap_or(0),
                    can: Can {
                        invoke: cached_bool(&first, UIA_IsInvokePatternAvailablePropertyId),
                        toggle: cached_bool(&first, UIA_IsTogglePatternAvailablePropertyId),
                        select: cached_bool(&first, UIA_IsSelectionItemPatternAvailablePropertyId),
                        expand: false,
                        value: false,
                        range: false,
                        scroll: false,
                        scroll_item: cached_bool(&first, UIA_IsScrollItemPatternAvailablePropertyId),
                        legacy: cached_bool(&first, UIA_IsLegacyIAccessiblePatternAvailablePropertyId),
                        legacy_default: cached_bool(&first, UIA_IsLegacyIAccessiblePatternAvailablePropertyId)
                            && !cached_text(&first, UIA_LegacyIAccessibleDefaultActionPropertyId).is_empty(),
                    },
                    element: Element(first.clone()),
                    outside: clip.out,
                    shows: clip.shows(),
                });
            }
            return;
        }

        let mut own = row;
        if listed {
            if off && !all {
                *hidden += 1;
            } else {
                // WinForms hands out window handles as ids, which mean nothing and change every run.
                let control_id = text(el.CachedAutomationId());
                let automation_id = Some(control_id.clone()).filter(|id| !id.bytes().all(|b| b.is_ascii_digit())).unwrap_or_default();
                if lines::is_window_chrome(&automation_id) {
                    walk_children(el, parent, kind, row, all, nodes, hidden, clip, depth, visited);
                    return;
                }
                let mut states = Vec::new();
                if !flag(el.CachedIsEnabled()) {
                    states.push("disabled");
                }
                match cached_i32(el, UIA_ToggleToggleStatePropertyId) {
                    Some(0) if can.toggle => states.push("off"),
                    Some(1) if can.toggle => states.push("on"),
                    Some(2) if can.toggle => states.push("mixed"),
                    _ => {}
                }
                if can.select && cached_bool(el, UIA_SelectionItemIsSelectedPropertyId) {
                    states.push("selected");
                }
                match cached_i32(el, UIA_ExpandCollapseExpandCollapseStatePropertyId) {
                    Some(0) if can.expand => states.push("closed"),
                    Some(1 | 2) if can.expand => states.push("open"),
                    _ => {}
                }
                if scrollable {
                    states.push("scroll");
                }
                let password = flag(el.CachedIsPassword());
                if password {
                    states.push("password");
                }
                if read_only_box(role, flag(el.CachedIsEnabled()), can.value && cached_bool(el, UIA_ValueIsReadOnlyPropertyId), native) {
                    states.push("read-only");
                }
                let has_text_pattern = cached_bool(el, UIA_IsTextPatternAvailablePropertyId);
                let value = if password {
                    None
                } else if can.range {
                    cached_f64(el, UIA_RangeValueValuePropertyId).map(|v| format!("{v}"))
                } else if can.value {
                    Some(cached_text(el, UIA_ValueValuePropertyId)).filter(|v| !v.is_empty() && *v != name)
                } else if can.legacy && matches!(role, Some("edit" | "document" | "combobox" | "slider" | "spinner")) {
                    Some(cached_text(el, UIA_LegacyIAccessibleValuePropertyId)).filter(|v| !v.is_empty() && *v != name)
                } else {
                    None
                }
                .or_else(|| {
                    if !password && has_text_pattern && matches!(role, Some("edit" | "document")) {
                        text_preview(el, &name)
                    } else {
                        None
                    }
                });
                let shown = if name.is_empty() && !automation_id.is_empty() { format!("#{automation_id}") } else { name.clone() };
                let parts = Parts {
                    role: role.map_or_else(|| lines::container_role(kind).to_string(), str::to_string),
                    name: shown,
                    value,
                    states,
                    cells: Vec::new(),
                };
                nodes.push(Node {
                    runtime: runtime_id(el),
                    identity: format!("{kind}|{automation_id}|{name}"),
                    control_id,
                    parts,
                    rect,
                    native,
                    can,
                    element: Element(el.clone()),
                    outside: clip.out,
                    shows: clip.shows(),
                });
                if lines::is_row(kind) {
                    own = Some(nodes.len() - 1);
                }
            }
        }
        let carried = if listed { name.as_str() } else { parent };
        walk_children(el, carried, kind, own, all, nodes, hidden, clip, depth, visited);
    }
}

unsafe fn text_preview(el: &IUIAutomationElement, name: &str) -> Option<String> {
    unsafe {
        let pattern = el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).ok()?;
        let range = pattern.DocumentRange().ok()?;
        let preview = text(range.GetText(120));
        let trimmed = preview.trim();
        (!trimmed.is_empty() && trimmed != name).then(|| trimmed.to_string())
    }
}

unsafe fn live_bool(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> bool {
    unsafe { el.GetCurrentPropertyValue(id) }.ok().and_then(|v: VARIANT| bool::try_from(&v).ok()).unwrap_or(false)
}

unsafe fn live_i32(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<i32> {
    unsafe { el.GetCurrentPropertyValue(id) }.ok().and_then(|v: VARIANT| i32::try_from(&v).ok())
}

unsafe fn live_f64(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<f64> {
    unsafe { el.GetCurrentPropertyValue(id) }.ok().and_then(|v: VARIANT| f64::try_from(&v).ok())
}

unsafe fn live_text(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> String {
    unsafe { el.GetCurrentPropertyValue(id) }.ok().and_then(|v: VARIANT| BSTR::try_from(&v).ok()).map(|s| s.to_string()).unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_live(
    walker: &IUIAutomationTreeWalker,
    el: &IUIAutomationElement,
    parent: &str,
    parent_kind: i32,
    row: Option<usize>,
    all: bool,
    nodes: &mut Vec<Node>,
    hidden: &mut usize,
    clip: Clip,
    depth: usize,
    visited: &mut usize,
    seen_ids: &mut std::collections::HashSet<Vec<i32>>,
) {
    unsafe {
        if walk_budget_exhausted(depth, MAX_DEPTH, nodes.len(), MAX_LIVE_NODES, *visited, MAX_LIVE_VISITED) {
            return;
        }
        *visited += 1;
        let id = runtime_id(el);
        if !id.is_empty() && !seen_ids.insert(id.clone()) {
            return;
        }
        let kind = el.CurrentControlType().map(|k| k.0).unwrap_or(0);
        if lines::skipped(kind) {
            return;
        }
        let native = el.CurrentNativeWindowHandle().map(|h| h.0 as Hwnd).unwrap_or(0);
        let rect = el.CurrentBoundingRectangle().map(rect_of).unwrap_or_default();
        let clip = clip.enter(kind, draws_in(native, kind, rect), rect, || {
            let first = walker.GetFirstChildElement(el).ok()?;
            (first.CurrentControlType().ok()?.0 == HEADER).then(|| first.CurrentBoundingRectangle().map(rect_of).ok())?
        });
        let name = {
            let primary = text(el.CurrentName());
            if !primary.is_empty() {
                primary
            } else {
                let legacy = live_text(el, UIA_LegacyIAccessibleNamePropertyId);
                if !legacy.is_empty() { legacy } else { live_text(el, UIA_HelpTextPropertyId) }
            }
        };
        let legacy = live_bool(el, UIA_IsLegacyIAccessiblePatternAvailablePropertyId);
        let legacy_default = legacy && !live_text(el, UIA_LegacyIAccessibleDefaultActionPropertyId).is_empty();
        let can = Can {
            invoke: live_bool(el, UIA_IsInvokePatternAvailablePropertyId),
            toggle: live_bool(el, UIA_IsTogglePatternAvailablePropertyId),
            select: live_bool(el, UIA_IsSelectionItemPatternAvailablePropertyId),
            expand: live_bool(el, UIA_IsExpandCollapsePatternAvailablePropertyId),
            value: live_bool(el, UIA_IsValuePatternAvailablePropertyId),
            range: live_bool(el, UIA_IsRangeValuePatternAvailablePropertyId),
            scroll: live_bool(el, UIA_IsScrollPatternAvailablePropertyId),
            scroll_item: live_bool(el, UIA_IsScrollItemPatternAvailablePropertyId),
            legacy,
            legacy_default,
        };
        let off = flag(el.CurrentIsOffscreen());
        let focusable = flag(el.CurrentIsKeyboardFocusable());
        let scrollable = can.scroll
            && (live_bool(el, UIA_ScrollVerticallyScrollablePropertyId) || live_bool(el, UIA_ScrollHorizontallyScrollablePropertyId));
        let read_only = live_bool(el, UIA_ValueIsReadOnlyPropertyId);
        let acts = can.invoke || can.toggle || can.select || can.expand || (can.value && !read_only) || can.range || (can.legacy && focusable);

        if let Some(at) = row
            && !acts && !focusable {
                let shown = if name.is_empty() { live_text(el, UIA_ValueValuePropertyId) } else { name.clone() };
                if !shown.is_empty() && shown != parent && !nodes[at].parts.cells.contains(&shown) {
                    nodes[at].parts.cells.push(shown);
                }
                walk_live_children(walker, el, &name, kind, row, all, nodes, hidden, clip, depth, visited, seen_ids);
                return;
            }

        let role = lines::role(kind);
        let fitting = !all
            && ((role == Some("button") && matches!(parent_kind, 50003 | 50016))
                || (kind == 50016 && !can.value && !can.range)
                || (kind == 50003 && !can.value && !can.expand && !can.range));
        let listed = match role {
            Some("") => !name.is_empty() && name != parent,
            Some("image") => acts && !name.is_empty(),
            Some(_) => true,
            None => acts || scrollable || matches!(kind, 50028 | 50036),
        } && !fitting;

        let mut own = row;
        if listed {
            if off && !all {
                *hidden += 1;
            } else {
                let control_id = text(el.CurrentAutomationId());
                let automation_id = Some(control_id.clone()).filter(|id| !id.bytes().all(|b| b.is_ascii_digit())).unwrap_or_default();
                if lines::is_window_chrome(&automation_id) {
                    walk_live_children(walker, el, parent, kind, row, all, nodes, hidden, clip, depth, visited, seen_ids);
                    return;
                }
                let mut states = Vec::new();
                let enabled = flag(el.CurrentIsEnabled());
                if !enabled {
                    states.push("disabled");
                }
                match live_i32(el, UIA_ToggleToggleStatePropertyId) {
                    Some(0) if can.toggle => states.push("off"),
                    Some(1) if can.toggle => states.push("on"),
                    Some(2) if can.toggle => states.push("mixed"),
                    _ => {}
                }
                if can.select && live_bool(el, UIA_SelectionItemIsSelectedPropertyId) {
                    states.push("selected");
                }
                match live_i32(el, UIA_ExpandCollapseExpandCollapseStatePropertyId) {
                    Some(0) if can.expand => states.push("closed"),
                    Some(1 | 2) if can.expand => states.push("open"),
                    _ => {}
                }
                if scrollable {
                    states.push("scroll");
                }
                let password = flag(el.CurrentIsPassword());
                if password {
                    states.push("password");
                }
                if read_only_box(role, enabled, can.value && live_bool(el, UIA_ValueIsReadOnlyPropertyId), native) {
                    states.push("read-only");
                }
                let has_text_pattern = live_bool(el, UIA_IsTextPatternAvailablePropertyId);
                let value = if password {
                    None
                } else if can.range {
                    live_f64(el, UIA_RangeValueValuePropertyId).map(|v| format!("{v}"))
                } else if can.value {
                    Some(live_text(el, UIA_ValueValuePropertyId)).filter(|v| !v.is_empty() && *v != name)
                } else if can.legacy && matches!(role, Some("edit" | "document" | "combobox" | "slider" | "spinner")) {
                    Some(live_text(el, UIA_LegacyIAccessibleValuePropertyId)).filter(|v| !v.is_empty() && *v != name)
                } else {
                    None
                }
                .or_else(|| {
                    if !password && has_text_pattern && matches!(role, Some("edit" | "document")) {
                        text_preview(el, &name)
                    } else {
                        None
                    }
                });
                let shown = if name.is_empty() && !automation_id.is_empty() { format!("#{automation_id}") } else { name.clone() };
                let parts = Parts {
                    role: role.map_or_else(|| lines::container_role(kind).to_string(), str::to_string),
                    name: shown,
                    value,
                    states,
                    cells: Vec::new(),
                };
                nodes.push(Node {
                    runtime: id,
                    identity: format!("{kind}|{automation_id}|{name}"),
                    control_id,
                    parts,
                    rect,
                    native,
                    can,
                    element: Element(el.clone()),
                    outside: clip.out,
                    shows: clip.shows(),
                });
                if lines::is_row(kind) {
                    own = Some(nodes.len() - 1);
                }
            }
        }
        let carried = if listed { name.as_str() } else { parent };
        walk_live_children(walker, el, carried, kind, own, all, nodes, hidden, clip, depth, visited, seen_ids);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_live_children(
    walker: &IUIAutomationTreeWalker,
    el: &IUIAutomationElement,
    parent: &str,
    parent_kind: i32,
    row: Option<usize>,
    all: bool,
    nodes: &mut Vec<Node>,
    hidden: &mut usize,
    clip: Clip,
    depth: usize,
    visited: &mut usize,
    seen_ids: &mut std::collections::HashSet<Vec<i32>>,
) {
    unsafe {
        let Ok(mut child) = walker.GetFirstChildElement(el) else { return };
        loop {
            if nodes.len() >= MAX_LIVE_NODES || *visited >= MAX_LIVE_VISITED {
                break;
            }
            walk_live(walker, &child, parent, parent_kind, row, all, nodes, hidden, clip, depth + 1, visited, seen_ids);
            if nodes.len() >= MAX_LIVE_NODES || *visited >= MAX_LIVE_VISITED {
                break;
            }
            let Ok(next) = walker.GetNextSiblingElement(&child) else { break };
            child = next;
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_children(
    el: &IUIAutomationElement,
    parent: &str,
    parent_kind: i32,
    row: Option<usize>,
    all: bool,
    nodes: &mut Vec<Node>,
    hidden: &mut usize,
    clip: Clip,
    depth: usize,
    visited: &mut usize,
) {
    unsafe {
        let Ok(children) = el.GetCachedChildren() else { return };
        for at in 0..children.Length().unwrap_or(0) {
            if nodes.len() >= MAX_LIVE_NODES || *visited >= MAX_LIVE_VISITED {
                break;
            }
            if let Ok(child) = children.GetElement(at) {
                walk(&child, parent, parent_kind, row, all, nodes, hidden, clip, depth + 1, visited);
            }
        }
    }
}

/// What the app answered, or that it is still busy with a dialog of its own.
pub enum Done {
    Finished,
    StillRunning,
}

/// Run a pattern call where a blocked app cannot block the agent.
fn patiently(element: &Element, call: impl FnOnce(&IUIAutomationElement) -> windows::core::Result<()> + Send + 'static) -> Result<Done, String> {
    let element = element.clone();
    let (done, wait) = mpsc::channel();
    thread::spawn(move || {
        enter_com();
        let owned = element;
        let _ = done.send(call(&owned.0).map_err(say));
    });
    match wait.recv_timeout(INVOKE_WAIT) {
        Ok(Ok(())) => Ok(Done::Finished),
        Ok(Err(error)) => Err(error),
        Err(_) => Ok(Done::StillRunning),
    }
}

/// A grid that offers no grid pattern, such as a WinForms data grid, read as rows of children:
/// a row whose cells carry no values is the header.
fn rows_of(element: &IUIAutomationElement, skip: usize, rows: usize, columns: usize, auto: &Uia) -> Result<Table, String> {
    unsafe {
        let every = auto.auto.CreateTrueCondition().map_err(say)?;
        let children = |parent: &IUIAutomationElement| -> Vec<IUIAutomationElement> {
            parent.FindAll(TreeScope_Children, &every).ok().map(|list| (0..list.Length().unwrap_or(0)).filter_map(|at| list.GetElement(at).ok()).collect()).unwrap_or_default()
        };
        let value = |el: &IUIAutomationElement| el.GetCurrentPropertyValue(UIA_ValueValuePropertyId).ok().and_then(|v| BSTR::try_from(&v).ok()).map(|s| s.to_string()).unwrap_or_default();
        let mut headers = Vec::new();
        let mut cells = Vec::new();
        let mut total_rows = 0;
        let mut total_columns = 0;
        for row in children(element) {
            // A grid's own scroll bars sit among its rows.
            if row.CurrentControlType().map(|k| k.0).unwrap_or(0) == 50014 {
                continue;
            }
            let parts = children(&row);
            if parts.is_empty() {
                continue;
            }
            let values: Vec<String> = parts.iter().map(&value).collect();
            let names: Vec<String> = parts.iter().map(|part| text(part.CurrentName())).collect();
            // Header cells carry no value, or their own name as one.
            if values.iter().zip(&names).all(|(v, n)| v.is_empty() || v == n) {
                if headers.is_empty() && cells.is_empty() {
                    headers = parts.iter().take(columns).map(|part| text(part.CurrentName())).collect();
                }
                continue;
            }
            total_rows += 1;
            total_columns = total_columns.max(values.len());
            if total_rows > skip && cells.len() < rows {
                cells.push(values.into_iter().take(columns).collect());
            }
        }
        if total_rows == 0 {
            return Err("that control is not a table or grid, or a cell in one".into());
        }
        // Row-header cells carry no values: drop columns that are empty in every row read. Only
        // columns that were read can be judged, and none when no row was read (past the end).
        let judged = if cells.is_empty() { 0 } else { total_columns.min(columns) };
        let empty: Vec<usize> = (0..judged).filter(|at| cells.iter().all(|row: &Vec<String>| row.get(*at).is_none_or(String::is_empty))).collect();
        let keep = |at: &usize| !empty.contains(at);
        let cells: Vec<Vec<String>> = cells.into_iter().map(|row| row.into_iter().enumerate().filter(|(at, _)| keep(at)).map(|(_, c)| c).collect()).collect();
        let headers: Vec<String> = headers.into_iter().enumerate().filter(|(at, _)| keep(at)).map(|(_, h)| h).collect();
        Ok(Table { headers, rows: cells, total_rows, total_columns: total_columns.saturating_sub(empty.len()) })
    }
}

/// The cells of a list read from its items, by the column each part of an item says it is in. None
/// when it does not hold an item for each of its `total` rows: which row an item is would be a guess.
fn cells_of_items(list: &IUIAutomationElement, wanted: std::ops::Range<usize>, total: usize, columns: usize, auto: &Uia) -> Option<Vec<Vec<String>>> {
    unsafe {
        let cache = auto.auto.CreateCacheRequest().ok()?;
        for id in [UIA_NamePropertyId, UIA_ValueValuePropertyId, UIA_GridItemColumnPropertyId, UIA_IsGridItemPatternAvailablePropertyId] {
            cache.AddProperty(id).ok()?;
        }
        cache.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0)).ok()?;
        let is_item = auto.auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ListItemControlTypeId.0)).ok()?;
        // Below the list, not only in it: its items may sit in groups.
        let items = list.FindAllBuildCache(TreeScope_Descendants, &is_item, &cache).ok()?;
        if items.Length().unwrap_or(0) as usize != total {
            return None;
        }
        let mut out = Vec::new();
        for at in wanted {
            let item = items.GetElement(at as i32).ok()?;
            let mut parts = Vec::new();
            if let Ok(children) = item.GetCachedChildren() {
                for at in 0..children.Length().unwrap_or(0) {
                    let part = children.GetElement(at).ok()?;
                    let column = cached_i32(&part, UIA_GridItemColumnPropertyId).filter(|_| cached_bool(&part, UIA_IsGridItemPatternAvailablePropertyId));
                    parts.push((column, cell_text(&part)));
                }
            }
            out.push(item_row(&text(item.CachedName()), parts, columns));
        }
        Some(out)
    }
}

/// One row of a list from the parts of an item: each in the column it names, else in the order
/// they come. The item's own name is the first column when no part is.
fn item_row(name: &str, parts: Vec<(Option<i32>, String)>, columns: usize) -> Vec<String> {
    let mut row = vec![String::new(); columns];
    for (at, (column, said)) in parts.into_iter().enumerate() {
        if let Some(cell) = row.get_mut(column.and_then(|c| usize::try_from(c).ok()).unwrap_or(at)) {
            *cell = said;
        }
    }
    if let Some(first) = row.first_mut().filter(|first| first.is_empty()) {
        *first = name.to_string();
    }
    row
}

/// The table or grid this control sits in: itself, or one of the few elements above it.
fn table_around(element: &IUIAutomationElement, auto: &Uia) -> Option<IUIAutomationElement> {
    unsafe {
        let walker = auto.auto.ControlViewWalker().ok()?;
        let mut at = element.clone();
        for _ in 0..4 {
            let kind = at.CurrentControlType().map(|k| k.0).unwrap_or(0);
            if matches!(kind, 50028 | 50036) || at.GetCurrentPatternAs::<IUIAutomationGridPattern>(UIA_GridPatternId).is_ok() {
                return Some(at);
            }
            at = walker.GetParentElement(&at).ok()?;
        }
        None
    }
}

pub struct Table {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total_rows: usize,
    pub total_columns: usize,
}

impl Element {
    /// Where this control's text ends, as a caret's top left on the screen and its height: where
    /// typed text goes in. An empty control puts it at its left edge.
    pub fn text_end(&self) -> Option<(i32, i32, i32)> {
        unsafe {
            let pattern = self.0.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).ok()?;
            let all = pattern.DocumentRange().ok()?;
            if let Some(&(left, top, width, height)) = rects_of(&all).last() {
                return Some((left.saturating_add(width), top, height));
            }
            let (x, y, _, h) = self.rect().ok()?;
            Some((x.saturating_add(h / 4), y.saturating_add(h / 5), (h.saturating_mul(3) / 5).max(8)))
        }
    }

    /// Where the text caret sits in this control, as its top left on the screen and its height.
    /// The caret is an empty range with no size, so the letter after it is measured, or failing
    /// that, at the end of the text, the letter before it.
    pub fn caret(&self) -> Option<(i32, i32, i32)> {
        unsafe {
            let range = match self.0.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) {
                Ok(newer) => {
                    let mut active = windows::core::BOOL(0);
                    newer.GetCaretRange(&mut active).ok()?
                }
                Err(_) => {
                    let pattern = self.0.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).ok()?;
                    let chosen = pattern.GetSelection().ok()?;
                    if chosen.Length().ok()? < 1 {
                        return None;
                    }
                    chosen.GetElement(0).ok()?
                }
            };
            let after = range.Clone().ok()?;
            let _ = after.MoveEndpointByRange(TextPatternRangeEndpoint_Start, &range, TextPatternRangeEndpoint_End);
            if after.MoveEndpointByUnit(TextPatternRangeEndpoint_End, TextUnit_Character, 1).unwrap_or(0) == 1
                && let Some(&(left, top, _, height)) = rects_of(&after).first()
            {
                return Some((left, top, height));
            }
            let before = range.Clone().ok()?;
            let _ = before.MoveEndpointByRange(TextPatternRangeEndpoint_End, &range, TextPatternRangeEndpoint_Start);
            before.MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, -1).ok()?;
            let &(left, top, width, height) = rects_of(&before).last()?;
            Some((left.saturating_add(width), top, height))
        }
    }

    pub fn rect(&self) -> Result<(i32, i32, i32, i32), String> {
        unsafe { self.0.CurrentBoundingRectangle().map(rect_of).map_err(say) }
    }

    pub fn invoke(&self) -> Result<Done, String> {
        patiently(self, |el| unsafe { el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)?.Invoke() })
    }

    pub fn toggle(&self) -> Result<Done, String> {
        patiently(self, |el| unsafe { el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)?.Toggle() })
    }

    pub fn select(&self) -> Result<Done, String> {
        patiently(self, |el| unsafe { el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)?.Select() })
    }

    pub fn default_action(&self) -> Result<Done, String> {
        patiently(self, |el| unsafe {
            el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)?.DoDefaultAction()
        })
    }

    pub fn open_or_close(&self) -> Result<Done, String> {
        patiently(self, |el| unsafe {
            let pattern = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)?;
            if pattern.CurrentExpandCollapseState()? == ExpandCollapseState_Expanded { pattern.Collapse() } else { pattern.Expand() }
        })
    }

    pub fn expand(&self, open: bool) -> Result<Done, String> {
        patiently(self, move |el| unsafe {
            let pattern = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)?;
            let state = pattern.CurrentExpandCollapseState()?;
            if (open && state == ExpandCollapseState_Expanded)
                || (!open && state == ExpandCollapseState_Collapsed)
            {
                return Ok(());
            }
            if open { pattern.Expand() } else { pattern.Collapse() }
        })
    }

    pub fn is_enabled(&self) -> Option<bool> {
        unsafe { self.0.CurrentIsEnabled().ok().map(|b| b.as_bool()) }
    }

    pub fn is_expanded(&self) -> Option<bool> {
        unsafe {
            self.0
                .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                .and_then(|p| p.CurrentExpandCollapseState())
                .ok()
                .map(|state| state == ExpandCollapseState_Expanded)
        }
    }

    pub fn open(&self) -> Result<Done, String> {
        patiently(self, |el| unsafe { el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)?.Expand() })
    }

    pub fn close(&self) -> Result<Done, String> {
        patiently(self, |el| unsafe { el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)?.Collapse() })
    }

    pub fn set_value(&self, value: &str) -> Result<(), String> {
        let value = BSTR::from(value);
        unsafe { self.0.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).and_then(|p| p.SetValue(&value)).map_err(say) }
    }

    /// Whether a rich text box of WPF or WinUI, which has no value of its own, says its text cannot
    /// be changed. None when it could not be asked, or for any other framework: a browser's plain
    /// page reads as read-only text, yet keys typed there still reach the page.
    pub fn text_read_only_known(&self) -> Option<bool> {
        unsafe {
            let framework = self.0.CurrentFrameworkId().ok()?.to_string();
            if !matches!(framework.as_str(), "WPF" | "XAML") {
                return None;
            }
            let range = self.0.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).ok()?.DocumentRange().ok()?;
            let said = range.GetAttributeValue(UIA_IsReadOnlyAttributeId).ok()?;
            bool::try_from(&said).ok()
        }
    }

    /// Whether the control says its value cannot be changed; None when it could not be asked.
    pub fn value_read_only_known(&self) -> Option<bool> {
        unsafe { self.0.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).and_then(|p| p.CurrentIsReadOnly()) }.ok().map(|b| b.as_bool())
    }

    pub fn value_read_only(&self) -> bool {
        unsafe { self.0.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).and_then(|p| p.CurrentIsReadOnly()) }
            .map(|b| b.as_bool())
            .unwrap_or(true)
    }

    pub fn set_range(&self, value: f64) -> Result<(), String> {
        unsafe { self.0.GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId).and_then(|p| p.SetValue(value)).map_err(say) }
    }

    /// `down` is right for a sideways scroll.
    pub fn scroll(&self, down: bool, large: bool, sideways: bool) -> Result<(), String> {
        let amount = match (down, large) {
            (true, true) => ScrollAmount_LargeIncrement,
            (true, false) => ScrollAmount_SmallIncrement,
            (false, true) => ScrollAmount_LargeDecrement,
            (false, false) => ScrollAmount_SmallDecrement,
        };
        unsafe { self.0.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).and_then(|p| if sideways { p.Scroll(amount, ScrollAmount_NoAmount) } else { p.Scroll(ScrollAmount_NoAmount, amount) }).map_err(say) }
    }

    pub fn class_name(&self) -> String {
        unsafe { self.0.CurrentClassName() }.map(|s| s.to_string()).unwrap_or_default()
    }

    pub fn set_focus(&self) -> Result<(), String> {
        unsafe { self.0.SetFocus().map_err(say) }
    }

    /// Whether this control scrolls through accessibility, up and down.
    pub fn scrolls_vertically(&self) -> bool {
        unsafe { live_bool(&self.0, UIA_IsScrollPatternAvailablePropertyId) && live_bool(&self.0, UIA_ScrollVerticallyScrollablePropertyId) }
    }

    /// The controls above this one, nearest first, up to the window it is in (left out), and that
    /// window: `top`, or a dialog or popup of it, which Windows lists under it. None when neither
    /// is above it.
    fn above(&self, auto: &Uia, top: Hwnd) -> Option<(Vec<IUIAutomationElement>, Hwnd)> {
        const MOST_LEVELS: usize = 32;
        let mut out = Vec::new();
        unsafe {
            let walker = auto.auto.ControlViewWalker().ok()?;
            let mut at = self.0.clone();
            while out.len() < MOST_LEVELS {
                let parent = walker.GetParentElement(&at).ok()?;
                let window = parent.CurrentNativeWindowHandle().map(|h| h.0 as Hwnd).unwrap_or(0);
                if window == top || window != 0 && crate::win::root_of(window) == window {
                    return Some((out, window));
                }
                out.push(parent.clone());
                at = parent;
            }
        }
        None
    }

    /// The window this control is in: `top`, or a dialog or popup of it.
    pub fn window(&self, auto: &Uia, top: Hwnd) -> Hwnd {
        self.above(auto, top).map_or(top, |(_, window)| window)
    }

    /// What scrolls this control into view: the nearest control above it that scrolls up and
    /// down through accessibility. None when the window comes first.
    pub fn scroller(&self, auto: &Uia, top: Hwnd) -> Option<Element> {
        self.above(auto, top)?.0.into_iter().map(Element).find(Element::scrolls_vertically)
    }

    /// The part of the screen where this control can show: the boxes of the controls above it
    /// and of the window it is in (`top`, or a dialog of it), cut to one another. None when they
    /// share no part.
    pub fn shown_within(&self, auto: &Uia, top: Hwnd) -> Option<(i32, i32, i32, i32)> {
        let (above, window) = self.above(auto, top).unwrap_or((Vec::new(), top));
        let mut area = crate::win::rect(window);
        for parent in above {
            let rect = unsafe { parent.CurrentBoundingRectangle() }.map(rect_of).ok()?;
            area = cut(area, rect)?;
        }
        Some(area)
    }

    /// Whether this control says it is out of view now.
    pub fn offscreen(&self) -> bool {
        unsafe { live_bool(&self.0, UIA_IsOffscreenPropertyId) }
    }

    /// How far down this control is scrolled, in percent; None when it does not say.
    pub fn vertical_percent(&self) -> Option<f64> {
        unsafe { self.0.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).and_then(|p| p.CurrentVerticalScrollPercent()).ok() }
    }

    /// Scroll this control down to `percent`, leaving it where it is sideways.
    pub fn set_vertical_percent(&self, percent: f64) -> Result<(), String> {
        // UIA_ScrollPatternNoScroll: not sideways.
        unsafe { self.0.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).and_then(|p| p.SetScrollPercent(-1.0, percent)).map_err(say) }
    }

    pub fn bring_into_view(&self) -> Result<(), String> {
        unsafe { self.0.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId).and_then(|p| p.ScrollIntoView()).map_err(say) }
    }

    /// What is in a field right now, and nothing else: an empty field gives an empty string.
    pub fn value_text(&self) -> String {
        self.value_now().unwrap_or_default()
    }

    /// What is in a field right now, or None when it cannot be read.
    pub fn value_now(&self) -> Option<String> {
        unsafe { self.0.GetCurrentPropertyValue(UIA_ValueValuePropertyId) }.ok().and_then(|v| BSTR::try_from(&v).ok()).map(|s| s.to_string())
    }

    /// The process the control belongs to, or 0.
    pub fn process_id(&self) -> u32 {
        unsafe { self.0.CurrentProcessId() }.map(|pid| pid as u32).unwrap_or(0)
    }

    /// Editable field content from ValuePattern or TextPattern (without falling back to a
    /// placeholder `Name`), so contenteditable web boxes like Gemini's prompt can be verified.
    pub fn field_text(&self) -> Option<String> {
        unsafe {
            if let Ok(value) = self.0.GetCurrentPropertyValue(UIA_ValueValuePropertyId)
                && let Ok(text) = BSTR::try_from(&value)
            {
                return Some(text.to_string());
            }
            if let Ok(pattern) = self.0.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                && let Ok(body) = pattern.DocumentRange().and_then(|r| r.GetText(MAX_TEXT))
            {
                return Some(body.to_string().trim_end_matches(['\r', '\n']).to_string());
            }
            None
        }
    }

    /// Currently selected text inside this control via UIA TextPattern, with no keyboard or focus.
    pub fn selected_text(&self) -> Option<String> {
        unsafe {
            let pattern = self.0.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).ok()?;
            let selection = pattern.GetSelection().ok()?;
            let count = selection.Length().ok()?;
            let mut out = String::new();
            for at in 0..count {
                if let Ok(range) = selection.GetElement(at)
                    && let Ok(piece) = range.GetText(MAX_TEXT)
                {
                    out.push_str(&piece.to_string());
                }
            }
            (!out.is_empty()).then_some(out)
        }
    }

    /// Select all text in this control via UIA TextPattern without needing keyboard focus.
    pub fn select_all(&self) -> bool {
        unsafe {
            self.0
                .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                .and_then(|p| p.DocumentRange())
                .and_then(|r| r.Select())
                .is_ok()
        }
    }

    /// All of a control's text: its document, then its value, then its name. An empty text box
    /// gives an empty string, not its name.
    pub fn full_text(&self) -> String {
        unsafe {
            let body = self.0.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).and_then(|p| p.DocumentRange()).and_then(|r| r.GetText(MAX_TEXT)).ok().map(|b| b.to_string());
            // A control without a value reads as an empty one unless defaults are left out.
            let value = self.0.GetCurrentPropertyValueEx(UIA_ValueValuePropertyId, true).ok().and_then(|v| BSTR::try_from(&v).ok()).map(|v| v.to_string());
            let kind = self.0.CurrentControlType().map(|k| k.0).unwrap_or(0);
            pick_text(body, value, kind, || text(self.0.CurrentName()))
        }
    }

    /// How many rows this grid says it has; None when it does not say.
    pub fn row_count(&self) -> Option<usize> {
        unsafe { self.0.GetCurrentPatternAs::<IUIAutomationGridPattern>(UIA_GridPatternId).and_then(|grid| grid.CurrentRowCount()) }.ok().and_then(|rows| usize::try_from(rows).ok())
    }

    /// A grid's cells as rows of text, with its column headers, and how many rows and columns it
    /// has in all. Only the first `rows` by `columns` cells are read.
    /// Rows of the table this control is or sits in, after the first `skip`.
    pub fn grid(&self, skip: usize, rows: usize, columns: usize, auto: &Uia) -> Result<Table, String> {
        unsafe {
            // A cell knows its grid, so naming any cell works too.
            let owner = match self.0.GetCurrentPatternAs::<IUIAutomationGridItemPattern>(UIA_GridItemPatternId).and_then(|item| item.CurrentContainingGrid()) {
                Ok(grid) => grid,
                Err(_) => table_around(&self.0, auto).unwrap_or_else(|| self.0.clone()),
            };
            // Some grids keep a cell's text in its value and the column's name in its name.
            let cell = |element: &IUIAutomationElement| {
                let value = element.GetCurrentPropertyValue(UIA_ValueValuePropertyId).ok().and_then(|v| BSTR::try_from(&v).ok()).map(|s| s.to_string()).unwrap_or_default();
                if value.is_empty() { text(element.CurrentName()) } else { value }
            };
            let Ok(grid) = owner.GetCurrentPatternAs::<IUIAutomationGridPattern>(UIA_GridPatternId) else {
                return rows_of(&owner, skip, rows, columns, auto);
            };
            let total_rows = grid.CurrentRowCount().map_err(say)?.max(0) as usize;
            let total_columns = grid.CurrentColumnCount().map_err(say)?.max(0) as usize;
            let mut headers = Vec::new();
            if let Ok(table) = owner.GetCurrentPatternAs::<IUIAutomationTablePattern>(UIA_TablePatternId)
                && let Ok(list) = table.GetCurrentColumnHeaders()
            {
                let max_headers = columns.min(i32::MAX as usize) as i32;
                for at in 0..list.Length().unwrap_or(0).min(max_headers) {
                    if let Ok(header) = list.GetElement(at) {
                        headers.push(cell(&header));
                    }
                }
            }
            let wanted = grid_row_range(skip, rows, total_rows);
            let width = total_columns.min(columns);
            // Some lists count their rows and columns but hand out none of the cells.
            if !wanted.is_empty()
                && (0..width).all(|column| grid.GetItem(wanted.start as i32, column as i32).is_err())
                && let Some(cells) = cells_of_items(&owner, wanted.clone(), total_rows, width, auto)
            {
                return Ok(Table { headers, rows: cells, total_rows, total_columns });
            }
            let mut cells = Vec::new();
            for row in wanted {
                let Ok(r) = i32::try_from(row) else { break };
                let mut line = Vec::new();
                for column in 0..width {
                    let Ok(c) = i32::try_from(column) else { break };
                    line.push(grid.GetItem(r, c).map(|item| cell(&item)).unwrap_or_default());
                }
                cells.push(line);
            }
            Ok(Table { headers, rows: cells, total_rows, total_columns })
        }
    }

    /// Find a named selectable item below this control, such as a dropdown's entry.
    pub fn find_named(&self, name: &str, auto: &Uia) -> Option<Element> {
        unsafe {
            let wanted = VARIANT::from(BSTR::from(name));
            let by_name = auto.auto.CreatePropertyCondition(UIA_NamePropertyId, &wanted).ok()?;
            let selectable = auto.auto.CreatePropertyCondition(UIA_IsSelectionItemPatternAvailablePropertyId, &VARIANT::from(true)).ok()?;
            let condition = auto.auto.CreateAndCondition(&by_name, &selectable).ok()?;
            self.0.FindFirst(TreeScope_Descendants, &condition).ok().map(Element)
        }
    }
}

impl Uia {
    /// Find an item with `name` in an open popup when a dropdown hosts its list outside its own
    /// UIA subtree (WinUI 3, Chromium, Qt), without matching unrelated controls in `root`.
    pub fn find_popup_item(&self, root: Hwnd, surfaces: &[Hwnd], name: &str) -> Option<Element> {
        unsafe {
            let wanted = VARIANT::from(BSTR::from(name));
            let by_name = self.auto.CreatePropertyCondition(UIA_NamePropertyId, &wanted).ok()?;
            let selectable = self.auto.CreatePropertyCondition(UIA_IsSelectionItemPatternAvailablePropertyId, &VARIANT::from(true)).ok()?;
            let list_item = self.auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ListItemControlTypeId.0)).ok()?;
            let menu_item = self.auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_MenuItemControlTypeId.0)).ok()?;
            let tree_item = self.auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_TreeItemControlTypeId.0)).ok()?;
            let list_or_menu = self.auto.CreateOrCondition(&list_item, &menu_item).ok()?;
            let any_item = self.auto.CreateOrCondition(&list_or_menu, &tree_item).ok()?;
            let name_and_sel = self.auto.CreateAndCondition(&by_name, &selectable).ok()?;
            let condition = self.auto.CreateAndCondition(&name_and_sel, &any_item).ok()?;

            let mut family = surfaces.to_vec();
            family.push(root);
            let mut candidates: Vec<Hwnd> = surfaces.to_vec();
            let pids = crate::win::app_pids(root);
            for hwnd in crate::win::of_processes(&pids) {
                if hwnd != root && !candidates.contains(&hwnd) && crate::win::belongs(hwnd, &family) {
                    candidates.push(hwnd);
                }
            }
            for hwnd in candidates {
                if hwnd == 0 || hwnd == root {
                    continue;
                }
                if let Ok(el) = self.auto.ElementFromHandle(HWND(hwnd as _))
                    && let Ok(found) = el.FindFirst(TreeScope_Descendants, &condition)
                {
                    return Some(Element(found));
                }
            }
            if root != 0
                && let Ok(root_el) = self.auto.ElementFromHandle(HWND(root as _))
                && let Ok(popup_cls) = self.auto.CreatePropertyCondition(UIA_ClassNamePropertyId, &VARIANT::from(BSTR::from("Popup")))
                && let Ok(popup_win) = self.auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_WindowControlTypeId.0))
                && let Ok(popup_cond) = self.auto.CreateOrCondition(&popup_cls, &popup_win)
                && let Ok(popups) = root_el.FindAll(TreeScope_Descendants, &popup_cond)
            {
                for at in 0..popups.Length().unwrap_or(0) {
                    if let Ok(popup) = popups.GetElement(at)
                        && let Ok(found) = popup.FindFirst(TreeScope_Descendants, &condition)
                    {
                        return Some(Element(found));
                    }
                }
            }
            None
        }
    }
}

fn grid_row_range(skip: usize, rows: usize, total_rows: usize) -> std::ops::Range<usize> {
    skip.min(total_rows)..total_rows.min(skip.saturating_add(rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxes_cut_to_the_part_they_share() {
        assert_eq!(cut((0, 0, 100, 100), (50, 50, 100, 100)), Some((50, 50, 50, 50)));
        assert_eq!(cut((0, 0, 100, 100), (20, 30, 10, 10)), Some((20, 30, 10, 10)));
        assert_eq!(cut((0, 0, 10, 10), (10, 0, 10, 10)), None, "touching is not sharing");
        assert_eq!(cut((0, 0, 10, 10), (0, 50, 10, 10)), None);
    }

    #[test]
    fn an_empty_text_box_reads_empty_and_not_as_its_label() {
        let some = |text: &str| Some(text.to_string());
        let name = || "Name".to_string();
        assert_eq!(pick_text(None, some(""), EDIT_KIND, name), "", "an emptied edit box");
        assert_eq!(pick_text(some(""), some(""), DOCUMENT_KIND, name), "", "an empty rich text box");
        assert_eq!(pick_text(some(""), None, DOCUMENT_KIND, name), "", "an empty document");
        assert_eq!(pick_text(None, some("abc"), EDIT_KIND, name), "abc");
        assert_eq!(pick_text(some("body"), some("value"), EDIT_KIND, name), "body", "the document first");
        assert_eq!(pick_text(some(""), some("value"), EDIT_KIND, name), "value");
        assert_eq!(pick_text(None, None, EDIT_KIND, name), "Name", "a box that cannot be read");
        // Anything else keeps its name as its text: a label, a button, a list item.
        assert_eq!(pick_text(None, some(""), 50000, name), "Name", "a button with an empty value");
        assert_eq!(pick_text(None, None, 50020, name), "Name", "a label");
    }

    #[test]
    fn a_window_closing_mid_read_is_told_apart_from_other_refusals() {
        assert!(is_server_gone("Windows refused: 0x80010105 The server threw an exception."));
        assert!(is_server_gone("Windows refused: 0x800706ba The RPC server is unavailable."));
        assert!(is_server_gone("Windows refused: 0x800706BE The remote procedure call failed."));
        assert!(!is_server_gone("Windows refused: 0x80070057 The parameter is incorrect."));
        assert!(!is_server_gone("that control is gone"));
    }

    #[test]
    fn uia_disables_auto_set_focus() {
        enter_com();
        let uia = Uia::new().expect("Uia::new should succeed");
        let newer = uia.auto.cast::<IUIAutomation2>().expect("CUIAutomation8 implements IUIAutomation2");
        let auto_focus = unsafe { newer.AutoSetFocus().expect("AutoSetFocus should succeed") };
        assert!(!auto_focus.as_bool(), "AutoSetFocus must be false so UIA actions do not steal focus or flash windows");
    }

    #[test]
    fn encloses_rect_of_and_grid_row_range_handle_extreme_bounds() {
        assert!(encloses((i32::MAX - 50, i32::MIN, 50, 100), (i32::MAX - 40, i32::MIN + 10, 30, 50)));
        assert!(!encloses((i32::MAX - 10, 0, 10, 10), (0, 0, 10, 10)));
        assert_eq!(rect_of(RECT { left: -100, top: 0, right: i32::MAX, bottom: i32::MIN }), (-100, 0, i32::MAX, i32::MIN));
        assert_eq!(grid_row_range(usize::MAX - 1, 20, 50), 50..50);
        assert_eq!(grid_row_range(10, 20, 50), 10..30);
    }

    #[test]
    fn rows_beyond_a_lists_own_window_are_out_of_view() {
        const LIST: i32 = 50008;
        const ITEM: i32 = 50007;
        const TEXT: i32 = 50020;
        const GRID: i32 = 50036;
        let none = || None;
        let list = Clip::default().enter(LIST, Some((100, 100, 200, 180)), (100, 100, 200, 180), none);
        let row = |top: i32| (102, top, 160, 26);
        assert!(!list.out);
        assert!(!list.enter(ITEM, None, row(100), none).out);
        assert!(!list.enter(ITEM, None, row(270), none).out, "cut off by the edge, with a third showing");
        assert!(list.enter(ITEM, None, row(277), none).out, "a sliver is not a row in view");
        assert!(list.enter(ITEM, None, row(280), none).out);
        assert!(list.enter(ITEM, None, row(1192), none).out);
        assert!(list.enter(ITEM, None, row(-500), none).out);
        assert!(list.enter(ITEM, None, (400, 120, 160, 26), none).out, "beside the box");
        assert!(!list.enter(ITEM, None, (102, -400, 160, 2000), none).out, "taller than the list");
        assert!(!list.enter(ITEM, None, (0, 0, 0, 0), none).out, "a row with no place says nothing");
        // What is in a row goes with it.
        assert!(list.enter(ITEM, None, row(1192), none).enter(TEXT, None, (200, 1192, 60, 26), none).out);
        assert!(!list.enter(ITEM, None, row(120), none).enter(TEXT, None, (200, 120, 60, 26), none).out);
        // A row inside another (a tree's) is judged by its own place.
        assert!(!list.enter(ITEM, None, row(-500), none).enter(ITEM, None, row(120), none).out);
        // Its scroll bar, at the bottom of its box, shows no rows.
        let barred = Clip::default().enter(LIST, Some((100, 100, 200, 160)), (100, 100, 200, 180), none);
        assert!(barred.enter(ITEM, None, row(258), none).out);
        assert!(!barred.enter(ITEM, None, row(250), none).out);
        // Column headers cover the rows scrolled under them.
        let headed = Clip::default().enter(GRID, Some((100, 100, 200, 180)), (100, 100, 200, 180), || Some((102, 102, 196, 30)));
        assert!(headed.enter(ITEM, None, row(106), none).out);
        assert!(!headed.enter(ITEM, None, row(134), none).out);
    }

    #[test]
    fn a_row_is_pressed_only_where_its_middle_shows() {
        let area = (100, 100, 200, 180);
        let row = |top: i32| (102, top, 160, 26);
        assert!(!beyond(area, row(100)));
        assert!(!beyond(area, row(266)), "its middle is on the last line that shows");
        assert!(beyond(area, row(270)), "listed, but its middle is below the box");
        assert!(beyond(area, row(86)), "and above it");
        assert!(beyond(area, row(1192)) && beyond(area, row(-500)));
        assert!(!beyond(area, (102, 120, 900, 26)), "wider than the list: scrolling up or down changes nothing");
        assert!(!beyond(area, (102, -400, 160, 700)), "taller than the list");
        assert!(!beyond(area, (0, 0, 0, 0)), "no place");
        // Only rows, and what is in them, are held to the list's box.
        let none = || None;
        let list = Clip::default().enter(50008, Some(area), area, none);
        assert_eq!(list.shows(), None);
        assert_eq!(list.enter(50034, None, (100, 80, 200, 20), none).shows(), None);
        let item = list.enter(50007, None, row(120), none);
        assert_eq!(item.shows(), Some(area));
        assert_eq!(item.enter(50020, None, row(120), none).shows(), Some(area));
        assert_eq!(item.enter(50004, Some(row(120)), row(120), none).shows(), None, "a box to edit it in is a window of its own");
    }

    #[test]
    fn only_a_list_that_is_a_window_of_its_own_clips_its_rows() {
        const COMBO: i32 = 50003;
        const LIST: i32 = 50008;
        const ITEM: i32 = 50007;
        let none = || None;
        let far = (100, 1000, 160, 26);
        // A list drawn by its app (WPF, a web page) may show rows in a popup, and says what is on screen itself.
        assert!(!Clip::default().enter(LIST, None, (100, 100, 200, 180), none).enter(ITEM, None, far, none).out);
        // A dropdown with a window of its own inside a list's row opens beyond the list.
        let row = Clip::default().enter(LIST, Some((100, 100, 200, 180)), (100, 100, 200, 180), none).enter(ITEM, None, (100, 120, 160, 26), none);
        assert!(!row.enter(COMBO, Some((100, 120, 80, 26)), (100, 120, 80, 26), none).enter(ITEM, None, far, none).out);
        assert!(!row.enter(LIST, Some((100, 990, 160, 200)), (100, 990, 160, 200), none).enter(ITEM, None, far, none).out);
        // A list with no box says nothing about its rows.
        assert!(!Clip::default().enter(LIST, Some((0, 0, 0, 0)), (0, 0, 0, 0), none).enter(ITEM, None, far, none).out);
    }

    #[test]
    fn a_list_items_parts_go_to_the_columns_they_name() {
        let said = |parts: &[(Option<i32>, &str)]| parts.iter().map(|(at, text)| (*at, text.to_string())).collect::<Vec<_>>();
        assert_eq!(item_row("Berry 1", said(&[(Some(0), "Berry 1"), (Some(1), "7")]), 2), ["Berry 1", "7"]);
        assert_eq!(item_row("Berry 1", said(&[(Some(2), "7")]), 3), ["Berry 1", "", "7"]);
        assert_eq!(item_row("Berry 1", said(&[(None, "Berry 1"), (None, "7")]), 2), ["Berry 1", "7"]);
        assert_eq!(item_row("Berry 1", Vec::new(), 2), ["Berry 1", ""]);
        assert_eq!(item_row("Berry 1", said(&[(Some(5), "far"), (Some(-1), "odd")]), 2), ["Berry 1", "odd"]);
        assert!(item_row("Berry 1", said(&[(Some(0), "x")]), 0).is_empty());
    }

    #[test]
    fn safe_array_count_and_walk_budget_enforce_bounds() {
        assert_eq!(safe_array_count(0, -1), 0);
        assert_eq!(safe_array_count(0, 3), 4);
        assert_eq!(safe_array_count(0, i32::MAX), MAX_SAFEARRAY_ITEMS);
        assert_eq!(safe_array_count(i32::MIN, i32::MAX), MAX_SAFEARRAY_ITEMS);
        assert!(!walk_budget_exhausted(0, MAX_DEPTH, 0, MAX_LIVE_NODES, 0, MAX_LIVE_VISITED));
        assert!(walk_budget_exhausted(MAX_DEPTH + 1, MAX_DEPTH, 0, MAX_LIVE_NODES, 0, MAX_LIVE_VISITED));
        assert!(walk_budget_exhausted(0, MAX_DEPTH, MAX_LIVE_NODES, MAX_LIVE_NODES, 0, MAX_LIVE_VISITED));
        assert!(walk_budget_exhausted(0, MAX_DEPTH, 0, MAX_LIVE_NODES, MAX_LIVE_VISITED, MAX_LIVE_VISITED));
    }
}
