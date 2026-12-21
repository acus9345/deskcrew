// Acting on a control without touching the real mouse or keyboard: the app's own accessibility
// actions first, then Windows messages for classic controls. Each result names the route taken.
use crate::real::{self, Button, Chord, Modifiers};
use crate::uia::{Done, Node, Uia};
use crate::win::{self, Hwnd};
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::{
    Foundation::{GetLastError, HWND},
    UI::{
        Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC, MapVirtualKeyW},
        WindowsAndMessaging::{
            PostMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_KEYDOWN, WM_KEYUP,
            WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE,
            WM_MOUSEWHEEL, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETTEXT,
        },
    },
};

pub const NEEDS_REAL: &str = "no background way to do this here: --real brings the window forward and takes the person's focus, so ask the person first before adding --real";
/// Returned when Ghost-Target raises the target `HWND_TOPMOST` but an elevated/UIAccess topmost
/// window still covers the pointer spot and cannot be outranked.
pub const BLOCKED_BY_TOPMOST: &str = "an elevated always-on-top window covers that spot and cannot be outranked in the background: --real brings the window forward and takes the person's focus, so ask the person first before adding --real";
/// Part of the reply for keys that would go to the app the person has in front.
pub const IN_FRONT: &str = "goes to the window in front";
pub const NEEDS_MOUSE: &str = "this control only answers the real mouse: try click x,y on it, or --mouse to ask the person to borrow their cursor";
const MINIMIZED_WPF: &str = "refused: this WPF window is minimized, and it takes no keys until it is shown again. Windows would not let deskcrew show it off screen without it coming forward just now. Ask the person to restore it, or ask them before adding --real (which brings the window forward and takes their focus)";
/// Closing or moving one of these takes the person's desktop with it.
const SHELL_WINDOWS: [&str; 4] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"];

pub fn is_shell_window(hwnd: Hwnd) -> bool {
    SHELL_WINDOWS.contains(&win::class(hwnd).as_str())
}
pub const NO_PEN: &str = "Windows would not take pen input here: --mouse asks the person to borrow their cursor";
const WHEEL_DELTA: i32 = 120;
const ACCESS_DENIED: u32 = 5;
const MK_LBUTTON: usize = 1;
const MK_RBUTTON: usize = 2;
const MK_MBUTTON: usize = 0x10;
const BN_CLICKED: usize = 0;
const CB_FINDSTRINGEXACT: u32 = 0x0158;
const CB_SETCURSEL: u32 = 0x014E;
const CBN_SELCHANGE: usize = 1;

fn post(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> Result<(), String> {
    if unsafe { PostMessageW(hwnd as HWND, message, wparam, lparam) } != 0 {
        return Ok(());
    }
    Err(if unsafe { GetLastError() } == ACCESS_DENIED {
        "blocked: the window runs as administrator".to_string()
    } else {
        "that window stopped taking messages".to_string()
    })
}

fn route(name: &'static str, done: Done) -> String {
    match done {
        Done::Finished => name.to_string(),
        Done::StillRunning => format!("{name} (the app is still busy, maybe showing a dialog)"),
    }
}

pub fn centre(rect: (i32, i32, i32, i32)) -> (i32, i32) {
    (rect.0.saturating_add(rect.2 / 2), rect.1.saturating_add(rect.3 / 2))
}

/// The control's own default action, picking the most direct one it offers.
pub fn press(node: &Node) -> Option<Result<String, String>> {
    let (can, element) = (node.can, &node.element);
    if can.toggle {
        return Some(element.toggle().map(|d| route("toggle", d)));
    }
    if can.invoke {
        return Some(element.invoke().map(|d| route("invoke", d)));
    }
    if can.select {
        return Some(element.select().map(|d| route("select", d)));
    }
    if can.expand {
        return Some(element.open_or_close().map(|d| route("expand", d)));
    }
    if can.legacy_default {
        return Some(element.default_action().map(|d| route("default", d)));
    }
    None
}

static PAGE_WAKE_DEPTH: std::sync::Mutex<std::collections::BTreeMap<Hwnd, usize>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Keeps a background Chromium/Electron/WebView2 window awake for posted clicks/keys, and hands
/// Chromium's internal active state back to the person's foreground Chromium window (if another
/// window of the same browser, e.g. AI Studio covering a Gemini PWA, was in front) once the
/// outermost `PageWake` guard for that foreground window drops.
#[must_use = "bind PageWake to `let _wake = act::wake_page(...)` so the background page stays awake across the action"]
pub struct PageWake {
    prev_chromium_front: Hwnd,
}

impl Drop for PageWake {
    fn drop(&mut self) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{WA_ACTIVE, WM_ACTIVATE};
        if self.prev_chromium_front == 0 {
            return;
        }
        let restore = {
            let mut depths = PAGE_WAKE_DEPTH.lock().unwrap_or_else(|e| e.into_inner());
            match depths.get_mut(&self.prev_chromium_front) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    depths.remove(&self.prev_chromium_front);
                    true
                }
                None => false,
            }
        };
        if restore && win::foreground() == self.prev_chromium_front {
            let host = win::chromium_host(self.prev_chromium_front).unwrap_or(self.prev_chromium_front);
            let mut ignored = 0;
            unsafe {
                SendMessageTimeoutW(
                    host as HWND,
                    WM_ACTIVATE,
                    WA_ACTIVE as usize,
                    0,
                    SMTO_ABORTIFHUNG,
                    300,
                    &mut ignored,
                );
            }
        }
    }
}

/// Give a Chromium/Electron/WebView2/CEF page in the back the keyboard/click target state.
/// Chromium routes keys and mouse events by its own internal Aura focus, not Windows', and gives
/// it to the page when its `Chrome_WidgetWin_1` host receives `WM_ACTIVATE(WA_ACTIVE)`: that
/// message does not change Windows' foreground window or Z-order. Works even when another window
/// of the same browser (e.g. AI Studio covering a Gemini PWA) is in front.
pub fn wake_page(root: Hwnd) -> PageWake {
    use windows_sys::Win32::UI::WindowsAndMessaging::{WA_ACTIVE, WM_ACTIVATE};
    let front = win::foreground();
    // In front already: the window itself, or the window that shows it as a detached page.
    if !win::is_chromium(root) || front == root || front == win::root_of(root) {
        return PageWake { prev_chromium_front: 0 };
    }
    let host = win::chromium_host(root).unwrap_or(root);
    if front == host {
        return PageWake { prev_chromium_front: 0 };
    }
    let _keep = KeepBehind::new(root);
    let _lock = win::is_background(root).then(win::ForegroundLock::take);
    let mut ignored = 0;
    unsafe { SendMessageTimeoutW(host as HWND, WM_ACTIVATE, WA_ACTIVE as usize, 0, SMTO_ABORTIFHUNG, 500, &mut ignored) };
    let prev_chromium_front = if front != 0 && win::is_chromium(front) {
        *PAGE_WAKE_DEPTH.lock().unwrap_or_else(|e| e.into_inner()).entry(front).or_insert(0) += 1;
        front
    } else {
        0
    };
    PageWake { prev_chromium_front }
}

/// How long a Store or WinUI app takes to bring its window forward after an accessibility action
/// runs, which it does on Invoke, Toggle, SelectionItem and ExpandCollapse.
const STORE_ACTIVATION: std::time::Duration = std::time::Duration::from_millis(250);

/// Run an accessibility action on `root`, keeping its app behind regardless of toolkit. A Store or
/// WinUI app such as Calculator, Settings, Photos or the new Notepad comes forward a moment after
/// accessibility acts on one of its controls, and WPF/Chromium/classic apps can try to activate as
/// well: Windows' foreground lock + immediate foreground restoration stops focus steals across all
/// app types, while never yanking focus if the person intentionally switched windows.
pub fn behind<T>(root: Hwnd, work: impl FnOnce() -> T) -> T {
    let front = win::foreground();
    if front == root {
        return work();
    }
    let _keep = KeepBehind::new(root);
    let store = win::is_store(root);
    let lock = win::ForegroundLock::try_take();
    let result = work();
    if lock.is_some() && store {
        std::thread::sleep(STORE_ACTIVATION);
    }
    result
}

/// Press a control of `root`, keeping its app behind.
pub fn press_behind(node: &Node, root: Hwnd) -> Option<Result<String, String>> {
    if !node.can.toggle && !node.can.invoke && !node.can.select && !node.can.expand && !node.can.legacy_default {
        return None;
    }
    behind(root, || press(node))
}

/// Expand or collapse a control of `root` to `open`, keeping its app behind.
pub fn expand_behind(node: &Node, root: Hwnd, open: bool) -> Result<String, String> {
    behind(root, || node.element.expand(open)).map(|d| route("expand", d))
}

/// A check box or radio button WinForms draws itself: its own default action flips it in place.
/// Accessibility's toggle needs the window active, and WinForms drops a posted click on a spot
/// another window covers.
pub fn flip_self_drawn(node: &Node) -> Option<Result<String, String>> {
    if !matches!(node.parts.role.as_str(), "checkbox" | "radio") || !node.can.legacy_default || !win::self_drawn_button(node.native) {
        return None;
    }
    Some(node.element.default_action().map(|d| route("default", d)))
}

/// A classic push button with its own window: tell its parent it was clicked. Accessibility would
/// activate the window and wait out any dialog, and a posted click is dropped when it is covered.
pub fn post_button(node: &Node, root: Hwnd) -> Option<Result<String, String>> {
    if node.native == 0 || node.parts.role != "button" || win::draws_itself(node.native) || win::draws_itself(root) {
        return None;
    }
    let (parent, id) = win::parent_and_id(node.native);
    if parent == 0 {
        return None;
    }
    let command = (BN_CLICKED << 16) | (id as usize & 0xFFFF);
    Some(post(parent, WM_COMMAND, command, node.native).map(|_| "command".to_string()))
}

/// Rows of a classic list: a list's accessibility select skips the app's own change event.
pub fn is_classic_row(node: &Node, root: Hwnd) -> bool {
    let (x, y) = centre(node.rect);
    let (hwnd, _, _) = win::child_at(root, x, y);
    let class = win::class(hwnd).to_uppercase();
    node.parts.role == "item" && ["LISTBOX", "SYSLISTVIEW32", "SYSTREEVIEW32"].iter().any(|name| class.contains(name))
}

/// True when posted mouse messages do nothing at `child` inside `root`. An embedded Chromium /
/// WebView2 / CEF child takes posted mouse messages directly even when hosted inside WinUI or WPF.
fn mouse_ignored_at(root: Hwnd, child: Hwnd) -> bool {
    if win::is_chromium_class(&win::class(child)) {
        return false;
    }
    win::ignores_posted_mouse(child)
        || win::ignores_posted_mouse(root)
        || win::is_paint(root)
        || (win::minimized(root) && win::is_store(root))
}

/// How to route a pointer click or stroke on a window that ignores posted mouse messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PenRoute {
    /// Window is already foreground and uncovered: inject pen via `front_if_already`.
    FrontPen,
    /// Window is in the background, not minimized, and the start/target point(s) are uncovered on
    /// screen: temporarily apply `WS_EX_NOACTIVATE` and inject pen without activating or raising.
    BackgroundNoActivatePen,
    /// Covered or off-screen Windows 11 Paint (`MSPaintApp`) on a plain left-button `draw` whose
    /// strokes fit inside the canvas: render transparent RGBA PNG via `tiny-skia` and paste +
    /// commit via UIA in the background without moving or changing window styles.
    PaintPaste,
    /// Covered, off-screen (fully hidden), or minimized target that supports Ghost-Target
    /// (`WS_EX_LAYERED` alpha=1 only while raised/moved/un-minimized + `WS_EX_NOACTIVATE` + DWM
    /// transitions off + brief `HWND_TOPMOST` across pen down).
    GhostPen,
    /// Window is minimized and cannot use Ghost-Target: refuse without stealing focus.
    Minimized,
    /// No background path is possible: ask the person before using `--real`.
    NeedsReal,
}

/// Pure inputs to [`choose_pen_route`] and [`resolve_walk_pen_plan`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PenRouteInput {
    pub minimized: bool,
    pub is_front: bool,
    pub points_on_screen: bool,
    pub starts_uncovered: bool,
    pub all_uncovered: bool,
    /// True when the window has no visible pixels on any monitor (minimized, completely off-screen,
    /// or every on-screen portion is covered by other windows).
    pub fully_hidden: bool,
    pub is_paint: bool,
    pub allow_paint_paste: bool,
    /// True when all strokes fit inside Paint's renderable canvas (keeps off-screen Paint `draw` on
    /// `PaintPaste` with zero window changes).
    pub paint_fits_canvas: bool,
    pub can_ghost: bool,
}

/// Pure decision function for background pen routing on WinUI/Store/WPF windows.
pub fn choose_pen_route(input: PenRouteInput) -> PenRoute {
    if !input.minimized && input.is_front && input.points_on_screen && input.all_uncovered {
        return PenRoute::FrontPen;
    }
    if !input.minimized && !input.is_front && input.points_on_screen && input.starts_uncovered {
        return PenRoute::BackgroundNoActivatePen;
    }
    if !input.minimized && input.is_paint && input.allow_paint_paste && (input.points_on_screen || input.paint_fits_canvas) {
        return PenRoute::PaintPaste;
    }
    // GhostPen is allowed when:
    // - minimized or fully hidden (no visible on-screen pixels, including completely off-screen), OR
    // - partly covered background window with all points on-screen (no move needed; alpha=1 is
    //   applied only while raised and restored immediately after `lower_back` before `draw_on`).
    // A window with visible on-screen pixels that would have to move (such as a front window with
    // off-screen points) must not use GhostPen, because moving it would hide or teleport it for
    // the entire stroke.
    let ghost_visibly_safe = input.minimized || input.fully_hidden || (input.points_on_screen && !input.is_front);
    if input.can_ghost && ghost_visibly_safe {
        return PenRoute::GhostPen;
    }
    if input.minimized {
        return PenRoute::Minimized;
    }
    PenRoute::NeedsReal
}

/// Pure execution plan for `Service::walk` combining [`choose_pen_route`] with quiet mode,
/// synthetic pen button/modifier limits, Paint fallback, and window-bounds validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PenWalkPlan {
    FrontPen,
    BackgroundNoActivatePen,
    PaintPaste,
    GhostPen,
    RefuseQuiet,
    RefusePenLimits,
    RefuseOutsideWindow,
    RefuseMinimized,
    RefuseNeedsReal,
}

pub fn resolve_walk_pen_plan(
    input: PenRouteInput,
    quiet: bool,
    pen_limits_violated: bool,
    points_inside: bool,
) -> PenWalkPlan {
    let can_paint_paste_fallback =
        !input.minimized && input.is_paint && input.allow_paint_paste && (input.points_on_screen || input.paint_fits_canvas);
    match choose_pen_route(input) {
        PenRoute::PaintPaste => PenWalkPlan::PaintPaste,
        PenRoute::Minimized => PenWalkPlan::RefuseMinimized,
        PenRoute::NeedsReal => PenWalkPlan::RefuseNeedsReal,
        route @ (PenRoute::FrontPen | PenRoute::BackgroundNoActivatePen | PenRoute::GhostPen) => {
            if quiet {
                return if can_paint_paste_fallback { PenWalkPlan::PaintPaste } else { PenWalkPlan::RefuseQuiet };
            }
            if pen_limits_violated {
                return PenWalkPlan::RefusePenLimits;
            }
            if route == PenRoute::GhostPen && !input.minimized && !points_inside {
                return if can_paint_paste_fallback { PenWalkPlan::PaintPaste } else { PenWalkPlan::RefuseOutsideWindow };
            }
            match route {
                PenRoute::FrontPen => PenWalkPlan::FrontPen,
                PenRoute::BackgroundNoActivatePen => PenWalkPlan::BackgroundNoActivatePen,
                PenRoute::GhostPen => PenWalkPlan::GhostPen,
                _ => unreachable!(),
            }
        }
    }
}

/// True for a point where posted mouse messages do nothing, so only pen input can reach it.
pub fn needs_pen_at(root: Hwnd, x: i32, y: i32) -> bool {
    mouse_ignored_at(root, win::child_at(root, x, y).0)
}

pub fn post_command(root: Hwnd, id: usize) -> Result<String, String> {
    post(root, WM_COMMAND, id & 0xFFFF, 0).map(|_| "command".to_string())
}

/// How long an app gets to take posted messages while keys are held down for it.
const HELD_SETTLE: std::time::Duration = std::time::Duration::from_millis(60);

/// Run `work` with these keys or mouse buttons down in the app's own copy of the keyboard state,
/// for apps that ask that state whether Ctrl or the left button is down rather than reading the
/// message, as WinForms does. The app's thread is joined to this one for those moments; the
/// person's own keyboard and mouse belong to another thread and are not touched. An app whose
/// window is in front shares its state with the person, so it is left alone.
fn with_state_held<T>(hwnd: Hwnd, keys: &[u16], work: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    if keys.is_empty() {
        return work();
    }
    unsafe {
        let theirs = GetWindowThreadProcessId(hwnd as HWND, std::ptr::null_mut());
        let mine = GetCurrentThreadId();
        if theirs == 0 || theirs == GetWindowThreadProcessId(GetForegroundWindow(), std::ptr::null_mut()) {
            return work();
        }
        let _lock = win::ForegroundLock::take();
        if AttachThreadInput(mine, theirs, 1) == 0 {
            return work();
        }
        let result = held_down(keys, work);
        AttachThreadInput(mine, theirs, 0);
        result
    }
}

fn set_key_state_bits(state: &mut [u8; 256], vk: u16) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MENU, VK_SHIFT};
    if (vk as usize) < 256 {
        state[vk as usize] |= 0x80;
    }
    let side = match vk {
        VK_CONTROL => VK_LCONTROL,
        VK_SHIFT => VK_LSHIFT,
        VK_MENU => VK_LMENU,
        other => other,
    };
    if (side as usize) < 256 {
        state[side as usize] |= 0x80;
    }
}

/// Run `work` with these keys down in the keyboard state of the thread this one is joined to,
/// and put that state back after.
fn held_down<T>(keys: &[u16], work: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState};
    let mut saved = [0u8; 256];
    unsafe { GetKeyboardState(saved.as_mut_ptr()) };
    let mut state = saved;
    for vk in keys {
        set_key_state_bits(&mut state, *vk);
    }
    unsafe { SetKeyboardState(state.as_ptr()) };
    let result = work();
    std::thread::sleep(HELD_SETTLE);
    unsafe { SetKeyboardState(saved.as_ptr()) };
    result
}

/// WPF reads posted mouse messages only while its window holds the mouse capture, and asks its
/// keyboard state whether the button is down. Both are given to it while `work` posts them, from
/// this thread joined to the app's, with the foreground lock held so the window stays behind. None
/// when the app is the one in front: its input is the person's.
fn with_capture<T>(hwnd: Hwnd, buttons: &[u16], work: impl FnOnce() -> T) -> Option<T> {
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    unsafe {
        let theirs = GetWindowThreadProcessId(hwnd as HWND, std::ptr::null_mut());
        let mine = GetCurrentThreadId();
        if theirs == 0 || win::front_thread(hwnd) {
            return None;
        }
        let _lock = win::ForegroundLock::take();
        if AttachThreadInput(mine, theirs, 1) == 0 {
            return None;
        }
        let result = held_down(buttons, || {
            SetCapture(hwnd as HWND);
            let result = work();
            // The messages are taken in turn: the capture has to last until the last one is read.
            std::thread::sleep(HELD_SETTLE);
            ReleaseCapture();
            result
        });
        AttachThreadInput(mine, theirs, 0);
        Some(result)
    }
}

/// WPF in the back takes a posted press or drag while it holds the mouse capture. In front its
/// input is the person's, and the pen is used instead.
pub fn posts_with_capture(root: Hwnd) -> bool {
    win::is_wpf(root) && !win::minimized(root) && !win::front_thread(root)
}

/// A whole press, drag and release as window messages, into the window under the first point,
/// with the chosen button and modifiers down in the app's keyboard state while it lasts.
pub fn post_stroke(
    root: Hwnd,
    path: &[(f32, f32)],
    button: Button,
    modifiers: Modifiers,
    stop: &AtomicBool,
    moved: impl FnMut(i32, i32),
) -> Result<bool, String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
    let _keep = KeepBehind::new(root);
    let _lock = win::is_background(root).then(win::ForegroundLock::take);
    let Some(first) = path.first() else { return Ok(true) };
    let hwnd = win::child_at(root, first.0 as i32, first.1 as i32).0;
    let chromium = win::is_chromium_class(&win::class(hwnd)) || win::is_chromium_class(&win::class(root));
    let _wake = chromium.then(|| wake_page(root));
    let button_vk = match button {
        Button::Right => VK_RBUTTON,
        Button::Middle => VK_MBUTTON,
        _ => VK_LBUTTON,
    };
    // Chromium/Electron/WebView2, Qt and Firefox read the button directly from wParam (MK_*).
    // Skipping AttachThreadInput on them avoids activation/titlebar flicker and missed releases.
    let mut held = if win::reads_posted_mouse(hwnd) || win::reads_posted_mouse(root) { Vec::new() } else { vec![button_vk] };
    held.extend(modifiers.virtual_keys());
    if win::is_wpf(root) && !chromium {
        // WPF wakes its mouse on the first message and looks for what is under it on the real
        // screen, where another window covers it: a press then has nothing to go to. A move first,
        // one pixel off, takes that, and the stroke's own first move finds the canvas by itself.
        let (_, cx, cy) = win::child_at(root, first.0 as i32, first.1 as i32);
        let stroke = || {
            post(hwnd, WM_MOUSEMOVE, modifiers.mouse_keys(), win::lparam(cx + 1, cy))?;
            post_stroke_now(root, path, button, modifiers.mouse_keys(), stop, moved)
        };
        with_capture(hwnd, &held, stroke).unwrap_or_else(|| Err(NEEDS_REAL.into()))
    } else {
        with_state_held(hwnd, &held, || post_stroke_now(root, path, button, modifiers.mouse_keys(), stop, moved))
    }
}

fn post_stroke_now(
    root: Hwnd,
    path: &[(f32, f32)],
    button: Button,
    keys: usize,
    stop: &AtomicBool,
    mut moved: impl FnMut(i32, i32),
) -> Result<bool, String> {
    let Some(first) = path.first() else { return Ok(true) };
    let (hwnd, x, y) = win::child_at(root, first.0 as i32, first.1 as i32);
    let (down, up, button_bit) = match button {
        Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
        Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
    };
    post(hwnd, WM_MOUSEMOVE, keys, win::lparam(x, y))?;
    post(hwnd, down, button_bit | keys, win::lparam(x, y))?;
    let mut last = (x, y);
    let finished = real::pace(path, stop, |at, x, y| {
        last = win::to_client(hwnd, x, y);
        let _ = post(hwnd, WM_MOUSEMOVE, button_bit | keys, win::lparam(last.0, last.1));
        if at % 3 == 0 {
            moved(x, y);
        }
    });
    post(hwnd, up, keys, win::lparam(last.0, last.1))?;
    Ok(finished)
}

/// Brief frame pause between posted move, press, and release on Chromium so Blink's async
/// hit-testing and Angular/React pointer listeners register background clicks cleanly.
const CHROMIUM_CLICK_STEP: std::time::Duration = std::time::Duration::from_millis(15);

/// A click as window messages, into the innermost window under the point.
pub fn post_click(root: Hwnd, x: i32, y: i32, right: bool, double: bool) -> Result<String, String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LBUTTON, VK_RBUTTON};
    let _keep = KeepBehind::new(root);
    let _lock = win::is_background(root).then(win::ForegroundLock::take);
    let (hwnd, cx, cy) = win::child_at(root, x, y);
    let chromium = win::is_chromium_class(&win::class(hwnd)) || win::is_chromium_class(&win::class(root));
    let _wake = chromium.then(|| wake_page(root));
    let wpf_bg = posts_with_capture(root) && !chromium;
    if !wpf_bg && mouse_ignored_at(root, hwnd) {
        return Err(NEEDS_REAL.into());
    }
    let at = win::lparam(cx, cy);
    let (down, up, again, held) = if right {
        (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDBLCLK, MK_RBUTTON)
    } else {
        (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, MK_LBUTTON)
    };
    let click = || {
        post(hwnd, WM_MOUSEMOVE, 0, at)?;
        if chromium {
            std::thread::sleep(CHROMIUM_CLICK_STEP);
        }
        post(hwnd, down, held, at)?;
        if chromium {
            std::thread::sleep(CHROMIUM_CLICK_STEP);
        }
        post(hwnd, up, 0, at)?;
        if double {
            if chromium {
                std::thread::sleep(CHROMIUM_CLICK_STEP);
            }
            post(hwnd, again, held, at)?;
            if chromium {
                std::thread::sleep(CHROMIUM_CLICK_STEP);
            }
            post(hwnd, up, 0, at)?;
        }
        Ok::<(), String>(())
    };
    if wpf_bg {
        let vk = if right { VK_RBUTTON } else { VK_LBUTTON };
        with_capture(hwnd, &[vk], || {
            post(hwnd, WM_MOUSEMOVE, 0, win::lparam(cx + 1, cy))?;
            click()
        })
        .unwrap_or_else(|| Err(NEEDS_REAL.into()))?;
    } else if win::is_winforms(hwnd) && !win::minimized(root) && !win::owns_point(&[root], x, y) {
        // WinForms raises Click only where its window really shows, so a covered one is moved off
        // every screen, where nothing covers it, until it has read the click.
        win::uncovered(root, || {
            let sent = click();
            std::thread::sleep(UNCOVERED_READ);
            sent
        })?;
    } else {
        click()?;
    }
    win::remember_field(hwnd);
    Ok("message".into())
}

/// How long a window moved off screen for a click stays there for its app to read the click.
const UNCOVERED_READ: std::time::Duration = std::time::Duration::from_millis(120);

/// A middle click or a triple click, which have no accessibility equivalent, or a click with Shift,
/// Ctrl or Alt held: those are set down in the app's keyboard state too, for apps that ask it.
pub fn post_press(root: Hwnd, x: i32, y: i32, button: Button, times: u32, keys: usize, modifiers: &[u16]) -> Result<String, String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
    use windows_sys::Win32::UI::WindowsAndMessaging::{WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_XBUTTONDBLCLK, WM_XBUTTONDOWN, WM_XBUTTONUP};
    const MK_XBUTTON1: usize = 0x20;
    const MK_XBUTTON2: usize = 0x40;
    let _keep = KeepBehind::new(root);
    let _lock = win::is_background(root).then(win::ForegroundLock::take);
    let (hwnd, cx, cy) = win::child_at(root, x, y);
    let chromium = win::is_chromium_class(&win::class(hwnd)) || win::is_chromium_class(&win::class(root));
    let _wake = chromium.then(|| wake_page(root));
    let wpf_bg = posts_with_capture(root) && !chromium;
    if !wpf_bg && mouse_ignored_at(root, hwnd) {
        return Err(NEEDS_REAL.into());
    }
    let at = win::lparam(cx, cy);
    let (down, up, again, button_bit, which) = match button {
        Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, MK_LBUTTON, 0),
        Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDBLCLK, MK_RBUTTON, 0),
        Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MBUTTONDBLCLK, MK_MBUTTON, 0),
        Button::Back => (WM_XBUTTONDOWN, WM_XBUTTONUP, WM_XBUTTONDBLCLK, MK_XBUTTON1, 1usize << 16),
        Button::Forward => (WM_XBUTTONDOWN, WM_XBUTTONUP, WM_XBUTTONDBLCLK, MK_XBUTTON2, 2usize << 16),
    };
    let send = || {
        post(hwnd, WM_MOUSEMOVE, keys, at)?;
        for time in 0..times {
            if chromium {
                std::thread::sleep(CHROMIUM_CLICK_STEP);
            }
            post(hwnd, if time == 1 { again } else { down }, button_bit | which | keys, at)?;
            if chromium {
                std::thread::sleep(CHROMIUM_CLICK_STEP);
            }
            post(hwnd, up, which | keys, at)?;
        }
        Ok("message".into())
    };
    if wpf_bg {
        let mut held = vec![match button {
            Button::Right => VK_RBUTTON,
            Button::Middle => VK_MBUTTON,
            _ => VK_LBUTTON,
        }];
        held.extend_from_slice(modifiers);
        with_capture(hwnd, &held, || {
            post(hwnd, WM_MOUSEMOVE, keys, win::lparam(cx + 1, cy))?;
            send()
        })
        .unwrap_or_else(|| Err(NEEDS_REAL.into()))
    } else if win::is_winforms(hwnd) && !win::minimized(root) && !win::owns_point(&[root], x, y) {
        win::uncovered(root, || {
            let sent = with_state_held(hwnd, modifiers, send);
            std::thread::sleep(UNCOVERED_READ);
            sent
        })
    } else {
        with_state_held(hwnd, modifiers, send)
    }
}

/// The pointer resting on a spot, without pressing.
pub fn post_hover(root: Hwnd, x: i32, y: i32) -> Result<String, String> {
    let _keep = KeepBehind::new(root);
    let _lock = win::is_background(root).then(win::ForegroundLock::take);
    let (hwnd, cx, cy) = win::child_at(root, x, y);
    if mouse_ignored_at(root, hwnd) {
        return Err(NEEDS_REAL.into());
    }
    post(hwnd, WM_MOUSEMOVE, 0, win::lparam(cx, cy))?;
    Ok("message".into())
}

/// Guard that restores the previous foreground window if `root` sneaks to the front during a
/// background action — unless the person already had `root` in front or switched apps.
struct KeepBehind {
    root: Hwnd,
    front: Hwnd,
    input_before: u32,
}

impl KeepBehind {
    fn new(hwnd: Hwnd) -> Self {
        Self { root: win::root_of(hwnd), front: win::foreground(), input_before: real::last_input_tick() }
    }
}

impl Drop for KeepBehind {
    fn drop(&mut self) {
        restore_if_stole(self.root, self.front, self.input_before);
    }
}

/// True when a background action caused `root`'s app to steal foreground from `front`
/// without the person having brought `root` forward before or during the action.
/// Never treats a Windows shell/task-switcher surface (`front_is_shell`) as a restore target.
pub fn should_restore_background(
    root: Hwnd,
    front: Hwnd,
    front_root: Hwnd,
    front_is_shell: bool,
    now_root: Hwnd,
    same_app: bool,
    user_switched: bool,
) -> bool {
    front != 0 && !front_is_shell && !user_switched && front_root != root && now_root != 0 && now_root != front_root && same_app
}

/// Pure inputs to [`decide_pen_end_focus`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PenEndFocusInput {
    pub target_root: Hwnd,
    pub was_front: Hwnd,
    pub was_root: Hwnd,
    pub was_front_is_shell: bool,
    pub now_root: Hwnd,
    pub now_is_shell: bool,
    pub now_is_same_app: bool,
    pub person_switched: bool,
}

/// Action to take on foreground focus at the end of a background synthetic pen operation
/// (`background_pen` / `ghost_pen`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PenEndFocusAction {
    /// Leave foreground untouched and keep the existing guard (or wait for an in-progress shell
    /// switcher to finish without adopting the shell surface).
    KeepCurrent,
    /// Person switched windows (including to the target window) before or during the stroke: keep
    /// their choice and adopt `Hwnd` so the focus keeper does not yank it back.
    AdoptCurrent(Hwnd),
    /// Target app stole focus on its own with no user switch and `was_front` is a real non-shell
    /// window: restore `was_front` and lower the target behind it.
    RestorePrevious,
}

/// Pure end-of-stroke focus decision for `ghost_pen` and `background_pen`.
pub fn decide_pen_end_focus(input: PenEndFocusInput) -> PenEndFocusAction {
    if input.now_root == 0 || input.now_is_shell {
        return PenEndFocusAction::KeepCurrent;
    }
    let switched = input.person_switched || input.was_front_is_shell;
    if switched {
        return if input.now_root != input.was_root || input.was_front_is_shell {
            PenEndFocusAction::AdoptCurrent(input.now_root)
        } else {
            PenEndFocusAction::KeepCurrent
        };
    }
    if input.now_root != input.was_root && !input.now_is_same_app {
        return PenEndFocusAction::AdoptCurrent(input.now_root);
    }
    if should_restore_background(
        input.target_root,
        input.was_front,
        input.was_root,
        input.was_front_is_shell,
        input.now_root,
        input.now_is_same_app,
        false,
    ) {
        PenEndFocusAction::RestorePrevious
    } else {
        PenEndFocusAction::KeepCurrent
    }
}

/// If a background app sneaked into the foreground during a posted message or shortcut, put the
/// person's window right back in front, lower the intruder behind it, and cancel any taskbar flash.
/// Skips restoration when `root` was already the foreground window or when the person switched to it.
fn restore_if_stole(root: Hwnd, front: Hwnd, input_before: u32) {
    let now = win::foreground();
    let front_root = win::root_of(front);
    let front_is_shell = win::is_shell_switch_window(front);
    let now_root = win::root_of(now);
    let user_switched = win::person_switching() || real::last_input_tick() != input_before || win::recent_switch_to(now_root);
    if should_restore_background(root, front, front_root, front_is_shell, now_root, win::same_app(now, root), user_switched) {
        if !win::bring_forward(front) {
            win::stop_flashing(front);
        }
        win::lower_behind(root, front);
        if now != root {
            win::lower_behind(now, front);
        }
    }
    win::stop_flashing(root);
}

/// Ask a text box to paste, which needs no keyboard and no focus.
pub fn post_paste(hwnd: Hwnd) -> Result<String, String> {
    const WM_PASTE: u32 = 0x0302;
    let _keep = KeepBehind::new(hwnd);
    let _lock = win::is_background(hwnd).then(win::ForegroundLock::take);
    post(hwnd, WM_PASTE, 0, 0)?;
    Ok("paste message".into())
}

/// Wheel notches: positive is up, or right for a sideways wheel.
pub fn post_wheel(root: Hwnd, x: i32, y: i32, notches: i32, sideways: bool) -> Result<String, String> {
    const WM_MOUSEHWHEEL: u32 = 0x020E;
    let _keep = KeepBehind::new(root);
    let _lock = win::is_background(root).then(win::ForegroundLock::take);
    let (hwnd, _, _) = win::child_at(root, x, y);
    let chromium = win::is_chromium_class(&win::class(hwnd)) || win::is_chromium_class(&win::class(root));
    let _wake = chromium.then(|| wake_page(root));
    if mouse_ignored_at(root, hwnd) {
        return Err(NEEDS_REAL.into());
    }
    let msg = if sideways { WM_MOUSEHWHEEL } else { WM_MOUSEWHEEL };
    for chunk in crate::motion::wheel_chunks(notches, crate::motion::MAX_SCROLL_NOTCHES) {
        let wheel = ((chunk * WHEEL_DELTA) as u32 & 0xFFFF) << 16;
        post(hwnd, msg, wheel as usize, win::lparam(x, y))?;
    }
    Ok("message".into())
}

/// A long press: the button stays down for `hold` before it lets go.
pub fn post_long_press(root: Hwnd, x: i32, y: i32, right: bool, hold: std::time::Duration) -> Result<String, String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LBUTTON, VK_RBUTTON};
    let _keep = KeepBehind::new(root);
    let _lock = win::is_background(root).then(win::ForegroundLock::take);
    let (hwnd, cx, cy) = win::child_at(root, x, y);
    let chromium = win::is_chromium_class(&win::class(hwnd)) || win::is_chromium_class(&win::class(root));
    let _wake = chromium.then(|| wake_page(root));
    let wpf_bg = posts_with_capture(root) && !chromium;
    if !wpf_bg && mouse_ignored_at(root, hwnd) {
        return Err(NEEDS_REAL.into());
    }
    let at = win::lparam(cx, cy);
    let (down, up, held) = if right { (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON) } else { (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON) };
    let send = || {
        post(hwnd, WM_MOUSEMOVE, 0, at)?;
        if chromium {
            std::thread::sleep(CHROMIUM_CLICK_STEP);
        }
        post(hwnd, down, held, at)?;
        std::thread::sleep(hold);
        post(hwnd, up, 0, at)?;
        Ok::<(), String>(())
    };
    if wpf_bg {
        let vk = if right { VK_RBUTTON } else { VK_LBUTTON };
        with_capture(hwnd, &[vk], || {
            post(hwnd, WM_MOUSEMOVE, 0, win::lparam(cx + 1, cy))?;
            send()
        })
        .unwrap_or_else(|| Err(NEEDS_REAL.into()))?;
    } else {
        send()?;
    }
    Ok("message".into())
}

fn set_window_text(hwnd: Hwnd, text: &str) -> Result<(), String> {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let mut result = 0;
    let sent = unsafe { SendMessageTimeoutW(hwnd as HWND, WM_SETTEXT, 0, wide.as_ptr() as isize, SMTO_ABORTIFHUNG, 1000, &mut result) };
    if sent != 0 { Ok(()) } else { Err("that window did not take the text".into()) }
}

/// The classic window behind a control, if it has one of its own.
pub fn native_window(node: &Node, root: Hwnd) -> Option<Hwnd> {
    let hwnd = if node.native != 0 {
        node.native
    } else {
        let (x, y) = centre(node.rect);
        win::child_at(root, x, y).0
    };
    (!win::draws_itself(hwnd) && !win::draws_itself(root)).then_some(hwnd)
}

/// A plain text box. Rich text boxes are left out: replacing their text this way leaves the app
/// unaware of the edit, so it would not offer to save it.
fn is_classic_text(node: &Node, root: Hwnd) -> bool {
    let class = win::class(node.native).to_uppercase();
    node.native != 0 && !win::draws_itself(root) && class.contains("EDIT") && !class.contains("RICH")
}

/// A rich text box with a window of its own, such as WordPad's or a WinForms RichTextBox.
pub fn is_rich_text(hwnd: Hwnd) -> bool {
    hwnd != 0 && win::class(hwnd).to_uppercase().contains("RICHEDIT")
}

/// A text box with a window of its own, plain or rich, which takes the edit box messages.
pub fn is_text_box(hwnd: Hwnd) -> bool {
    hwnd != 0 && win::class(hwnd).to_uppercase().contains("EDIT")
}

pub const READ_ONLY: &str = "that control is read-only";

/// A text box that takes no typing: an edit box that says so through accessibility, or a text box
/// with a window of its own made read-only, which window messages would still change. A drop-down
/// list reads as read-only too, but typing a letter there picks an item, so it is not counted.
pub fn is_read_only(node: &Node) -> bool {
    // Only a text box's own word counts: a web page's document reports its address as a read-only
    // value, and a call that failed says nothing.
    let says = match node.parts.role.as_str() {
        "edit" => node.can.value && node.element.value_read_only_known() == Some(true),
        "document" => node.element.text_read_only_known() == Some(true),
        _ => false,
    };
    says || is_read_only_window(node.native)
}

/// A text box with a window of its own made read-only.
pub fn is_read_only_window(hwnd: Hwnd) -> bool {
    const ES_READONLY: u32 = 0x0800;
    is_text_box(hwnd) && win::style(hwnd) & ES_READONLY != 0
}

/// The text of a text box with a window of its own, read with window messages: accessibility can
/// stop short of the end of a long one. At least `limit` letters are copied when there are that
/// many; the second number is how many it holds in all (or, past what was copied, its length in
/// two-byte units). None if the window does not answer.
pub fn text_box_text(hwnd: Hwnd, limit: usize) -> Option<(String, usize)> {
    const WM_GETTEXT: u32 = 0x000D;
    const WM_GETTEXTLENGTH: u32 = 0x000E;
    let length = usize::try_from(send(hwnd, WM_GETTEXTLENGTH, 0, 0).ok()?).ok()?;
    // A letter can take two units, so twice the limit holds at least `limit` letters.
    let room = length.min(limit.saturating_mul(2));
    let mut buffer = vec![0u16; room + 1];
    let copied = usize::try_from(send(hwnd, WM_GETTEXT, buffer.len(), buffer.as_mut_ptr() as isize).ok()?).ok()?;
    let text = String::from_utf16_lossy(&buffer[..copied.min(room)]);
    // All of it came: count its letters, as a rich text box can say it is longer than it is.
    let total = if length <= room { text.chars().count() } else { length };
    Some((text, total))
}

/// A key's release, which has nowhere to go once its press closed the window, as Escape closes a
/// dialog, and needs nowhere then.
fn release(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> Result<(), String> {
    post(hwnd, message, wparam, lparam).or_else(|e| if win::exists(hwnd) { Err(e) } else { Ok(()) })
}

fn send(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> Result<isize, String> {
    let mut result = 0;
    let sent = unsafe { SendMessageTimeoutW(hwnd as HWND, message, wparam, lparam, SMTO_ABORTIFHUNG, 1000, &mut result) };
    if sent != 0 {
        return Ok(result as isize);
    }
    Err(if unsafe { GetLastError() } == ACCESS_DENIED {
        "blocked: the window runs as administrator".to_string()
    } else {
        "that window stopped taking messages".to_string()
    })
}

/// Put a text box's caret after its last letter, so typing adds to the end.
pub fn caret_to_end(hwnd: Hwnd) -> Result<(), String> {
    const WM_GETTEXTLENGTH: u32 = 0x000E;
    const EM_SETSEL: u32 = 0x00B1;
    let length = send(hwnd, WM_GETTEXTLENGTH, 0, 0)?.max(0) as usize;
    send(hwnd, EM_SETSEL, length, length as isize).map(|_| ())
}

/// Replace all the text of a rich text box as an edit of its own, the way typing over it would:
/// the app is told the text changed and that there are changes to save, and can undo it.
fn replace_rich_text(hwnd: Hwnd, value: &str) -> Result<String, String> {
    const EM_SETSEL: u32 = 0x00B1;
    const EM_REPLACESEL: u32 = 0x00C2;
    send(hwnd, EM_SETSEL, 0, -1)?;
    let wide: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    send(hwnd, EM_REPLACESEL, 1, wide.as_ptr() as isize)?;
    win::remember_field(hwnd);
    Ok("message".into())
}

pub fn set(node: &Node, root: Hwnd, value: &str) -> Result<String, String> {
    if is_read_only(node) && !node.can.range {
        return Err(READ_ONLY.into());
    }
    if win::is_qt(root)
        && node.can.value
        && !node.element.value_read_only()
        && is_qt_line_edit(&node.element.class_name())
        && let Some(done) = set_qt_line_edit(root, node, value)
    {
        return done;
    }
    if is_rich_text(node.native) && !win::draws_itself(root) {
        return replace_rich_text(node.native, value);
    }
    // Accessibility would focus a classic text box first, which activates its window.
    if is_classic_text(node, root) {
        win::remember_field(node.native);
        set_window_text(node.native, value)?;
        // New text leaves the caret at its start: typing after it adds to the end, as with --real.
        let _ = caret_to_end(node.native);
        return Ok("message".into());
    }
    if node.can.range
        && let Ok(number) = value.parse::<f64>()
    {
        return behind(root, || node.element.set_range(number)).map(|_| "range".into());
    }
    if node.can.value && !node.element.value_read_only() {
        let check = set_needs_check(node.element.value_now().as_deref(), value, node.parts.states.contains(&"password"));
        behind(root, || node.element.set_value(value))?;
        if check && !value_shows(|| node.element.value_now(), VALUE_SHOWS, VALUE_STEP) {
            return Err(TEXT_DID_NOT_LAND.into());
        }
        return Ok("value".into());
    }
    Err(NEEDS_REAL.into())
}

/// How long a box gets to show the text accessibility gave it, and how often it is read meanwhile.
const VALUE_SHOWS: std::time::Duration = std::time::Duration::from_millis(1000);
const VALUE_STEP: std::time::Duration = std::time::Duration::from_millis(20);

const TEXT_DID_NOT_LAND: &str = "the text did not land: the box still reads empty. --real brings the window forward and takes the person's focus, so ask the person first";

/// True once a box that read empty shows something or can no longer be read, false if it still
/// reads empty after `wait`.
fn value_shows(mut read: impl FnMut() -> Option<String>, wait: std::time::Duration, step: std::time::Duration) -> bool {
    let until = std::time::Instant::now() + wait;
    loop {
        if read().as_deref() != Some("") {
            return true;
        }
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(step);
    }
}

/// Some boxes accept a value from accessibility and keep their own text (a web page's editor
/// does). One that read empty before, and was given text, is read again afterwards. A box that
/// cannot be read, or that does not say what it holds (a password), is not checked.
fn set_needs_check(before: Option<&str>, value: &str, password: bool) -> bool {
    before == Some("") && !value.is_empty() && !password
}

/// How long a Qt app that came forward gets to settle behind again before its box is tried once more.
const QT_RETRY_SETTLE: std::time::Duration = std::time::Duration::from_millis(150);

/// A single-line Qt text box, such as a QLineEdit or the one inside a spin box.
fn is_qt_line_edit(class: &str) -> bool {
    class.starts_with('Q') && class.ends_with("LineEdit")
}

/// Text for a Qt line edit in the back, applied as typing it and leaving the box would. Setting the
/// value through accessibility changes the text but Qt tells no one (no `editingFinished`), so a
/// box such as Krita's hex colour keeps the old colour. Qt sends that on leaving the box, and only
/// for a key it reads while it thinks its window is active, so the window gets focus inside its own
/// app for a moment with the foreground lock held, the box takes the text, Tab moves on and Shift+Tab
/// returns, which leaves the box the app's focused one for the keys that follow. None where this
/// cannot be done quietly (the app is in front, or its input will not join ours): the caller then
/// sets the value alone.
fn set_qt_line_edit(root: Hwnd, node: &Node, value: &str) -> Option<Result<String, String>> {
    if !win::is_background(root) {
        return None;
    }
    // Without the lock a Qt process that may take the front (one the person's own session started)
    // activates on the first focus step, so then the value is only set, as before.
    let _lock = win::ForegroundLock::try_take()?;
    let keep = KeepBehind::new(root);
    let front = keep.front;
    let window = win::key_window(root);
    // A Qt window that gets focus inside its app can come forward by itself, lock or no lock, when
    // it has not caught up with being active yet: seen on the first set after the app opened, never
    // on the ones after. So when it does, the person's window goes back in front and the box is
    // tried once more, before any key is sent; only if it comes forward again does the reply say so
    // instead of claiming the text was applied.
    let mut put = Err(String::new());
    for attempt in 0..2 {
        put = attached(window, "set", true, || {
            node.element.set_focus()?;
            node.element.set_value(value).map(|_| ())
        });
        let now = win::foreground();
        if now == front || !win::same_app(now, root) {
            break;
        }
        restore_if_stole(root, front, keep.input_before);
        let stolen = win::foreground();
        // `restore_if_stole` leaves the app in front whenever any input arrived meanwhile, the
        // person's or not (on a hosted runner that left it there every time). Here the person's
        // window goes back unless they are switching right now: a button, Alt or Win held
        // (ADR-008). `recent_switch_to` is not asked: one press of Alt or Win at any time since it
        // was last asked counts there, so it would leave the app in front for a key that had
        // nothing to do with it. A shell surface is never brought forward. The front is only taken
        // back from the app itself, never from a window the person went to meanwhile. (A click of
        // theirs into the app that began and ended within this one call is not told apart from
        // the app coming forward, and is undone: the focus keeper has the bits that would tell.)
        if stolen != front && win::same_app(stolen, root) && !win::person_switching() && !win::is_shell_switch_window(front) {
            win::bring_forward(front);
        }
        let back = win::foreground() == front;
        if attempt == 1 || !back {
            let after = if back { "; the person's window was put back in front" } else { "" };
            return Some(Err(format!("the app came forward when its box was focused, so the text may be set without being applied: press Enter in the box, or use a spinner or slider{after}")));
        }
        std::thread::sleep(QT_RETRY_SETTLE);
        // Only with the person's window still in front is the box tried again. If they went to
        // another window meanwhile, the text stays only set. If the app is in front now, they may
        // have clicked into it: nothing is focused under them and nothing is taken back, and the
        // reply says the app is in front.
        let now = win::foreground();
        if now != front {
            if !win::same_app(now, root) {
                return None;
            }
            return Some(Err("the app came forward when its box was focused, so the text may be set without being applied: press Enter in the box, or use a spinner or slider; the app is in front now".into()));
        }
    }
    if put.is_err() {
        return None;
    }
    let keys = real::chord("tab").and_then(|tab| real::chord("shift+tab").map(|back| (tab, back)));
    let Ok((tab, back)) = keys else { return None };
    let left = post_chord(window, &tab, "tab", true);
    // Back into the box even if Tab failed, so the next key still goes where the agent set text.
    let returned = post_chord(window, &back, "shift+tab", true);
    Some(left.and(returned).map(|_| "message".into()))
}

/// Characters as window messages, one at a time, where the app's own text handling picks them up.
pub fn post_text(hwnd: Hwnd, text: &str, stop: &AtomicBool) -> Result<String, String> {
    post_text_watched(hwnd, text, stop, |_, _| {})
}

/// Type as window messages, telling `next` before each key which window takes it and what it is.
pub fn post_text_watched(hwnd: Hwnd, text: &str, stop: &AtomicBool, next: impl FnMut(Hwnd, u16)) -> Result<String, String> {
    let _keep = KeepBehind::new(hwnd);
    let _lock = win::is_background(hwnd).then(win::ForegroundLock::take);
    if !win::takes_posted_keys(hwnd) {
        return Err(NEEDS_REAL.into());
    }
    win::remember_field(hwnd);
    post_chars(hwnd, text, stop, next)
}

fn post_chars(hwnd: Hwnd, text: &str, stop: &AtomicBool, mut next: impl FnMut(Hwnd, u16)) -> Result<String, String> {
    // WPF checks keyboard focus when dispatching posted WM_CHAR messages: if focus leaves right
    // after PostMessageW, trailing characters still in the queue are dropped. Sending WM_CHAR
    // synchronously delivers every character while focus is held, while newlines in WPF controls
    // require a posted Return keydown/keyup.
    const VK_RETURN: usize = 0x0D;
    let sync = win::is_wpf(hwnd);
    for step in crate::motion::text_typing_steps(text) {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped by the person with Ctrl+Alt+Esc".into());
        }
        let started = std::time::Instant::now();
        match step {
            crate::motion::TypingStep::Enter => {
                next(hwnd, 13);
                if sync {
                    let scan = unsafe { MapVirtualKeyW(VK_RETURN as u32, MAPVK_VK_TO_VSC) } as isize;
                    send(hwnd, WM_KEYDOWN, VK_RETURN, 1 | (scan << 16))?;
                    let _ = send(hwnd, WM_KEYUP, VK_RETURN, 1 | (scan << 16) | (1 << 30) | (1 << 31));
                } else {
                    post(hwnd, WM_CHAR, 13, 1)?;
                }
            }
            crate::motion::TypingStep::Units(units, len) => {
                for &unit in &units[..len] {
                    next(hwnd, unit);
                    if sync {
                        send(hwnd, WM_CHAR, unit as usize, 1)?;
                    } else {
                        post(hwnd, WM_CHAR, unit as usize, 1)?;
                    }
                }
            }
        }
        std::thread::sleep(crate::motion::KEY_EVERY.saturating_sub(started.elapsed()));
    }
    Ok("message".into())
}

/// Direct classic Edit/RichEdit clipboard and selection messages that work completely in the
/// background with zero `AttachThreadInput`, zero keyboard-state mutation, and zero focus change.
fn direct_edit_shortcut(target: Hwnd, chord: &Chord) -> Option<Result<String, String>> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_CONTROL;
    const WM_CUT: u32 = 0x0300;
    const WM_COPY: u32 = 0x0301;
    const WM_PASTE: u32 = 0x0302;
    const WM_UNDO: u32 = 0x0304;
    const EM_SETSEL: u32 = 0x00B1;
    if !chord.modified || chord.keys.len() != 2 || chord.keys[0].0 != VK_CONTROL {
        return None;
    }
    let raw_class = win::class(target);
    let class = raw_class.to_uppercase();
    if win::draws_itself(target) || win::is_chromium_class(&raw_class) || !(class.contains("EDIT") || class.contains("COMBO")) {
        return None;
    }
    match chord.keys[1].0 as u8 {
        b'C' => Some(send(target, WM_COPY, 0, 0).map(|_| "copy message".into())),
        b'X' => Some(send(target, WM_CUT, 0, 0).map(|_| "cut message".into())),
        b'V' => Some(post(target, WM_PASTE, 0, 0).map(|_| "paste message".into())),
        b'Z' => Some(send(target, WM_UNDO, 0, 0).map(|_| "undo message".into())),
        b'A' if class.contains("EDIT") => Some(send(target, EM_SETSEL, 0, -1).map(|_| "select-all message".into())),
        _ => None,
    }
}

/// One key or shortcut as window messages, to the control with focus in the app's window.
pub fn post_key(root: Hwnd, chord: &Chord, spec: &str) -> Result<String, String> {
    let _keep = KeepBehind::new(root);
    let _lock = win::is_background(root).then(win::ForegroundLock::take);
    if chord.has_win() {
        return Err(format!("{spec} needs the real keyboard: --real brings the window forward and takes the person's focus, so ask the person first"));
    }
    // WPF reads keys only while its window has keyboard focus, which a minimized one cannot get.
    if win::is_wpf(root) && win::minimized(root) {
        return Err(MINIMIZED_WPF.into());
    }
    if win::keys_need_focus(root) {
        return post_chord(win::key_window(root), chord, spec, true);
    }
    let target = win::keyboard_target(root);
    if let Some(direct) = direct_edit_shortcut(target, chord) {
        return direct;
    }
    if !win::takes_posted_keys(target) {
        return Err(NEEDS_REAL.into());
    }
    if chord.modified {
        return post_chord(target, chord, spec, false);
    }
    let vk = chord.keys[0].0 as u32;
    let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) } as isize;
    post(target, WM_KEYDOWN, vk as usize, 1 | (scan << 16))?;
    // XAML makes the character from the key itself, so it would get Enter twice.
    if matches!(vk, 0x08 | 0x09 | 0x0D | 0x1B | 0x20) && !win::key_site(target) {
        post(target, WM_CHAR, vk as usize, 1 | (scan << 16))?;
    }
    release(target, WM_KEYUP, vk as usize, 1 | (scan << 16) | (1 << 30) | (1 << 31))?;
    Ok("message".into())
}

/// Pick an entry of an open classic popup menu, with the app in the back, where a click on the
/// menu needs the real mouse. The menu is closed and its owner gets the entry's command, as it
/// would from a real pick: a menu opened while its app is in the back does not take posted keys.
/// The arrow keys and Enter are left for an entry with no command of its own. None if the menu
/// has no entry by that name.
fn popup_shortcut_command(submenu: Hwnd, command: usize) -> Option<usize> {
    (submenu == 0 && command != 0).then_some(command & 0xFFFF)
}

pub fn choose_in_popup(popup: Hwnd, label: &str) -> Option<Result<String, String>> {
    let entries = win::menu_entries(win::menu_of_popup(popup));
    let wanted = label.to_lowercase();
    let at = entries.iter().position(|entry| entry.label.to_lowercase() == wanted)?;
    if entries[at].greyed {
        return Some(Err(format!("'{}' is disabled", entries[at].label)));
    }
    let entry = &entries[at];
    if let Some(cmd) = popup_shortcut_command(entry.submenu, entry.command)
        && let Some(owner) = win::menu_owner(popup)
    {
        const WM_CANCELMODE: u32 = 0x001F;
        let mut ignored = 0;
        unsafe { SendMessageTimeoutW(owner as _, WM_CANCELMODE, 0, 0, SMTO_ABORTIFHUNG, 500, &mut ignored) };
        // A command that arrives while the app is still in its menu is swallowed by it.
        let until = std::time::Instant::now() + std::time::Duration::from_millis(1000);
        while win::in_menu(owner) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if win::in_menu(owner) {
            return Some(Err("the menu would not close: try key escape, then another way".into()));
        }
        return Some(post(owner, WM_COMMAND, cmd, 0).map(|_| "menu command".to_string()));
    }
    const VK_DOWN: usize = 0x28;
    const VK_RETURN: usize = 0x0D;
    let key = |vk: usize, release: bool| {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as isize;
        1 | (scan << 16) | if release { (1 << 30) | (1 << 31) } else { 0 }
    };
    let pressed = (|| {
        // Separators are skipped by the arrow keys, and menu_entries leaves them out too.
        for _ in 0..=at {
            post(popup, WM_KEYDOWN, VK_DOWN, key(VK_DOWN, false))?;
            post(popup, WM_KEYUP, VK_DOWN, key(VK_DOWN, true))?;
        }
        post(popup, WM_KEYDOWN, VK_RETURN, key(VK_RETURN, false))?;
        post(popup, WM_KEYUP, VK_RETURN, key(VK_RETURN, true))?;
        Ok("menu keys".to_string())
    })();
    Some(pressed)
}

/// How long a held key waits before it repeats, and how often it repeats then, as a keyboard does.
const REPEAT_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
const REPEAT_EVERY: std::time::Duration = std::time::Duration::from_millis(33);

/// A key held down for a while as window messages: down, repeats as a keyboard sends them, then up,
/// with it set down in the app's keyboard state the whole time for apps that ask that state.
pub fn post_hold(root: Hwnd, chord: &Chord, hold: std::time::Duration, stop: &AtomicBool) -> Result<String, String> {
    let _keep = KeepBehind::new(root);
    if chord.has_win() {
        return Err("holding the Windows key needs the real keyboard: --real brings the window forward and takes the person's focus, so ask the person first".into());
    }
    if win::is_wpf(root) && win::minimized(root) {
        return Err(MINIMIZED_WPF.into());
    }
    let all: Vec<u16> = chord.keys.iter().map(|(vk, _)| *vk).collect();
    // WPF, Qt and Firefox take keys only with focus inside their own app, held for the whole time.
    if win::keys_need_focus(root) {
        let window = win::key_window(root);
        attached(window, "a held key", true, || held_down(&all, || hold_keys(window, chord, hold, stop)))
    } else {
        let target = win::keyboard_target(root);
        if !win::takes_posted_keys(target) {
            return Err(NEEDS_REAL.into());
        }
        with_state_held(target, &all, || hold_keys(target, chord, hold, stop))
    }
}

fn release_sequence(pressed: Vec<(u16, bool)>, mut release_fn: impl FnMut(u16, bool) -> Result<(), String>) -> Result<(), String> {
    let mut first_err = None;
    for (vk, extended) in pressed.into_iter().rev() {
        if let Err(err) = release_fn(vk, extended)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
    }
    first_err.map_or(Ok(()), Err)
}

fn release_pressed(target: Hwnd, up: u32, pressed: Vec<(u16, bool)>, bits: impl Fn(u16, bool) -> isize) -> Result<(), String> {
    release_sequence(pressed, |vk, extended| release(target, up, vk as usize, bits(vk, extended)))
}

fn hold_keys(target: Hwnd, chord: &Chord, hold: std::time::Duration, stop: &AtomicBool) -> Result<String, String> {
    let Some(((key, extended), modifiers)) = chord.keys.split_last() else { return Err("no key given".into()) };
    let bits = |vk: u16, extended: bool, again: bool, release: bool| {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as isize;
        let mut lparam = 1 | (scan << 16);
        if extended {
            lparam |= 1 << 24;
        }
        if again {
            lparam |= 1 << 30;
        }
        if release {
            lparam |= (1 << 30) | (1 << 31);
        }
        lparam
    };
    let mut pressed: Vec<(u16, bool)> = Vec::new();
    let res: Result<(), String> = (|| {
        for (vk, e) in modifiers {
            post(target, WM_KEYDOWN, *vk as usize, bits(*vk, *e, false, false))?;
            pressed.push((*vk, *e));
        }
        post(target, WM_KEYDOWN, *key as usize, bits(*key, *extended, false, false))?;
        pressed.push((*key, *extended));
        let started = std::time::Instant::now();
        let mut next = REPEAT_DELAY;
        while started.elapsed() < hold {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if started.elapsed() >= next {
                post(target, WM_KEYDOWN, *key as usize, bits(*key, *extended, true, false))?;
                next += REPEAT_EVERY;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    })();
    let release_res = release_pressed(target, WM_KEYUP, pressed, |vk, e| bits(vk, e, false, true));
    res?;
    release_res?;
    Ok("message".to_string())
}

/// How long an app gets to take each half of a posted shortcut while its Ctrl, Shift or Alt is
/// held down for it.
const CHORD_SETTLE: std::time::Duration = std::time::Duration::from_millis(40);

/// A shortcut such as ctrl+s as window messages. A posted key does not move the keyboard's state,
/// and apps ask that state whether Ctrl is down, so the app's thread is joined to this one for a
/// moment and its Ctrl, Shift or Alt set down while the keys go in. The person's own keyboard is
/// another thread's, and is not touched.
///
/// With `focus`, the window is also given keyboard focus inside its own app for those moments, as
/// WPF needs. That makes it the active window of its app only: the lock keeps Windows from
/// bringing it forward, and the person's window keeps their keys.
fn post_chord(target: Hwnd, chord: &Chord, spec: &str, focus: bool) -> Result<String, String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState, VK_CONTROL, VK_MENU};
    use windows_sys::Win32::UI::WindowsAndMessaging::{WM_SYSKEYDOWN, WM_SYSKEYUP};
    let Some(((key, extended), held)) = chord.keys.split_last() else { return Err("no key given".into()) };
    if chord.has_win() {
        return Err(format!("{spec} needs the real keyboard: --real brings the window forward and takes the person's focus, so ask the person first"));
    }
    let alt = held.iter().any(|(vk, _)| *vk == VK_MENU);
    let ctrl = held.iter().any(|(vk, _)| *vk == VK_CONTROL);
    // Alt on its own makes system keys, which is how menus and Alt shortcuts are found.
    let (down, up) = if alt && !ctrl { (WM_SYSKEYDOWN, WM_SYSKEYUP) } else { (WM_KEYDOWN, WM_KEYUP) };
    let bits = |vk: u16, extended: bool, release: bool| {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as isize;
        let mut lparam = 1 | (scan << 16);
        if extended {
            lparam |= 1 << 24;
        }
        if alt {
            lparam |= 1 << 29;
        }
        if release {
            lparam |= (1 << 30) | (1 << 31);
        }
        lparam
    };
    attached(target, spec, focus, || unsafe {
        let mut saved = [0u8; 256];
        GetKeyboardState(saved.as_mut_ptr());
        let mut state = saved;
        for (vk, _) in held {
            set_key_state_bits(&mut state, *vk);
        }
        SetKeyboardState(state.as_ptr());
        let sent = (|| {
            let mut pressed: Vec<(u16, bool)> = Vec::new();
            let press_res: Result<(), String> = (|| {
                for (vk, e) in held {
                    post(target, down, *vk as usize, bits(*vk, *e, false))?;
                    pressed.push((*vk, *e));
                }
                post(target, down, *key as usize, bits(*key, *extended, false))?;
                pressed.push((*key, *extended));
                std::thread::sleep(CHORD_SETTLE);
                Ok(())
            })();
            let release_res = release_pressed(target, up, pressed, |vk, e| bits(vk, e, true));
            press_res?;
            release_res?;
            std::thread::sleep(CHORD_SETTLE);
            Ok::<(), String>(())
        })();
        SetKeyboardState(saved.as_ptr());
        sent
    })?;
    Ok("message".into())
}

/// The windows `attached` has given focus to, and how long one given focus for the first time gets.
static FOCUSED: std::sync::Mutex<std::collections::BTreeSet<Hwnd>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
const FIRST_FOCUS_SETTLE: std::time::Duration = std::time::Duration::from_millis(100);

/// Run `work` with this thread's input joined to the app's, so it shares the app's keyboard state.
/// With `focus`, the window also gets keyboard focus inside its own app for that moment, with the
/// foreground lock held so it stays behind. It keeps that focus after, unless another of the app's
/// windows had it: Windows cannot make the app inactive again, and a window left active with nothing
/// focused takes none of the person's keys when they bring it forward, since Windows sees it already
/// active and does not focus it again.
fn attached<T>(target: Hwnd, spec: &str, focus: bool, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let theirs = GetWindowThreadProcessId(target as HWND, std::ptr::null_mut());
        // An app the person is using shares its thread keyboard state with them (including
        // other browser/PWA windows on the same UI thread): never mutate its keyboard state.
        if theirs == 0 || theirs == GetWindowThreadProcessId(GetForegroundWindow(), std::ptr::null_mut()) {
            return Err(format!("{spec} {IN_FRONT}: --real brings the window forward and takes the person's focus, so ask the person first"));
        }
        let _lock = focus.then(win::ForegroundLock::take);
        let mine = GetCurrentThreadId();
        if AttachThreadInput(mine, theirs, 1) == 0 {
            return Err(NEEDS_REAL.into());
        }
        let before = GetFocus();
        if focus {
            SetFocus(target as HWND);
            if GetFocus() != target as HWND {
                if !before.is_null() || win::is_wpf(target) {
                    SetFocus(before);
                }
                AttachThreadInput(mine, theirs, 0);
                return Err(NEEDS_REAL.into());
            }
            // A window focused for the first time, such as a dialog just opened in the back, picks
            // the control that takes its keys a moment later. Qt drops a key that comes before.
            let first_focus = {
                let mut focused = FOCUSED.lock().unwrap_or_else(|e| e.into_inner());
                if focused.len() > 256 {
                    focused.retain(|&h| h == target || win::exists(h));
                }
                focused.insert(target)
            };
            if first_focus {
                std::thread::sleep(FIRST_FOCUS_SETTLE);
            }
        }
        let done = work();
        // WPF keeps no focused window after, as it always has, and takes the person's keys anyway
        // once they bring it forward.
        if focus && (!before.is_null() || win::is_wpf(target)) {
            SetFocus(before);
        }
        AttachThreadInput(mine, theirs, 0);
        done
    }
}

/// Characters for an app that reads keys only while it has focus inside itself (WPF, Qt and
/// Firefox), sent while it has that focus for the moment. They go to whatever the app last had
/// focused, in a dialog it opened if there is one.
pub fn post_text_focused(root: Hwnd, text: &str, stop: &AtomicBool) -> Result<String, String> {
    if win::is_wpf(root) && win::minimized(root) {
        return Err(MINIMIZED_WPF.into());
    }
    let window = win::key_window(root);
    attached(window, "typing", true, || post_chars(window, text, stop, |_, _| {}))
}

/// Put the caret in a WPF text box in the back, as a click on it would: the window gets keyboard
/// focus inside its own app for a moment, with the foreground lock held so it stays behind, and
/// the box is focused through accessibility then. WPF keeps it as the focused box, so the keys an
/// agent sends later go to it.
pub fn focus_wpf_field(root: Hwnd, node: &Node) -> Result<String, String> {
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    if win::is_wpf(root) && win::minimized(root) {
        return Err(MINIMIZED_WPF.into());
    }
    let window = win::key_window(root);
    let front = win::foreground();
    let input_before = real::last_input_tick();
    if win::root_of(front) == win::root_of(root) || front == root || front == window {
        return if node.element.set_focus().is_ok() {
            Ok("focus".into())
        } else {
            Err(NEEDS_REAL.into())
        };
    }
    unsafe {
        let theirs = GetWindowThreadProcessId(window as HWND, std::ptr::null_mut());
        if theirs == 0 || theirs == GetWindowThreadProcessId(GetForegroundWindow(), std::ptr::null_mut()) {
            return Err(NEEDS_REAL.into());
        }
        let _lock = win::ForegroundLock::take();
        let mine = GetCurrentThreadId();
        if AttachThreadInput(mine, theirs, 1) == 0 {
            return Err(NEEDS_REAL.into());
        }
        SetFocus(window as HWND);
        let focused = GetFocus() == window as HWND && node.element.set_focus().is_ok();
        SetFocus(std::ptr::null_mut());
        AttachThreadInput(mine, theirs, 0);
        // Should the app have come forward all the same, the person gets their window back.
        restore_if_stole(root, front, input_before);
        if !focused {
            return Err(NEEDS_REAL.into());
        }
        Ok("focus".into())
    }
}

fn run_sta<T: Send>(work: impl FnOnce() -> Result<T, String> + Send) -> Result<T, String> {
    std::thread::scope(|s| {
        s.spawn(|| unsafe {
            use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let result = work();
            if hr.is_ok() {
                CoUninitialize();
            }
            result
        })
        .join()
        .unwrap_or_else(|_| Err("shell call failed".into()))
    })
}

fn shell_dispatch<I: windows::core::Interface>(work: impl FnOnce(&I) -> windows::core::Result<()> + Send) -> Result<(), String> {
    run_sta(|| unsafe {
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
        use windows::Win32::UI::Shell::Shell;
        let shell: I = CoCreateInstance(&Shell, None, CLSCTX_INPROC_SERVER).map_err(|e| format!("shell COM refused: {e}"))?;
        work(&shell).map_err(|e| format!("shell action failed: {e}"))
    })
}

fn windows_dir_path(windows_root: bool) -> Result<String, String> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW};
    let query = |buf: &mut [u16]| unsafe {
        if windows_root {
            GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32)
        } else {
            GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32)
        }
    };
    let mut buf = vec![0u16; 260];
    let mut len = query(&mut buf);
    if len as usize >= buf.len() {
        buf.resize(len as usize + 1, 0);
        len = query(&mut buf);
    }
    if len == 0 || len as usize >= buf.len() {
        return Err("Windows would not report its system folder".into());
    }
    Ok(String::from_utf16_lossy(&buf[..len as usize]))
}

fn system_file(windows_root: bool, name: &str) -> Result<String, String> {
    Ok(format!("{}\\{name}", windows_dir_path(windows_root)?.trim_end_matches('\\')))
}

fn shell_launch(file: &str) -> Result<(), String> {
    let file = file.to_string();
    let dir = windows_dir_path(false)?;
    run_sta(move || {
        let wide = |t: &str| t.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (verb, target, work_dir) = (wide("open"), wide(&file), wide(&dir));
        let code = unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                work_dir.as_ptr(),
                windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            )
        };
        if code as isize > 32 { Ok(()) } else { Err(format!("Windows could not open '{file}'")) }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinShortcut {
    Explorer,
    ToggleDesktop,
    MinimizeAll,
    UndoMinimizeAll,
    RunDialog,
    TaskView,
    Search,
    Settings,
    Accessibility,
    About,
    ActionCenter,
    Project,
    Cast,
    ScreenSnip,
    GameBar,
    OnScreenKeyboard,
    Magnifier,
    Lock,
    MaximizeWindow,
    MinimizeOrRestoreWindow,
    SnapLeft,
    SnapRight,
    PrevMonitor,
    NextMonitor,
}

impl WinShortcut {
    pub fn from_chord(chord: &Chord) -> Option<Self> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            VK_A, VK_D, VK_DOWN, VK_E, VK_G, VK_I, VK_K, VK_L, VK_LEFT, VK_M, VK_O, VK_OEM_PLUS, VK_P, VK_PAUSE, VK_Q, VK_R,
            VK_RIGHT, VK_S, VK_TAB, VK_U, VK_UP,
        };
        let (ctrl, shift, alt, vk) = chord.win_pattern()?;
        if alt {
            return None;
        }
        Some(match (ctrl, shift, vk) {
            (false, false, VK_E) => Self::Explorer,
            (false, false, VK_D) => Self::ToggleDesktop,
            (false, false, VK_M) => Self::MinimizeAll,
            (false, true, VK_M) => Self::UndoMinimizeAll,
            (false, false, VK_R) => Self::RunDialog,
            (false, false, VK_TAB) => Self::TaskView,
            (false, false, VK_S | VK_Q) => Self::Search,
            (false, false, VK_I) => Self::Settings,
            (false, false, VK_U) => Self::Accessibility,
            (false, false, VK_PAUSE) => Self::About,
            (false, false, VK_A) => Self::ActionCenter,
            (false, false, VK_P) => Self::Project,
            (false, false, VK_K) => Self::Cast,
            (false, true, VK_S) => Self::ScreenSnip,
            (false, false, VK_G) => Self::GameBar,
            (true, false, VK_O) => Self::OnScreenKeyboard,
            (false, false, VK_OEM_PLUS) => Self::Magnifier,
            (false, false, VK_L) => Self::Lock,
            (false, false, VK_UP) => Self::MaximizeWindow,
            (false, false, VK_DOWN) => Self::MinimizeOrRestoreWindow,
            (false, false, VK_LEFT) => Self::SnapLeft,
            (false, false, VK_RIGHT) => Self::SnapRight,
            (false, true, VK_LEFT) => Self::PrevMonitor,
            (false, true, VK_RIGHT) => Self::NextMonitor,
            _ => return None,
        })
    }

    pub fn needs_window(self) -> bool {
        matches!(
            self,
            Self::MaximizeWindow | Self::MinimizeOrRestoreWindow | Self::SnapLeft | Self::SnapRight | Self::PrevMonitor | Self::NextMonitor
        )
    }
}

/// True if this chord is a desktop/shell-level Windows shortcut with a direct equivalent (needs no target window).
pub fn is_shell_win_shortcut(chord: &Chord) -> bool {
    WinShortcut::from_chord(chord).is_some_and(|action| !action.needs_window())
}

/// Run a Windows-key shortcut through its direct shell COM, protocol URI, Win32, or background
/// window equivalent without using the real keyboard. `None` if no direct equivalent exists.
pub fn win_shortcut(chord: &Chord, target: Option<Hwnd>) -> Option<Result<String, String>> {
    use windows::Win32::UI::Shell::{IShellDispatch, IShellDispatch4, IShellDispatch5, IShellDispatch6};
    let action = WinShortcut::from_chord(chord)?;
    if action.needs_window() {
        let hwnd = target?;
        if is_shell_window(hwnd) {
            return Some(Err("refused: that window is the Windows desktop or taskbar".into()));
        }
        return Some(match action {
            WinShortcut::MaximizeWindow => (|| {
                if win::root_of(win::foreground()) == win::root_of(hwnd) {
                    win::place_max_front(hwnd)?;
                } else {
                    win::fill_screen_behind(hwnd)?;
                }
                Ok("direct (maximize)".into())
            })(),
            WinShortcut::MinimizeOrRestoreWindow => win::minimize_or_restore(hwnd).map(|_| "direct (restore or minimize)".into()),
            WinShortcut::SnapLeft => win::snap_half(hwnd, false).map(|_| "direct (snap left)".into()),
            WinShortcut::SnapRight => win::snap_half(hwnd, true).map(|_| "direct (snap right)".into()),
            WinShortcut::PrevMonitor => win::move_monitor(hwnd, false).map(|moved| {
                if moved { "direct (previous monitor)" } else { "direct (only one monitor)" }.into()
            }),
            WinShortcut::NextMonitor => win::move_monitor(hwnd, true).map(|moved| {
                if moved { "direct (next monitor)" } else { "direct (only one monitor)" }.into()
            }),
            _ => unreachable!(),
        });
    }
    Some(match action {
        WinShortcut::Explorer => system_file(true, "explorer.exe").and_then(|p| shell_launch(&p)).map(|_| "direct (explorer)".into()),
        WinShortcut::ToggleDesktop => shell_dispatch::<IShellDispatch4>(|s| unsafe { s.ToggleDesktop() }).map(|_| "direct (toggle desktop)".into()),
        WinShortcut::MinimizeAll => shell_dispatch::<IShellDispatch>(|s| unsafe { s.MinimizeAll() }).map(|_| "direct (minimize all)".into()),
        WinShortcut::UndoMinimizeAll => shell_dispatch::<IShellDispatch>(|s| unsafe { s.UndoMinimizeALL() }).map(|_| "direct (restore minimized)".into()),
        WinShortcut::RunDialog => shell_dispatch::<IShellDispatch>(|s| unsafe { s.FileRun() }).map(|_| "direct (run dialog)".into()),
        WinShortcut::TaskView => shell_dispatch::<IShellDispatch5>(|s| unsafe { s.WindowSwitcher() }).map(|_| "direct (task view)".into()),
        WinShortcut::Search => shell_dispatch::<IShellDispatch6>(|s| unsafe { s.SearchCommand() })
            .or_else(|_| shell_launch("ms-search:"))
            .map(|_| "direct (search)".into()),
        WinShortcut::Settings => shell_launch("ms-settings:").map(|_| "direct (settings)".into()),
        WinShortcut::Accessibility => shell_launch("ms-settings:easeofaccess").map(|_| "direct (accessibility)".into()),
        WinShortcut::About => shell_launch("ms-settings:about").map(|_| "direct (about)".into()),
        WinShortcut::ActionCenter => shell_launch("ms-actioncenter:").map(|_| "direct (action center)".into()),
        WinShortcut::Project => system_file(false, "DisplaySwitch.exe").and_then(|p| shell_launch(&p)).map(|_| "direct (project)".into()),
        WinShortcut::Cast => shell_launch("ms-settings-connectabledevices:devicediscovery").map(|_| "direct (cast)".into()),
        WinShortcut::ScreenSnip => shell_launch("ms-screenclip:").map(|_| "direct (screen snip)".into()),
        WinShortcut::GameBar => shell_launch("ms-gamebar:").map(|_| "direct (game bar)".into()),
        WinShortcut::OnScreenKeyboard => system_file(false, "osk.exe").and_then(|p| shell_launch(&p)).map(|_| "direct (on-screen keyboard)".into()),
        WinShortcut::Magnifier => system_file(false, "Magnify.exe").and_then(|p| shell_launch(&p)).map(|_| "direct (magnifier)".into()),
        WinShortcut::Lock => {
            if unsafe { windows_sys::Win32::System::Shutdown::LockWorkStation() } != 0 {
                Ok("direct (lock)".into())
            } else {
                Err("Windows refused to lock the workstation".into())
            }
        }
        _ => unreachable!(),
    })
}

pub fn close_window(hwnd: Hwnd) -> Result<(), String> {
    if is_shell_window(hwnd) {
        return Err("refused: that window is the Windows desktop or taskbar".into());
    }
    post(hwnd, WM_CLOSE, 0, 0)
}

/// A classic dropdown takes the entry directly, and is told about it as a click would.
fn select_in_classic_combo(node: &Node, item: &str) -> Option<Result<String, String>> {
    let class = win::class(node.native).to_uppercase();
    if node.native == 0 || !class.contains("COMBOBOX") {
        return None;
    }
    let wide: Vec<u16> = item.encode_utf16().chain(Some(0)).collect();
    let mut index = 0;
    let asked = unsafe {
        SendMessageTimeoutW(node.native as HWND, CB_FINDSTRINGEXACT, usize::MAX, wide.as_ptr() as isize, SMTO_ABORTIFHUNG, 1000, &mut index)
    };
    if asked == 0 {
        return Some(Err("that dropdown did not answer".into()));
    }
    if index as isize == -1 {
        return Some(Err(format!("no entry named '{item}'")));
    }
    let (parent, id) = win::parent_and_id(node.native);
    let result = post(node.native, CB_SETCURSEL, index, 0).and_then(|_| {
        if parent != 0 {
            post(parent, WM_COMMAND, (CBN_SELCHANGE << 16) | (id as usize & 0xFFFF), node.native)
        } else {
            Ok(())
        }
    });
    Some(result.map(|_| "message".to_string()))
}

/// Open a dropdown or list, pick the named entry, and close it again.
pub fn select_item(node: &Node, item: &str, uia: &Uia, root: Hwnd, surfaces: &[Hwnd]) -> Result<String, String> {
    if !win::draws_itself(root) && !win::draws_itself(node.native) && let Some(result) = select_in_classic_combo(node, item) {
        return result;
    }
    behind(root, || {
        let already_open = if node.can.expand {
            node.element.is_expanded().unwrap_or_else(|| node.parts.states.contains(&"open"))
        } else {
            node.parts.states.contains(&"open")
        };
        let mut opened = false;
        let mut opening = false;
        if node.can.expand && !already_open {
            match node.element.open() {
                Ok(done) => {
                    opened = true;
                    opening = matches!(done, Done::StillRunning);
                    std::thread::sleep(std::time::Duration::from_millis(120));
                }
                Err(error) if error.contains("administrator") || error.contains("gone") => return Err(error),
                Err(_) => {}
            }
        }
        let find_once = || {
            node.element.find_named(item, uia).or_else(|| {
                (opened || already_open || !node.can.expand)
                    .then(|| uia.find_popup_item(root, surfaces, item))
                    .flatten()
            })
        };
        let mut found = find_once();
        if found.is_none() && (opening || (opened && node.element.is_expanded() == Some(false))) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(900);
            while std::time::Instant::now() < deadline {
                let expanded = node.element.is_expanded().unwrap_or(false);
                std::thread::sleep(std::time::Duration::from_millis(100));
                found = find_once();
                if found.is_some() || expanded {
                    break;
                }
            }
        }
        let done = match found {
            Some(entry) => entry.select(),
            None => Err(format!("no entry named '{item}'")),
        };
        if opened && !matches!(done, Ok(Done::StillRunning)) {
            let _ = node.element.close();
        }
        done.map(|d| route("select", d))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_is_read_back_only_for_an_empty_readable_box_given_text() {
        assert!(set_needs_check(Some(""), "hello", false));
        assert!(!set_needs_check(Some("old"), "hello", false), "a box that held text");
        assert!(!set_needs_check(None, "hello", false), "a box that cannot be read");
        assert!(!set_needs_check(Some(""), "", false), "clearing");
        assert!(!set_needs_check(Some(""), "hello", true), "a password box");
    }

    #[test]
    fn a_set_box_that_stays_empty_is_reported_and_one_that_fills_is_not() {
        use std::time::{Duration, Instant};
        let reads = |answers: Vec<Option<&'static str>>| {
            let mut answers = answers.into_iter();
            let count = std::rc::Rc::new(std::cell::Cell::new(0));
            let seen = count.clone();
            let read = move || {
                seen.set(seen.get() + 1);
                answers.next().unwrap_or(Some("")).map(str::to_string)
            };
            (read, count)
        };
        let (wait, step) = (Duration::from_millis(60), Duration::from_millis(5));
        // A box that shows the text ends the wait, so a long one costs nothing on a slow machine.
        let long = Duration::from_secs(5);

        let (read, count) = reads(vec![Some("hello")]);
        assert!(value_shows(read, long, step), "shows the text at once");
        assert_eq!(count.get(), 1);

        let (read, count) = reads(vec![Some(""), Some(""), Some("hello")]);
        assert!(value_shows(read, long, step), "shows it a moment later");
        assert_eq!(count.get(), 3);

        let (read, _) = reads(vec![Some(""), None]);
        assert!(value_shows(read, long, step), "can no longer be read: not checked");

        let (read, count) = reads(vec![]);
        let started = Instant::now();
        assert!(!value_shows(read, wait, step), "still reads empty");
        assert!(started.elapsed() >= wait, "the box was given the whole wait");
        assert!(count.get() > 1, "and read more than once");

        assert!(VALUE_SHOWS >= Duration::from_millis(500), "a web page gets time to show what it was given");
        assert!(TEXT_DID_NOT_LAND.contains("did not land") && TEXT_DID_NOT_LAND.contains("--real"));
    }

    #[test]
    fn win_shortcuts_map_known_chords_and_reject_unmapped() {
        assert_eq!(WinShortcut::from_chord(&real::chord("win+e").unwrap()), Some(WinShortcut::Explorer));
        assert_eq!(WinShortcut::from_chord(&real::chord("cmd+d").unwrap()), Some(WinShortcut::ToggleDesktop));
        assert_eq!(WinShortcut::from_chord(&real::chord("win+shift+m").unwrap()), Some(WinShortcut::UndoMinimizeAll));
        assert_eq!(WinShortcut::from_chord(&real::chord("shift+win+s").unwrap()), Some(WinShortcut::ScreenSnip));
        assert_eq!(WinShortcut::from_chord(&real::chord("win+ctrl+o").unwrap()), Some(WinShortcut::OnScreenKeyboard));
        assert_eq!(WinShortcut::from_chord(&real::chord("win+pause").unwrap()), Some(WinShortcut::About));
        assert_eq!(WinShortcut::from_chord(&real::chord("win+plus").unwrap()), Some(WinShortcut::Magnifier));
        assert_eq!(WinShortcut::from_chord(&real::chord("win+up").unwrap()), Some(WinShortcut::MaximizeWindow));
        assert_eq!(WinShortcut::from_chord(&real::chord("win+shift+left").unwrap()), Some(WinShortcut::PrevMonitor));
        assert!(is_shell_win_shortcut(&real::chord("win+i").unwrap()));
        assert!(!is_shell_win_shortcut(&real::chord("win+left").unwrap()));
        assert_eq!(WinShortcut::from_chord(&real::chord("win").unwrap()), None);
        assert_eq!(WinShortcut::from_chord(&real::chord("win+x").unwrap()), None);
        assert_eq!(WinShortcut::from_chord(&real::chord("win+alt+e").unwrap()), None);
        assert_eq!(WinShortcut::from_chord(&real::chord("ctrl+s").unwrap()), None);
    }

    #[test]
    fn centre_saturates_extreme_bounds_without_overflow() {
        assert_eq!(centre((10, 20, 100, 40)), (60, 40));
        assert_eq!(centre((i32::MAX, i32::MIN, 100, -100)), (i32::MAX, i32::MIN));
    }

    #[test]
    fn qt_line_edits_are_found_by_class() {
        assert!(is_qt_line_edit("QLineEdit"));
        assert!(is_qt_line_edit("QDoubleSpinBoxLineEdit"));
        assert!(!is_qt_line_edit("QTextEdit"));
        assert!(!is_qt_line_edit("QPlainTextEdit"));
        assert!(!is_qt_line_edit("Edit"));
        assert!(!is_qt_line_edit("MyLineEdit"));
        assert!(!is_qt_line_edit(""));
    }

    #[test]
    fn key_release_state_bits_and_popup_command_handle_edges() {
        let mut released = Vec::new();
        let err = release_sequence(vec![(17, false), (b'S' as u16, false), (16, true)], |vk, ext| {
            released.push((vk, ext));
            if vk == b'S' as u16 {
                Err("first error".into())
            } else if vk == 17 {
                Err("second error".into())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(released, vec![(16, true), (b'S' as u16, false), (17, false)]);
        assert_eq!(err, "first error");

        let mut state = [0u8; 256];
        set_key_state_bits(&mut state, windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_CONTROL);
        set_key_state_bits(&mut state, 300);
        assert_eq!(state[windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_CONTROL as usize], 0x80);
        assert_eq!(state[windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_LCONTROL as usize], 0x80);

        assert_eq!(popup_shortcut_command(0, 0), None);
        assert_eq!(popup_shortcut_command(1, 42), None);
        assert_eq!(popup_shortcut_command(0, 0x1_002A), Some(0x002A));
    }

    #[test]
    fn background_restore_respects_user_focus_and_switches() {
        // B already in front when the action started (direct handle or Store/child frame): never restore.
        assert!(!should_restore_background(200, 200, 200, false, 200, true, false));
        assert!(!should_restore_background(200, 201, 200, false, 202, true, false));
        // Person switched to B right before or during the action: never restore A.
        assert!(!should_restore_background(200, 100, 100, false, 200, true, true));
        // Shell/task-switcher window (e.g. XamlExplorerHostIslandWindow) is never a restore target.
        assert!(!should_restore_background(200, 0x51092, 0x51092, true, 200, true, false));
        // No previous foreground window or same foreground root: nothing to restore.
        assert!(!should_restore_background(200, 0, 0, false, 200, true, false));
        assert!(!should_restore_background(200, 100, 100, false, 100, true, false));
        // B (or its popup) stole focus from A with no user switch: restore A.
        assert!(should_restore_background(200, 100, 100, false, 200, true, false));
        assert!(should_restore_background(200, 100, 100, false, 205, true, false));
        // Unrelated app C came forward on its own: do not yank it back.
        assert!(!should_restore_background(200, 100, 100, false, 300, false, false));
    }

    #[test]
    fn decide_pen_end_focus_keeps_person_switch_and_never_restores_task_switcher() {
        // Exact Bug 2 repro: ghost_pen captured XamlExplorerHostIslandWindow (0x51092) while
        // Alt+Tab was open, then Alt was released onto target (200) before stroke end.
        assert_eq!(
            decide_pen_end_focus(PenEndFocusInput {
                target_root: 200,
                was_front: 0x51092,
                was_root: 0x51092,
                was_front_is_shell: true,
                now_root: 200,
                now_is_shell: false,
                now_is_same_app: true,
                person_switched: false,
            }),
            PenEndFocusAction::AdoptCurrent(200)
        );
        // Mid-stroke Alt+Tab from Notepad (100) to target (200), Alt already released before end.
        assert_eq!(
            decide_pen_end_focus(PenEndFocusInput {
                target_root: 200,
                was_front: 100,
                was_root: 100,
                was_front_is_shell: false,
                now_root: 200,
                now_is_shell: false,
                now_is_same_app: true,
                person_switched: true,
            }),
            PenEndFocusAction::AdoptCurrent(200)
        );
        // Mid-stroke Alt+Tab from Notepad (100) to unrelated window (300).
        assert_eq!(
            decide_pen_end_focus(PenEndFocusInput {
                target_root: 200,
                was_front: 100,
                was_root: 100,
                was_front_is_shell: false,
                now_root: 300,
                now_is_shell: false,
                now_is_same_app: false,
                person_switched: true,
            }),
            PenEndFocusAction::AdoptCurrent(300)
        );
        // Person clicked unrelated window (300) mid-stroke without Alt/Win -> adopt 300.
        assert_eq!(
            decide_pen_end_focus(PenEndFocusInput {
                target_root: 200,
                was_front: 100,
                was_root: 100,
                was_front_is_shell: false,
                now_root: 300,
                now_is_shell: false,
                now_is_same_app: false,
                person_switched: false,
            }),
            PenEndFocusAction::AdoptCurrent(300)
        );
        // Alt+Tab switcher still open at stroke end -> keep open, never restore Notepad or adopt switcher.
        assert_eq!(
            decide_pen_end_focus(PenEndFocusInput {
                target_root: 200,
                was_front: 100,
                was_root: 100,
                was_front_is_shell: false,
                now_root: 0x51092,
                now_is_shell: true,
                now_is_same_app: false,
                person_switched: true,
            }),
            PenEndFocusAction::KeepCurrent
        );
        // Person pressed Alt+F inside Notepad (100) and stayed on Notepad -> KeepCurrent.
        assert_eq!(
            decide_pen_end_focus(PenEndFocusInput {
                target_root: 200,
                was_front: 100,
                was_root: 100,
                was_front_is_shell: false,
                now_root: 100,
                now_is_shell: false,
                now_is_same_app: false,
                person_switched: true,
            }),
            PenEndFocusAction::KeepCurrent
        );
        // Genuine unprovoked focus steal by target (200) from Notepad (100) -> RestorePrevious.
        assert_eq!(
            decide_pen_end_focus(PenEndFocusInput {
                target_root: 200,
                was_front: 100,
                was_root: 100,
                was_front_is_shell: false,
                now_root: 200,
                now_is_shell: false,
                now_is_same_app: true,
                person_switched: false,
            }),
            PenEndFocusAction::RestorePrevious
        );
        // Steady foreground on Notepad (100) -> KeepCurrent.
        assert_eq!(
            decide_pen_end_focus(PenEndFocusInput {
                target_root: 200,
                was_front: 100,
                was_root: 100,
                was_front_is_shell: false,
                now_root: 100,
                now_is_shell: false,
                now_is_same_app: false,
                person_switched: false,
            }),
            PenEndFocusAction::KeepCurrent
        );
    }

    #[test]
    fn choose_pen_route_prefers_existing_routes_then_ghost_pen_then_fallbacks() {
        let base = PenRouteInput { can_ghost: true, ..PenRouteInput::default() };

        // Already in front, on screen, and uncovered uses FrontPen.
        assert_eq!(
            choose_pen_route(PenRouteInput { is_front: true, points_on_screen: true, starts_uncovered: true, all_uncovered: true, is_paint: true, allow_paint_paste: true, ..base }),
            PenRoute::FrontPen
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { is_front: true, points_on_screen: true, starts_uncovered: true, all_uncovered: true, can_ghost: false, ..base }),
            PenRoute::FrontPen
        );

        // Background, on screen, and start points uncovered uses BackgroundNoActivatePen (even if end passes under another window).
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: true, starts_uncovered: true, is_paint: true, allow_paint_paste: true, ..base }),
            PenRoute::BackgroundNoActivatePen
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: true, starts_uncovered: true, all_uncovered: true, ..base }),
            PenRoute::BackgroundNoActivatePen
        );

        // Background, on screen, and covered (partly or fully): Paint draw keeps PaintPaste; Paint drag/click and non-Paint WinUI route to GhostPen.
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: true, is_paint: true, allow_paint_paste: true, ..base }),
            PenRoute::PaintPaste
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: true, is_paint: true, allow_paint_paste: false, ..base }),
            PenRoute::GhostPen
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: true, ..base }),
            PenRoute::GhostPen
        );

        // Front window with off-screen points (visibly on screen, !fully_hidden): must NOT use GhostPen!
        // Uses PaintPaste for Paint draw when shape fits canvas, else NeedsReal.
        assert_eq!(
            choose_pen_route(PenRouteInput { is_front: true, points_on_screen: false, fully_hidden: false, is_paint: true, allow_paint_paste: true, paint_fits_canvas: true, ..base }),
            PenRoute::PaintPaste
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { is_front: true, points_on_screen: false, fully_hidden: false, is_paint: true, allow_paint_paste: true, paint_fits_canvas: false, ..base }),
            PenRoute::NeedsReal
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { is_front: true, points_on_screen: false, fully_hidden: false, is_paint: true, allow_paint_paste: false, ..base }),
            PenRoute::NeedsReal
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { is_front: true, points_on_screen: false, fully_hidden: false, ..base }),
            PenRoute::NeedsReal
        );

        // Background window partly visible on screen with off-screen points (!fully_hidden): must NOT move via GhostPen.
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: false, fully_hidden: false, ..base }),
            PenRoute::NeedsReal
        );

        // Off-screen Paint draw: keeps PaintPaste when shape fits inside canvas (zero window changes),
        // uses GhostPen when shape does not fit inside canvas and window is fully hidden.
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: false, fully_hidden: true, is_paint: true, allow_paint_paste: true, paint_fits_canvas: true, ..base }),
            PenRoute::PaintPaste
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: false, fully_hidden: true, is_paint: true, allow_paint_paste: true, paint_fits_canvas: false, ..base }),
            PenRoute::GhostPen
        );
        // Off-screen Paint drag or non-Paint WinUI when fully hidden uses GhostPen.
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: false, fully_hidden: true, is_paint: true, allow_paint_paste: false, ..base }),
            PenRoute::GhostPen
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: false, fully_hidden: true, ..base }),
            PenRoute::GhostPen
        );

        // Minimized ghostable windows (Paint draw, drag, other WinUI apps) route to GhostPen.
        assert_eq!(
            choose_pen_route(PenRouteInput { minimized: true, fully_hidden: true, is_paint: true, allow_paint_paste: true, paint_fits_canvas: true, ..base }),
            PenRoute::GhostPen
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { minimized: true, fully_hidden: true, ..base }),
            PenRoute::GhostPen
        );

        // Non-ghostable windows (shell windows, minimized UpdateLayeredWindow windows) preserve fallbacks.
        let no_ghost = PenRouteInput { can_ghost: false, ..PenRouteInput::default() };
        assert_eq!(
            choose_pen_route(PenRouteInput { minimized: true, fully_hidden: true, is_paint: true, allow_paint_paste: true, ..no_ghost }),
            PenRoute::Minimized
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: true, is_paint: true, allow_paint_paste: false, ..no_ghost }),
            PenRoute::NeedsReal
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: true, ..no_ghost }),
            PenRoute::NeedsReal
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: false, fully_hidden: true, is_paint: true, allow_paint_paste: true, paint_fits_canvas: true, ..no_ghost }),
            PenRoute::PaintPaste
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: false, fully_hidden: true, is_paint: true, allow_paint_paste: true, paint_fits_canvas: false, ..no_ghost }),
            PenRoute::NeedsReal
        );
        assert_eq!(
            choose_pen_route(PenRouteInput { points_on_screen: false, fully_hidden: true, ..no_ghost }),
            PenRoute::NeedsReal
        );
    }

    #[test]
    fn resolve_walk_pen_plan_handles_quiet_paint_and_ghost_branches() {
        let ghost_base = PenRouteInput { can_ghost: true, ..PenRouteInput::default() };

        // Quiet mode falls back to PaintPaste for on-screen Paint draw (front or background),
        // and keeps PaintPaste for off-screen Paint draw when shape fits canvas.
        assert_eq!(
            resolve_walk_pen_plan(
                PenRouteInput { is_front: true, points_on_screen: true, starts_uncovered: true, all_uncovered: true, is_paint: true, allow_paint_paste: true, ..ghost_base },
                true,
                false,
                true,
            ),
            PenWalkPlan::PaintPaste
        );
        assert_eq!(
            resolve_walk_pen_plan(
                PenRouteInput { points_on_screen: true, starts_uncovered: true, is_paint: true, allow_paint_paste: true, ..ghost_base },
                true,
                false,
                true,
            ),
            PenWalkPlan::PaintPaste
        );
        assert_eq!(
            resolve_walk_pen_plan(
                PenRouteInput { points_on_screen: false, fully_hidden: true, is_paint: true, allow_paint_paste: true, paint_fits_canvas: true, ..ghost_base },
                true,
                false,
                true,
            ),
            PenWalkPlan::PaintPaste
        );

        // Quiet mode refuses GhostPen for minimized Paint, off-screen Paint draw that doesn't fit
        // canvas, Paint drag, and non-Paint WinUI windows.
        assert_eq!(
            resolve_walk_pen_plan(
                PenRouteInput { minimized: true, fully_hidden: true, is_paint: true, allow_paint_paste: true, paint_fits_canvas: true, ..ghost_base },
                true,
                false,
                false,
            ),
            PenWalkPlan::RefuseQuiet
        );
        assert_eq!(
            resolve_walk_pen_plan(
                PenRouteInput { points_on_screen: false, fully_hidden: true, is_paint: true, allow_paint_paste: true, paint_fits_canvas: false, ..ghost_base },
                true,
                false,
                true,
            ),
            PenWalkPlan::RefuseQuiet
        );
        assert_eq!(
            resolve_walk_pen_plan(
                PenRouteInput { points_on_screen: true, is_paint: true, allow_paint_paste: false, ..ghost_base },
                true,
                false,
                true,
            ),
            PenWalkPlan::RefuseQuiet
        );
        assert_eq!(
            resolve_walk_pen_plan(
                PenRouteInput { points_on_screen: true, ..ghost_base },
                true,
                false,
                true,
            ),
            PenWalkPlan::RefuseQuiet
        );

        // Non-quiet GhostPen checks pen limits (modifiers / middle button) and window bounds.
        assert_eq!(
            resolve_walk_pen_plan(PenRouteInput { points_on_screen: true, ..ghost_base }, false, true, true),
            PenWalkPlan::RefusePenLimits
        );
        assert_eq!(
            resolve_walk_pen_plan(PenRouteInput { points_on_screen: true, ..ghost_base }, false, false, false),
            PenWalkPlan::RefuseOutsideWindow
        );
        // Minimized GhostPen does not fail `points_inside` before un-minimizing.
        assert_eq!(
            resolve_walk_pen_plan(PenRouteInput { minimized: true, fully_hidden: true, ..ghost_base }, false, false, false),
            PenWalkPlan::GhostPen
        );
        // Normal covered/off-screen GhostPen executes.
        assert_eq!(
            resolve_walk_pen_plan(PenRouteInput { points_on_screen: true, ..ghost_base }, false, false, true),
            PenWalkPlan::GhostPen
        );
        assert_eq!(
            resolve_walk_pen_plan(PenRouteInput { points_on_screen: false, fully_hidden: true, is_paint: true, allow_paint_paste: true, paint_fits_canvas: false, ..ghost_base }, false, false, true),
            PenWalkPlan::GhostPen
        );
    }

    #[test]
    fn needs_real_and_topmost_messages_warn_about_focus_and_asking_person() {
        for msg in [NEEDS_REAL, BLOCKED_BY_TOPMOST] {
            assert!(msg.contains("--real"));
            assert!(msg.contains("focus"));
            assert!(msg.contains("ask the person"));
        }
        assert!(BLOCKED_BY_TOPMOST.contains("top"));
    }
}
