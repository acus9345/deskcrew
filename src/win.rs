// Top-level windows: finding them, naming them, and leaving focus where the person had it.
use std::{
    collections::HashSet,
    mem::zeroed,
    ptr::null_mut,
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HWND, LPARAM, POINT, RECT, SetLastError},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_TRANSITIONS_FORCEDISABLED, DwmFlush, DwmGetWindowAttribute, DwmSetWindowAttribute},
            Gdi::{
                CreateRectRgn, DeleteObject, EnumDisplayMonitors, GetMonitorInfoW, GetWindowRgn, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
                MONITORINFO, MonitorFromWindow, ScreenToClient, SetWindowRgn,
            },
        },
        System::Threading::{
            AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
        UI::WindowsAndMessaging::{
            BringWindowToTop, ChildWindowFromPointEx, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, EnumChildWindows,
            EnumWindows, GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetLayeredWindowAttributes,
            GetWindowPlacement, GA_ROOT, GW_HWNDPREV, GW_OWNER, GetAncestor, GetDlgCtrlID, GetMenu, GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW,
            GetParent, GetSubMenu, GetWindow, GetWindowLongPtrW, HMENU, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, LWA_ALPHA, MF_BYPOSITION, MF_DISABLED, MF_GRAYED, MF_SEPARATOR,
            GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
            IsWindow, IsWindowVisible, LSFW_LOCK, LSFW_UNLOCK, LockSetForegroundWindow, SW_RESTORE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetLayeredWindowAttributes,
            SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, SwitchToThisWindow, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
            WPF_SETMINPOSITION, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_CAPTION, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE, WindowFromPoint,
        },
    },
    core::BOOL,
};

pub type Hwnd = isize;

fn raw(hwnd: Hwnd) -> HWND {
    hwnd as HWND
}

#[derive(Clone, Debug)]
pub struct Win {
    pub hwnd: Hwnd,
    pub title: String,
    pub app: String,
}

fn utf16(buffer: &[u16]) -> String {
    String::from_utf16_lossy(buffer)
}

pub fn title(hwnd: Hwnd) -> String {
    unsafe {
        let mut buffer = vec![0; GetWindowTextLengthW(raw(hwnd)).max(0) as usize + 1];
        let got = GetWindowTextW(raw(hwnd), buffer.as_mut_ptr(), buffer.len() as i32);
        utf16(&buffer[..got.max(0) as usize])
    }
}

pub fn class(hwnd: Hwnd) -> String {
    unsafe {
        let mut buffer = [0; 128];
        let got = GetClassNameW(raw(hwnd), buffer.as_mut_ptr(), buffer.len() as i32);
        utf16(&buffer[..got.max(0) as usize])
    }
}

pub fn pid(hwnd: Hwnd) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(raw(hwnd), &mut pid) };
    pid
}

pub fn exists(hwnd: Hwnd) -> bool {
    unsafe { IsWindow(raw(hwnd)) != 0 }
}

/// Whether the window is shown: a Qt dialog that is closing stays a window for a moment, hidden.
pub fn visible(hwnd: Hwnd) -> bool {
    unsafe { IsWindowVisible(raw(hwnd)) != 0 }
}

pub fn minimized(hwnd: Hwnd) -> bool {
    unsafe { IsIconic(raw(hwnd)) != 0 }
}

/// The window is open but was minimized or hidden, as by its minimize button or by closing to the tray.
pub fn put_away(hwnd: Hwnd) -> bool {
    exists(hwnd) && (minimized(hwnd) || !visible(hwnd))
}

pub fn app(hwnd: Hwnd) -> String {
    image_name(content_pid(hwnd))
}

pub fn image_name(pid: u32) -> String {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return String::new();
        }
        let mut buffer = [0; 520];
        let mut size = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut size);
        CloseHandle(process);
        if ok == 0 {
            return String::new();
        }
        let path = utf16(&buffer[..size as usize]);
        let name = path.rsplit('\\').next().unwrap_or("");
        // Office and others are stored in capitals: WINWORD.EXE is winword too.
        match name.len().checked_sub(4).and_then(|cut| Some((cut, name.get(cut..)?))) {
            Some((cut, extension)) if extension.eq_ignore_ascii_case(".exe") => name[..cut].to_string(),
            _ => name.to_string(),
        }
    }
}

unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> BOOL {
    unsafe { (*(list as *mut Vec<Hwnd>)).push(hwnd as Hwnd) };
    1
}

fn children(hwnd: Hwnd) -> Vec<Hwnd> {
    let mut list: Vec<Hwnd> = Vec::new();
    unsafe { EnumChildWindows(raw(hwnd), Some(collect), &mut list as *mut _ as LPARAM) };
    list
}

pub fn top_level() -> Vec<Hwnd> {
    let mut list: Vec<Hwnd> = Vec::new();
    unsafe { EnumWindows(Some(collect), &mut list as *mut _ as LPARAM) };
    list
}

/// Store apps sit inside a frame owned by another process, so ask the frame's children.
pub fn content_pid(hwnd: Hwnd) -> u32 {
    let own = pid(hwnd);
    if class(hwnd) != "ApplicationFrameWindow" {
        return own;
    }
    children(hwnd).into_iter().map(pid).find(|p| *p != 0 && *p != own).unwrap_or(own)
}

fn is_frame_host(process_id: u32) -> bool {
    image_name(process_id).eq_ignore_ascii_case("applicationframehost")
}

/// Process ids belonging to this window's own app, excluding Windows' shared
/// `ApplicationFrameHost` frame process so Store apps do not collide with each other.
pub fn app_pids(hwnd: Hwnd) -> Vec<u32> {
    let own = pid(hwnd);
    if class(hwnd) != "ApplicationFrameWindow" {
        return (own != 0).then_some(own).into_iter().collect();
    }
    let mut out: Vec<u32> = children(hwnd).into_iter().map(pid).filter(|p| *p != 0 && *p != own).collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn shown(hwnd: Hwnd) -> bool {
    unsafe {
        if IsWindowVisible(raw(hwnd)) == 0 {
            return false;
        }
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(raw(hwnd), DWMWA_CLOAKED as u32, &mut cloaked as *mut _ as *mut _, 4);
        cloaked == 0
    }
}

/// The windows a person could see or switch to, front first.
pub fn list() -> Vec<Win> {
    top_level()
        .into_iter()
        .filter(|&hwnd| shown(hwnd))
        .filter(|&hwnd| unsafe { GetWindowLongPtrW(raw(hwnd), GWL_EXSTYLE) } & WS_EX_TOOLWINDOW as isize == 0)
        .filter(|&hwnd| class(hwnd) != "deskcrew")
        .filter_map(|hwnd| {
            let title = title(hwnd);
            if title.is_empty() {
                return None;
            }
            Some(Win { hwnd, title, app: image_name(content_pid(hwnd)) })
        })
        .collect()
}

/// Every visible window of these processes, popups included.
pub fn of_processes(pids: &[u32]) -> Vec<Hwnd> {
    if pids.is_empty() {
        return Vec::new();
    }
    top_level()
        .into_iter()
        .filter(|&hwnd| shown(hwnd) && (pids.contains(&pid(hwnd)) || pids.contains(&content_pid(hwnd))) && class(hwnd) != "deskcrew")
        .collect()
}

/// Top-level windows of `pids` matching `class_name`, including hidden ones. WinUI 3 populates
/// `Microsoft.UI.Content.PopupWindowSiteBridge` (`PopupHost`) menus even while `IsWindowVisible`
/// is false in the background.
pub fn popups_of_class(pids: &[u32], class_name: &str) -> Vec<Hwnd> {
    if pids.is_empty() {
        return Vec::new();
    }
    top_level()
        .into_iter()
        .filter(|&hwnd| (pids.contains(&pid(hwnd)) || pids.contains(&content_pid(hwnd))) && class(hwnd) == class_name)
        .collect()
}

/// A screen point in a window's own client coordinates.
pub fn to_client(hwnd: Hwnd, x: i32, y: i32) -> (i32, i32) {
    let mut point = POINT { x, y };
    unsafe { ScreenToClient(raw(hwnd), &mut point) };
    (point.x, point.y)
}

pub fn inside(hwnd: Hwnd, x: i32, y: i32) -> bool {
    let (left, top, w, h) = outer_rect(hwnd);
    if w <= 0 || h <= 0 {
        return false;
    }
    let (x, y, left, top, w, h) = (x as i64, y as i64, left as i64, top as i64, w as i64, h as i64);
    x >= left && y >= top && x < left + w && y < top + h
}

fn enabled(hwnd: Hwnd) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    unsafe { IsWindowEnabled(raw(hwnd)) != 0 }
}

/// `root` and the dialogs, menus and popups it opened, the highest first. Another main window of
/// the same app is not among them, unless `root` is disabled: then the app shows a dialog that
/// takes all its input, and one shown at startup has no owner.
fn own_windows(root: Hwnd) -> impl Iterator<Item = Hwnd> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GW_HWNDNEXT, GetTopWindow};
    let owners = app_pids(root);
    let blocked = !enabled(root);
    let top = unsafe { GetTopWindow(null_mut()) } as Hwnd;
    std::iter::successors((top != 0).then_some(top), |&at| Some(unsafe { GetWindow(raw(at), GW_HWNDNEXT) } as Hwnd).filter(|&next| next != 0))
        .filter(move |&hwnd| unsafe { IsWindowVisible(raw(hwnd)) } != 0 && (hwnd == root || owners.contains(&pid(hwnd)) || owners.contains(&content_pid(hwnd))) && class(hwnd) != "SysShadow")
        .filter(move |&hwnd| hwnd == root || blocked || belongs(hwnd, &[root]))
}

/// Where a window draws, on screen: its box without its borders and scroll bars.
pub fn client_on_screen(hwnd: Hwnd) -> Option<(i32, i32, i32, i32)> {
    use windows_sys::Win32::{
        Foundation::{GetLastError, SetLastError},
        Graphics::Gdi::MapWindowPoints,
        UI::WindowsAndMessaging::GetClientRect,
    };
    let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // Both corners in one call: a right-to-left window counts from its right edge, and only then
    // does Windows swap the sides. Zero is an answer too, for a window at the screen's corner.
    let known = unsafe {
        GetClientRect(raw(hwnd), &mut rect) != 0 && {
            SetLastError(0);
            MapWindowPoints(raw(hwnd), null_mut(), (&raw mut rect).cast(), 2) != 0 || GetLastError() == 0
        }
    };
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    (known && width > 0 && height > 0).then_some((rect.left, rect.top, width, height))
}

/// The app's own window at this point: a dialog or menu `root` opened over itself is where a real
/// click there would land.
pub fn own_window_at(root: Hwnd, x: i32, y: i32) -> Hwnd {
    own_windows(root).find(|&hwnd| inside(hwnd, x, y)).unwrap_or(root)
}

/// The window that takes `root`'s keys: `root`, or the dialog it opened over itself, which keeps
/// `root` from taking any input until it closes.
pub fn key_window(root: Hwnd) -> Hwnd {
    if enabled(root) {
        return root;
    }
    own_windows(root).find(|&hwnd| hwnd != root && enabled(hwnd)).unwrap_or(root)
}

/// One entry of a classic menu bar, which can be run without ever opening the menu.
pub struct MenuEntry {
    pub label: String,
    pub command: usize,
    pub submenu: isize,
    pub greyed: bool,
}

pub fn menu_bar(hwnd: Hwnd) -> isize {
    unsafe { GetMenu(raw(hwnd)) as isize }
}

pub fn menu_entries(menu: isize) -> Vec<MenuEntry> {
    let handle = menu as HMENU;
    let mut out = Vec::new();
    unsafe {
        for at in 0..GetMenuItemCount(handle).max(0) {
            let state = GetMenuState(handle, at as u32, MF_BYPOSITION);
            if state & MF_SEPARATOR != 0 {
                continue;
            }
            let mut text = [0u16; 128];
            let got = GetMenuStringW(handle, at as u32, text.as_mut_ptr(), text.len() as i32, MF_BYPOSITION);
            let label = utf16(&text[..got.max(0) as usize]);
            let label = label.split('\t').next().unwrap_or("").replace('&', "");
            out.push(MenuEntry {
                label,
                command: GetMenuItemID(handle, at) as usize,
                submenu: GetSubMenu(handle, at) as isize,
                greyed: state & (MF_GRAYED | MF_DISABLED) != 0,
            });
        }
    }
    out
}

/// Classic popup menus open now in these processes, newest first.
pub fn popup_menus(pids: &[u32]) -> Vec<Hwnd> {
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowExW;
    let class: Vec<u16> = "#32768".encode_utf16().chain(Some(0)).collect();
    let mut found = Vec::new();
    let mut after = null_mut();
    unsafe {
        loop {
            after = FindWindowExW(null_mut(), after, class.as_ptr(), std::ptr::null());
            if after.is_null() {
                break;
            }
            if IsWindowVisible(after) != 0 && pids.contains(&pid(after as Hwnd)) {
                found.push(after as Hwnd);
            }
        }
    }
    found
}

/// The menu a popup menu window shows.
pub fn menu_of_popup(popup: Hwnd) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SMTO_ABORTIFHUNG, SendMessageTimeoutW};
    const MN_GETHMENU: u32 = 0x01E1;
    let mut menu = 0;
    unsafe { SendMessageTimeoutW(raw(popup), MN_GETHMENU, 0, 0, SMTO_ABORTIFHUNG, 500, &mut menu) };
    menu as isize
}

fn menu_state(hwnd: Hwnd) -> Option<GUITHREADINFO> {
    unsafe {
        let thread = GetWindowThreadProcessId(raw(hwnd), null_mut());
        let mut info: GUITHREADINFO = zeroed();
        info.cbSize = size_of::<GUITHREADINFO>() as u32;
        (thread != 0 && GetGUIThreadInfo(thread, &mut info) != 0).then_some(info)
    }
}

/// The window an open popup menu reports its choice to, from its thread's menu state.
pub fn menu_owner(popup: Hwnd) -> Option<Hwnd> {
    menu_state(popup).filter(|info| !info.hwndMenuOwner.is_null()).map(|info| info.hwndMenuOwner as Hwnd)
}

/// True while this window's thread is still in a menu, which can outlast the menu showing.
pub fn in_menu(hwnd: Hwnd) -> bool {
    const GUI_INMENUMODE: u32 = 0x4;
    const GUI_POPUPMENUMODE: u32 = 0x10;
    menu_state(hwnd).is_some_and(|info| info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE) != 0)
}

/// The entry with this label anywhere in a menu.
pub fn find_menu(menu: isize, wanted: &str) -> Option<MenuEntry> {
    if menu == 0 {
        return None;
    }
    let wanted = wanted.to_lowercase();
    let entries = menu_entries(menu);
    let submenus: Vec<isize> = entries.iter().map(|e| e.submenu).filter(|s| *s != 0).collect();
    entries.into_iter().find(|e| e.label.to_lowercase() == wanted).or_else(|| submenus.into_iter().find_map(|s| find_menu(s, &wanted)))
}

/// Browser processes deskcrew started with their cover check off.
static TAKES_INPUT_COVERED: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

pub fn note_takes_input_covered(pid: u32) {
    TAKES_INPUT_COVERED.lock().unwrap().push(pid);
}

/// True if this browser window would hold input sent to it now: no part of it shows, and it is
/// not one deskcrew started to take input while covered.
pub fn holds_input(hwnd: Hwnd) -> bool {
    !TAKES_INPUT_COVERED.lock().unwrap().contains(&pid(hwnd)) && !draws_covered_by_policy(hwnd) && fully_covered(hwnd)
}

/// True if this browser's WindowOcclusionEnabled policy is off, for the person or the machine
/// (`deskcrew browsers on`): it then keeps drawing covered windows and takes input there.
fn draws_covered_by_policy(hwnd: Hwnd) -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    let vendor = match image_name(pid(hwnd)).to_lowercase().as_str() {
        "msedge" => "Microsoft\\Edge",
        "chrome" => "Google\\Chrome",
        "brave" => "BraveSoftware\\Brave",
        "vivaldi" => "Vivaldi",
        "opera" => "Opera Software\\Opera Stable",
        "chromium" => "Chromium",
        _ => return false,
    };
    let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let key = wide(&format!("SOFTWARE\\Policies\\{vendor}"));
    let name = wide("WindowOcclusionEnabled");
    let read = |root| {
        let mut value: u32 = 1;
        let mut size = size_of::<u32>() as u32;
        let found = unsafe { RegGetValueW(root, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, null_mut(), (&mut value as *mut u32).cast(), &mut size) } == 0;
        found.then_some(value)
    };
    // A machine policy wins over the person's.
    read(HKEY_LOCAL_MACHINE).or_else(|| read(HKEY_CURRENT_USER)) == Some(0)
}

/// How long Chromium takes to draw a covered window again once told to, and to take input there.
const REDRAW_WAIT: Duration = Duration::from_millis(300);

/// How long any other app takes to lay out and draw a window shown again.
const SHOWN_WAIT: Duration = Duration::from_millis(150);

/// How many agents are working in covered browser windows right now, and from when Chromium is
/// drawing them.
static KEPT_DRAWN: std::sync::Mutex<(usize, Option<Instant>)> = std::sync::Mutex::new((0, None));

/// A window of the kind Windows shows its task switcher thumbnails in, never put on screen.
fn thumbnail_stand_in() -> Option<Hwnd> {
    static STAND_IN: std::sync::OnceLock<Hwnd> = std::sync::OnceLock::new();
    let made = *STAND_IN.get_or_init(|| {
        let (tell, heard) = std::sync::mpsc::channel();
        // A window ends with the thread that made it, so it gets a thread of its own.
        thread::spawn(move || unsafe {
            use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
            use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW, WNDCLASSW};
            let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
            let module = GetModuleHandleW(null_mut());
            let class = wide("TaskListThumbnailWnd");
            let mut kind: WNDCLASSW = zeroed();
            kind.lpfnWndProc = Some(DefWindowProcW);
            kind.hInstance = module;
            kind.lpszClassName = class.as_ptr();
            RegisterClassW(&kind);
            let window = CreateWindowExW(WS_EX_TOOLWINDOW, class.as_ptr(), null_mut(), 0, 0, 0, 0, 0, null_mut(), null_mut(), module, null_mut());
            let _ = tell.send(window as Hwnd);
            let mut message: MSG = zeroed();
            while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&message);
            }
        });
        heard.recv_timeout(Duration::from_secs(2)).unwrap_or(0)
    });
    (made != 0).then_some(made)
}

fn announce(stand_in: Hwnd, shown: bool) {
    use windows_sys::Win32::UI::{
        Accessibility::NotifyWinEvent,
        WindowsAndMessaging::{CHILDID_SELF, EVENT_OBJECT_HIDE, EVENT_OBJECT_SHOW, OBJID_WINDOW},
    };
    unsafe { NotifyWinEvent(if shown { EVENT_OBJECT_SHOW } else { EVENT_OBJECT_HIDE }, raw(stand_in), OBJID_WINDOW, CHILDID_SELF as i32) };
}

type ReadySignal = std::sync::Arc<(std::sync::Mutex<Option<bool>>, std::sync::Condvar)>;

/// A minimized window shown off screen for a while, and how to put it back.
struct OffScreen {
    hwnd: Hwnd,
    placement: windows_sys::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT,
    _lock: Option<ForegroundLock>,
    restore_minimized: bool,
    front: Hwnd,
    ready: ReadySignal,
}

/// Minimized windows shown off screen now, keyed with a generation token and agent refcount.
/// The last agent in a matching generation minimizes it again.
static OFF_SCREEN: std::sync::Mutex<std::collections::BTreeMap<Hwnd, (u64, usize, OffScreen)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
static NEXT_OFF_SCREEN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

static WINDOW_LOCKS: std::sync::Mutex<std::collections::BTreeMap<Hwnd, std::sync::Weak<std::sync::Mutex<()>>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn window_lock(hwnd: Hwnd) -> std::sync::Arc<std::sync::Mutex<()>> {
    let mut map = WINDOW_LOCKS.lock().unwrap();
    if let Some(lock) = map.get(&hwnd).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    if map.len() > 64 {
        map.retain(|_, v| v.strong_count() > 0);
    }
    let lock = std::sync::Arc::new(std::sync::Mutex::new(()));
    map.insert(hwnd, std::sync::Arc::downgrade(&lock));
    lock
}

enum ShareOutcome {
    Created(u64, ReadySignal),
    Existing(u64, ReadySignal),
    SelfActivated(Hwnd),
    Unavailable,
}

struct ReadyGuard(ReadySignal);

impl ReadyGuard {
    fn set(&self, ok: bool) {
        let mut locked = self.0.0.lock().unwrap();
        if locked.is_none() {
            *locked = Some(ok);
            self.0.1.notify_all();
        }
    }
}

impl Drop for ReadyGuard {
    fn drop(&mut self) {
        self.set(false);
    }
}

fn share_off_screen_inner(hwnd: Hwnd) -> ShareOutcome {
    {
        let mut shown = OFF_SCREEN.lock().unwrap();
        if let Some((epoch, count, off)) = shown.get_mut(&hwnd) {
            *count += 1;
            return ShareOutcome::Existing(*epoch, std::sync::Arc::clone(&off.ready));
        }
    }
    if !minimized(hwnd) {
        return ShareOutcome::Unavailable;
    }
    match show_off_screen(hwnd) {
        ShownOffScreen::Ok(off) => {
            let epoch = NEXT_OFF_SCREEN_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let ready = std::sync::Arc::clone(&off.ready);
            OFF_SCREEN.lock().unwrap().insert(hwnd, (epoch, 1, off));
            ShareOutcome::Created(epoch, ready)
        }
        ShownOffScreen::SelfActivated(front) => ShareOutcome::SelfActivated(front),
        ShownOffScreen::Failed => ShareOutcome::Unavailable,
    }
}

fn leave_off_screen_inner(hwnd: Hwnd, epoch: u64) -> Option<OffScreen> {
    let mut shown = OFF_SCREEN.lock().unwrap();
    let remove = match shown.get_mut(&hwnd) {
        Some((entry_epoch, count, _)) if *entry_epoch == epoch => {
            *count -= 1;
            *count == 0
        }
        _ => false,
    };
    remove.then(|| shown.remove(&hwnd).map(|(_, _, off)| off)).flatten()
}

fn leave_off_screen(hwnd: Hwnd, epoch: u64) {
    let lock = window_lock(hwnd);
    let _guard = lock.lock().unwrap();
    let dropped = leave_off_screen_inner(hwnd, epoch);
    drop(dropped);
}

/// While held, covered browser and Electron windows are drawn and take input. Dropping it lets
/// Chromium hide them again once no agent is working in one, and minimizes again one that was.
pub struct KeptDrawn(Option<Hwnd>, Option<(Hwnd, u64)>);

/// Turn a window's minimize and restore animations off or back on.
fn animations(hwnd: Hwnd, on: bool) {
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
    let off: i32 = if on { 0 } else { 1 };
    unsafe { DwmSetWindowAttribute(raw(hwnd), DWMWA_TRANSITIONS_FORCEDISABLED as u32, &off as *const i32 as *const _, size_of::<i32>() as u32) };
}

pub fn same_app(now: Hwnd, target: Hwnd) -> bool {
    if now == target {
        return true;
    }
    let pids = app_pids(target);
    pids.contains(&pid(now)) || pids.contains(&content_pid(now))
}

/// Root top-level window for `hwnd` (or `hwnd` itself if Windows reports no ancestor root).
pub fn root_of(hwnd: Hwnd) -> Hwnd {
    if hwnd == 0 {
        return 0;
    }
    // A detached page belongs to the window that shows it.
    if let Some(host) = host_of(hwnd) {
        return host;
    }
    let outer = unsafe { GetAncestor(raw(hwnd), GA_ROOT) } as Hwnd;
    if outer != 0 { outer } else { hwnd }
}

/// True if `name` is a Windows taskbar, Alt+Tab switcher, or shell switching surface.
pub fn is_shell_switch_class(name: &str) -> bool {
    matches!(
        name,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "TaskListThumbnailWnd"
            | "XamlExplorerHostIslandWindow"
            | "MultitaskingViewFrame"
            | "TaskSwitcherWnd"
            | "TaskSwitcherOverlayWnd"
            | "ForegroundStaging"
    )
}

/// True if `hwnd` (or its top-level root) is a Windows taskbar, Alt+Tab switcher, or shell switching surface.
pub fn is_shell_switch_window(hwnd: Hwnd) -> bool {
    if hwnd == 0 {
        return false;
    }
    let root = root_of(hwnd);
    (root != 0 && is_shell_switch_class(&class(root))) || (hwnd != root && is_shell_switch_class(&class(hwnd)))
}

fn settle_behind(hwnd: Hwnd, front: Hwnd, input_before: u32) {
    if is_shell_switch_window(front) {
        stop_flashing(hwnd);
        return;
    }
    let now = foreground();
    let front_root = root_of(front);
    let hwnd_root = root_of(hwnd);
    let now_root = root_of(now);
    let user_switched = crate::real::last_input_tick() != input_before || person_switching() || recent_switch_to(now_root);
    if !user_switched && front_root != 0 && front_root != hwnd_root && now_root != front_root && same_app(now, hwnd) && !bring_forward(front) {
        stop_flashing(front);
    }
    if !user_switched && front_root != 0 && front_root != hwnd_root && root_of(foreground()) == front_root {
        lower_behind(hwnd, front);
    }
    stop_flashing(hwnd);
}

/// Make a window in the back fill its screen, short of the taskbar, without activating it:
/// Windows' own maximize always activates the window. True if it was already maximized.
pub fn fill_screen_behind(hwnd: Hwnd) -> Result<bool, String> {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsZoomed, SW_SHOWNOACTIVATE};
    let front = foreground();
    let input_before = crate::real::last_input_tick();
    let lock = window_lock(hwnd);
    let guard = lock.lock().unwrap();
    let _fg_lock = (!front_thread(hwnd)).then(ForegroundLock::take);
    let was_min = was_minimized(hwnd);
    if was_min {
        FILLED.lock().unwrap().remove(&hwnd);
    }
    commit_shown_inner(hwnd);
    if unsafe { IsZoomed(raw(hwnd)) } != 0 {
        return Ok(true);
    }
    if unsafe { IsIconic(raw(hwnd)) } != 0 {
        FILLED.lock().unwrap().remove(&hwnd);
        show(hwnd, SW_SHOWNOACTIVATE)?;
        if unsafe { IsZoomed(raw(hwnd)) } != 0 {
            drop(_fg_lock);
            drop(guard);
            settle_behind(hwnd, front, input_before);
            return Ok(false);
        }
    }
    unsafe {
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromWindow(raw(hwnd), MONITOR_DEFAULTTONEAREST), &mut info) != 0 {
            let work = info.rcWork;
            let mut before: RECT = zeroed();
            let has_before = GetWindowRect(raw(hwnd), &mut before) != 0;
            place(hwnd, work.left, work.top, work.right - work.left, work.bottom - work.top)?;
            if has_before {
                FILLED.lock().unwrap().entry(hwnd).or_insert(before);
            }
        }
    }
    drop(_fg_lock);
    drop(guard);
    settle_behind(hwnd, front, input_before);
    Ok(false)
}

/// Windows made to fill their screen in the back, and where each was before.
static FILLED: std::sync::Mutex<std::collections::BTreeMap<Hwnd, RECT>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn restore_behind_inner(hwnd: Hwnd) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsZoomed, SW_SHOWNOACTIVATE};
    let was_min = was_minimized(hwnd);
    commit_shown_inner(hwnd);
    if unsafe { IsIconic(raw(hwnd)) } != 0 {
        show(hwnd, SW_SHOWNOACTIVATE)?;
    }
    if unsafe { IsZoomed(raw(hwnd)) } != 0 {
        show(hwnd, SW_SHOWNOACTIVATE)?;
    }
    let before = FILLED.lock().unwrap().remove(&hwnd);
    if !was_min
        && let Some(before) = before
        && unsafe { IsIconic(raw(hwnd)) } == 0
        && unsafe { IsZoomed(raw(hwnd)) } == 0
    {
        place(hwnd, before.left, before.top, before.right - before.left, before.bottom - before.top)?;
    }
    Ok(())
}

/// Restore a window in the back without activating it: from minimized, maximized, or filling its
/// screen, back to where it was.
pub fn restore_behind(hwnd: Hwnd) -> Result<(), String> {
    let lock = window_lock(hwnd);
    let _guard = lock.lock().unwrap();
    restore_behind_inner(hwnd)
}

/// If `hwnd` was only shown off-screen temporarily, put it back at its real normal position so
/// `KeptDrawn::drop` won't re-minimize it after an explicit restore/snap/maximize.
/// Returns `true` if the off-screen window originally had `WPF_RESTORETOMAXIMIZED` set.
fn commit_shown_inner(hwnd: Hwnd) -> bool {
    let removed = OFF_SCREEN.lock().unwrap().remove(&hwnd);
    if let Some((_, _, mut off)) = removed {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, SetWindowPlacement, WPF_RESTORETOMAXIMIZED};
        let was_zoomed = (off.placement.flags & WPF_RESTORETOMAXIMIZED) != 0;
        off.restore_minimized = false;
        let _lock = off._lock.take();
        let ready = std::sync::Arc::clone(&off.ready);
        off.placement.flags = 0;
        off.placement.showCmd = SW_SHOWNOACTIVATE as u32;
        unsafe { SetWindowPlacement(raw(hwnd), &off.placement) };
        animations(hwnd, true);
        let mut locked = ready.0.lock().unwrap();
        if locked.is_none() {
            *locked = Some(true);
            ready.1.notify_all();
        }
        was_zoomed
    } else {
        false
    }
}

pub fn place_min(hwnd: Hwnd, theirs: bool) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, SW_SHOWMINNOACTIVE};
    let lock = window_lock(hwnd);
    let _guard = lock.lock().unwrap();
    FILLED.lock().unwrap().remove(&hwnd);
    if !was_minimized(hwnd) {
        show(hwnd, if theirs { SW_MINIMIZE } else { SW_SHOWMINNOACTIVE })?;
    }
    Ok(())
}

pub fn place_max_front(hwnd: Hwnd) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_MAXIMIZE;
    let lock = window_lock(hwnd);
    let _guard = lock.lock().unwrap();
    commit_shown_inner(hwnd);
    FILLED.lock().unwrap().remove(&hwnd);
    show(hwnd, SW_MAXIMIZE)
}

pub fn place_restore_front(hwnd: Hwnd) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsZoomed, SW_RESTORE};
    let lock = window_lock(hwnd);
    let _guard = lock.lock().unwrap();
    if was_minimized(hwnd) || unsafe { IsZoomed(raw(hwnd)) != 0 } {
        commit_shown_inner(hwnd);
        FILLED.lock().unwrap().remove(&hwnd);
        show(hwnd, SW_RESTORE)
    } else {
        restore_behind_inner(hwnd)
    }
}

pub fn place_rect(hwnd: Hwnd, x: i32, y: i32, w: i32, h: i32) -> Result<(), String> {
    let lock = window_lock(hwnd);
    let _guard = lock.lock().unwrap();
    commit_shown_inner(hwnd);
    FILLED.lock().unwrap().remove(&hwnd);
    place(hwnd, x, y, w, h)
}

pub fn was_minimized(hwnd: Hwnd) -> bool {
    minimized(hwnd) || OFF_SCREEN.lock().unwrap().contains_key(&hwnd)
}

pub fn is_zoomed_or_filled(hwnd: Hwnd) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::IsZoomed;
    if was_minimized(hwnd) {
        return false;
    }
    FILLED.lock().unwrap().contains_key(&hwnd) || unsafe { IsZoomed(raw(hwnd)) != 0 }
}

fn snap_rect(work: RECT, right: bool) -> (i32, i32, i32, i32) {
    let half = (work.right - work.left) / 2;
    let (x, w) = if right { (work.left + half, work.right - (work.left + half)) } else { (work.left, half) };
    (x, work.top, w.max(1), (work.bottom - work.top).max(1))
}

fn move_monitor_rect(win: (i32, i32, i32, i32), src: RECT, dst: RECT) -> (i32, i32, i32, i32) {
    let (x, y, w, h) = win;
    let dst_w = (dst.right as i64 - dst.left as i64).max(1);
    let dst_h = (dst.bottom as i64 - dst.top as i64).max(1);
    let nw = (w as i64).max(1).min(dst_w);
    let nh = (h as i64).max(1).min(dst_h);
    let nx = (dst.left as i64 + (x as i64 - src.left as i64)).clamp(dst.left as i64, dst.left as i64 + dst_w - nw);
    let ny = (dst.top as i64 + (y as i64 - src.top as i64)).clamp(dst.top as i64, dst.top as i64 + dst_h - nh);
    (nx as i32, ny as i32, nw as i32, nh as i32)
}

/// Snap `hwnd` to the left or right half of its monitor's work area without taking focus.
pub fn snap_half(hwnd: Hwnd, right: bool) -> Result<(), String> {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsZoomed, SW_SHOWNOACTIVATE};
    let front = foreground();
    let input_before = crate::real::last_input_tick();
    let lock = window_lock(hwnd);
    let guard = lock.lock().unwrap();
    let _fg_lock = is_background(hwnd).then(ForegroundLock::take);
    commit_shown_inner(hwnd);
    FILLED.lock().unwrap().remove(&hwnd);
    if unsafe { IsIconic(raw(hwnd)) } != 0 {
        show(hwnd, SW_SHOWNOACTIVATE)?;
    }
    if unsafe { IsZoomed(raw(hwnd)) } != 0 {
        show(hwnd, SW_SHOWNOACTIVATE)?;
    }
    unsafe {
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromWindow(raw(hwnd), MONITOR_DEFAULTTONEAREST), &mut info) != 0 {
            let (x, y, w, h) = snap_rect(info.rcWork, right);
            place(hwnd, x, y, w, h)?;
        }
    }
    drop(_fg_lock);
    drop(guard);
    settle_behind(hwnd, front, input_before);
    Ok(())
}

fn apply_move_monitor(hwnd: Hwnd, pick: impl FnOnce(&[(isize, RECT)], isize) -> Result<RECT, String>) -> Result<(), String> {
    use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsZoomed, SW_MAXIMIZE, SW_SHOWNOACTIVATE};
    let front = foreground();
    let input_before = crate::real::last_input_tick();
    let theirs = root_of(front) == root_of(hwnd);
    let lock = window_lock(hwnd);
    let guard = lock.lock().unwrap();
    let _fg_lock = is_background(hwnd).then(ForegroundLock::take);
    let was_min = was_minimized(hwnd);
    let restored_maximized = commit_shown_inner(hwnd);
    if was_min {
        FILLED.lock().unwrap().remove(&hwnd);
    }
    if unsafe { IsIconic(raw(hwnd)) } != 0 {
        show(hwnd, SW_SHOWNOACTIVATE)?;
    }
    let monitors = enum_monitor_works();
    let monitor = unsafe { MonitorFromWindow(raw(hwnd), MONITOR_DEFAULTTONEAREST) };
    let current = monitor as isize;
    let mut info: MONITORINFO = unsafe { zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    let src_work = monitors
        .iter()
        .find(|(m, _)| *m == current)
        .map(|(_, r)| *r)
        .or_else(|| (unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then_some(info.rcWork));
    let dst_work = pick(&monitors, current)?;
    let src_work = src_work.unwrap_or(dst_work);
    let os_zoomed = unsafe { IsZoomed(raw(hwnd)) } != 0;
    let zoomed = restored_maximized || os_zoomed;
    let filled = FILLED.lock().unwrap().remove(&hwnd);
    if zoomed || filled.is_some() {
        if os_zoomed {
            show(hwnd, SW_SHOWNOACTIVATE)?;
        }
        let normal = match filled {
            Some(r) => (r.left, r.top, r.right - r.left, r.bottom - r.top),
            None => outer_rect(hwnd),
        };
        let (nx, ny, nw, nh) = move_monitor_rect(normal, src_work, dst_work);
        if theirs && zoomed {
            place(hwnd, nx, ny, nw, nh)?;
            show(hwnd, SW_MAXIMIZE)?;
        } else {
            place(hwnd, dst_work.left, dst_work.top, dst_work.right - dst_work.left, dst_work.bottom - dst_work.top)?;
            FILLED.lock().unwrap().insert(hwnd, RECT { left: nx, top: ny, right: nx + nw, bottom: ny + nh });
        }
    } else {
        let (nx, ny, nw, nh) = move_monitor_rect(outer_rect(hwnd), src_work, dst_work);
        place(hwnd, nx, ny, nw, nh)?;
    }
    drop(_fg_lock);
    drop(guard);
    settle_behind(hwnd, front, input_before);
    Ok(())
}

fn enum_monitor_works() -> Vec<(isize, RECT)> {
    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, found: LPARAM) -> i32 {
        unsafe {
            let mut info: MONITORINFO = zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                (*(found as *mut Vec<(isize, RECT)>)).push((monitor as isize, info.rcWork));
            }
        }
        1
    }
    let mut monitors: Vec<(isize, RECT)> = Vec::new();
    unsafe { EnumDisplayMonitors(null_mut(), std::ptr::null(), Some(each), &mut monitors as *mut _ as LPARAM) };
    monitors
}

/// Move `hwnd` to monitor `index` (matching `screens()`) without taking focus.
pub fn move_to_monitor(hwnd: Hwnd, index: usize) -> Result<(), String> {
    if enum_monitor_works().get(index).is_none() {
        return Err(format!("no monitor {index}: run deskcrew screens"));
    }
    apply_move_monitor(hwnd, |monitors, _| {
        monitors.get(index).map(|(_, r)| *r).ok_or_else(|| format!("no monitor {index}: run deskcrew screens"))
    })
}

/// Move `hwnd` to the next or previous monitor's work area without taking focus.
/// Returns `Ok(false)` if there is only one monitor.
pub fn move_monitor(hwnd: Hwnd, next: bool) -> Result<bool, String> {
    if enum_monitor_works().len() < 2 {
        return Ok(false);
    }
    apply_move_monitor(hwnd, |monitors, current| {
        let mut sorted = monitors.to_vec();
        sorted.sort_by_key(|(_, r)| (r.left, r.top));
        if sorted.is_empty() {
            return Err("no monitors found".into());
        }
        let idx = sorted.iter().position(|(m, _)| *m == current).unwrap_or(0);
        let target = if next { (idx + 1) % sorted.len() } else { (idx + sorted.len() - 1) % sorted.len() };
        Ok(sorted[target].1)
    })?;
    Ok(true)
}

/// Minimize or restore `hwnd` (the Win+Down action), staying in the background unless `hwnd` is
/// already the person's foreground window.
pub fn minimize_or_restore(hwnd: Hwnd) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsZoomed, SW_MINIMIZE, SW_SHOWMINNOACTIVE};
    let front = foreground();
    let input_before = crate::real::last_input_tick();
    let theirs = root_of(front) == root_of(hwnd);
    let lock = window_lock(hwnd);
    let guard = lock.lock().unwrap();
    let _fg_lock = (!theirs).then(ForegroundLock::take);
    if was_minimized(hwnd) {
        FILLED.lock().unwrap().remove(&hwnd);
        return Ok(());
    }
    if is_zoomed_or_filled(hwnd) {
        if theirs && unsafe { IsZoomed(raw(hwnd)) != 0 } {
            FILLED.lock().unwrap().remove(&hwnd);
            show(hwnd, SW_RESTORE)?;
        } else {
            restore_behind_inner(hwnd)?;
        }
    } else {
        FILLED.lock().unwrap().remove(&hwnd);
        show(hwnd, if theirs { SW_MINIMIZE } else { SW_SHOWMINNOACTIVE })?;
    }
    drop(_fg_lock);
    drop(guard);
    if !theirs {
        settle_behind(hwnd, front, input_before);
    } else {
        stop_flashing(hwnd);
    }
    Ok(())
}

/// A place for a window off every screen where Windows still counts it as on the screen it was on,
/// so an app that follows each screen's pixel density does not lay itself out again.
fn far_from_screens(normal: RECT, width: i32, height: i32) -> RECT {
    use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromRect};
    const FAR: i32 = 31_000;
    let at = |left: i32, top: i32| RECT { left, top, right: left + width, bottom: top + height };
    let own = unsafe { MonitorFromRect(&normal, MONITOR_DEFAULTTONEAREST) };
    let tries = [at(-FAR, -FAR), at(normal.left, -FAR), at(-FAR, normal.top), at(normal.left, FAR - height), at(FAR - width, normal.top)];
    tries.into_iter().find(|rect| unsafe { MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST) } == own).unwrap_or(tries[0])
}

/// Whether this window's thread is the one in front, whose input is the person's.
pub fn front_thread(hwnd: Hwnd) -> bool {
    let thread = |hwnd: HWND| unsafe { GetWindowThreadProcessId(hwnd, null_mut()) };
    thread(raw(hwnd)) == thread(unsafe { GetForegroundWindow() })
}

/// Whether `hwnd` (or its top-level owner window) is currently NOT the foreground window.
/// Unlike `!front_thread(hwnd)`, this stays `true` when two windows share a browser UI thread
/// (e.g. a Gemini PWA covered by AI Studio in the same Chrome/Edge process).
pub fn is_background(hwnd: Hwnd) -> bool {
    if hwnd == 0 {
        return false;
    }
    foreground() != root_of(hwnd)
}

pub fn is_winforms(hwnd: Hwnd) -> bool {
    class(hwnd).starts_with("WindowsForms10.")
}

/// Run `work` with the window moved off every screen, where nothing covers it, then put it back.
/// WinForms raises a click only when the window really shows at the spot of the release: covered,
/// it takes the press and drops the click. Its own coordinates do not change on the way.
pub fn uncovered<T>(hwnd: Hwnd, work: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::UI::WindowsAndMessaging::SWP_ASYNCWINDOWPOS;
    let was_front = foreground();
    let input_before = crate::real::last_input_tick();
    let _lock = is_background(hwnd).then(ForegroundLock::take);
    let mut was: RECT = unsafe { zeroed() };
    if unsafe { GetWindowRect(raw(hwnd), &mut was) } == 0 {
        return work();
    }
    let (width, height) = (was.right - was.left, was.bottom - was.top);
    let away = far_from_screens(was, width, height);
    let (dx, dy) = (was.left - away.left, was.top - away.top);
    let before: Vec<Hwnd> = own_windows(hwnd).collect();
    let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
    unsafe { SetWindowPos(raw(hwnd), null_mut(), away.left, away.top, 0, 0, flags) };
    let result = work();
    // The way back does not wait on the app, which may still be running what the click started.
    // A dialog it opened meanwhile, centred on the window, comes back with it.
    let back = flags | SWP_ASYNCWINDOWPOS;
    unsafe { SetWindowPos(raw(hwnd), null_mut(), was.left, was.top, 0, 0, back) };
    for opened in own_windows(hwnd).filter(|w| !before.contains(w)) {
        let mut at: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(raw(opened), &mut at) } != 0 && !on_screen(at.left + (at.right - at.left) / 2, at.top + (at.bottom - at.top) / 2) {
            unsafe { SetWindowPos(raw(opened), null_mut(), at.left + dx, at.top + dy, 0, 0, back) };
        }
    }
    let now = foreground();
    let was_root = root_of(was_front);
    let now_root = root_of(now);
    let hwnd_root = root_of(hwnd);
    if was_root != 0
        && !is_shell_switch_window(was_front)
        && was_root != hwnd_root
        && now_root != was_root
        && same_app(now, hwnd)
        && !person_switching()
        && crate::real::last_input_tick() == input_before
        && !recent_switch_to(now_root)
    {
        if !bring_forward(was_front) {
            stop_flashing(was_front);
        }
        lower_behind(hwnd, was_front);
        if now != hwnd {
            lower_behind(now, was_front);
        }
    }
    stop_flashing(hwnd);
    result
}

/// Show a minimized window, far off every screen and without activating it. For Chromium we
/// require `ForegroundLock::try_take()` because Chromium can self-activate on un-minimize; WPF does
/// not activate from `SW_SHOWNOACTIVATE`, so it still proceeds when Windows withheld the lock (for
/// instance in a non-foreground sandbox desktop or right after user input), and any unexpected
/// activation is reversed immediately by `show_off_screen` and `keep_drawn`.
enum ShownOffScreen {
    Ok(OffScreen),
    SelfActivated(Hwnd),
    Failed,
}

fn show_off_screen(hwnd: Hwnd) -> ShownOffScreen {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, HWND_BOTTOM, SW_SHOWNOACTIVATE, SetWindowPlacement, WINDOWPLACEMENT, WS_EX_TOPMOST};
    let lock = if is_wpf(hwnd) {
        ForegroundLock::try_take()
    } else {
        match ForegroundLock::try_take() {
            Some(lock) => Some(lock),
            None => return ShownOffScreen::Failed,
        }
    };
    let front = foreground();
    unsafe {
        let mut placement: WINDOWPLACEMENT = zeroed();
        placement.length = size_of::<WINDOWPLACEMENT>() as u32;
        if GetWindowPlacement(raw(hwnd), &mut placement) == 0 {
            return ShownOffScreen::Failed;
        }
        let normal = placement.rcNormalPosition;
        let (width, height) = ((normal.right - normal.left).max(1), (normal.bottom - normal.top).max(1));
        let mut away = placement;
        away.flags = 0;
        away.showCmd = SW_SHOWNOACTIVATE as u32;
        away.rcNormalPosition = far_from_screens(normal, width, height);
        animations(hwnd, false);
        let ex_style = GetWindowLongPtrW(raw(hwnd), GWL_EXSTYLE);
        if SetWindowPlacement(raw(hwnd), &away) == 0 {
            animations(hwnd, true);
            return ShownOffScreen::Failed;
        }
        if ex_style as u32 & WS_EX_TOPMOST == 0 {
            SetWindowPos(raw(hwnd), HWND_BOTTOM, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        let ready = std::sync::Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
        FILLED.lock().unwrap().remove(&hwnd);
        let shown = OffScreen { hwnd, placement, _lock: lock, restore_minimized: true, front, ready };
        // Should it come forward all the same, the person gets their window back at once.
        let now = foreground();
        if now != front && same_app(now, hwnd) {
            drop(shown);
            return ShownOffScreen::SelfActivated(front);
        }
        ShownOffScreen::Ok(shown)
    }
}

impl Drop for OffScreen {
    fn drop(&mut self) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWMINNOACTIVE, SetWindowPlacement, WPF_RESTORETOMAXIMIZED};
        if self.restore_minimized {
            let mut back = self.placement;
            back.flags &= WPF_RESTORETOMAXIMIZED;
            back.showCmd = SW_SHOWMINNOACTIVE as u32;
            unsafe { SetWindowPlacement(raw(self.hwnd), &back) };
            animations(self.hwnd, true);
        }
        stop_flashing(self.hwnd);
    }
}

impl Drop for KeptDrawn {
    fn drop(&mut self) {
        // Minimized again first, while the foreground lock is still held.
        if let Some((hwnd, epoch)) = self.1 {
            leave_off_screen(hwnd, epoch);
        }
        let Some(stand_in) = self.0 else { return };
        let mut working = KEPT_DRAWN.lock().unwrap();
        working.0 -= 1;
        if working.0 == 0 {
            announce(stand_in, false);
        }
    }
}

/// Chromium stops drawing a browser or Electron window that other windows cover all over: it
/// leaves it out of accessibility and drops the clicks sent to it. While Windows shows its task
/// switcher thumbnails, Chromium draws every window it has, so deskcrew tells it a thumbnail view
/// opened for as long as an agent works in a covered window. Nothing shows on screen, nothing
/// moves, and the person's windows stay in front.
///
/// A minimized window is shown far off screen for that time, without being activated, and
/// minimized again afterwards: a browser, Electron or WPF one always, since they take no input
/// while minimized, and any other when the agent needs its picture (`pixels`). If Windows would
/// let it come forward over the person's window just then, it stays minimized.
pub fn keep_drawn(hwnd: Hwnd, pixels: bool) -> KeptDrawn {
    let chromium = is_chromium(hwnd);
    let input_before = crate::real::last_input_tick();
    let off_screen = if minimized(hwnd) || OFF_SCREEN.lock().unwrap().contains_key(&hwnd) {
        if !(chromium || is_wpf(hwnd) || pixels) {
            return KeptDrawn(None, None);
        }
        let op_lock = window_lock(hwnd);
        let outcome = {
            let _guard = op_lock.lock().unwrap();
            share_off_screen_inner(hwnd)
        };
        let shown = match outcome {
            ShareOutcome::Unavailable => return KeptDrawn(None, None),
            ShareOutcome::SelfActivated(front) => {
                let now_root = root_of(foreground());
                let switched = crate::real::last_input_tick() != input_before || person_switching() || recent_switch_to(now_root);
                if front != 0 && !is_shell_switch_window(front) && !switched && root_of(front) != root_of(hwnd) && !bring_forward(front) {
                    stop_flashing(front);
                }
                return KeptDrawn(None, None);
            }
            ShareOutcome::Created(epoch, ready) if !chromium => {
                let signal = ReadyGuard(std::sync::Arc::clone(&ready));
                thread::sleep(SHOWN_WAIT);
                let mut bring_back = 0;
                let keep = {
                    let _guard = op_lock.lock().unwrap();
                    let found = OFF_SCREEN
                        .lock()
                        .unwrap()
                        .get(&hwnd)
                        .filter(|(e, ..)| *e == epoch)
                        .map(|(_, _, off)| off.front);
                    if let Some(front) = found {
                        let now = foreground();
                        let front_root = root_of(front);
                        let now_root = root_of(now);
                        let switched = crate::real::last_input_tick() != input_before || person_switching() || recent_switch_to(now_root);
                        if !switched && !is_shell_switch_window(front) && front_root != root_of(hwnd) && now_root != front_root && same_app(now, hwnd) {
                            let removed = OFF_SCREEN.lock().unwrap().remove(&hwnd);
                            drop(removed);
                            bring_back = front;
                            false
                        } else {
                            signal.set(true);
                            true
                        }
                    } else {
                        signal.set(true);
                        true
                    }
                };
                if !keep {
                    if bring_back != 0 && !bring_forward(bring_back) {
                        stop_flashing(bring_back);
                    }
                    signal.set(false);
                    return KeptDrawn(None, None);
                }
                Some((hwnd, epoch))
            }
            ShareOutcome::Created(epoch, ready) => {
                ReadyGuard(ready).set(true);
                Some((hwnd, epoch))
            }
            ShareOutcome::Existing(epoch, ready) if !chromium => {
                let mut ok = ready.0.lock().unwrap();
                while ok.is_none() {
                    ok = ready.1.wait(ok).unwrap();
                }
                if !ok.unwrap_or(false) {
                    return KeptDrawn(None, None);
                }
                Some((hwnd, epoch))
            }
            ShareOutcome::Existing(epoch, _) => Some((hwnd, epoch)),
        };
        if !chromium {
            return KeptDrawn(None, shown);
        }
        shown
    } else if chromium && holds_input(hwnd) {
        None
    } else {
        return KeptDrawn(None, None);
    };
    let Some(stand_in) = thumbnail_stand_in() else { return KeptDrawn(None, off_screen) };
    let ready = {
        let mut working = KEPT_DRAWN.lock().unwrap();
        if working.0 == 0 {
            announce(stand_in, true);
            working.1 = Some(Instant::now() + REDRAW_WAIT);
        }
        working.0 += 1;
        working.1
    };
    if let Some(ready) = ready {
        thread::sleep(ready.saturating_duration_since(Instant::now()));
    }
    // A window just shown needs its own moment to draw, even when the view was already open.
    if off_screen.is_some() {
        thread::sleep(REDRAW_WAIT);
    }
    KeptDrawn(Some(stand_in), off_screen)
}

/// True if no part of this window shows: it is minimized, or other windows cover it all over.
/// A grid of points across it is checked, and any one that reaches it or a popup it owns counts.
pub fn fully_covered(hwnd: Hwnd) -> bool {
    const ACROSS: i32 = 14;
    if unsafe { IsIconic(raw(hwnd)) } != 0 {
        return true;
    }
    let (left, top, width, height) = rect(hwnd);
    if width < 1 || height < 1 {
        return true;
    }
    let inset = 6;
    let at = |from: i32, size: i32, step: i32| from + inset + (size - 2 * inset).max(1) * step / (ACROSS - 1);
    !(0..ACROSS).any(|i| (0..ACROSS).any(|j| owns_point(&[hwnd], at(left, width, i), at(top, height, j))))
}

/// Sample screen points across the intersection of `win_rect` `(left, top, width, height)` with
/// every monitor `(mx, my, mw, mh, primary)`. Empty when the window has no on-screen area at all.
pub fn on_screen_sample_points(win_rect: (i32, i32, i32, i32), monitors: &[(i32, i32, i32, i32, bool)]) -> Vec<(i32, i32)> {
    const ACROSS: i32 = 10;
    let (wl, wt, ww, wh) = win_rect;
    if ww < 1 || wh < 1 {
        return Vec::new();
    }
    let (wr, wb) = (wl.saturating_add(ww), wt.saturating_add(wh));
    let mut pts = Vec::new();
    for &(mx, my, mw, mh, _) in monitors {
        if mw < 1 || mh < 1 {
            continue;
        }
        let il = wl.max(mx);
        let it = wt.max(my);
        let ir = wr.min(mx.saturating_add(mw));
        let ib = wb.min(my.saturating_add(mh));
        let iw = ir - il;
        let ih = ib - it;
        if iw < 1 || ih < 1 {
            continue;
        }
        let inset_x = 4.min((iw - 1) / 2);
        let inset_y = 4.min((ih - 1) / 2);
        let span_x = (iw - 1 - 2 * inset_x).max(0);
        let span_y = (ih - 1 - 2 * inset_y).max(0);
        let steps_x = if span_x == 0 { 1 } else { ACROSS.min(span_x + 1) };
        let steps_y = if span_y == 0 { 1 } else { ACROSS.min(span_y + 1) };
        for i in 0..steps_x {
            let px = il + inset_x + if steps_x > 1 { span_x * i / (steps_x - 1) } else { 0 };
            for j in 0..steps_y {
                let py = it + inset_y + if steps_y > 1 { span_y * j / (steps_y - 1) } else { 0 };
                pts.push((px, py));
            }
        }
    }
    pts
}

/// True when no part of `hwnd` has visible pixels on any monitor (minimized, completely off-screen,
/// or every on-screen portion is covered by other windows).
pub fn is_fully_hidden(hwnd: Hwnd, family: &[Hwnd]) -> bool {
    if minimized(hwnd) {
        return true;
    }
    let monitors = screens();
    let pts = on_screen_sample_points(rect(hwnd), &monitors);
    !pts.into_iter().any(|(px, py)| owns_point(family, px, py))
}

/// True if a real click at this point would reach one of these windows, or a popup one of them
/// owns, and nothing else.
pub fn owns_point(family: &[Hwnd], x: i32, y: i32) -> bool {
    unsafe {
        let hit = WindowFromPoint(POINT { x, y });
        if hit.is_null() {
            return false;
        }
        let mut at = GetAncestor(hit, GA_ROOT);
        while !at.is_null() {
            if family.contains(&(at as Hwnd)) {
                return true;
            }
            at = GetWindow(at, GW_OWNER);
        }
        false
    }
}

/// A popup, menu or dialog of this window rather than an unrelated window of the same app.
pub fn belongs(hwnd: Hwnd, family: &[Hwnd]) -> bool {
    let mut owner = unsafe { GetWindow(raw(hwnd), GW_OWNER) } as Hwnd;
    if owner != 0 {
        for _ in 0..8 {
            if family.contains(&owner) {
                return true;
            }
            let next = unsafe { GetWindow(raw(owner), GW_OWNER) } as Hwnd;
            if next == 0 || next == owner {
                break;
            }
            owner = next;
        }
        return false;
    }
    let name = class(hwnd);
    name == "#32768" || name == "#32770" || name.contains("Popup") || name.contains("DropDown")
}

/// Put an overlay window directly above this window, or above the highest of its menus and popups,
/// and under whatever else covers them. Only overlay windows may sit in between.
pub fn stack_above(layer: Hwnd, root: Hwnd, force: bool) {
    stack_above_with(layer, root, force, 0);
}

/// `stack_above`, with more `SetWindowPos` flags (`SWP_SHOWWINDOW` shows a hidden layer already in
/// place, so no frame is composed in front). True if the window was positioned.
pub fn stack_above_with(layer: Hwnd, root: Hwnd, force: bool, flags: u32) -> bool {
    use windows_sys::Win32::{
        System::Threading::GetCurrentProcessId,
        UI::WindowsAndMessaging::{HWND_NOTOPMOST, HWND_TOPMOST, IsWindow, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, WS_EX_TOOLWINDOW, WS_EX_TOPMOST},
    };
    unsafe {
        let (layer, root) = (raw(layer), raw(root));
        if IsWindow(root) == 0 {
            return false;
        }
        let process = |window: HWND| {
            let mut id = 0;
            GetWindowThreadProcessId(window, &mut id);
            id
        };
        let topmost = |window: HWND| GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0;
        let me = GetCurrentProcessId();
        let owners = app_pids(root as Hwnd);
        let is_theirs = |window: HWND| {
            let w = window as Hwnd;
            w == root as Hwnd || owners.contains(&pid(w)) || owners.contains(&content_pid(w))
        };
        let mut top = root;
        let mut at = GetWindow(root, GW_HWNDPREV);
        while !at.is_null() {
            let theirs = is_theirs(at);
            let popup = GetWindow(at, GW_OWNER) == root || (theirs && GetWindowLongPtrW(at, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0);
            let shown = IsWindowVisible(at) != 0;
            if popup && shown {
                top = at;
            } else if shown && process(at) != me && !theirs {
                // Someone else's window covers this one: a popup above that, such as a tooltip
                // kept on top, would lift the cursor over the person's window too.
                break;
            }
            at = GetWindow(at, GW_HWNDPREV);
        }
        let mut above = GetWindow(top, GW_HWNDPREV);
        while !above.is_null() && process(above) == me {
            if above == layer && !force {
                return false;
            }
            above = GetWindow(above, GW_HWNDPREV);
        }
        let after = match (topmost(top), above.is_null()) {
            (true, true) => HWND_TOPMOST,
            (false, true) => HWND_NOTOPMOST,
            (false, false) if topmost(above) => HWND_NOTOPMOST,
            _ => above,
        };
        SetWindowPos(layer, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | flags);
        true
    }
}

fn process_identity(owner: u32) -> (u32, u64) {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, owner);
        if process.is_null() {
            return (owner, 0);
        }
        let (mut made, mut ended, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) = (zeroed(), zeroed(), zeroed(), zeroed());
        let read = GetProcessTimes(process, &mut made, &mut ended, &mut kernel, &mut user);
        CloseHandle(process);
        (owner, if read != 0 { (made.dwHighDateTime as u64) << 32 | made.dwLowDateTime as u64 } else { 0 })
    }
}

/// Which process owns this window, and when that process started. A handle can be given to a new
/// window after the old one closes, so a handle alone does not prove it is the same window.
pub fn identity(hwnd: Hwnd) -> (u32, u64) {
    process_identity(pid(hwnd))
}

/// For a Store app (`ApplicationFrameWindow`), the hosted child app's process identity when present.
/// Returns `None` for non-Store windows or when a minimized/suspended Store app temporarily has no
/// attached content child, so callers can detect frame reuse without mistaking minimize for close.
pub fn content_identity(hwnd: Hwnd) -> Option<(u32, u64)> {
    if class(hwnd) != "ApplicationFrameWindow" {
        return None;
    }
    let own = pid(hwnd);
    let content = content_pid(hwnd);
    (content != 0 && content != own).then(|| process_identity(content))
}

/// Whether the window in front is this one or a dialog or popup of its own. Being the same process
/// is not enough: two windows of one app share a process, and keys must not reach the other one.
pub fn front_is(root: Hwnd, surfaces: &[Hwnd]) -> bool {
    let front = foreground();
    // A dialog that holds all of the window's input counts, owned by it or not.
    if front == root || surfaces.contains(&front) || (!enabled(root) && key_window(root) == front) {
        return true;
    }
    let mut owner = front;
    while owner != 0 {
        owner = unsafe { GetWindow(raw(owner), GW_OWNER) } as Hwnd;
        if owner == root {
            return true;
        }
    }
    false
}

/// Every monitor as x, y, width, height, and whether it is the primary one.
pub fn screens() -> Vec<(i32, i32, i32, i32, bool)> {
    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, found: LPARAM) -> i32 {
        unsafe {
            let mut info: MONITORINFO = zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                let r = info.rcMonitor;
                (*(found as *mut Vec<(i32, i32, i32, i32, bool)>)).push((r.left, r.top, r.right - r.left, r.bottom - r.top, info.dwFlags & 1 != 0));
            }
        }
        1
    }
    let mut found = Vec::new();
    unsafe { EnumDisplayMonitors(null_mut(), std::ptr::null(), Some(each), &mut found as *mut _ as LPARAM) };
    found
}

pub fn rect(hwnd: Hwnd) -> (i32, i32, i32, i32) {
    unsafe {
        let mut r: RECT = zeroed();
        let got = DwmGetWindowAttribute(raw(hwnd), DWMWA_EXTENDED_FRAME_BOUNDS as u32, &mut r as *mut _ as *mut _, size_of::<RECT>() as u32);
        if got != 0 {
            GetWindowRect(raw(hwnd), &mut r);
        }
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }
}

pub fn outer_rect(hwnd: Hwnd) -> (i32, i32, i32, i32) {
    unsafe {
        let mut r: RECT = zeroed();
        GetWindowRect(raw(hwnd), &mut r);
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }
}

pub fn place(hwnd: Hwnd, x: i32, y: i32, w: i32, h: i32) -> Result<(), String> {
    unsafe {
        if IsWindow(raw(hwnd)) == 0 {
            return Err("that window is gone".into());
        }
        SetLastError(0);
        if SetWindowPos(raw(hwnd), null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) != 0 {
            return Ok(());
        }
        Err(if GetLastError() == ERROR_ACCESS_DENIED {
            "blocked: the window runs as administrator".into()
        } else {
            "Windows could not move or resize that window".into()
        })
    }
}

pub fn show(hwnd: Hwnd, how: i32) -> Result<(), String> {
    unsafe {
        if IsWindow(raw(hwnd)) == 0 {
            return Err("that window is gone".into());
        }
        SetLastError(0);
        if ShowWindow(raw(hwnd), how) == 0 && GetLastError() == ERROR_ACCESS_DENIED {
            return Err("blocked: the window runs as administrator".into());
        }
        Ok(())
    }
}

pub fn foreground() -> Hwnd {
    unsafe { GetForegroundWindow() as Hwnd }
}

/// The window keyboard input goes to inside this window's thread.
pub fn keyboard_target(hwnd: Hwnd) -> Hwnd {
    // A detached page is the one that was picked: its thread serves the app's other pages too.
    if host_of(hwnd).is_some() {
        return hwnd;
    }
    if let Some(page) = page_for_keys(hwnd) {
        return page;
    }
    unsafe {
        let focus = thread_focus(hwnd);
        if focus != 0 {
            return focus;
        }
        // Chromium/Electron/WebView2 routes keys through its Aura HWNDMessageHandler
        // (Chrome_WidgetWin_1), not through child accessibility/GPU windows.
        if let Some(input) = chromium_render_window(hwnd) {
            return input;
        }
        // A window in the back has no focused control, so keys go where an agent last clicked or
        // typed in it, as they would after a real click there.
        let field = FIELDS.lock().unwrap().get(&hwnd).copied();
        if let Some(field) = field
            && IsWindow(raw(field)) != 0
            && GetAncestor(raw(field), GA_ROOT) as Hwnd == hwnd
        {
            return field;
        }
        children(hwnd).into_iter().find(|child| key_site(*child)).unwrap_or(hwnd)
    }
}

pub fn is_wpf(hwnd: Hwnd) -> bool {
    class(hwnd).starts_with("HwndWrapper")
}

/// The window a Store app or hosted XAML (Windows Terminal, for one) reads its keys from.
pub fn key_site(hwnd: Hwnd) -> bool {
    let name = class(hwnd);
    name == "Windows.UI.Core.CoreWindow" || name.contains("InputSite")
}

/// Windows that take posted keys and characters: every classic window, Chromium/WebView2/CEF
/// widgets, and the key/bridge windows (`CoreWindow`/`InputSite`) of WinUI/XAML/Store apps.
pub fn takes_posted_keys(hwnd: Hwnd) -> bool {
    !draws_itself(hwnd) || key_site(hwnd) || is_chromium_class(&class(hwnd))
}

/// The control in each window that an agent last clicked or typed in.
static FIELDS: std::sync::Mutex<std::collections::BTreeMap<Hwnd, Hwnd>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Note that an agent clicked or typed in this control, so later keys go to it.
pub fn remember_field(control: Hwnd) {
    // A detached page is noted for the window that shows it.
    let root = root_of(control);
    if root != 0 && root != control {
        FIELDS.lock().unwrap().insert(root, control);
    }
}

pub fn parent_and_id(hwnd: Hwnd) -> (Hwnd, i32) {
    unsafe { (GetParent(raw(hwnd)) as Hwnd, GetDlgCtrlID(raw(hwnd))) }
}

/// A check box or radio button an app draws itself on a classic button window, as WinForms does.
pub fn self_drawn_button(hwnd: Hwnd) -> bool {
    const BS_TYPEMASK: u32 = 0x0F;
    const BS_OWNERDRAW: u32 = 0x0B;
    hwnd != 0 && class(hwnd).to_uppercase().contains("BUTTON") && style(hwnd) & BS_TYPEMASK == BS_OWNERDRAW
}

/// A window's style bits, or 0 for no window.
pub fn style(hwnd: Hwnd) -> u32 {
    if hwnd == 0 {
        return 0;
    }
    unsafe { GetWindowLongPtrW(raw(hwnd), GWL_STYLE) as u32 }
}

/// Screen pixels per app unit. An app that predates high-DPI screens works in larger units than
/// the pixels Windows shows it at, so its messages and its own pictures are in those units.
pub fn app_scale(hwnd: Hwnd) -> f32 {
    unsafe {
        let mut screen_x = 96;
        let mut screen_y = 96;
        GetDpiForMonitor(MonitorFromWindow(raw(hwnd), MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut screen_x, &mut screen_y);
        screen_x.max(1) as f32 / GetDpiForWindow(raw(hwnd)).max(1) as f32
    }
}

/// Place `hwnd` immediately behind `after` in Z-order without activating or moving it.
pub fn lower_behind(hwnd: Hwnd, after: Hwnd) {
    if hwnd == 0 || after == 0 || hwnd == after {
        return;
    }
    unsafe {
        SetWindowPos(raw(hwnd), raw(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

/// Child helper windows inside Chromium/WebView2 that never process posted mouse/key input:
/// `Intermediate D3D Window` is a disabled GPU swapchain surface and `Chrome_RenderWidgetHostHWND`
/// is Chromium's legacy accessibility/trackpad proxy. Real input goes to `Chrome_WidgetWin_1`.
fn is_chromium_non_input_child(name: &str) -> bool {
    name == "Intermediate D3D Window" || name == "Chrome_RenderWidgetHostHWND"
}

/// Window classes that run Chromium's `HWNDMessageHandler` and process posted mouse/key input.
pub fn is_chromium_input_class(name: &str) -> bool {
    name.starts_with("Chrome_WidgetWin_") || name.contains("CefBrowserWindow")
}

/// How long the detached pages found for a window are kept, and how long finding none is.
const PAGES_KEPT: std::time::Duration = std::time::Duration::from_millis(1000);
const NO_PAGES_KEPT: std::time::Duration = std::time::Duration::from_millis(250);

/// How far, in pixels, a detached page may reach past the window it is shown in.
const PAGE_SLACK: i32 = 16;

/// The detached pages last found for each window, and when.
static PAGES: std::sync::Mutex<Pages> = std::sync::Mutex::new(std::collections::BTreeMap::new());

type Bounds = (i32, i32, i32, i32);

fn rect_holds((left, top, width, height): Bounds, x: i32, y: i32) -> bool {
    x >= left && y >= top && x < left + width && y < top + height
}

/// True if `inner` is not empty and lies inside `outer`, give or take `slack` pixels.
fn rect_within(inner: Bounds, outer: Bounds, slack: i32) -> bool {
    inner.2 > 0
        && inner.3 > 0
        && inner.0 >= outer.0 - slack
        && inner.1 >= outer.1 - slack
        && inner.0 + inner.2 <= outer.0 + outer.2 + slack
        && inner.1 + inner.3 <= outer.1 + outer.3 + slack
}

/// What decides whether a top-level window is a web page shown inside another app's window.
struct PageFacts<'a> {
    class: &'a str,
    visible: bool,
    owner: Hwnd,
    style: u32,
    ex_style: u32,
    rect: Bounds,
    /// The program of the window's process, lower case without `.exe`, and the process that started it.
    program: &'a str,
    parent: u32,
}

/// True for the page of a WebView2 that the app `host_pid` shows inside its window at `host_rect`.
/// A WinUI app keeps only an empty `Chrome_WidgetWin_0` inside its own window; the page is a
/// `Chrome_WidgetWin_1` of the WebView2 process the app started, a bare popup with no owner that
/// never takes the foreground, placed where the app draws it. A browser or Electron app the app
/// started has a caption, a taskbar button or another program name, and is not one.
fn is_detached_page(facts: &PageFacts, host_pid: u32, host_rect: Bounds) -> bool {
    let bare = facts.style & WS_POPUP != 0 && facts.style & WS_CAPTION != WS_CAPTION;
    let quiet = facts.ex_style & WS_EX_NOACTIVATE != 0 && facts.ex_style & WS_EX_TOOLWINDOW != 0;
    facts.visible
        && facts.class == "Chrome_WidgetWin_1"
        && facts.owner == 0
        && bare
        && quiet
        && facts.program == "msedgewebview2"
        && facts.parent == host_pid
        && host_pid != 0
        && rect_within(facts.rect, host_rect, PAGE_SLACK)
}

/// The web pages a window shows that are not windows inside it (see [`is_detached_page`]). They
/// take posted clicks and keys as any Chromium page does.
pub fn detached_pages(root: Hwnd) -> Vec<Hwnd> {
    if root == 0 {
        return Vec::new();
    }
    let kept = |found: &Vec<(Hwnd, u32)>| if found.is_empty() { NO_PAGES_KEPT } else { PAGES_KEPT };
    let known = PAGES.lock().unwrap_or_else(|e| e.into_inner()).get(&root).filter(|(at, found)| at.elapsed() < kept(found)).map(|(_, pages)| pages.clone());
    let pages = known.unwrap_or_else(|| {
        let found = find_detached_pages(root);
        let mut all = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|window, _| exists(*window));
        all.insert(root, (std::time::Instant::now(), found.clone()));
        found
    });
    pages.into_iter().map(|(page, _)| page).filter(|page| visible(*page)).collect()
}

/// Only a window that is not a browser itself, with the empty holder and no page window inside
/// it, can show a detached page. A browser, an Electron app, and an app whose WebView2 page is a
/// window inside its own are found the usual way.
fn may_have_detached_page(root_class: &str, inside: &[String]) -> bool {
    !is_chromium_class(root_class) && inside.iter().any(|name| name == "Chrome_WidgetWin_0") && !inside.iter().any(|name| name == "Chrome_WidgetWin_1")
}

/// The window that has the keyboard focus in `root`'s thread, or 0 if none has.
fn thread_focus(root: Hwnd) -> Hwnd {
    unsafe {
        let thread = GetWindowThreadProcessId(raw(root), null_mut());
        let mut info: GUITHREADINFO = zeroed();
        info.cbSize = size_of::<GUITHREADINFO>() as u32;
        if GetGUIThreadInfo(thread, &mut info) != 0 { info.hwndFocus as Hwnd } else { 0 }
    }
}

/// The detached page that keys for a window go to. `focus` is the class of the window that has
/// the focus in the app, and whether it lies inside this window; `last_field` is what deskcrew last
/// clicked or typed in there; `page` finds the window's only page. Focus on the page's empty holder
/// inside this window means the page has it. With no focus at all, the page takes keys only if
/// deskcrew last used it. Focus on one of the app's own controls, or in another of its windows,
/// keeps keys out of the page, so a plain `key enter` cannot send what is in it.
fn keys_to(focus: Option<(&str, bool)>, last_field: Option<Hwnd>, page: impl FnOnce() -> Option<Hwnd>) -> Option<Hwnd> {
    match focus {
        Some(("Chrome_WidgetWin_0", true)) => page(),
        None if last_field.is_some() => page().filter(|page| last_field == Some(*page)),
        _ => None,
    }
}

/// The detached page that keys for `root` go to, if any (see [`keys_to`]).
fn page_for_keys(root: Hwnd) -> Option<Hwnd> {
    let focus = thread_focus(root);
    let name = (focus != 0).then(|| class(focus));
    let inside = focus != 0 && unsafe { GetAncestor(raw(focus), GA_ROOT) } as Hwnd == root;
    let last_field = FIELDS.lock().unwrap_or_else(|e| e.into_inner()).get(&root).copied();
    keys_to(name.as_deref().map(|name| (name, inside)), last_field, || sole_detached_page(root))
}

/// Of the windows of one app that could show a page, the one a page at `page` is shown in: the
/// smallest that holds it, so a second window placed over the main one keeps its own page. None
/// when no window holds it, or two of the same size do.
fn shown_in(page: Bounds, hosts: &[(Hwnd, Bounds)]) -> Option<Hwnd> {
    let area = |(_, _, width, height): Bounds| width as i64 * height as i64;
    let mut holding: Vec<&(Hwnd, Bounds)> = hosts.iter().filter(|(_, host)| rect_within(page, *host, PAGE_SLACK)).collect();
    holding.sort_by_key(|(_, host)| area(*host));
    match holding.as_slice() {
        [] => None,
        [only] => Some(only.0),
        [first, second, ..] => (area(first.1) < area(second.1)).then_some(first.0),
    }
}

/// The detached pages of `root`, each with its process.
fn find_detached_pages(root: Hwnd) -> Vec<(Hwnd, u32)> {
    let holds_page = |window: Hwnd| may_have_detached_page(&class(window), &children(window).into_iter().map(class).collect::<Vec<_>>());
    if !holds_page(root) {
        return Vec::new();
    }
    let processes = crate::client::processes();
    let (host_pid, host_rect) = (pid(root), rect(root));
    let windows = top_level();
    let pages: Vec<(Hwnd, Bounds)> = windows
        .iter()
        .filter_map(|&window| {
            let name = class(window);
            if name != "Chrome_WidgetWin_1" {
                return None;
            }
            let (parent, program) = processes.get(&pid(window))?;
            let facts = PageFacts {
                class: &name,
                visible: visible(window),
                owner: unsafe { GetWindow(raw(window), GW_OWNER) } as Hwnd,
                style: unsafe { GetWindowLongPtrW(raw(window), GWL_STYLE) } as u32,
                ex_style: unsafe { GetWindowLongPtrW(raw(window), GWL_EXSTYLE) } as u32,
                rect: rect(window),
                program,
                parent: *parent,
            };
            is_detached_page(&facts, host_pid, host_rect).then_some((window, facts.rect))
        })
        .collect();
    if pages.is_empty() {
        return Vec::new();
    }
    // The app's other windows that could show a page too: each page belongs to one of them.
    let hosts: Vec<(Hwnd, Bounds)> = std::iter::once(root)
        .chain(windows.into_iter().filter(|&window| window != root && pid(window) == host_pid && visible(window) && holds_page(window)))
        .map(|window| (window, rect(window)))
        .collect();
    pages.into_iter().filter(|(_, place)| shown_in(*place, &hosts) == Some(root)).map(|(page, _)| (page, pid(page))).collect()
}

type Pages = std::collections::BTreeMap<Hwnd, (std::time::Instant, Vec<(Hwnd, u32)>)>;

/// The window that `page` was found as a detached page of, and the process the page had then.
fn host_in(pages: &Pages, page: Hwnd) -> Option<(Hwnd, u32)> {
    pages.iter().find_map(|(host, (_, found))| found.iter().find(|(each, _)| *each == page).map(|(_, owner)| (*host, *owner)))
}

/// The window whose detached page this is, if it was found as one and both are still there: a
/// handle Windows has since given to another window has another process.
fn host_of(page: Hwnd) -> Option<Hwnd> {
    let (host, owner) = host_in(&PAGES.lock().unwrap_or_else(|e| e.into_inner()), page)?;
    (exists(host) && pid(page) == owner && class(page) == "Chrome_WidgetWin_1").then_some(host)
}

/// Of a window's detached pages, each with its process and place, the one a control of process
/// `control_pid` at a screen point is in. None when the control is the app's own, drawn over the
/// page, or when two pages could be meant.
fn pick_page(pages: &[(Hwnd, u32, Bounds)], control_pid: u32, x: i32, y: i32) -> Option<Hwnd> {
    let mut fits = pages.iter().filter(|(_, pid, rect)| *pid == control_pid && rect_holds(*rect, x, y));
    let page = fits.next()?.0;
    fits.next().is_none().then_some(page)
}

/// The detached page of `root` that a control of process `control_pid` at a screen point is in.
pub fn detached_page_for(root: Hwnd, control_pid: u32, x: i32, y: i32) -> Option<Hwnd> {
    let pages: Vec<(Hwnd, u32, Bounds)> = detached_pages(root).into_iter().map(|page| (page, pid(page), rect(page))).collect();
    pick_page(&pages, control_pid, x, y)
}

/// The only one, when there is exactly one.
fn sole(pages: &[Hwnd]) -> Option<Hwnd> {
    (pages.len() == 1).then(|| pages[0])
}

/// The detached page of a window that shows exactly one.
fn sole_detached_page(root: Hwnd) -> Option<Hwnd> {
    sole(&detached_pages(root))
}

/// The innermost child window under a screen point, and that point in its client area. Windows
/// has already converted it to the app's own units, so a message can carry it as it is.
pub fn child_at(root: Hwnd, x: i32, y: i32) -> (Hwnd, i32, i32) {
    let mut at = root;
    loop {
        let mut point = POINT { x, y };
        unsafe {
            ScreenToClient(raw(at), &mut point);
            let child = ChildWindowFromPointEx(raw(at), point, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT) as Hwnd;
            if child == 0 || child == at {
                return (at, point.x, point.y);
            }
            let child_class = class(child);
            if is_chromium_non_input_child(&child_class) {
                return (at, point.x, point.y);
            }
            // Once we reach a Chromium HWNDMessageHandler (e.g. Chrome_WidgetWin_1), stop unless
            // descending into a nested Chromium input host (e.g. WebView2 Chrome_WidgetWin_0 -> _1).
            if is_chromium_input_class(&class(at)) && !is_chromium_input_class(&child_class) {
                return (at, point.x, point.y);
            }
            at = child;
        }
    }
}

/// Window classes belonging to Chromium, Electron, CEF and WebView2 hosts or render widgets.
pub fn is_chromium_class(name: &str) -> bool {
    name.starts_with("Chrome_") || name.contains("CefBrowser") || name.contains("WebView")
}

/// The Chromium/Electron/WebView2/CEF `HWNDMessageHandler` window that processes posted mouse and
/// keyboard messages (`Chrome_WidgetWin_1` first, then `Chrome_WidgetWin_0` / `CefBrowserWindow`,
/// falling back to `Chrome_RenderWidgetHostHWND` only when no `Chrome_WidgetWin_*` exists).
pub fn chromium_render_window(root: Hwnd) -> Option<Hwnd> {
    if root == 0 {
        return None;
    }
    let root_class = class(root);
    if root_class == "Chrome_WidgetWin_1" {
        return Some(root);
    }
    let kids = children(root);
    let mut widget0 = None;
    let mut legacy = None;
    for child in kids {
        let name = class(child);
        if name == "Chrome_WidgetWin_1" || name.contains("CefBrowserWindow") {
            return Some(child);
        }
        if widget0.is_none() && name.starts_with("Chrome_WidgetWin_") {
            widget0 = Some(child);
        }
        if legacy.is_none() && name == "Chrome_RenderWidgetHostHWND" {
            legacy = Some(child);
        }
    }
    // The empty holder of a page that is a window of its own takes nothing: the page does, while
    // the app's focus is on the holder and not on one of the app's own controls (see [`keys_to`]).
    if widget0.is_some()
        && let Some(page) = page_for_keys(root)
    {
        return Some(page);
    }
    widget0
        .or_else(|| is_chromium_input_class(&root_class).then_some(root))
        .or(legacy)
        .or_else(|| is_chromium_class(&root_class).then_some(root))
}

/// The Chromium/Electron/WebView2/CEF host window to wake with `WM_ACTIVATE`.
pub fn chromium_host(root: Hwnd) -> Option<Hwnd> {
    chromium_render_window(root)
}

/// Browsers, Electron apps, and embedded Chromium apps (WebView2, Tauri, CEF). They draw
/// themselves, but they read posted mouse and character messages, even while covered.
pub fn is_chromium(hwnd: Hwnd) -> bool {
    hwnd != 0 && (is_chromium_class(&class(hwnd)) || chromium_render_window(hwnd).is_some())
}

/// True when the specific screen point `(x, y)` inside `root` lands in a Chromium/Electron/WebView2/CEF
/// surface (distinguishing embedded WebView2 panels from native WinUI/WPF controls in the same window).
pub fn is_chromium_at(root: Hwnd, x: i32, y: i32) -> bool {
    root != 0 && (is_chromium_class(&class(root)) || is_chromium_class(&class(child_at(root, x, y).0)))
}

/// Apps that read the mouse button directly from posted mouse messages (wParam MK_* flags):
/// Chromium/Electron/WebView2/CEF surfaces, Qt (Krita's canvas draws and its buttons press from
/// them, in the back), and Firefox. Avoiding AttachThreadInput + held button state on these
/// prevents activation/titlebar flicker during drawing and prevents missed button releases.
pub fn reads_posted_mouse(hwnd: Hwnd) -> bool {
    class_reads_posted_mouse(&class(hwnd))
}

fn class_reads_posted_mouse(name: &str) -> bool {
    is_chromium_class(name) || name.starts_with("Qt") || name.starts_with("MozillaWindowClass")
}

pub fn is_firefox(hwnd: Hwnd) -> bool {
    class(hwnd).starts_with("MozillaWindowClass")
}

pub fn is_qt(hwnd: Hwnd) -> bool {
    class(hwnd).starts_with("Qt")
}

/// Windows that read keys only while they hold keyboard focus in their own app: WPF, Qt, which
/// takes a shortcut only in the window it thinks is active, and Firefox.
pub fn keys_need_focus(hwnd: Hwnd) -> bool {
    is_wpf(hwnd) || is_qt(hwnd) || is_firefox(hwnd)
}

/// Windows whose pointer input only comes from a real mouse, pen or touch: posted mouse messages
/// do nothing there (WPF, WinUI and Store apps), so they need the pen or `--real`. WPF does take
/// them while it holds the mouse capture, but only once its window is active.
pub fn ignores_posted_mouse(hwnd: Hwnd) -> bool {
    class_ignores_posted_mouse(&class(hwnd))
}

/// Pure class-name rule behind [`ignores_posted_mouse`]: only windows of an engine that draws its
/// own controls and takes pointer input alone (WinUI, XAML, Store frames, WPF) need the pen. Every
/// other class, whatever its extended styles (a per-pixel-alpha `UpdateLayeredWindow` window
/// included), gets posted mouse messages in the background.
fn class_ignores_posted_mouse(name: &str) -> bool {
    class_draws_itself(name) && !class_reads_posted_mouse(name)
}

/// True if this point is on some monitor.
pub fn on_screen(x: i32, y: i32) -> bool {
    screens().iter().any(|&(left, top, w, h, _)| x >= left && y >= top && x < left + w && y < top + h)
}

/// Windows of Store and WinUI apps, and the XAML bridge windows hosted inside desktop apps such as
/// the new Notepad.
fn is_xaml_class(name: &str) -> bool {
    [
        "Xaml",
        "CoreWindow",
        "DesktopChildSiteBridge",
        "DesktopWindowContentBridge",
        "InputSite",
        "ApplicationFrame",
        "WinUIDesktop",
    ]
    .iter()
    .any(|part| name.contains(part))
}

fn is_xaml(hwnd: Hwnd) -> bool {
    is_xaml_class(&class(hwnd))
}

/// True if this window is a Store or WinUI app, or hosts WinUI / XAML Islands inside itself.
/// Store and WinUI apps can pull themselves forward a moment after an accessibility action runs.
pub fn is_store(hwnd: Hwnd) -> bool {
    if hwnd == 0 {
        return false;
    }
    if is_xaml(hwnd) {
        return true;
    }
    unsafe extern "system" fn find_xaml(child: HWND, found: LPARAM) -> BOOL {
        if is_xaml(child as Hwnd) {
            unsafe { *(found as *mut bool) = true };
            return 0;
        }
        1
    }
    let mut found = false;
    unsafe { EnumChildWindows(raw(hwnd), Some(find_xaml), &mut found as *mut bool as LPARAM) };
    found
}

/// True for Windows 11 Paint (`MSPaintApp` hosting XAML islands), whose WinUI 3 canvas supports
/// background drawing via UIA + transparent PNG clipboard paste when covered. Classic Windows 10
/// Paint has no XAML children and accepts posted mouse messages directly.
pub fn is_paint(hwnd: Hwnd) -> bool {
    hwnd != 0 && class(hwnd) == "MSPaintApp" && is_store(hwnd)
}

/// Temporarily adds `WS_EX_NOACTIVATE` to a background top-level window so synthetic pen input on
/// an uncovered point does not activate or raise the window, always clearing the bit on drop.
/// The release build aborts on panic, which skips `Drop`, so every window that has the bit from
/// deskcrew is also listed in memory (cleared by the panic hook) and in a file under `.deskcrew`
/// (cleared when the service next starts, after a crash or kill). Otherwise a person's app could
/// be left so that clicking it no longer gives it focus.
pub struct NoActivate {
    hwnd: Hwnd,
    applied: bool,
}

static ATOMIC_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Atomically write `content` to `file` via a unique sibling temp file and rename.
fn write_file_atomic(file: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let pid = std::process::id();
    let seq = ATOMIC_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut temp_name = file.as_os_str().to_os_string();
    temp_name.push(format!(".{pid}.{seq}.tmp"));
    let temp = std::path::PathBuf::from(temp_name);
    {
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
        if let Err(err) = out.write_all(content.as_bytes()) {
            drop(out);
            let _ = std::fs::remove_file(&temp);
            return Err(err);
        }
    }
    if let Err(err) = std::fs::rename(&temp, file) {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    Ok(())
}

fn encode_hex(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(text.len() * 2);
    for b in text.as_bytes() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn decode_hex(hex: &str) -> Option<String> {
    if hex.is_empty() || (hex.len() & 1) != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for chunk in hex.as_bytes().as_chunks::<2>().0 {
        let hi = (chunk[0] as char).to_digit(16)? as u8;
        let lo = (chunk[1] as char).to_digit(16)? as u8;
        bytes.push((hi << 4) | lo);
    }
    String::from_utf8(bytes).ok()
}

/// Pure identity check before applying persisted recovery state to a window handle.
pub fn recovery_matches_window(saved_pid: u32, saved_class: &str, actual_exists: bool, actual_pid: u32, actual_class: &str) -> bool {
    actual_exists && actual_pid == saved_pid && !saved_class.is_empty() && actual_class == saved_class
}

/// Pure computation of the extended window style to apply in [`NoActivate::apply`].
///
/// Returns `None` if `WS_EX_NOACTIVATE` is already set. Otherwise returns `Some((new_ex, added_appwindow))`,
/// pairing `WS_EX_APPWINDOW` with `WS_EX_NOACTIVATE` in the same `SetWindowLongPtrW` call for normal
/// unowned non-tool windows that lack `WS_EX_APPWINDOW` (e.g. Paint, Snipping Tool, Notepad) so the
/// Windows shell never drops or reorders their taskbar button or removes them from Alt+Tab.
pub fn compute_no_activate_exstyle(ex: isize, has_owner: bool) -> Option<(isize, bool)> {
    let bits = ex as u32;
    if (bits & WS_EX_NOACTIVATE) != 0 {
        return None;
    }
    let add_appwindow = (bits & WS_EX_APPWINDOW) == 0 && (bits & WS_EX_TOOLWINDOW) == 0 && !has_owner;
    let added_mask = WS_EX_NOACTIVATE | if add_appwindow { WS_EX_APPWINDOW } else { 0 };
    Some((ex | added_mask as isize, add_appwindow))
}

/// Pure computation of the extended window style to restore when releasing [`NoActivate`].
/// Clears `WS_EX_NOACTIVATE` and (when `added_appwindow` is true) `WS_EX_APPWINDOW` atomically so
/// `WS_EX_NOACTIVATE` is never left set without `WS_EX_APPWINDOW` and the original exstyle is restored.
pub fn restore_no_activate_exstyle(current: isize, added_appwindow: bool) -> Option<isize> {
    let clear_mask = WS_EX_NOACTIVATE | if added_appwindow { WS_EX_APPWINDOW } else { 0 };
    if (current as u32 & clear_mask) == 0 {
        return None;
    }
    Some(current & !(clear_mask as isize))
}

/// Windows that have `WS_EX_NOACTIVATE` from deskcrew right now, with their process ids, class names,
/// and whether deskcrew also paired `WS_EX_APPWINDOW` to preserve their taskbar/Alt+Tab entry.
static NO_ACTIVATE: std::sync::Mutex<Vec<(Hwnd, u32, String, bool)>> = std::sync::Mutex::new(Vec::new());

fn no_activate_file() -> std::path::PathBuf {
    std::env::var_os("USERPROFILE").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir).join(".deskcrew").join("noactivate.txt")
}

/// One `hwnd pid class_hex added_appwindow` line per window that has the bit from deskcrew.
fn no_activate_lines(held: &[(Hwnd, u32, String, bool)]) -> String {
    held.iter()
        .map(|(hwnd, pid, cls, added_appwindow)| format!("{hwnd} {pid} {} {}\n", encode_hex(cls), u8::from(*added_appwindow)))
        .collect()
}

fn parse_no_activate(text: &str) -> Vec<(Hwnd, u32, String, bool)> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let hwnd = words.next()?.parse::<Hwnd>().ok()?;
            let pid = words.next()?.parse::<u32>().ok()?;
            let cls = decode_hex(words.next()?)?;
            let added_appwindow = match words.next() {
                None => false,
                Some("0") => false,
                Some("1") => true,
                Some(_) => return None,
            };
            (hwnd > 0 && !cls.is_empty() && words.next().is_none()).then_some((hwnd, pid, cls, added_appwindow))
        })
        .collect()
}

fn save_no_activate(held: &[(Hwnd, u32, String, bool)]) {
    let file = no_activate_file();
    if held.is_empty() {
        let _ = std::fs::remove_file(&file);
    } else {
        let _ = write_file_atomic(&file, &no_activate_lines(held));
    }
}

/// Take `WS_EX_NOACTIVATE` (and any paired `WS_EX_APPWINDOW`) off a window, if it still belongs to
/// the same process and window class.
fn clear_no_activate(hwnd: Hwnd, owner: u32, expected_class: &str, added_appwindow: bool) {
    if !recovery_matches_window(owner, expected_class, exists(hwnd), pid(hwnd), &class(hwnd)) {
        return;
    }
    unsafe {
        SetLastError(0);
        let current = GetWindowLongPtrW(raw(hwnd), GWL_EXSTYLE);
        if current == 0 && GetLastError() != 0 {
            return;
        }
        let Some(restored) = restore_no_activate_exstyle(current, added_appwindow) else {
            return;
        };
        SetWindowLongPtrW(raw(hwnd), GWL_EXSTYLE, restored);
        SetWindowPos(raw(hwnd), null_mut(), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
    }
}

/// For the panic hook: give back every window that has the bit from deskcrew. Never blocks.
pub fn release_all_no_activate() {
    if let Ok(mut held) = NO_ACTIVATE.try_lock() {
        for (hwnd, owner, cls, added_appwindow) in held.drain(..) {
            clear_no_activate(hwnd, owner, &cls, added_appwindow);
        }
        save_no_activate(&[]);
    }
}

/// At service start: give back windows left with the bit by a deskcrew that crashed or was killed.
pub fn recover_no_activate() {
    let file = no_activate_file();
    if let Ok(text) = std::fs::read_to_string(&file) {
        for (hwnd, owner, cls, added_appwindow) in parse_no_activate(&text) {
            clear_no_activate(hwnd, owner, &cls, added_appwindow);
        }
    }
    let _ = std::fs::remove_file(&file);
}

impl NoActivate {
    pub fn apply(hwnd: Hwnd) -> Result<NoActivate, String> {
        let root = root_of(hwnd);
        if root == 0 || !is_background(root) {
            return Err("window is not in the background".into());
        }
        let owner = pid(root);
        let class_name = class(root);
        if class_name.is_empty() {
            return Err("could not read window class".into());
        }
        unsafe {
            SetLastError(0);
            let ex = GetWindowLongPtrW(raw(root), GWL_EXSTYLE);
            if ex == 0 && GetLastError() != 0 {
                return Err("could not read window style".into());
            }
            let has_owner = !GetWindow(raw(root), GW_OWNER).is_null();
            let Some((new_ex, added_appwindow)) = compute_no_activate_exstyle(ex, has_owner) else {
                return Ok(NoActivate { hwnd: root, applied: false });
            };
            // Listed before the bits are set, so a crash between the two still gets them cleared.
            {
                let mut held = NO_ACTIVATE.lock().unwrap_or_else(|e| e.into_inner());
                held.push((root, owner, class_name, added_appwindow));
                save_no_activate(&held);
            }
            SetLastError(0);
            let prev = SetWindowLongPtrW(raw(root), GWL_EXSTYLE, new_ex);
            if prev == 0 && GetLastError() != 0 {
                forget_no_activate(root);
                return Err("could not apply WS_EX_NOACTIVATE to window".into());
            }
            SetWindowPos(raw(root), null_mut(), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
            Ok(NoActivate { hwnd: root, applied: true })
        }
    }
}

fn forget_no_activate(hwnd: Hwnd) -> Option<(u32, String, bool)> {
    let mut held = NO_ACTIVATE.lock().unwrap_or_else(|e| e.into_inner());
    let at = held.iter().position(|(h, _, _, _)| *h == hwnd)?;
    let (_, owner, cls, added_appwindow) = held.remove(at);
    save_no_activate(&held);
    Some((owner, cls, added_appwindow))
}

impl Drop for NoActivate {
    fn drop(&mut self) {
        if !self.applied {
            return;
        }
        if let Some((owner, cls, added_appwindow)) = forget_no_activate(self.hwnd) {
            clear_no_activate(self.hwnd, owner, &cls, added_appwindow);
        }
    }
}

const GHOST_UNMINIMIZE_WAIT: Duration = Duration::from_millis(300);
const GHOST_UNMINIMIZE_SETTLE: Duration = Duration::from_millis(120);
const GHOST_MOVE_SETTLE: Duration = Duration::from_millis(60);
const GHOST_SHELL_CLASSES: [&str; 5] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "deskcrew"];

/// How long after a real mouse click or pointer activity inside the target rect Ghost-Target waits
/// before raising a covered window.
pub const GHOST_CLICK_SETTLE_MS: u64 = 100;
/// Bounded wait while the person's cursor is active inside the target rect, a mouse button is down,
/// or a click happened within `GHOST_CLICK_SETTLE_MS`.
pub const GHOST_RAISE_MAX_WAIT_MS: u64 = 2000;
/// Extra bounded grace after `GHOST_RAISE_MAX_WAIT_MS` solely to avoid raising on top of a held
/// mouse button or a cursor sitting directly over the pen touchdown pinhole.
pub const GHOST_RAISE_PINHOLE_GRACE_MS: u64 = 200;
/// Half-extent (in pixels) of the temporary `SetWindowRgn` pinhole around the pen touchdown point.
pub const GHOST_PINHOLE_HALF_PX: i32 = 4;
/// Radius around the pen touchdown point avoided during post-timeout grace.
pub const GHOST_PINHOLE_AVOID_PX: i32 = 24;

/// True when `pt` lies inside `(left, top, right, bottom)`.
pub fn point_in_rect(pt: (i32, i32), rect: (i32, i32, i32, i32)) -> bool {
    pt.0 >= rect.0 && pt.0 < rect.2 && pt.1 >= rect.1 && pt.1 < rect.3
}

/// True when `pt` lies within `radius` pixels (Chebyshev distance) of `touchdown`.
pub fn point_near_touchdown(pt: (i32, i32), touchdown: (i32, i32), radius: i32) -> bool {
    let r = radius.max(0) as i64;
    (pt.0 as i64 - touchdown.0 as i64).abs() <= r && (pt.1 as i64 - touchdown.1 as i64).abs() <= r
}

/// Pure helper computing a tiny window-relative `CreateRectRgn` pinhole `(left, top, right, bottom)`
/// around `screen_pt` so clicks anywhere else inside the raised alpha=1 target pass straight through
/// to the person's window below. Returns `None` if `screen_pt` is outside `win_rect`.
pub fn compute_pinhole_rgn_rect(
    win_rect: (i32, i32, i32, i32),
    screen_pt: (i32, i32),
    dpi_scale: f32,
    half_px: i32,
) -> Option<(i32, i32, i32, i32)> {
    let win_w = win_rect.2.saturating_sub(win_rect.0);
    let win_h = win_rect.3.saturating_sub(win_rect.1);
    if win_w <= 0 || win_h <= 0 {
        return None;
    }
    let scale = if dpi_scale.is_finite() && dpi_scale > 0.0 { dpi_scale } else { 1.0 };
    let rx = ((screen_pt.0 as i64 - win_rect.0 as i64) as f32 / scale).round() as i32;
    let ry = ((screen_pt.1 as i64 - win_rect.1 as i64) as f32 / scale).round() as i32;
    let rw = ((win_w as f32) / scale).ceil().max(1.0) as i32;
    let rh = ((win_h as f32) / scale).ceil().max(1.0) as i32;
    if rx < 0 || ry < 0 || rx >= rw || ry >= rh {
        return None;
    }
    let h = half_px.max(1);
    let l = (rx - h).max(0);
    let t = (ry - h).max(0);
    let r = (rx + h + 1).min(rw);
    let b = (ry + h + 1).min(rh);
    (r > l && b > t).then_some((l, t, r, b))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GhostRaiseGateDecision {
    RaiseNow,
    Wait,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GhostRaiseObservation {
    pub elapsed_ms: u64,
    pub cursor: Option<(i32, i32)>,
    pub target_rect: (i32, i32, i32, i32),
    pub touchdown: (i32, i32),
    pub mouse_button_down: bool,
    pub mouse_button_edge: bool,
}

/// Pure bounded state machine deciding when Ghost-Target may raise `HWND_TOPMOST` without
/// absorbing the person's clicks or drags inside the covered target's rect.
#[derive(Clone, Copy, Debug)]
pub struct GhostRaiseGate {
    max_wait_ms: u64,
    pinhole_grace_ms: u64,
    click_settle_ms: u64,
    pinhole_avoid_px: i32,
    last_cursor: Option<(i32, i32)>,
    last_click_ms: Option<u64>,
    initial_click_age_ms: Option<u64>,
    last_in_rect_ms: Option<u64>,
    last_move_ms: Option<u64>,
    initialized: bool,
}

impl GhostRaiseGate {
    pub fn new(initial_click_age_ms: Option<u64>) -> Self {
        Self::with_bounds(
            GHOST_RAISE_MAX_WAIT_MS,
            GHOST_RAISE_PINHOLE_GRACE_MS,
            GHOST_CLICK_SETTLE_MS,
            GHOST_PINHOLE_AVOID_PX,
            initial_click_age_ms,
        )
    }

    pub fn with_bounds(
        max_wait_ms: u64,
        pinhole_grace_ms: u64,
        click_settle_ms: u64,
        pinhole_avoid_px: i32,
        initial_click_age_ms: Option<u64>,
    ) -> Self {
        Self {
            max_wait_ms,
            pinhole_grace_ms,
            click_settle_ms,
            pinhole_avoid_px,
            last_cursor: None,
            last_click_ms: None,
            initial_click_age_ms: initial_click_age_ms.filter(|&age| age < click_settle_ms),
            last_in_rect_ms: None,
            last_move_ms: None,
            initialized: false,
        }
    }

    pub fn step(&mut self, obs: GhostRaiseObservation) -> GhostRaiseGateDecision {
        let in_rect = obs.cursor.is_some_and(|pt| point_in_rect(pt, obs.target_rect));
        let near_pinhole = obs.cursor.is_some_and(|pt| point_near_touchdown(pt, obs.touchdown, self.pinhole_avoid_px));
        if !self.initialized {
            self.initialized = true;
            self.last_cursor = obs.cursor;
            if obs.mouse_button_down || obs.mouse_button_edge {
                self.last_click_ms = Some(obs.elapsed_ms);
                self.initial_click_age_ms = None;
            }
            if in_rect {
                self.last_in_rect_ms = Some(obs.elapsed_ms);
            }
        } else {
            let cursor_moved = obs.cursor.is_some() && self.last_cursor.is_some() && obs.cursor != self.last_cursor;
            self.last_cursor = obs.cursor;
            if cursor_moved {
                self.last_move_ms = Some(obs.elapsed_ms);
            }
            if obs.mouse_button_down || obs.mouse_button_edge {
                self.last_click_ms = Some(obs.elapsed_ms);
                self.initial_click_age_ms = None;
            }
            if !in_rect {
                self.last_in_rect_ms = None;
            } else if cursor_moved || self.last_in_rect_ms.is_none() {
                self.last_in_rect_ms = Some(obs.elapsed_ms);
            }
        }

        let recent_click = self
            .last_click_ms
            .is_some_and(|at| obs.elapsed_ms.saturating_sub(at) < self.click_settle_ms)
            || self
                .initial_click_age_ms
                .is_some_and(|age| age.saturating_add(obs.elapsed_ms) < self.click_settle_ms);
        let recent_move = self
            .last_move_ms
            .is_some_and(|at| obs.elapsed_ms.saturating_sub(at) < self.click_settle_ms);
        let active_in_rect =
            in_rect && self.last_in_rect_ms.is_some_and(|at| obs.elapsed_ms.saturating_sub(at) < self.click_settle_ms);

        if obs.elapsed_ms < self.max_wait_ms {
            if obs.mouse_button_down || recent_click || recent_move || active_in_rect {
                GhostRaiseGateDecision::Wait
            } else {
                GhostRaiseGateDecision::RaiseNow
            }
        } else if obs.elapsed_ms < self.max_wait_ms.saturating_add(self.pinhole_grace_ms) {
            if obs.mouse_button_down || near_pinhole {
                GhostRaiseGateDecision::Wait
            } else {
                GhostRaiseGateDecision::RaiseNow
            }
        } else {
            GhostRaiseGateDecision::RaiseNow
        }
    }
}

fn poll_mouse_buttons_all() -> (bool, bool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
    };
    let mut down = false;
    let mut edge = false;
    for vk in [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2] {
        let state = unsafe { GetAsyncKeyState(vk as i32) } as u16;
        down |= (state & 0x8000) != 0;
        edge |= (state & 0x0001) != 0;
    }
    (down, edge)
}

/// Clear `GetAsyncKeyState` mouse button edges produced by deskcrew's own synthetic pen stroke so
/// the next stroke's pre-raise gate only reacts to real mouse clicks from the person.
pub fn drain_mouse_button_edges() {
    let _ = poll_mouse_buttons_all();
}

/// Forget presses of Alt and the Windows key that are no sign of a switch: an agent's own, or those
/// of the stop keys. True while one is still down.
pub fn drain_switch_key_edges() -> bool {
    poll_switch_key_bits_only().0
}

fn has_custom_window_region(hwnd: Hwnd) -> bool {
    unsafe {
        let probe = CreateRectRgn(0, 0, 1, 1);
        if probe.is_null() {
            return true;
        }
        let kind = GetWindowRgn(raw(hwnd), probe);
        DeleteObject(probe);
        // GetWindowRgn returns ERROR (0) when the window has no custom region.
        kind != 0
    }
}

fn clear_window_region(hwnd: Hwnd, redraw: bool) {
    unsafe {
        SetWindowRgn(raw(hwnd), null_mut(), i32::from(redraw));
    }
}

pub fn is_topmost(hwnd: Hwnd) -> bool {
    hwnd != 0 && (unsafe { GetWindowLongPtrW(raw(hwnd), GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST) != 0
}

/// Marker stored in [`GhostSaved::orig_layered_flags`] for a window that draws its own per-pixel
/// alpha with `UpdateLayeredWindow` (`WS_EX_LAYERED` where `GetLayeredWindowAttributes` fails).
/// Such a window is never given `SetLayeredWindowAttributes` (that would drop its bitmap and
/// cannot be undone), so Ghost-Target only uses its pinhole region and brief topmost on it.
const GHOST_ULW_FLAGS: u32 = u32::MAX;

/// Pure rule for the windows Ghost-Target handles without hiding them with alpha: a window that
/// draws its own per-pixel alpha can only be raised on-screen, never parked invisibly, so it
/// cannot be un-minimized or moved for a stroke.
pub fn ghost_ulw_allowed(minimized: bool) -> bool {
    !minimized
}

/// True if `hwnd`'s top-level window can safely use Ghost-Target (`WS_EX_LAYERED` alpha=1 +
/// `WS_EX_NOACTIVATE` + temporary `HWND_TOPMOST`).
///
/// Skips shell windows. A UWP `ApplicationFrameWindow` is raised like any other window: pen input
/// hits the frame's input sink and is routed to the hosted CoreWindow. A window that uses
/// `UpdateLayeredWindow` is allowed only while it is not minimized, and its layered attributes are
/// never touched (see [`GHOST_ULW_FLAGS`]).
pub fn can_ghost_target(hwnd: Hwnd) -> bool {
    let root = root_of(hwnd);
    if root == 0 || !exists(root) {
        return false;
    }
    let name = class(root);
    if name.is_empty() || GHOST_SHELL_CLASSES.contains(&name.as_str()) {
        return false;
    }
    unsafe {
        SetLastError(0);
        let ex = GetWindowLongPtrW(raw(root), GWL_EXSTYLE);
        if ex == 0 && GetLastError() != 0 {
            return false;
        }
        if (ex as u32 & WS_EX_LAYERED) != 0 {
            let mut key = 0u32;
            let mut alpha = 0u8;
            let mut flags = 0u32;
            if GetLayeredWindowAttributes(raw(root), &mut key, &mut alpha, &mut flags) == 0 && !ghost_ulw_allowed(minimized(root)) {
                return false;
            }
        }
    }
    true
}

/// Saved window state for [`GhostTarget`], persisted atomically to `~/.deskcrew/ghost.txt` before
/// mutating the window so panics (`panic = "abort"` in release) and process kills can restore everything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhostSaved {
    pub hwnd: Hwnd,
    pub owner_pid: u32,
    pub class_name: String,
    pub orig_exstyle: isize,
    pub had_layered: bool,
    pub orig_key: u32,
    pub orig_alpha: u8,
    pub orig_layered_flags: u32,
    pub orig_transitions_disabled: bool,
    pub z_anchors: Vec<Hwnd>,
    pub was_topmost: bool,
    pub was_minimized: bool,
    pub unminimized: bool,
    pub moved: bool,
    pub raised: bool,
    pub orig_rect: (i32, i32, i32, i32),
    pub orig_placement_flags: u32,
    pub orig_placement_show: u32,
    pub orig_min_pos: (i32, i32),
    pub orig_max_pos: (i32, i32),
    pub orig_normal_rect: (i32, i32, i32, i32),
    pub has_rgn: bool,
}

static GHOST_TARGETS: std::sync::Mutex<Vec<GhostSaved>> = std::sync::Mutex::new(Vec::new());

fn ghost_file() -> std::path::PathBuf {
    std::env::var_os("USERPROFILE").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir).join(".deskcrew").join("ghost.txt")
}

fn format_anchors(anchors: &[Hwnd]) -> String {
    if anchors.is_empty() {
        return "-".into();
    }
    anchors.iter().map(ToString::to_string).collect::<Vec<_>>().join(",")
}

fn parse_anchors(word: &str) -> Option<Vec<Hwnd>> {
    if word == "-" {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for part in word.split(',') {
        let hwnd = part.parse::<Hwnd>().ok()?;
        if hwnd <= 0 {
            return None;
        }
        out.push(hwnd);
    }
    (!out.is_empty()).then_some(out)
}

/// Serialize active ghost targets, one space-separated record per line.
pub fn ghost_lines(held: &[GhostSaved]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for s in held {
        let _ = writeln!(
            out,
            "{} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
            s.hwnd,
            s.owner_pid,
            encode_hex(&s.class_name),
            s.orig_exstyle,
            u8::from(s.had_layered),
            s.orig_key,
            s.orig_alpha,
            s.orig_layered_flags,
            u8::from(s.orig_transitions_disabled),
            format_anchors(&s.z_anchors),
            u8::from(s.was_topmost),
            u8::from(s.was_minimized),
            u8::from(s.unminimized),
            u8::from(s.moved),
            u8::from(s.raised),
            s.orig_rect.0,
            s.orig_rect.1,
            s.orig_rect.2,
            s.orig_rect.3,
            s.orig_placement_flags,
            s.orig_placement_show,
            s.orig_min_pos.0,
            s.orig_min_pos.1,
            s.orig_max_pos.0,
            s.orig_max_pos.1,
            s.orig_normal_rect.0,
            s.orig_normal_rect.1,
            s.orig_normal_rect.2,
            s.orig_normal_rect.3,
            u8::from(s.has_rgn),
        );
    }
    out
}

fn parse_bool_digit(word: &str) -> Option<bool> {
    match word {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// Parse persisted ghost target records, ignoring malformed or trailing-garbage lines.
pub fn parse_ghost(text: &str) -> Vec<GhostSaved> {
    text.lines()
        .filter_map(|line| {
            let mut w = line.split_whitespace();
            let hwnd = w.next()?.parse::<Hwnd>().ok()?;
            let owner_pid = w.next()?.parse::<u32>().ok()?;
            let class_name = decode_hex(w.next()?)?;
            let orig_exstyle = w.next()?.parse::<isize>().ok()?;
            let had_layered = parse_bool_digit(w.next()?)?;
            let orig_key = w.next()?.parse::<u32>().ok()?;
            let orig_alpha = w.next()?.parse::<u8>().ok()?;
            let orig_layered_flags = w.next()?.parse::<u32>().ok()?;
            let orig_transitions_disabled = parse_bool_digit(w.next()?)?;
            let z_anchors = parse_anchors(w.next()?)?;
            let was_topmost = parse_bool_digit(w.next()?)?;
            let was_minimized = parse_bool_digit(w.next()?)?;
            let unminimized = parse_bool_digit(w.next()?)?;
            let moved = parse_bool_digit(w.next()?)?;
            let raised = parse_bool_digit(w.next()?)?;
            let orig_rect = (
                w.next()?.parse::<i32>().ok()?,
                w.next()?.parse::<i32>().ok()?,
                w.next()?.parse::<i32>().ok()?,
                w.next()?.parse::<i32>().ok()?,
            );
            let orig_placement_flags = w.next()?.parse::<u32>().ok()?;
            let orig_placement_show = w.next()?.parse::<u32>().ok()?;
            let orig_min_pos = (w.next()?.parse::<i32>().ok()?, w.next()?.parse::<i32>().ok()?);
            let orig_max_pos = (w.next()?.parse::<i32>().ok()?, w.next()?.parse::<i32>().ok()?);
            let orig_normal_rect = (
                w.next()?.parse::<i32>().ok()?,
                w.next()?.parse::<i32>().ok()?,
                w.next()?.parse::<i32>().ok()?,
                w.next()?.parse::<i32>().ok()?,
            );
            let has_rgn = match w.next() {
                None => false,
                Some(word) => parse_bool_digit(word)?,
            };
            (hwnd > 0 && !class_name.is_empty() && w.next().is_none()).then_some(GhostSaved {
                hwnd,
                owner_pid,
                class_name,
                orig_exstyle,
                had_layered,
                orig_key,
                orig_alpha,
                orig_layered_flags,
                orig_transitions_disabled,
                z_anchors,
                was_topmost,
                was_minimized,
                unminimized,
                moved,
                raised,
                orig_rect,
                orig_placement_flags,
                orig_placement_show,
                orig_min_pos,
                orig_max_pos,
                orig_normal_rect,
                has_rgn,
            })
        })
        .collect()
}

fn save_ghost_targets(held: &[GhostSaved]) {
    let file = ghost_file();
    if held.is_empty() {
        let _ = std::fs::remove_file(&file);
    } else {
        let _ = write_file_atomic(&file, &ghost_lines(held));
    }
}

/// Compute the restored `GWL_EXSTYLE` value from the current style and saved original style,
/// modifying only `WS_EX_LAYERED` (and `WS_EX_NOACTIVATE | WS_EX_APPWINDOW` when
/// `include_noactivate` is true) so unrelated style changes made by the app are preserved.
pub fn restored_exstyle(current: isize, orig: isize, include_noactivate: bool) -> isize {
    let mask = if include_noactivate { WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_APPWINDOW } else { WS_EX_LAYERED } as isize;
    (current & !mask) | (orig & mask)
}

/// Pure geometry helper: compute `(dx, dy)` translation to bring all `points` (and ideally
/// `win_rect`) onto a monitor so `InjectSyntheticPointerInput` does not clamp or drop off-screen
/// coordinates. Returns `Some((0, 0))` when every point is already on some monitor, `Some((dx, dy))`
/// when a translation brings all points on-screen, or `None` when the points cannot fit on screen.
pub fn compute_on_screen_shift(
    win_rect: (i32, i32, i32, i32),
    points: &[(i32, i32)],
    monitors: &[(i32, i32, i32, i32, bool)],
    preferred_monitor: Option<(i32, i32, i32, i32)>,
) -> Option<(i32, i32)> {
    if points.is_empty() {
        return Some((0, 0));
    }
    let on_any = |x: i64, y: i64| -> bool {
        monitors
            .iter()
            .any(|&(mx, my, mw, mh, _)| mw > 0 && mh > 0 && x >= mx as i64 && y >= my as i64 && x < mx as i64 + mw as i64 && y < my as i64 + mh as i64)
    };
    if points.iter().all(|&(px, py)| on_any(px as i64, py as i64)) {
        return Some((0, 0));
    }
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (i64::MAX, i64::MIN, i64::MAX, i64::MIN);
    for &(px, py) in points {
        let (x, y) = (px as i64, py as i64);
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let span_w = max_x - min_x + 1;
    let span_h = max_y - min_y + 1;

    let mut candidates: Vec<(i64, i64, i64, i64)> = Vec::new();
    let mut push_unique = |m: (i32, i32, i32, i32)| {
        if m.2 > 0 && m.3 > 0 {
            let cand = (m.0 as i64, m.1 as i64, m.2 as i64, m.3 as i64);
            if !candidates.contains(&cand) {
                candidates.push(cand);
            }
        }
    };
    if let Some(pref) = preferred_monitor {
        push_unique(pref);
    }
    for &(mx, my, mw, mh, primary) in monitors {
        if primary {
            push_unique((mx, my, mw, mh));
        }
    }
    for &(mx, my, mw, mh, primary) in monitors {
        if !primary {
            push_unique((mx, my, mw, mh));
        }
    }

    let (wl, wt, wr, wb) = (win_rect.0 as i64, win_rect.1 as i64, win_rect.2 as i64, win_rect.3 as i64);
    let (win_w, win_h) = (wr - wl, wb - wt);

    for (mx, my, mw, mh) in candidates {
        if span_w <= mw && span_h <= mh {
            // Prefer moving the entire window cleanly onto the monitor when it fits and keeps all
            // target points inside the monitor.
            if win_w > 0 && win_h > 0 && win_w <= mw && win_h <= mh {
                let wdx = if wl < mx {
                    mx - wl
                } else if wr > mx + mw {
                    (mx + mw) - wr
                } else {
                    0
                };
                let wdy = if wt < my {
                    my - wt
                } else if wb > my + mh {
                    (my + mh) - wb
                } else {
                    0
                };
                if min_x + wdx >= mx && max_x + wdx < mx + mw && min_y + wdy >= my && max_y + wdy < my + mh {
                    return Some((i32::try_from(wdx).ok()?, i32::try_from(wdy).ok()?));
                }
            }
            let margin_x = ((mw - span_w) / 2).min(8);
            let margin_y = ((mh - span_h) / 2).min(8);
            let dx = if min_x < mx + margin_x {
                (mx + margin_x) - min_x
            } else if max_x > mx + mw - 1 - margin_x {
                (mx + mw - 1 - margin_x) - max_x
            } else {
                0
            };
            let dy = if min_y < my + margin_y {
                (my + margin_y) - min_y
            } else if max_y > my + mh - 1 - margin_y {
                (my + mh - 1 - margin_y) - max_y
            } else {
                0
            };
            if points.iter().all(|&(px, py)| on_any(px as i64 + dx, py as i64 + dy)) {
                return Some((i32::try_from(dx).ok()?, i32::try_from(dy).ok()?));
            }
        }
    }

    // Multi-monitor span fallback: shift into the bounding box of all monitors if every point lands on one.
    let valid: Vec<_> = monitors.iter().copied().filter(|m| m.2 > 0 && m.3 > 0).collect();
    if valid.is_empty() {
        return None;
    }
    let vleft = valid.iter().map(|m| m.0 as i64).min()?;
    let vtop = valid.iter().map(|m| m.1 as i64).min()?;
    let vright = valid.iter().map(|m| m.0 as i64 + m.2 as i64).max()?;
    let vbottom = valid.iter().map(|m| m.1 as i64 + m.3 as i64).max()?;
    let dx = if min_x < vleft {
        vleft - min_x
    } else if max_x >= vright {
        (vright - 1) - max_x
    } else {
        0
    };
    let dy = if min_y < vtop {
        vtop - min_y
    } else if max_y >= vbottom {
        (vbottom - 1) - max_y
    } else {
        0
    };
    if points.iter().all(|&(px, py)| on_any(px as i64 + dx, py as i64 + dy)) {
        Some((i32::try_from(dx).ok()?, i32::try_from(dy).ok()?))
    } else {
        None
    }
}

fn is_owned_by(hwnd: Hwnd, owner: Hwnd) -> bool {
    let mut at = unsafe { GetWindow(raw(hwnd), GW_OWNER) } as Hwnd;
    for _ in 0..8 {
        if at == 0 {
            return false;
        }
        if at == owner {
            return true;
        }
        let next = unsafe { GetWindow(raw(at), GW_OWNER) } as Hwnd;
        if next == at {
            return false;
        }
        at = next;
    }
    false
}

/// Snapshot of a window encountered while walking `GW_HWNDPREV` above a target window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZOrderSibling {
    pub hwnd: Hwnd,
    pub pid: u32,
    pub owned_by_root: bool,
    pub visible: bool,
    pub topmost: bool,
}

const MAX_Z_ORDER_ANCHORS: usize = 64;

/// Pure selection of Z-order anchor candidates above a target window, given `GW_HWNDPREV` order
/// (nearest-above first). Skips deskcrew's own overlays, invisible helper/IME windows, and windows
/// owned by the target; stops upon crossing the topmost/non-topmost band boundary.
pub fn select_z_order_anchors(siblings_above: &[ZOrderSibling], own_pid: u32, was_topmost: bool) -> Vec<Hwnd> {
    let mut anchors = Vec::new();
    for s in siblings_above {
        if s.hwnd == 0 || s.pid == own_pid || s.owned_by_root || !s.visible {
            continue;
        }
        if s.topmost != was_topmost {
            break;
        }
        anchors.push(s.hwnd);
        if anchors.len() >= MAX_Z_ORDER_ANCHORS {
            break;
        }
    }
    anchors
}

/// Pure decision for restoring `hwnd`'s Z-order after Ghost-Target raised, un-minimized, or moved it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZOrderAction {
    /// Leave Z-order untouched.
    Leave,
    /// Demote out of topmost (`HWND_NOTOPMOST`) only (or return to `HWND_TOP` of non-topmost when
    /// it was originally at the top of its band and temporarily parked at `HWND_BOTTOM`).
    TopOfNonTopmost { demote_first: bool },
    /// Promote back into the topmost band (`HWND_TOPMOST`).
    TopOfTopmost,
    /// Place directly behind `anchor`, optionally demoting or promoting band first.
    Behind { anchor: Hwnd, demote_first: bool, promote_first: bool },
}

/// Pure anchor-choice function for [`restore_z_order`].
///
/// Prefers the nearest surviving valid window from `saved_anchors` (ordered nearest-above first).
/// Never falls back to the current foreground window and never forces `HWND_BOTTOM` when saved
/// anchors are gone: if all saved anchors are gone, fixes only the topmost band if needed, else
/// leaves the window where it is.
pub fn choose_z_order_restore(
    hwnd: Hwnd,
    was_topmost: bool,
    currently_topmost: bool,
    z_touched: bool,
    was_parked_bottom: bool,
    saved_anchors: &[Hwnd],
    mut anchor_valid: impl FnMut(Hwnd) -> bool,
) -> ZOrderAction {
    if !z_touched {
        return ZOrderAction::Leave;
    }
    let demote_first = !was_topmost && currently_topmost;
    let promote_first = was_topmost && !currently_topmost;
    if let Some(&anchor) = saved_anchors.iter().find(|&&cand| cand != 0 && cand != hwnd && anchor_valid(cand)) {
        return ZOrderAction::Behind { anchor, demote_first, promote_first };
    }
    if demote_first {
        ZOrderAction::TopOfNonTopmost { demote_first: true }
    } else if promote_first {
        ZOrderAction::TopOfTopmost
    } else if saved_anchors.is_empty() && was_parked_bottom && !was_topmost {
        ZOrderAction::TopOfNonTopmost { demote_first: false }
    } else {
        ZOrderAction::Leave
    }
}

fn z_order_anchors(root: Hwnd, was_topmost: bool) -> Vec<Hwnd> {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    let me = unsafe { GetCurrentProcessId() };
    let mut siblings = Vec::new();
    let mut at = unsafe { GetWindow(raw(root), GW_HWNDPREV) } as Hwnd;
    let mut kept = 0usize;
    for _ in 0..512 {
        if at == 0 {
            break;
        }
        let s = ZOrderSibling {
            hwnd: at,
            pid: pid(at),
            owned_by_root: is_owned_by(at, root),
            visible: unsafe { IsWindowVisible(raw(at)) != 0 },
            topmost: is_topmost(at),
        };
        let relevant = s.pid != me && !s.owned_by_root && s.visible;
        siblings.push(s);
        if relevant {
            if s.topmost != was_topmost {
                break;
            }
            kept += 1;
            if kept >= MAX_Z_ORDER_ANCHORS {
                break;
            }
        }
        at = unsafe { GetWindow(raw(at), GW_HWNDPREV) } as Hwnd;
    }
    select_z_order_anchors(&siblings, me, was_topmost)
}

fn lower_to_bottom(hwnd: Hwnd) {
    let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING;
    unsafe {
        if is_topmost(hwnd) {
            SetWindowPos(raw(hwnd), HWND_NOTOPMOST, 0, 0, 0, 0, flags);
        }
        SetWindowPos(raw(hwnd), HWND_BOTTOM, 0, 0, 0, 0, flags);
    }
}

fn restore_z_order(hwnd: Hwnd, saved_anchors: &[Hwnd], was_topmost: bool, z_touched: bool, was_parked_bottom: bool) {
    let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING;
    let currently_topmost = is_topmost(hwnd);
    let action = choose_z_order_restore(hwnd, was_topmost, currently_topmost, z_touched, was_parked_bottom, saved_anchors, |cand| {
        exists(cand) && unsafe { IsWindowVisible(raw(cand)) != 0 } && is_topmost(cand) == was_topmost
    });
    unsafe {
        match action {
            ZOrderAction::Leave => {}
            ZOrderAction::TopOfNonTopmost { demote_first } => {
                let target = if demote_first { HWND_NOTOPMOST } else { HWND_TOP };
                SetWindowPos(raw(hwnd), target, 0, 0, 0, 0, flags);
            }
            ZOrderAction::TopOfTopmost => {
                SetWindowPos(raw(hwnd), HWND_TOPMOST, 0, 0, 0, 0, flags);
            }
            ZOrderAction::Behind { anchor, demote_first, promote_first } => {
                if demote_first {
                    SetWindowPos(raw(hwnd), HWND_NOTOPMOST, 0, 0, 0, 0, flags);
                } else if promote_first {
                    SetWindowPos(raw(hwnd), HWND_TOPMOST, 0, 0, 0, 0, flags);
                }
                SetWindowPos(raw(hwnd), raw(anchor), 0, 0, 0, 0, flags);
            }
        }
    }
}

fn read_transitions_disabled(hwnd: Hwnd) -> bool {
    let mut val: i32 = 0;
    let hr = unsafe { DwmGetWindowAttribute(raw(hwnd), DWMWA_TRANSITIONS_FORCEDISABLED as u32, &mut val as *mut i32 as *mut _, size_of::<i32>() as u32) };
    hr == 0 && val != 0
}

fn set_transitions_disabled(hwnd: Hwnd, disabled: bool) {
    let val: i32 = i32::from(disabled);
    unsafe { DwmSetWindowAttribute(raw(hwnd), DWMWA_TRANSITIONS_FORCEDISABLED as u32, &val as *const i32 as *const _, size_of::<i32>() as u32) };
}

fn restore_layered_style(saved: &GhostSaved, include_noactivate: bool) {
    unsafe {
        SetLastError(0);
        let current = GetWindowLongPtrW(raw(saved.hwnd), GWL_EXSTYLE);
        if current == 0 && GetLastError() != 0 {
            return;
        }
        let restored = restored_exstyle(current, saved.orig_exstyle, include_noactivate);
        if saved.had_layered && saved.orig_layered_flags == GHOST_ULW_FLAGS {
            // UpdateLayeredWindow window: only the style bits deskcrew added go; its bitmap stays.
            if restored != current {
                SetWindowLongPtrW(raw(saved.hwnd), GWL_EXSTYLE, restored);
            }
        } else if saved.had_layered {
            if restored != current {
                SetWindowLongPtrW(raw(saved.hwnd), GWL_EXSTYLE, restored);
            }
            SetLayeredWindowAttributes(raw(saved.hwnd), saved.orig_key, saved.orig_alpha, saved.orig_layered_flags);
            SetWindowPos(
                raw(saved.hwnd),
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        } else if restored != current {
            SetWindowLongPtrW(raw(saved.hwnd), GWL_EXSTYLE, restored);
            SetWindowPos(
                raw(saved.hwnd),
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

/// Pure decision for how `GhostTarget::enter` un-minimizes an iconic window without triggering
/// win32k's visible-iconic activation path when `GUITHREADINFO.hwndActive == root`, and without
/// calling `SWP_HIDEWINDOW` (which would drop and reorder the taskbar button).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GhostUnminimizeMode {
    NotMinimized,
    ClearVisibleStyleThenShowNoActivate,
    ShowNoActivateOnly,
}

pub fn choose_ghost_unminimize_mode(was_minimized: bool, has_no_activate: bool) -> GhostUnminimizeMode {
    if !was_minimized {
        GhostUnminimizeMode::NotMinimized
    } else if has_no_activate {
        GhostUnminimizeMode::ClearVisibleStyleThenShowNoActivate
    } else {
        GhostUnminimizeMode::ShowNoActivateOnly
    }
}

/// Clear `WS_VISIBLE` directly in `GWL_STYLE` without calling `SetWindowPos(SWP_HIDEWINDOW)`.
/// Unlike `SWP_HIDEWINDOW`, this does not fire `HSHELL_WINDOWDESTROYED` or drop/reorder the
/// window's taskbar button, yet causes the immediately following `ShowWindow(SW_SHOWNOACTIVATE)`
/// to take win32k's hidden-to-visible restore path instead of the visible-iconic path that steals
/// foreground when `GUITHREADINFO.hwndActive == root`.
unsafe fn clear_ws_visible_style(hwnd: Hwnd) {
    unsafe {
        SetLastError(0);
        let style = GetWindowLongPtrW(raw(hwnd), GWL_STYLE);
        if !(style == 0 && GetLastError() != 0) && (style as u32 & WS_VISIBLE) != 0 {
            SetWindowLongPtrW(raw(hwnd), GWL_STYLE, style & !(WS_VISIBLE as isize));
        }
    }
}

/// Pure decision for which window `ITaskbarList::ActivateTab` should highlight on the taskbar
/// after `clear_ws_visible_style` + `ShowWindow(SW_SHOWNOACTIVATE)`.
///
/// When a minimized target holds `GUITHREADINFO.hwndActive == target_root`, that hidden-to-visible
/// restore emits a spurious `HSHELL_WINDOWACTIVATED(target_root)` to Explorer even though
/// `GetForegroundWindow()` never leaves the person's window. Without resyncing Explorer's active
/// tab back to the real foreground window, a subsequent mid-stroke click on `target_root`'s taskbar
/// button makes Explorer think `target_root` is already active and minimize it instead of bringing
/// it forward.
///
/// Returns `None` when the person is inside a shell switcher or has already switched to
/// `target_root`, `Some(0)` when the desktop or no real window is foreground (clearing the active
/// taskbar highlight), and `Some(current_fg_root)` otherwise.
pub fn choose_taskbar_active_tab(
    target_root: Hwnd,
    current_fg_root: Hwnd,
    fg_is_shell: bool,
    fg_is_desktop: bool,
) -> Option<Hwnd> {
    if fg_is_shell || (target_root != 0 && current_fg_root == target_root) {
        return None;
    }
    if fg_is_desktop || current_fg_root == 0 {
        return Some(0);
    }
    Some(current_fg_root)
}

fn activate_taskbar_tab(hwnd: Hwnd) {
    use windows::Win32::Foundation::HWND as WinHWND;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = hr.is_ok();
        if let Ok(list) = CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            && list.HrInit().is_ok()
        {
            let _ = list.ActivateTab(WinHWND(hwnd as *mut _));
        }
        if need_uninit {
            CoUninitialize();
        }
    }
}

/// Resync Explorer's active taskbar tab to the real foreground window after an invisible
/// `clear_ws_visible_style` + `ShowWindow(SW_SHOWNOACTIVATE)` restore. Does not activate or change
/// `GetForegroundWindow()`.
fn sync_taskbar_active_tab(target_root: Hwnd) {
    let fg = foreground();
    let fg_root = root_of(fg);
    let fg_is_shell = is_shell_switch_window(fg);
    let fg_is_desktop = fg_root != 0 && matches!(class(fg_root).as_str(), "Progman" | "WorkerW");
    if let Some(tab) = choose_taskbar_active_tab(target_root, fg_root, fg_is_shell, fg_is_desktop) {
        activate_taskbar_tab(tab);
    }
}

/// Pure cleanup plan for [`GhostTarget::drop`] and crash recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GhostDropPlan {
    pub clear_noactivate_first: bool,
    pub re_minimize: bool,
    pub restore_position: bool,
    pub restore_z_order: bool,
    pub demote_topmost_only: bool,
    pub restore_layered: bool,
}

pub fn choose_ghost_drop_plan(
    was_minimized: bool,
    unminimized: bool,
    moved: bool,
    was_topmost: bool,
    z_touched: bool,
    restore_layered: bool,
    user_adopted: bool,
) -> GhostDropPlan {
    if user_adopted {
        return GhostDropPlan {
            clear_noactivate_first: true,
            re_minimize: false,
            restore_position: false,
            restore_z_order: false,
            demote_topmost_only: !was_topmost,
            restore_layered,
        };
    }
    let re_minimize = was_minimized && unminimized;
    GhostDropPlan {
        clear_noactivate_first: re_minimize,
        re_minimize,
        restore_position: !re_minimize && moved,
        restore_z_order: z_touched,
        demote_topmost_only: false,
        restore_layered,
    }
}

fn restore_ghost_saved_opts(
    saved: &GhostSaved,
    include_noactivate: bool,
    flush: bool,
    z_touched: bool,
    was_parked_bottom: bool,
    restore_layered: bool,
    user_adopted: bool,
) {
    if !recovery_matches_window(saved.owner_pid, &saved.class_name, exists(saved.hwnd), pid(saved.hwnd), &class(saved.hwnd)) {
        return;
    }
    let plan = choose_ghost_drop_plan(
        saved.was_minimized,
        saved.unminimized,
        saved.moved,
        saved.was_topmost,
        z_touched,
        restore_layered,
        user_adopted,
    );
    unsafe {
        // Keep transitions off while reversing position/minimize state so there is no animation.
        set_transitions_disabled(saved.hwnd, true);
        if plan.re_minimize {
            if include_noactivate {
                SetLastError(0);
                let cur = GetWindowLongPtrW(raw(saved.hwnd), GWL_EXSTYLE);
                if !(cur == 0 && GetLastError() != 0) {
                    let mask = (WS_EX_NOACTIVATE | WS_EX_APPWINDOW) as isize;
                    let restored = (cur & !mask) | (saved.orig_exstyle & mask);
                    if restored != cur {
                        SetWindowLongPtrW(raw(saved.hwnd), GWL_EXSTYLE, restored);
                        SetWindowPos(
                            raw(saved.hwnd),
                            null_mut(),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                        );
                    }
                }
            }
            if !saved.was_topmost && is_topmost(saved.hwnd) {
                SetWindowPos(
                    raw(saved.hwnd),
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING,
                );
            }
            if saved.has_rgn {
                clear_window_region(saved.hwnd, false);
            }
            if saved.moved || (saved.orig_placement_flags & WPF_RESTORETOMAXIMIZED) != 0 {
                let mut back: WINDOWPLACEMENT = zeroed();
                back.length = size_of::<WINDOWPLACEMENT>() as u32;
                back.ptMinPosition = POINT { x: saved.orig_min_pos.0, y: saved.orig_min_pos.1 };
                back.ptMaxPosition = POINT { x: saved.orig_max_pos.0, y: saved.orig_max_pos.1 };
                back.rcNormalPosition = RECT {
                    left: saved.orig_normal_rect.0,
                    top: saved.orig_normal_rect.1,
                    right: saved.orig_normal_rect.2,
                    bottom: saved.orig_normal_rect.3,
                };
                if (saved.orig_placement_flags & WPF_RESTORETOMAXIMIZED) != 0 {
                    back.flags = WPF_RESTORETOMAXIMIZED | WPF_SETMINPOSITION;
                    back.showCmd = SW_SHOWMINNOACTIVE as u32;
                    SetWindowPlacement(raw(saved.hwnd), &back);
                } else {
                    // Restore normal rect invisibly first, then minimize with SW_SHOWMINNOACTIVE
                    // so Windows preserves ptMinPosition (-32000, -32000) and flags=0 identically
                    // without sending SWP_HIDEWINDOW (which would drop/reorder the taskbar button).
                    let cleared_vis = minimized(saved.hwnd);
                    if cleared_vis {
                        clear_ws_visible_style(saved.hwnd);
                    }
                    back.flags = 0;
                    back.showCmd = SW_SHOWNOACTIVATE as u32;
                    SetWindowPlacement(raw(saved.hwnd), &back);
                    ShowWindow(raw(saved.hwnd), SW_SHOWMINNOACTIVE);
                    if cleared_vis {
                        sync_taskbar_active_tab(saved.hwnd);
                    }
                }
            } else {
                ShowWindow(raw(saved.hwnd), SW_SHOWMINNOACTIVE);
            }
            if plan.restore_z_order {
                restore_z_order(saved.hwnd, &saved.z_anchors, saved.was_topmost, true, false);
            }
        } else {
            if plan.demote_topmost_only && is_topmost(saved.hwnd) {
                SetWindowPos(
                    raw(saved.hwnd),
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING,
                );
            }
            if plan.restore_position {
                let (l, t, r, b) = saved.orig_rect;
                let (w, h) = ((r - l).max(1), (b - t).max(1));
                SetWindowPos(raw(saved.hwnd), null_mut(), l, t, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                if flush {
                    let _ = DwmFlush();
                }
            }
            if plan.restore_z_order {
                restore_z_order(saved.hwnd, &saved.z_anchors, saved.was_topmost, true, was_parked_bottom);
            }
            if saved.has_rgn {
                clear_window_region(saved.hwnd, true);
            }
        }
        if plan.restore_layered || include_noactivate {
            restore_layered_style(saved, include_noactivate);
        }
        set_transitions_disabled(saved.hwnd, saved.orig_transitions_disabled);
    }
}

fn restore_ghost_saved(saved: &GhostSaved, include_noactivate: bool, flush: bool) {
    let z_touched = saved.raised || saved.unminimized || saved.moved;
    let was_parked_bottom = saved.unminimized || saved.moved;
    restore_ghost_saved_opts(saved, include_noactivate, flush, z_touched, was_parked_bottom, true, false);
}

/// For the panic hook: restore every active Ghost-Target window without blocking.
pub fn release_all_ghost_targets() {
    if let Ok(mut held) = GHOST_TARGETS.try_lock() {
        for saved in held.drain(..) {
            restore_ghost_saved(&saved, true, false);
        }
        save_ghost_targets(&[]);
    }
}

/// At service start (only by the singleton service): restore any windows left ghosted by a
/// deskcrew that crashed or was killed.
pub fn recover_ghost_targets() {
    let file = ghost_file();
    if let Ok(text) = std::fs::read_to_string(&file) {
        for saved in parse_ghost(&text) {
            restore_ghost_saved(&saved, true, false);
        }
    }
    let _ = std::fs::remove_file(&file);
}

fn forget_ghost_target(hwnd: Hwnd) -> Option<GhostSaved> {
    let mut held = GHOST_TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    let at = held.iter().position(|s| s.hwnd == hwnd)?;
    let saved = held.remove(at);
    save_ghost_targets(&held);
    Some(saved)
}

fn update_ghost_flags(hwnd: Hwnd, persist: bool, f: impl FnOnce(&mut GhostSaved) -> bool) {
    let mut held = GHOST_TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = held.iter_mut().find(|s| s.hwnd == hwnd)
        && f(entry)
        && persist
    {
        save_ghost_targets(&held);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GhostRaiseError {
    /// An elevated/UIAccess `WS_EX_TOPMOST` window sits above our target at the pointer spot.
    BlockedByTopmost,
    /// Raising topmost still left another window covering the spot.
    NotHit,
}

/// RAII guard for the "Ghost-Target" synthetic pen route: keeps on-screen windows visible except
/// while briefly raised (`WS_EX_LAYERED` alpha=1 + `HWND_TOPMOST` across pen `POINTER_DOWN`),
/// parks un-minimized or moved windows invisibly at `HWND_BOTTOM` until `POINTER_DOWN`, prevents
/// activation (`NoActivate`), disables DWM transitions, and restores every changed attribute on
/// drop (and on panic/restart).
pub struct GhostTarget {
    saved: GhostSaved,
    invisible: bool,
    raised: bool,
    has_rgn: bool,
    parked_bottom: bool,
    layered_dirty: bool,
    user_adopted: bool,
    /// Tight `LockSetForegroundWindow(LSFW_LOCK)` guard held only across `raise_topmost`..`lower_back`.
    down_fg_lock: Option<ForegroundLock>,
    // Declared after `saved` so `GhostTarget::drop` restores layered/z-order/placement/minimized
    // while `WS_EX_NOACTIVATE` is still active, and then `_no_activate` clears `WS_EX_NOACTIVATE`.
    _no_activate: Option<NoActivate>,
}

impl GhostTarget {
    pub fn enter(hwnd: Hwnd) -> Result<GhostTarget, String> {
        let root = root_of(hwnd);
        if !can_ghost_target(root) {
            return Err("window cannot use ghost pen route".into());
        }
        let owner_pid = pid(root);
        let class_name = class(root);
        if class_name.is_empty() {
            return Err("could not read window class".into());
        }
        let (orig_exstyle, had_layered, orig_key, orig_alpha, orig_layered_flags) = unsafe {
            SetLastError(0);
            let ex = GetWindowLongPtrW(raw(root), GWL_EXSTYLE);
            if ex == 0 && GetLastError() != 0 {
                return Err("could not read window style".into());
            }
            let layered = (ex as u32 & WS_EX_LAYERED) != 0;
            let (mut key, mut alpha, mut flags) = (0u32, 255u8, 0u32);
            if layered && GetLayeredWindowAttributes(raw(root), &mut key, &mut alpha, &mut flags) == 0 {
                if !ghost_ulw_allowed(minimized(root)) {
                    return Err("window uses UpdateLayeredWindow".into());
                }
                (key, alpha, flags) = (0, 255, GHOST_ULW_FLAGS);
            }
            (ex, layered, key, alpha, flags)
        };
        let was_topmost = (orig_exstyle as u32 & WS_EX_TOPMOST) != 0;
        let was_minimized = minimized(root);
        let orig_transitions_disabled = read_transitions_disabled(root);
        let z_anchors = z_order_anchors(root, was_topmost);
        let mut rect: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(raw(root), &mut rect) } == 0 {
            return Err("could not read window rectangle".into());
        }
        let mut wp: WINDOWPLACEMENT = unsafe { zeroed() };
        wp.length = size_of::<WINDOWPLACEMENT>() as u32;
        if unsafe { GetWindowPlacement(raw(root), &mut wp) } == 0 {
            return Err("could not read window placement".into());
        }
        let saved = GhostSaved {
            hwnd: root,
            owner_pid,
            class_name,
            orig_exstyle,
            had_layered,
            orig_key,
            orig_alpha,
            orig_layered_flags,
            orig_transitions_disabled,
            z_anchors,
            was_topmost,
            was_minimized,
            unminimized: false,
            moved: false,
            raised: false,
            orig_rect: (rect.left, rect.top, rect.right, rect.bottom),
            orig_placement_flags: wp.flags,
            orig_placement_show: wp.showCmd,
            orig_min_pos: (wp.ptMinPosition.x, wp.ptMinPosition.y),
            orig_max_pos: (wp.ptMaxPosition.x, wp.ptMaxPosition.y),
            orig_normal_rect: (wp.rcNormalPosition.left, wp.rcNormalPosition.top, wp.rcNormalPosition.right, wp.rcNormalPosition.bottom),
            has_rgn: false,
        };

        // Persist before mutating anything on the window so crashes/kills always recover it.
        {
            let mut held = GHOST_TARGETS.lock().unwrap_or_else(|e| e.into_inner());
            held.retain(|s| s.hwnd != root);
            held.push(saved.clone());
            save_ghost_targets(&held);
        }

        let no_activate = if is_background(root) {
            match NoActivate::apply(root) {
                Ok(guard) => Some(guard),
                Err(err) => {
                    let _ = forget_ghost_target(root);
                    return Err(err);
                }
            }
        } else {
            None
        };

        let mut ghost = GhostTarget {
            saved,
            invisible: false,
            raised: false,
            has_rgn: false,
            parked_bottom: false,
            layered_dirty: false,
            user_adopted: false,
            down_fg_lock: None,
            _no_activate: no_activate,
        };

        set_transitions_disabled(root, true);
        let unmin_mode = choose_ghost_unminimize_mode(ghost.saved.was_minimized, ghost._no_activate.is_some());
        if unmin_mode != GhostUnminimizeMode::NotMinimized {
            let _unmin_fg_lock = ForegroundLock::try_take();
            ghost.make_invisible()?;
            ghost.saved.unminimized = true;
            update_ghost_flags(root, true, |e| {
                let changed = !e.unminimized;
                e.unminimized = true;
                changed
            });
            unsafe {
                let clear_vis = unmin_mode == GhostUnminimizeMode::ClearVisibleStyleThenShowNoActivate;
                if clear_vis {
                    clear_ws_visible_style(root);
                }
                ShowWindow(raw(root), SW_SHOWNOACTIVATE);
                // Lower immediately so the un-minimized ghost never sits at the top swallowing clicks.
                lower_to_bottom(root);
                let deadline = Instant::now() + GHOST_UNMINIMIZE_WAIT;
                while minimized(root) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                if minimized(root) {
                    if clear_vis {
                        sync_taskbar_active_tab(root);
                    }
                    return Err("could not un-minimize window for ghost pen".into());
                }
                lower_to_bottom(root);
                if clear_vis {
                    // Resync Explorer's active taskbar tab immediately and again after settle so
                    // any async HSHELL_WINDOWACTIVATED from clear_ws_visible_style + ShowWindow
                    // cannot leave Explorer thinking the target is active and minimizing on click.
                    sync_taskbar_active_tab(root);
                }
                ghost.parked_bottom = true;
                thread::sleep(GHOST_UNMINIMIZE_SETTLE);
                if clear_vis {
                    sync_taskbar_active_tab(root);
                }
                let _ = DwmFlush();
            }
        }
        Ok(ghost)
    }

    fn make_invisible(&mut self) -> Result<(), String> {
        if self.invisible {
            return Ok(());
        }
        if self.saved.orig_layered_flags == GHOST_ULW_FLAGS {
            // Per-pixel-alpha window: nothing to hide it with, so it stays as drawn.
            self.invisible = true;
            return Ok(());
        }
        let root = self.saved.hwnd;
        unsafe {
            SetLastError(0);
            let cur_ex = GetWindowLongPtrW(raw(root), GWL_EXSTYLE);
            if cur_ex == 0 && GetLastError() != 0 {
                return Err("could not read window style".into());
            }
            if (cur_ex as u32 & WS_EX_LAYERED) == 0 {
                SetLastError(0);
                let prev = SetWindowLongPtrW(raw(root), GWL_EXSTYLE, cur_ex | WS_EX_LAYERED as isize);
                if prev == 0 && GetLastError() != 0 {
                    return Err("could not apply WS_EX_LAYERED to window".into());
                }
                self.layered_dirty = true;
            }
            if SetLayeredWindowAttributes(raw(root), 0, 1, LWA_ALPHA) == 0 {
                return Err("could not set layered window alpha".into());
            }
            self.layered_dirty = true;
            self.invisible = true;
            let _ = DwmFlush();
        }
        Ok(())
    }

    fn restore_visible(&mut self) {
        if !self.invisible {
            return;
        }
        restore_layered_style(&self.saved, false);
        self.invisible = false;
        self.layered_dirty = false;
    }

    /// Ensure every point in `points` lies inside monitor bounds, temporarily shifting the window
    /// on-screen (`SWP_NOACTIVATE` + `HWND_BOTTOM`) at alpha=1 if needed. Returns the actual
    /// `(dx, dy)` delta applied to the window so the caller can translate all stroke/click
    /// coordinates by the exact shift.
    pub fn ensure_on_screen(&mut self, points: &[(i32, i32)]) -> Result<(i32, i32), String> {
        let monitors = screens();
        let mut cur: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(raw(self.saved.hwnd), &mut cur) } == 0 {
            return Err("could not read window rectangle".into());
        }
        let preferred = unsafe {
            let mon = MonitorFromWindow(raw(self.saved.hwnd), MONITOR_DEFAULTTONEAREST);
            let mut info: MONITORINFO = zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            (GetMonitorInfoW(mon, &mut info) != 0).then(|| {
                let r = info.rcMonitor;
                (r.left, r.top, r.right - r.left, r.bottom - r.top)
            })
        };
        let Some((dx, dy)) = compute_on_screen_shift((cur.left, cur.top, cur.right, cur.bottom), points, &monitors, preferred) else {
            return Err("stroke points cannot fit on screen".into());
        };
        if dx == 0 && dy == 0 {
            return Ok((0, 0));
        }
        if self.saved.orig_layered_flags == GHOST_ULW_FLAGS {
            return Err("window draws its own transparency and cannot be moved invisibly".into());
        }
        self.make_invisible()?;
        self.saved.moved = true;
        update_ghost_flags(self.saved.hwnd, true, |e| {
            let changed = !e.moved;
            e.moved = true;
            changed
        });
        // Move directly at HWND_BOTTOM so the moved ghost never sits on top swallowing clicks.
        let moved = unsafe {
            if is_topmost(self.saved.hwnd) {
                SetWindowPos(
                    raw(self.saved.hwnd),
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING,
                );
            }
            SetWindowPos(
                raw(self.saved.hwnd),
                HWND_BOTTOM,
                cur.left.saturating_add(dx),
                cur.top.saturating_add(dy),
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING,
            )
        };
        if moved == 0 {
            return Err("could not move window on-screen for ghost pen".into());
        }
        self.parked_bottom = true;
        let mut after: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(raw(self.saved.hwnd), &mut after) } == 0 {
            return Err("could not read moved window rectangle".into());
        }
        let actual_dx = after.left - cur.left;
        let actual_dy = after.top - cur.top;
        if !points.iter().all(|&(px, py)| on_screen(px + actual_dx, py + actual_dy)) {
            return Err("window did not move far enough on-screen for pen input".into());
        }
        unsafe {
            let _ = DwmFlush();
        }
        thread::sleep(GHOST_MOVE_SETTLE);
        unsafe {
            let _ = DwmFlush();
        }
        Ok((actual_dx, actual_dy))
    }

    /// Wait (bounded) before raising `HWND_TOPMOST` while the person's real cursor is active
    /// inside this target's rect, a mouse button is down, or a real click happened within
    /// `GHOST_CLICK_SETTLE_MS`. Ignores cursor positions left behind by deskcrew's own synthetic
    /// pen (`is_own_cursor`) and immediately adopts the window if the person switches to it while
    /// waiting.
    pub fn wait_for_safe_raise(
        &mut self,
        touchdown_x: i32,
        touchdown_y: i32,
        is_own_cursor: impl Fn(i32, i32) -> bool,
        mut saw_switch: impl FnMut() -> bool,
    ) {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        if self.user_adopted {
            return;
        }
        let mut wr: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(raw(self.saved.hwnd), &mut wr) } == 0 {
            return;
        }
        let target_rect = (wr.left, wr.top, wr.right, wr.bottom);
        let initial_click_age_ms = last_tracked_click_age_ms();
        let mut gate = GhostRaiseGate::new(initial_click_age_ms);
        let start = Instant::now();
        loop {
            if root_of(foreground()) == self.saved.hwnd
                && (saw_switch() || person_switching() || has_recent_switch_key() || recent_shell_fg())
            {
                self.adopt_visible();
                return;
            }
            let mut pt = POINT { x: 0, y: 0 };
            let cursor = (unsafe { GetCursorPos(&mut pt) } != 0)
                .then_some((pt.x, pt.y))
                .filter(|&(x, y)| !is_own_cursor(x, y));
            let (mouse_button_down, mouse_button_edge) = poll_mouse_buttons_all();
            if mouse_button_down || mouse_button_edge {
                let (pointer_root, pointer_is_shell) = pointer_root_and_shell();
                let now_ms = clock_ms();
                let mut tracker = FOCUS_TRACKER.lock().unwrap_or_else(|e| e.into_inner());
                tracker.latch_bits(
                    SwitchKeyBits {
                        mouse_down: mouse_button_down,
                        mouse_edge: mouse_button_edge,
                        switch_key_down: false,
                        switch_key_edge: false,
                    },
                    pointer_root,
                    pointer_is_shell,
                    now_ms,
                );
            }
            let elapsed_ms = start.elapsed().as_millis() as u64;
            match gate.step(GhostRaiseObservation {
                elapsed_ms,
                cursor,
                target_rect,
                touchdown: (touchdown_x, touchdown_y),
                mouse_button_down,
                mouse_button_edge,
            }) {
                GhostRaiseGateDecision::RaiseNow => return,
                GhostRaiseGateDecision::Wait => {
                    if elapsed_ms < GHOST_RAISE_MAX_WAIT_MS {
                        thread::sleep(Duration::from_millis(4));
                    } else {
                        let spin_start = Instant::now();
                        while spin_start.elapsed() < Duration::from_millis(1) {
                            std::hint::spin_loop();
                        }
                    }
                }
            }
        }
    }

    fn clear_pinhole_rgn(&mut self, redraw: bool) {
        if self.has_rgn {
            clear_window_region(self.saved.hwnd, redraw);
            self.has_rgn = false;
            self.saved.has_rgn = false;
            update_ghost_flags(self.saved.hwnd, false, |e| {
                let changed = e.has_rgn;
                e.has_rgn = false;
                changed
            });
        }
    }

    /// Briefly make invisible (if not already), restrict hit-testing to a tiny `SetWindowRgn`
    /// pinhole around `(x, y)` (when the window has no custom region), lock foreground tightly,
    /// and promote the target to `HWND_TOPMOST` (no activation), verifying `family` receives
    /// hit-testing at `(x, y)`. Detects elevated/UIAccess topmost windows blocking the spot and
    /// immediately lowers back on failure.
    pub fn raise_topmost(&mut self, family: &[Hwnd], x: i32, y: i32) -> Result<(), GhostRaiseError> {
        if self.user_adopted && owns_point(family, x, y) {
            return Ok(());
        }
        self.make_invisible().map_err(|_| GhostRaiseError::NotHit)?;
        let pinhole = if !self.has_rgn && !has_custom_window_region(self.saved.hwnd) {
            let mut wr: RECT = unsafe { zeroed() };
            if unsafe { GetWindowRect(raw(self.saved.hwnd), &mut wr) } != 0 {
                compute_pinhole_rgn_rect((wr.left, wr.top, wr.right, wr.bottom), (x, y), app_scale(self.saved.hwnd), GHOST_PINHOLE_HALF_PX)
            } else {
                None
            }
        } else {
            None
        };
        self.saved.raised = true;
        if pinhole.is_some() {
            self.saved.has_rgn = true;
        }
        update_ghost_flags(self.saved.hwnd, true, |e| {
            let changed = !e.raised || (pinhole.is_some() && !e.has_rgn);
            e.raised = true;
            if pinhole.is_some() {
                e.has_rgn = true;
            }
            changed
        });
        if let Some((rl, rt, rr, rb)) = pinhole {
            unsafe {
                let rgn = CreateRectRgn(rl, rt, rr, rb);
                if !rgn.is_null() {
                    if SetWindowRgn(raw(self.saved.hwnd), rgn, 0) != 0 {
                        self.has_rgn = true;
                        // Commit the pinhole region to DWM while still lowered so promoting to
                        // HWND_TOPMOST never exposes an unclipped frame to DWM/InputSite hit-testing.
                        let _ = DwmFlush();
                    } else {
                        DeleteObject(rgn);
                    }
                }
            }
        }
        self.down_fg_lock = ForegroundLock::try_take();
        // SWP_NOOWNERZORDER | SWP_NOSENDCHANGING prevents owned popups/IME windows from being
        // dragged into the topmost band and avoids WinUI/MSPaintApp WM_WINDOWPOSCHANGING vetoing
        // the temporary HWND_TOPMOST promotion when a non-topmost overlay sits above it.
        let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING;
        let ok = unsafe { SetWindowPos(raw(self.saved.hwnd), HWND_TOPMOST, 0, 0, 0, 0, flags) } != 0;
        if !ok {
            self.down_fg_lock = None;
            self.clear_pinhole_rgn(false);
            if !self.saved.unminimized && !self.saved.moved {
                self.restore_visible();
            }
            return Err(GhostRaiseError::NotHit);
        }
        self.raised = true;
        self.parked_bottom = false;
        if owns_point(family, x, y) {
            // Commit the temporary HWND_TOPMOST Z-order and pinhole region to DWM's hit-test tree
            // before injecting synthetic POINTER_DOWN so WinUI/DWM targets never miss the touchdown
            // and leak a click onto the person's window underneath.
            unsafe { let _ = DwmFlush(); };
            return Ok(());
        }
        // If the pinhole region missed due to an unusual DPI/client mapping, fall back to full
        // window hit-testing before declaring the point blocked.
        if self.has_rgn {
            self.clear_pinhole_rgn(false);
            if owns_point(family, x, y) {
                unsafe { let _ = DwmFlush(); };
                return Ok(());
            }
        }
        let blocked_topmost = unsafe {
            let hit = WindowFromPoint(POINT { x, y });
            let hit_root = if hit.is_null() { 0 } else { root_of(hit as Hwnd) };
            hit_root != 0 && is_topmost(hit_root)
        };
        self.lower_back();
        Err(if blocked_topmost { GhostRaiseError::BlockedByTopmost } else { GhostRaiseError::NotHit })
    }

    pub fn hwnd(&self) -> Hwnd {
        self.saved.hwnd
    }

    pub fn is_user_adopted(&self) -> bool {
        self.user_adopted
    }

    /// Mark that the person intentionally switched foreground to this target mid-stroke, so
    /// [`GhostTarget::drop`] restores opacity/styles and demotes temporary topmost without
    /// re-minimizing, moving off-screen, or pushing it behind other windows.
    pub fn mark_user_adopted(&mut self) {
        self.user_adopted = true;
    }

    /// Immediately adopt the target after the person switches to it mid-stroke (via taskbar click
    /// or Alt+Tab): clear `WS_EX_NOACTIVATE` (and any paired `WS_EX_APPWINDOW`), demote temporary
    /// topmost if active, and restore opacity immediately so a minimized/moved target becomes
    /// visible right away rather than staying alpha=1 until the stroke finishes.
    pub fn adopt_visible(&mut self) {
        self.user_adopted = true;
        self.down_fg_lock = None;
        let _ = self._no_activate.take();
        if !self.saved.was_topmost && is_topmost(self.saved.hwnd) {
            let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING;
            unsafe { SetWindowPos(raw(self.saved.hwnd), HWND_NOTOPMOST, 0, 0, 0, 0, flags) };
        }
        self.clear_pinhole_rgn(true);
        if self.raised {
            self.raised = false;
            update_ghost_flags(self.saved.hwnd, false, |e| {
                let changed = e.raised;
                e.raised = false;
                changed
            });
        }
        self.restore_visible();
    }

    /// Lower the target back out of `HWND_TOPMOST`: un-minimized or moved windows park back at
    /// `HWND_BOTTOM` at alpha=1 until drop; on-screen windows return to their saved Z-order slot
    /// and immediately restore their original alpha / `WS_EX_LAYERED` before `draw_on` runs.
    pub fn lower_back(&mut self) {
        if !self.raised {
            self.down_fg_lock = None;
            self.clear_pinhole_rgn(false);
            return;
        }
        if root_of(foreground()) == self.saved.hwnd
            && (self.user_adopted || person_switching() || has_recent_switch_key() || recent_shell_fg())
        {
            self.adopt_visible();
            return;
        }
        if self.saved.unminimized || self.saved.moved {
            lower_to_bottom(self.saved.hwnd);
            if self.has_rgn {
                // Commit the lowered Z-order to DWM before clearing the pinhole back to full size.
                unsafe { let _ = DwmFlush(); };
            }
            self.clear_pinhole_rgn(false);
            self.down_fg_lock = None;
            self.raised = false;
            self.parked_bottom = true;
            update_ghost_flags(self.saved.hwnd, false, |e| {
                let changed = e.raised;
                e.raised = false;
                changed
            });
            return;
        }
        restore_z_order(self.saved.hwnd, &self.saved.z_anchors, self.saved.was_topmost, true, false);
        if self.has_rgn {
            // Commit the lowered Z-order to DWM before restoring the full window region so DWM
            // hit-testing never sees the full window still at HWND_TOPMOST.
            unsafe { let _ = DwmFlush(); };
        }
        self.clear_pinhole_rgn(true);
        self.down_fg_lock = None;
        self.raised = false;
        update_ghost_flags(self.saved.hwnd, false, |e| {
            let changed = e.raised;
            e.raised = false;
            changed
        });
        self.restore_visible();
    }
}

impl Drop for GhostTarget {
    fn drop(&mut self) {
        self.down_fg_lock = None;
        self.clear_pinhole_rgn(false);
        let z_touched = self.raised || self.saved.unminimized || self.saved.moved;
        let was_parked_bottom = self.parked_bottom;
        let restore_layered = self.layered_dirty;
        let plan = choose_ghost_drop_plan(
            self.saved.was_minimized,
            self.saved.unminimized,
            self.saved.moved,
            self.saved.was_topmost,
            z_touched,
            restore_layered,
            self.user_adopted,
        );
        if plan.clear_noactivate_first {
            // Clear WS_EX_NOACTIVATE while WS_EX_LAYERED (alpha=1) and
            // DWMWA_TRANSITIONS_FORCEDISABLED are still active: Windows parks a
            // WS_EX_NOACTIVATE window at (0, bottom) instead of (-32000, -32000) on
            // SW_SHOWMINNOACTIVE, and SW_SHOWMINNOACTIVE never activates anyway.
            let _ = self._no_activate.take();
        }
        if let Some(saved) = forget_ghost_target(self.saved.hwnd) {
            restore_ghost_saved_opts(&saved, false, true, z_touched, was_parked_bottom, restore_layered, self.user_adopted);
        }
        self.raised = false;
    }
}

/// Windows drawn by their own engine: their controls are not separate windows, and posted
/// messages do not reach them, Qt's pointer input aside.
pub fn draws_itself(hwnd: Hwnd) -> bool {
    class_draws_itself(&class(hwnd))
}

fn class_draws_itself(name: &str) -> bool {
    is_xaml_class(name) || ["Mozilla", "HwndWrapper", "Qt"].iter().any(|part| name.contains(part))
}

fn holds_front(hwnd: Hwnd, ms: u64) -> bool {
    let until = Instant::now() + Duration::from_millis(ms);
    loop {
        if foreground() == hwnd {
            thread::sleep(Duration::from_millis(15));
            if foreground() == hwnd {
                return true;
            }
        }
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Bring a window forward, and report whether Windows really did.
pub fn bring_forward(hwnd: Hwnd) -> bool {
    if foreground() == hwnd {
        return true;
    }
    unsafe {
        if IsIconic(raw(hwnd)) != 0 {
            ShowWindow(raw(hwnd), SW_RESTORE);
        }
        let front = GetForegroundWindow();
        let their_thread = if front.is_null() { 0 } else { GetWindowThreadProcessId(front, null_mut()) };
        let mine = GetCurrentThreadId();
        let attached = their_thread != 0 && their_thread != mine && AttachThreadInput(mine, their_thread, 1) != 0;
        SetForegroundWindow(raw(hwnd));
        BringWindowToTop(raw(hwnd));
        if attached {
            AttachThreadInput(mine, their_thread, 0);
        }
        if holds_front(hwnd, 250) {
            return true;
        }
        SwitchToThisWindow(raw(hwnd), 1);
    }
    holds_front(hwnd, 350)
}

/// Cancel the taskbar flash Windows starts when an app, woken by an agent's input, tries to come
/// forward and is not allowed to. The person never asked for that window.
pub fn stop_flashing(hwnd: Hwnd) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FLASHW_STOP, FLASHWINFO, FlashWindowEx};
    if foreground() == hwnd {
        return;
    }
    let info = FLASHWINFO { cbSize: size_of::<FLASHWINFO>() as u32, hwnd: raw(hwnd), dwFlags: FLASHW_STOP, uCount: 0, dwTimeout: 0 };
    unsafe { FlashWindowEx(&info) };
}

/// No app can take the foreground while this is held.
pub struct ForegroundLock;

impl ForegroundLock {
    pub fn take() -> ForegroundLock {
        let mut held = LOCKS.lock().unwrap();
        // Always refresh the OS lock: Windows drops it automatically if the user switches windows,
        // while keeping `held.1` true if an outer guard already holds the OS lock.
        let locked = unsafe { LockSetForegroundWindow(LSFW_LOCK) } != 0;
        held.1 = if held.0 == 0 { locked } else { held.1 || locked };
        held.0 += 1;
        ForegroundLock
    }

    /// The lock, if Windows gave it: it only does to a process that could take the foreground.
    pub fn try_take() -> Option<ForegroundLock> {
        let mut held = LOCKS.lock().unwrap();
        let locked = unsafe { LockSetForegroundWindow(LSFW_LOCK) } != 0;
        if !locked {
            if held.0 == 0 {
                held.1 = false;
            }
            return None;
        }
        held.1 = true;
        held.0 += 1;
        Some(ForegroundLock)
    }
}

/// Windows has one foreground lock, so agents working at once share it: how many hold it, and
/// whether Windows gave it. The last to let go unlocks it.
static LOCKS: std::sync::Mutex<(usize, bool)> = std::sync::Mutex::new((0, false));

impl Drop for ForegroundLock {
    fn drop(&mut self) {
        let mut held = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        held.0 = held.0.saturating_sub(1);
        if held.0 == 0 && held.1 {
            unsafe { LockSetForegroundWindow(LSFW_UNLOCK) };
            held.1 = false;
        }
    }
}

/// For the panic hook: unlock `LockSetForegroundWindow` if deskcrew currently holds it. Never blocks.
pub fn release_all_foreground_locks() {
    if let Ok(mut held) = LOCKS.try_lock() {
        if held.1 {
            unsafe { LockSetForegroundWindow(LSFW_UNLOCK) };
            held.1 = false;
        }
        held.0 = 0;
    }
}

/// Processes that took focus when an agent pressed a control through accessibility. A posted
/// click does not, so these are pressed that way from then on.
static PULLED: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// True if one of these processes has already pulled its window forward over the person's.
pub fn pulls_forward(pids: &[u32]) -> bool {
    PULLED.lock().unwrap().iter().any(|pid| pids.contains(pid))
}

const SWITCH_GRACE_MS: u64 = 600;
const CLICK_EDGE_GRACE_MS: u64 = 1500;

static CLOCK_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn clock_ms() -> u64 {
    CLOCK_START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Snapshot of foreground and input state consumed by [`FocusTracker::observe`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FocusSample {
    pub now_ms: u64,
    pub guard_front: Hwnd,
    pub guard_is_target: bool,
    /// The person's window is minimized or hidden.
    pub guard_put_away: bool,
    pub front_root: Hwnd,
    pub front_is_target: bool,
    pub front_is_shell: bool,
    pub mouse_down: bool,
    pub mouse_edge: bool,
    pub pointer_root: Hwnd,
    pub pointer_is_shell: bool,
    pub switch_key_down: bool,
    pub switch_key_edge: bool,
}

/// Outcome of inspecting a foreground transition while the focus keeper watches `guard_front`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusDecision {
    Same,
    OtherApp,
    ChosenByPerson(Hwnd),
    StoleFocus,
}

/// Pure state machine deciding whether a foreground change was the person switching windows
/// (including quick clicks between polls, taskbar/thumbnail clicks, Alt+Tab, and Win+number)
/// or an automated background app stealing focus on its own.
#[derive(Debug, Default)]
pub struct FocusTracker {
    press_began_on: Option<(Hwnd, bool)>,
    last_mouse_click_on: Option<(Hwnd, bool, u64)>,
    last_switch_key_ms: Option<u64>,
    chosen_front: Option<Hwnd>,
    pending_mouse_edge: bool,
    pending_switch_edge: bool,
}

impl FocusTracker {
    /// Reset transient gesture edges (for example after synthetic `SendInput`). When
    /// `preserve_recent_input` is true, already-latched switch timestamps are preserved.
    pub fn prime(&mut self, front_root: Hwnd, preserve_recent_input: bool) {
        self.press_began_on = None;
        self.pending_mouse_edge = false;
        self.pending_switch_edge = false;
        if !preserve_recent_input {
            self.last_mouse_click_on = None;
            self.last_switch_key_ms = None;
            if front_root == 0 || self.chosen_front.is_some_and(|w| w != front_root) {
                self.chosen_front = None;
            }
        } else if self.chosen_front.is_some_and(|w| w != front_root) && front_root != 0 {
            self.chosen_front = None;
        }
    }

    /// Record that `front_root` was intentionally brought forward or chosen as the person's window.
    pub fn mark_chosen(&mut self, front_root: Hwnd) {
        self.chosen_front = (front_root != 0).then_some(front_root);
        self.last_mouse_click_on = None;
        self.last_switch_key_ms = None;
        self.pending_mouse_edge = false;
        self.pending_switch_edge = false;
    }

    fn latch_bits(&mut self, bits: SwitchKeyBits, pointer_root: Hwnd, pointer_is_shell: bool, now_ms: u64) {
        if !bits.mouse_down {
            if let Some((began_root, began_shell)) = self.press_began_on.take() {
                self.last_mouse_click_on = Some((began_root, began_shell, now_ms));
            } else if bits.mouse_edge && pointer_root != 0 {
                self.last_mouse_click_on = Some((pointer_root, pointer_is_shell, now_ms));
            }
        } else if self.press_began_on.is_none() && pointer_root != 0 {
            self.press_began_on = Some((pointer_root, pointer_is_shell));
        }
        if bits.mouse_edge {
            self.pending_mouse_edge = true;
        }
        if bits.switch_key_down || bits.switch_key_edge {
            self.pending_switch_edge |= bits.switch_key_edge;
            self.last_switch_key_ms = Some(now_ms);
        }
    }

    fn is_switch_for(&self, front: Hwnd, now_ms: u64) -> bool {
        let recent_switch_key = self.last_switch_key_ms.is_some_and(|at| now_ms.saturating_sub(at) <= SWITCH_GRACE_MS);
        let mouse_click_for_front = self.press_began_on.is_some_and(|(r, shell)| r == front || shell)
            || self.last_mouse_click_on.is_some_and(|(r, shell, at)| {
                now_ms.saturating_sub(at) <= CLICK_EDGE_GRACE_MS && (r == front || shell)
            });
        recent_switch_key || mouse_click_for_front
    }

    pub fn recent_switch_to(&self, target_root: Hwnd, now_ms: u64) -> bool {
        target_root != 0 && (self.chosen_front == Some(target_root) || self.is_switch_for(target_root, now_ms))
    }

    pub fn observe(&mut self, mut sample: FocusSample) -> FocusDecision {
        sample.mouse_edge |= std::mem::take(&mut self.pending_mouse_edge);
        sample.switch_key_edge |= std::mem::take(&mut self.pending_switch_edge);

        if !sample.mouse_down {
            if let Some((began_root, began_shell)) = self.press_began_on.take() {
                self.last_mouse_click_on = Some((began_root, began_shell, sample.now_ms));
            } else if sample.mouse_edge && sample.pointer_root != 0 {
                self.last_mouse_click_on = Some((sample.pointer_root, sample.pointer_is_shell, sample.now_ms));
            }
        } else if self.press_began_on.is_none() && sample.pointer_root != 0 {
            self.press_began_on = Some((sample.pointer_root, sample.pointer_is_shell));
        }

        if sample.switch_key_down || sample.switch_key_edge {
            self.last_switch_key_ms = Some(sample.now_ms);
        }

        let front = sample.front_root;
        let guard = sample.guard_front;
        if front == 0 || guard == 0 || front == guard {
            if front != 0 && !sample.front_is_target {
                self.chosen_front = None;
            }
            return FocusDecision::Same;
        }

        if !sample.front_is_target {
            if sample.guard_is_target && !sample.front_is_shell {
                self.chosen_front = None;
                if !sample.mouse_down && !sample.switch_key_down {
                    self.last_mouse_click_on = None;
                    self.last_switch_key_ms = None;
                }
                return FocusDecision::ChosenByPerson(front);
            }
            if !sample.front_is_shell && self.is_switch_for(front, sample.now_ms) {
                self.chosen_front = None;
                if !sample.mouse_down && !sample.switch_key_down {
                    self.last_mouse_click_on = None;
                    self.last_switch_key_ms = None;
                }
                return FocusDecision::ChosenByPerson(front);
            }
            return FocusDecision::OtherApp;
        }

        // The person put their window away and Windows brought the next one forward. An app that
        // steals the front is caught within a poll or two, before the window it took it from can
        // minimize itself, as full screen games do.
        if self.is_switch_for(front, sample.now_ms) || self.chosen_front == Some(front) || sample.guard_put_away {
            self.chosen_front = Some(front);
            if !sample.mouse_down && !sample.switch_key_down {
                self.last_mouse_click_on = None;
                self.last_switch_key_ms = None;
            }
            return FocusDecision::ChosenByPerson(front);
        }

        FocusDecision::StoleFocus
    }
}

/// Decision made when `focus_in` wakes with no active `FocusGuard`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartAction {
    GuardCurrentAsPerson(Hwnd),
    /// A taskbar/Alt+Tab shell surface is foreground right now: never store it as the person's
    /// window; keep guarding `prior_person` (if any) and latch switch activity so whatever real
    /// window they land on next is adopted.
    PreservePriorWhileSwitching(Hwnd),
    AdoptTarget(Hwnd),
    RestorePerson(Hwnd),
}

/// Choose the initial guard when an agent starts work while the focus keeper was idle.
pub fn decide_start_guard(
    current_front: Hwnd,
    current_is_target: bool,
    current_is_shell: bool,
    prior_person: Option<Hwnd>,
    person_switched_while_idle: bool,
) -> StartAction {
    if current_is_shell {
        return StartAction::PreservePriorWhileSwitching(prior_person.unwrap_or(0));
    }
    if current_front == 0 || !current_is_target {
        return StartAction::GuardCurrentAsPerson(current_front);
    }
    match prior_person {
        Some(person) if person != current_front && !person_switched_while_idle => StartAction::RestorePerson(person),
        _ => StartAction::AdoptTarget(current_front),
    }
}

/// Pure observation step while a background pen (`ghost_pen` / `background_pen`) runs.
/// Synthetic pen injection generates `VK_LBUTTON` edges and cursor movement, so mouse state is
/// ignored here; Alt/Win keys, shell/task-switcher foreground, or a foreground change to any
/// other non-target window are unambiguous proof that the person switched windows.
pub fn pen_loan_saw_switch(
    was_root: Hwnd,
    target_root: Hwnd,
    fg_root: Hwnd,
    fg_is_target: bool,
    fg_is_shell: bool,
    switch_key_down: bool,
    switch_key_edge: bool,
) -> bool {
    if switch_key_down || switch_key_edge || fg_is_shell {
        return true;
    }
    fg_root != 0 && was_root != 0 && fg_root != was_root && !fg_is_target && fg_root != target_root
}

/// Pure decision for [`finish_synthetic_loan`] when a synthetic input loan ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishLoanAction {
    /// Adopt `front_root` as the person's chosen window (only when non-shell).
    AdoptFront,
    /// Keep recent switch-key evidence alive because a shell switcher is open or Alt/Win was
    /// pressed/held; do not adopt the current window yet so `keep_focus` recognizes the switch
    /// when Alt/Win releases.
    PreserveSwitchEvidence,
    /// Reset transient synthetic input edges and keep the previous guard.
    ResetTransient,
}

pub fn decide_finish_synthetic_loan(
    front_root: Hwnd,
    front_is_shell: bool,
    adopt_if_held: bool,
    mouse_down: bool,
    switch_key_down: bool,
    switch_key_edge: bool,
) -> FinishLoanAction {
    if front_is_shell || switch_key_down || switch_key_edge {
        return FinishLoanAction::PreserveSwitchEvidence;
    }
    if adopt_if_held && front_root != 0 && mouse_down {
        return FinishLoanAction::AdoptFront;
    }
    FinishLoanAction::ResetTransient
}

/// True if physical input or switch gestures happened while idle so a target window now in front
/// is treated as the person's own switch rather than idle focus theft.
pub fn idle_switch_detected(
    idle_input_tick: Option<u32>,
    current_input_tick: u32,
    any_switch_key_or_mouse: bool,
    recent_switch: bool,
) -> bool {
    idle_input_tick.is_none_or(|prev| prev != current_input_tick) || any_switch_key_or_mouse || recent_switch
}

#[derive(Clone, Copy, Default)]
struct SwitchKeyBits {
    mouse_down: bool,
    mouse_edge: bool,
    switch_key_down: bool,
    switch_key_edge: bool,
}

fn poll_switch_keys() -> SwitchKeyBits {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_RWIN};
    let read = |keys: &[u16]| -> (bool, bool) {
        let mut down = false;
        let mut edge = false;
        for &key in keys {
            let state = unsafe { GetAsyncKeyState(key as i32) } as u16;
            down |= (state & 0x8000) != 0;
            edge |= (state & 0x0001) != 0;
        }
        (down, edge)
    };
    let (mouse_down, mouse_edge) = read(&[VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]);
    let (switch_key_down, switch_key_edge) = read(&[VK_MENU, VK_LWIN, VK_RWIN]);
    SwitchKeyBits { mouse_down, mouse_edge, switch_key_down, switch_key_edge }
}

fn pointer_root_and_shell() -> (Hwnd, bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, WindowFromPoint};
    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } == 0 {
        return (0, false);
    }
    let root = root_of(unsafe { WindowFromPoint(point) } as Hwnd);
    let shell = root != 0 && is_shell_switch_class(&class(root));
    (root, shell)
}

static FOCUS_TRACKER: std::sync::Mutex<FocusTracker> = std::sync::Mutex::new(FocusTracker {
    press_began_on: None,
    last_mouse_click_on: None,
    last_switch_key_ms: None,
    chosen_front: None,
    pending_mouse_edge: false,
    pending_switch_edge: false,
});

/// Age in milliseconds of the most recent real mouse click observed by `FOCUS_TRACKER`, if any.
fn last_tracked_click_age_ms() -> Option<u64> {
    let now_ms = clock_ms();
    let tracker = FOCUS_TRACKER.lock().unwrap_or_else(|e| e.into_inner());
    tracker.last_mouse_click_on.map(|(_, _, at)| now_ms.saturating_sub(at))
}

/// Reset transient switch edges (for example after synthetic `SendInput` returns or before parking).
pub fn prime_focus_tracker(front_root: Hwnd, preserve_recent_input: bool) {
    let mut tracker = FOCUS_TRACKER.lock().unwrap();
    if !preserve_recent_input {
        let _ = poll_switch_keys();
    }
    tracker.prime(root_of(front_root), preserve_recent_input);
}

fn poll_switch_key_bits_only() -> (bool, bool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LWIN, VK_MENU, VK_RWIN};
    let mut down = false;
    let mut edge = false;
    for key in [VK_MENU, VK_LWIN, VK_RWIN] {
        let state = unsafe { GetAsyncKeyState(key as i32) } as u16;
        down |= (state & 0x8000) != 0;
        edge |= (state & 0x0001) != 0;
    }
    (down, edge)
}

/// Sample Alt/Win switch keys without reading mouse buttons (safe during synthetic pen injection,
/// which only generates mouse/pointer events), latching any activity into `FOCUS_TRACKER`.
pub fn poll_pen_loan_switch_keys() -> (bool, bool) {
    let (down, edge) = poll_switch_key_bits_only();
    if down || edge {
        let now_ms = clock_ms();
        let mut tracker = FOCUS_TRACKER.lock().unwrap();
        tracker.last_switch_key_ms = Some(now_ms);
    }
    (down, edge)
}

/// Record that the person is actively switching windows (e.g. a task-switcher/shell surface is
/// foreground) so the window they land on next is adopted rather than treated as a focus steal.
pub fn note_switch_activity() {
    let now_ms = clock_ms();
    let mut tracker = FOCUS_TRACKER.lock().unwrap();
    tracker.last_switch_key_ms = Some(now_ms);
}

/// True if Alt/Win is currently down, was pressed since the last check, or was observed by
/// `FOCUS_TRACKER` within `SWITCH_GRACE_MS`. Ignores mouse edges so synthetic pen input cannot
/// trigger a false positive.
pub fn has_recent_switch_key() -> bool {
    let (down, edge) = poll_switch_key_bits_only();
    let now_ms = clock_ms();
    let mut tracker = FOCUS_TRACKER.lock().unwrap();
    if down || edge {
        tracker.last_switch_key_ms = Some(now_ms);
        return true;
    }
    tracker.last_switch_key_ms.is_some_and(|at| now_ms.saturating_sub(at) <= SWITCH_GRACE_MS)
}

/// Drain synthetic `GetAsyncKeyState` edges produced while focus was on loan (`--real`, `--mouse`,
/// synthetic pen, or notification panel shortcut). Never adopts a shell/task-switcher window;
/// preserves switch-key evidence if Alt/Win or a shell switcher is active so `keep_focus` adopts
/// the window the person lands on.
pub fn finish_synthetic_loan(front_root: Hwnd, adopt_if_held: bool) -> bool {
    let front_root = root_of(front_root);
    let front_is_shell = is_shell_switch_window(front_root);
    let now_ms = clock_ms();
    let mut tracker = FOCUS_TRACKER.lock().unwrap();
    let bits = poll_switch_keys();
    match decide_finish_synthetic_loan(
        front_root,
        front_is_shell,
        adopt_if_held,
        bits.mouse_down,
        bits.switch_key_down,
        bits.switch_key_edge,
    ) {
        FinishLoanAction::AdoptFront => {
            tracker.mark_chosen(front_root);
            true
        }
        FinishLoanAction::PreserveSwitchEvidence => {
            tracker.last_switch_key_ms = Some(now_ms);
            tracker.prime(front_root, true);
            false
        }
        FinishLoanAction::ResetTransient => {
            tracker.prime(front_root, false);
            false
        }
    }
}

/// Record that `front_root` was intentionally chosen by the person (or explicitly focused).
pub fn adopt_front_tracker(front_root: Hwnd) {
    FOCUS_TRACKER.lock().unwrap().mark_chosen(root_of(front_root));
}

/// True if the person switched to `target_root` (click, taskbar, Alt+Tab, Win+key) within the grace window.
pub fn recent_switch_to(target_root: Hwnd) -> bool {
    let target_root = root_of(target_root);
    if target_root == 0 {
        return false;
    }
    let now_ms = clock_ms();
    let (pointer_root, pointer_is_shell) = pointer_root_and_shell();
    let mut tracker = FOCUS_TRACKER.lock().unwrap();
    let bits = poll_switch_keys();
    tracker.latch_bits(bits, pointer_root, pointer_is_shell, now_ms);
    tracker.recent_switch_to(target_root, now_ms)
}

/// True if physical input or a mouse/Alt/Windows-key switch happened while the keeper was idle.
pub fn switched_since_idle(idle_input_tick: Option<u32>, target_root: Hwnd) -> bool {
    let target_root = root_of(target_root);
    let now_ms = clock_ms();
    let input_tick = crate::real::last_input_tick();
    let (pointer_root, pointer_is_shell) = pointer_root_and_shell();
    let mut tracker = FOCUS_TRACKER.lock().unwrap();
    let bits = poll_switch_keys();
    tracker.latch_bits(bits, pointer_root, pointer_is_shell, now_ms);
    let any_key_or_mouse = bits.switch_key_down || bits.switch_key_edge || bits.mouse_down || bits.mouse_edge;
    let switched = idle_switch_detected(idle_input_tick, input_tick, any_key_or_mouse, tracker.recent_switch_to(target_root, now_ms));
    if switched {
        tracker.mark_chosen(target_root);
    }
    switched
}

/// Remembers the person's window, and takes focus back if the app under control grabbed it.
#[derive(Clone)]
pub struct FocusGuard {
    front: Hwnd,
}

impl FocusGuard {
    pub fn take() -> FocusGuard {
        // A Store app reports its inner window, which cannot be brought forward on its own.
        FocusGuard { front: root_of(foreground()) }
    }

    /// Guard a window already known to be the person's.
    pub fn of(front: Hwnd) -> FocusGuard {
        FocusGuard { front: root_of(front) }
    }

    pub fn front(&self) -> Hwnd {
        self.front
    }

    /// True if the window in front belongs to one of these processes.
    pub fn is_one_of(&self, pids: &[u32]) -> bool {
        pids.contains(&pid(self.front)) || pids.contains(&content_pid(self.front))
    }

    /// While an app starts: a window that did not exist before taking the front is that app, so
    /// the person gets it back. Going to a window that already existed was their own doing.
    pub fn hold_against(&self, existing: &HashSet<Hwnd>) {
        if is_shell_switch_window(self.front) || put_away(self.front) {
            return;
        }
        let now = foreground();
        let outer = root_of(now);
        if now != 0 && now != self.front && outer != self.front && !existing.contains(&now) && !existing.contains(&outer) && exists(self.front) {
            bring_forward(self.front);
        }
    }

    /// Put a window directly behind the person's, if it has landed in front of it.
    pub fn keep_behind(&self, hwnd: Hwnd) {
        if self.front == 0 || !exists(self.front) || put_away(self.front) {
            return;
        }
        unsafe {
            let mut above = GetWindow(raw(self.front), GW_HWNDPREV);
            while !above.is_null() {
                if above as Hwnd == hwnd {
                    SetWindowPos(raw(hwnd), raw(self.front), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    return;
                }
                above = GetWindow(above, GW_HWNDPREV);
            }
        }
    }

    /// True if focus had to be taken back. A switch to any other app was the person's, so it stays.
    pub fn restore(&self, target_pids: &[u32]) -> bool {
        let now = foreground();
        let outer = root_of(now);
        if now == self.front || outer == self.front || now == 0 || self.front == 0 || !exists(self.front) || is_shell_switch_window(self.front) {
            return false;
        }
        if !target_pids.contains(&pid(now)) && !target_pids.contains(&content_pid(now)) {
            return false;
        }
        // A button or Alt held down means the person is switching to that app themself.
        if person_switching() {
            return false;
        }
        let mut pulled = PULLED.lock().unwrap();
        let owners = app_pids(now);
        let owners = if owners.is_empty() { vec![pid(now)] } else { owners };
        for owner in owners {
            if !is_frame_host(owner) && !pulled.contains(&owner) {
                pulled.push(owner);
            }
        }
        drop(pulled);
        if !bring_forward(self.front) {
            stop_flashing(self.front);
        }
        self.keep_behind(outer);
        stop_flashing(outer);
        true
    }

    /// Classify the current foreground state so the keeper either adopts the person's chosen
    /// window, ignores unrelated apps, or restores focus if the target app stole it.
    pub fn watch_step(&self, target_pids: &[u32]) -> FocusDecision {
        let now = foreground();
        let front_root = root_of(now);
        let front_is_target = now != 0 && (target_pids.contains(&pid(now)) || target_pids.contains(&content_pid(now)));
        let guard_is_target = self.front != 0 && self.is_one_of(target_pids);
        let front_is_shell = front_root != 0 && is_shell_switch_class(&class(front_root));
        let now_ms = clock_ms();
        let (pointer_root, pointer_is_shell) = pointer_root_and_shell();
        let mut tracker = FOCUS_TRACKER.lock().unwrap();
        let bits = poll_switch_keys();
        let sample = FocusSample {
            now_ms,
            guard_front: self.front,
            guard_is_target,
            guard_put_away: put_away(self.front),
            front_root,
            front_is_target,
            front_is_shell,
            mouse_down: bits.mouse_down,
            mouse_edge: bits.mouse_edge,
            pointer_root,
            pointer_is_shell,
            switch_key_down: bits.switch_key_down,
            switch_key_edge: bits.switch_key_edge,
        };
        tracker.observe(sample)
    }
}

/// The person is pressing a mouse button, or holding Alt or the Windows key to switch apps.
pub fn person_switching() -> bool {
    let now_ms = clock_ms();
    let (pointer_root, pointer_is_shell) = pointer_root_and_shell();
    let mut tracker = FOCUS_TRACKER.lock().unwrap();
    let bits = poll_switch_keys();
    tracker.latch_bits(bits, pointer_root, pointer_is_shell, now_ms);
    bits.mouse_down || bits.switch_key_down
}

pub fn lparam(x: i32, y: i32) -> LPARAM {
    (((y as u32 & 0xFFFF) << 16) | (x as u32 & 0xFFFF)) as i32 as LPARAM
}


/// Where the next letter goes in a classic edit box, as the caret's top left on the screen and its
/// height. The box need not have focus. None for other kinds of field.
pub fn caret_in(hwnd: Hwnd) -> Option<(i32, i32, i32)> {
    use windows_sys::Win32::Foundation::SIZE;
    use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, CreateFontIndirectW, DeleteObject, GetDC, GetObjectW, GetTextExtentPoint32W, HFONT, LOGFONTW, ReleaseDC, SelectObject};
    use windows_sys::Win32::UI::WindowsAndMessaging::{WM_GETTEXT, WM_GETTEXTLENGTH};
    const LINE_PER_EM: f32 = 1.33;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SMTO_ABORTIFHUNG, SendMessageTimeoutW};
    const EM_GETSEL: u32 = 0x00B0;
    const EM_POSFROMCHAR: u32 = 0x00D6;
    const WM_GETFONT: u32 = 0x0031;
    let kind = class(hwnd).to_lowercase();
    if kind != "edit" && !kind.contains(".edit.") {
        return None;
    }
    let ask = |message: u32, wparam: usize| -> Option<isize> {
        let mut result = 0;
        let sent = unsafe { SendMessageTimeoutW(raw(hwnd), message, wparam, 0, SMTO_ABORTIFHUNG, 200, &mut result) };
        (sent != 0).then_some(result as isize)
    };
    let selection = ask(EM_GETSEL, 0)?;
    let end = ((selection >> 16) & 0xFFFF) as usize;
    let unpack = |packed: isize| ((packed & 0xFFFF) as i16 as i32, ((packed >> 16) & 0xFFFF) as i16 as i32);
    // The box's font belongs to its own program, so its size is read rather than measured.
    let font = ask(WM_GETFONT, 0).unwrap_or(0);
    let mut logfont: LOGFONTW = unsafe { zeroed() };
    let read = unsafe { GetObjectW(font as HFONT, size_of::<LOGFONTW>() as i32, (&mut logfont as *mut LOGFONTW).cast()) };
    let em = if read > 0 && logfont.lfHeight != 0 { logfont.lfHeight.abs() } else { 16 };
    // A negative size is the letters' own height; the caret spans the whole line around them.
    let height = if logfont.lfHeight < 0 { (em as f32 * LINE_PER_EM).round() as i32 } else { em };
    // The last letter's width, measured in the box's font, for a caret just past it.
    let last_width = |index: usize| -> i32 {
        let mut text = [0u16; 2];
        let mut result = 0;
        // EM_GETLINE can't pick one letter, so the whole text is read and the letter picked out.
        let length = unsafe { SendMessageTimeoutW(raw(hwnd), WM_GETTEXTLENGTH, 0, 0, SMTO_ABORTIFHUNG, 200, &mut result) };
        if length == 0 || result == 0 {
            return em / 2;
        }
        let mut all = vec![0u16; result + 1];
        let mut got = 0;
        unsafe { SendMessageTimeoutW(raw(hwnd), WM_GETTEXT, all.len(), all.as_mut_ptr() as isize, SMTO_ABORTIFHUNG, 200, &mut got) };
        let Some(&letter) = all.get(index) else { return em / 2 };
        text[0] = letter;
        unsafe {
            let made = CreateFontIndirectW(&logfont);
            let dc = GetDC(null_mut());
            let old = SelectObject(dc, made);
            let mut size: SIZE = zeroed();
            GetTextExtentPoint32W(dc, text.as_ptr(), 1, &mut size);
            SelectObject(dc, old);
            ReleaseDC(null_mut(), dc);
            DeleteObject(made);
            if size.cx > 0 { size.cx } else { em / 2 }
        }
    };
    // Past the last letter a box may not answer, so the last letter's place and width stand in.
    let (x, y) = match ask(EM_POSFROMCHAR, end).filter(|&at| at != -1) {
        Some(at) => unpack(at),
        None if end > 0 => {
            let (x, y) = unpack(ask(EM_POSFROMCHAR, end - 1).filter(|&at| at != -1)?);
            (x + last_width(end - 1), y)
        }
        None => (2, 2),
    };
    // A window Windows enlarges for a high-DPI screen answers in its own small units: the corner is
    // found on the screen, and the rest scaled up from there.
    let scale = app_scale(hwnd);
    let mut corner = POINT { x: 0, y: 0 };
    unsafe { ClientToScreen(raw(hwnd), &mut corner) };
    let grow = |n: i32| (n as f32 * scale).round() as i32;
    Some((corner.x + grow(x), corner.y + grow(y), grow(height.max(8))))
}


/// Where the caret is in a classic edit box, counted in letters, or None for other fields.
pub fn caret_index(hwnd: Hwnd) -> Option<usize> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SMTO_ABORTIFHUNG, SendMessageTimeoutW};
    const EM_GETSEL: u32 = 0x00B0;
    let mut result = 0;
    let sent = unsafe { SendMessageTimeoutW(raw(hwnd), EM_GETSEL, 0, 0, SMTO_ABORTIFHUNG, 200, &mut result) };
    (sent != 0).then_some((result >> 16) & 0xFFFF)
}

/// How wide one letter is in a classic edit box's font, in screen pixels.
pub fn letter_width(hwnd: Hwnd, letter: u16) -> Option<i32> {
    use windows_sys::Win32::Foundation::SIZE;
    use windows_sys::Win32::Graphics::Gdi::{CreateFontIndirectW, DeleteObject, GetDC, GetObjectW, GetTextExtentPoint32W, HFONT, LOGFONTW, ReleaseDC, SelectObject};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SMTO_ABORTIFHUNG, SendMessageTimeoutW};
    const WM_GETFONT: u32 = 0x0031;
    let mut font = 0;
    if unsafe { SendMessageTimeoutW(raw(hwnd), WM_GETFONT, 0, 0, SMTO_ABORTIFHUNG, 200, &mut font) } == 0 {
        return None;
    }
    let mut logfont: LOGFONTW = unsafe { zeroed() };
    if unsafe { GetObjectW(font as HFONT, size_of::<LOGFONTW>() as i32, (&mut logfont as *mut LOGFONTW).cast()) } == 0 {
        return None;
    }
    let width = unsafe {
        let made = CreateFontIndirectW(&logfont);
        let dc = GetDC(null_mut());
        let old = SelectObject(dc, made);
        let mut size: SIZE = zeroed();
        GetTextExtentPoint32W(dc, &letter, 1, &mut size);
        SelectObject(dc, old);
        ReleaseDC(null_mut(), dc);
        DeleteObject(made);
        size.cx
    };
    Some((width as f32 * app_scale(hwnd)).round() as i32)
}

/// The processes agents worked in, and when they last did.
static WORKED: std::sync::Mutex<Vec<(u32, Instant)>> = std::sync::Mutex::new(Vec::new());
/// How long after an agent's last action its app's taskbar flashes are still put out.
const FLASHES_WATCHED_FOR: Duration = Duration::from_secs(15 * 60);
/// A flash can start again a moment after it was stopped, as the app finishes what it was doing.
const FLASH_AGAIN: Duration = Duration::from_millis(600);

/// Note that agents are working in this window's app. A Store app's frame belongs to a process
/// that frames every Store app, so only the app inside it counts.
pub fn note_worked_in(hwnd: Hwnd) {
    let app = content_pid(hwnd);
    if class(hwnd) == "ApplicationFrameWindow" && app == pid(hwnd) {
        return;
    }
    note_worked(&[app]);
}

/// Note that agents are working in these processes.
pub fn note_worked(pids: &[u32]) {
    let pids: Vec<u32> = pids.iter().copied().filter(|p| !is_frame_host(*p)).collect();
    let pids = &pids[..];
    let mut worked = WORKED.lock().unwrap();
    worked.retain(|(pid, at)| !pids.contains(pid) && at.elapsed() < FLASHES_WATCHED_FOR);
    worked.extend(pids.iter().map(|pid| (*pid, Instant::now())));
}

fn worked_in(hwnd: Hwnd) -> bool {
    let app = content_pid(hwnd);
    WORKED.lock().unwrap().iter().any(|(pid, at)| *pid == app && at.elapsed() < FLASHES_WATCHED_FOR)
}

/// Monotonic count of `EVENT_SYSTEM_FOREGROUND` transitions onto Windows shell switching surfaces
/// (taskbar, taskbar thumbnails, Alt+Tab switcher, `ForegroundStaging`), recorded by
/// [`watch_flashes`] so even sub-millisecond taskbar clicks are never missed by polling.
static SHELL_FG_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `clock_ms() + 1` of the most recent shell-switch foreground event, or `0` if none seen yet.
static LAST_SHELL_FG_MS_PLUS1: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Pure decision: true if a shell switching surface became foreground since `start_seq` or within
/// `SWITCH_GRACE_MS` of `now_ms`.
pub fn shell_switch_observed(start_seq: u64, current_seq: u64, last_shell_ms: Option<u64>, now_ms: u64) -> bool {
    current_seq != start_seq || last_shell_ms.is_some_and(|at| now_ms.saturating_sub(at) <= SWITCH_GRACE_MS)
}

pub fn shell_fg_seq() -> u64 {
    SHELL_FG_SEQ.load(std::sync::atomic::Ordering::Acquire)
}

fn last_shell_fg_ms() -> Option<u64> {
    let raw = LAST_SHELL_FG_MS_PLUS1.load(std::sync::atomic::Ordering::Acquire);
    raw.checked_sub(1)
}

/// True if a shell switching surface (taskbar/Alt+Tab) fired `EVENT_SYSTEM_FOREGROUND` within
/// `SWITCH_GRACE_MS`.
pub fn recent_shell_fg() -> bool {
    let seq = shell_fg_seq();
    shell_switch_observed(seq, seq, last_shell_fg_ms(), clock_ms())
}

/// True if a shell switching surface fired `EVENT_SYSTEM_FOREGROUND` after `start_seq` was captured
/// (or within `SWITCH_GRACE_MS`).
pub fn shell_fg_since(start_seq: u64) -> bool {
    shell_switch_observed(start_seq, shell_fg_seq(), last_shell_fg_ms(), clock_ms())
}

/// Windows flashes an app's taskbar button when the app tries to come forward and is not allowed
/// to. Apps do that after an agent's input, though the person never asked for them, so those
/// flashes are put out as soon as the shell reports them. Also hooks `EVENT_SYSTEM_FOREGROUND`
/// on the same message loop to catch brief taskbar/Alt+Tab shell switches without polling gaps.
pub fn watch_flashes() {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW, RegisterShellHookWindow, RegisterWindowMessageW,
        TranslateMessage, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
    };
    const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
    const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
    static SHELL_MESSAGE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    const HSHELL_FLASH: usize = 0x8006;
    unsafe extern "system" fn heard(hwnd: HWND, message: u32, w: usize, l: LPARAM) -> isize {
        let shell = SHELL_MESSAGE.load(std::sync::atomic::Ordering::Relaxed);
        if shell != 0 && message == shell && w == HSHELL_FLASH {
            let flashing = l as Hwnd;
            if worked_in(flashing) {
                stop_flashing(flashing);
                thread::spawn(move || {
                    thread::sleep(FLASH_AGAIN);
                    stop_flashing(flashing);
                });
            }
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, message, w, l) }
    }
    unsafe extern "system" fn on_foreground_event(
        _hook: HWINEVENTHOOK,
        _event: u32,
        hwnd: HWND,
        _id_object: i32,
        _id_child: i32,
        _thread_id: u32,
        _time_ms: u32,
    ) {
        if !hwnd.is_null() && is_shell_switch_window(hwnd as Hwnd) {
            LAST_SHELL_FG_MS_PLUS1.store(clock_ms().saturating_add(1), std::sync::atomic::Ordering::Release);
            SHELL_FG_SEQ.fetch_add(1, std::sync::atomic::Ordering::Release);
        }
    }
    thread::spawn(|| unsafe {
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let module = GetModuleHandleW(null_mut());
        let class = wide("deskcrew-flash-watch");
        let mut kind: WNDCLASSW = zeroed();
        kind.lpfnWndProc = Some(heard);
        kind.hInstance = module;
        kind.lpszClassName = class.as_ptr();
        RegisterClassW(&kind);
        let window = CreateWindowExW(WS_EX_TOOLWINDOW, class.as_ptr(), class.as_ptr(), WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), module, null_mut());
        let shell_ok = if !window.is_null() {
            SHELL_MESSAGE.store(RegisterWindowMessageW(wide("SHELLHOOK").as_ptr()), std::sync::atomic::Ordering::Relaxed);
            RegisterShellHookWindow(window) != 0
        } else {
            false
        };
        let fg_hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            null_mut(),
            Some(on_foreground_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        if !shell_ok && fg_hook.is_null() {
            return;
        }
        let mut message: MSG = zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xaml_classes_include_store_winui_and_xaml_islands_bridges() {
        for name in [
            "ApplicationFrameWindow",
            "Windows.UI.Core.CoreWindow",
            "Windows.UI.Composition.DesktopWindowContentBridge",
            "Microsoft.UI.Content.DesktopChildSiteBridge",
            "Windows.UI.Input.InputSite.WindowClass",
            "InputSiteWindowClass",
            "WinUIDesktopWin32WindowClass",
            "DesktopWindowXamlSource",
        ] {
            assert!(is_xaml_class(name), "{name} should be recognized as XAML/WinUI");
        }
        for name in ["Notepad", "Edit", "RichEditD2DPT", "Chrome_WidgetWin_1", "WindowsForms10.Window.8.app.0.1", "HwndWrapper[App;;123]"] {
            assert!(!is_xaml_class(name), "{name} should not match is_xaml_class directly");
        }
    }

    /// The page of a chat app's WebView2 as Windows reports it, and the app's window.
    fn page_facts() -> PageFacts<'static> {
        PageFacts { class: "Chrome_WidgetWin_1", visible: true, owner: 0, style: 0x9600_0000, ex_style: 0x0828_0080, rect: (391, 249, 1778, 1140), program: "msedgewebview2", parent: 10 }
    }
    const APP_RECT: Bounds = (380, 200, 1800, 1200);

    #[test]
    fn a_detached_page_is_the_apps_own_webview_shown_inside_its_window() {
        assert!(is_detached_page(&page_facts(), 10, APP_RECT));
        assert!(!is_detached_page(&PageFacts { visible: false, ..page_facts() }, 10, APP_RECT), "hidden");
        assert!(!is_detached_page(&PageFacts { class: "Chrome_WidgetWin_0", ..page_facts() }, 10, APP_RECT), "the empty holder");
        assert!(!is_detached_page(&PageFacts { parent: 77, ..page_facts() }, 10, APP_RECT), "another app's page");
        assert!(!is_detached_page(&page_facts(), 0, APP_RECT), "a window with no process");
        assert!(!is_detached_page(&PageFacts { parent: 0, ..page_facts() }, 0, APP_RECT), "a page whose parent is unknown, for a window with no process");
    }

    #[test]
    fn a_browser_the_app_started_is_not_its_page() {
        // Edge opened from a link: a captioned window with a taskbar button, another program.
        let edge = PageFacts { style: 0x16CF_0000, ex_style: 0x0000_0100, program: "msedge", ..page_facts() };
        assert!(!is_detached_page(&edge, 10, APP_RECT));
        assert!(!is_detached_page(&PageFacts { program: "msedge", ..page_facts() }, 10, APP_RECT), "the program alone");
        assert!(!is_detached_page(&PageFacts { style: 0x16CF_0000, ..page_facts() }, 10, APP_RECT), "a caption alone");
        assert!(!is_detached_page(&PageFacts { ex_style: 0x0000_0100, ..page_facts() }, 10, APP_RECT), "a window that takes the foreground");
        assert!(!is_detached_page(&PageFacts { ex_style: 0x0800_0000, ..page_facts() }, 10, APP_RECT), "no tool window style");
        assert!(!is_detached_page(&PageFacts { ex_style: 0x0028_0080, ..page_facts() }, 10, APP_RECT), "a tool window that can take the foreground");
        // A list or menu the page opened has an owner.
        assert!(!is_detached_page(&PageFacts { owner: 0x10d7a, ..page_facts() }, 10, APP_RECT), "an owned popup");
    }

    #[test]
    fn a_detached_page_lies_inside_the_window_that_shows_it() {
        // The page of a second window of the same app, cascaded over this one.
        assert!(!is_detached_page(&PageFacts { rect: (800, 600, 1778, 1140), ..page_facts() }, 10, APP_RECT), "reaches past the window");
        assert!(!is_detached_page(&PageFacts { rect: (3000, 249, 500, 500), ..page_facts() }, 10, APP_RECT), "another monitor");
        assert!(!is_detached_page(&PageFacts { rect: (391, 249, 0, 0), ..page_facts() }, 10, APP_RECT), "empty");
        assert!(is_detached_page(&PageFacts { rect: (372, 196, 1816, 1208), ..page_facts() }, 10, APP_RECT), "a few pixels of frame");
        assert!(is_detached_page(&PageFacts { rect: (380 - PAGE_SLACK, 200, 1800, 1200), ..page_facts() }, 10, APP_RECT), "the slack");
        assert!(!is_detached_page(&PageFacts { rect: (380 - PAGE_SLACK - 1, 200, 1800, 1200), ..page_facts() }, 10, APP_RECT), "past the slack");
        assert!(!is_detached_page(&PageFacts { style: 0x1600_0000, ..page_facts() }, 10, APP_RECT), "not a popup");
        assert!(!is_detached_page(&PageFacts { style: 0x96C0_0000, ..page_facts() }, 10, APP_RECT), "a popup with a caption");
        assert!(rect_holds((391, 249, 1778, 1140), 1490, 1322));
        assert!(!rect_holds((391, 249, 1778, 1140), 385, 220), "the app's own title bar");
    }

    #[test]
    fn only_a_window_with_an_empty_holder_can_show_a_detached_page() {
        let classes = |names: &[&str]| names.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        assert!(may_have_detached_page("WinUIDesktopWin32WindowClass", &classes(&["InputSiteWindowClass", "Chrome_WidgetWin_0"])));
        assert!(!may_have_detached_page("Chrome_WidgetWin_1", &classes(&["Chrome_WidgetWin_0"])), "a browser or Electron app");
        assert!(!may_have_detached_page("Tauri Window", &classes(&["Chrome_WidgetWin_0", "Chrome_WidgetWin_1", "Chrome_RenderWidgetHostHWND"])), "a page inside the window");
        assert!(!may_have_detached_page("Notepad", &classes(&["Edit"])), "no web view");
        assert!(!may_have_detached_page("Notepad", &[]));
    }

    #[test]
    fn a_control_goes_to_the_one_page_of_its_own_process_under_it() {
        let (left, right) = ((391, 249, 800, 1140), (1191, 249, 978, 1140));
        let pages = [(0xA, 20, left), (0xB, 20, right)];
        assert_eq!(pick_page(&pages, 20, 500, 600), Some(0xA));
        assert_eq!(pick_page(&pages, 20, 1500, 600), Some(0xB));
        assert_eq!(pick_page(&pages, 10, 500, 600), None, "the app's own control drawn over the page");
        assert_eq!(pick_page(&pages, 20, 385, 220), None, "outside every page");
        assert_eq!(pick_page(&[(0xA, 20, left), (0xB, 20, left)], 20, 500, 600), None, "two pages could be meant");
        assert_eq!(pick_page(&[], 20, 500, 600), None);
    }

    #[test]
    fn keys_go_to_a_page_only_when_it_is_the_only_one_and_has_the_focus() {
        assert_eq!(sole(&[0xA]), Some(0xA));
        assert_eq!(sole(&[0xA, 0xB]), None);
        assert_eq!(sole(&[]), None);
        let page = || Some(0xA);
        let holder = Some(("Chrome_WidgetWin_0", true));
        assert_eq!(keys_to(holder, None, page), Some(0xA), "the empty holder inside the window");
        assert_eq!(keys_to(holder, Some(0x5), page), Some(0xA), "whatever deskcrew used last");
        assert_eq!(keys_to(holder, None, || None), None, "no page, or two");
        assert_eq!(keys_to(Some(("Chrome_WidgetWin_0", false)), Some(0xA), page), None, "the holder of another of the app's windows");
        assert_eq!(keys_to(Some(("InputSiteWindowClass", true)), Some(0xA), page), None, "one of the app's own controls");
        assert_eq!(keys_to(Some(("Edit", true)), None, page), None);
        assert_eq!(keys_to(None, None, page), None, "no focus, and deskcrew has not used the page");
        assert_eq!(keys_to(None, Some(0x5), page), None, "no focus, and deskcrew last used something else");
        assert_eq!(keys_to(None, Some(0xA), page), Some(0xA), "no focus, and deskcrew last clicked or typed in the page");
        assert_eq!(keys_to(None, Some(0xA), || None), None);
        let looked = std::cell::Cell::new(false);
        let _ = keys_to(Some(("Edit", true)), Some(0xA), || {
            looked.set(true);
            None
        });
        assert!(!looked.get(), "the pages are not looked for when the focus rules them out");
    }

    #[test]
    fn a_page_belongs_to_the_smallest_of_the_apps_windows_that_holds_it() {
        let main = (0x1, (0, 0, 1800, 1200));
        let popped = (0x2, (400, 300, 800, 600));
        let hosts = [main, popped];
        assert_eq!(shown_in((10, 40, 1780, 1150), &hosts), Some(0x1), "the main window's page");
        assert_eq!(shown_in((410, 340, 780, 550), &hosts), Some(0x2), "the page of a window placed over the main one");
        assert_eq!(shown_in((410, 340, 780, 550), &[main]), Some(0x1), "one window");
        assert_eq!(shown_in((410, 340, 780, 550), &[main, (0x3, (0, 0, 1800, 1200))]), None, "two windows of the same size");
        assert_eq!(shown_in((3000, 0, 500, 500), &hosts), None, "outside every window");
        assert_eq!(shown_in((10, 40, 1780, 1150), &[]), None);
    }

    #[test]
    fn a_detached_page_counts_as_part_of_the_window_that_shows_it() {
        let now = std::time::Instant::now();
        let pages: Pages = [(0x60c1a, (now, vec![(0x10d7a, 41020)])), (0x70000, (now, vec![])), (0x80000, (now, vec![(0x1, 7), (0x2, 8)]))].into_iter().collect();
        assert_eq!(host_in(&pages, 0x10d7a), Some((0x60c1a, 41020)));
        assert_eq!(host_in(&pages, 0x2), Some((0x80000, 8)));
        assert_eq!(host_in(&pages, 0x60c1a), None, "the window itself");
        assert_eq!(host_in(&pages, 0x99), None, "any other window");
    }

    #[test]
    fn snap_rect_splits_work_area_cleanly() {
        let work = RECT { left: 100, top: 40, right: 1101, bottom: 840 };
        assert_eq!(snap_rect(work, false), (100, 40, 500, 800));
        assert_eq!(snap_rect(work, true), (600, 40, 501, 800));
    }

    #[test]
    fn move_monitor_rect_preserves_offset_and_clamps_to_destination() {
        let src = RECT { left: -1920, top: 0, right: 0, bottom: 1040 };
        let dst = RECT { left: 0, top: 0, right: 1280, bottom: 720 };
        assert_eq!(move_monitor_rect((-1820, 100, 600, 400), src, dst), (100, 100, 600, 400));
        assert_eq!(move_monitor_rect((-320, 400, 1600, 900), src, dst), (0, 0, 1280, 720));
        let empty = RECT { left: 100, top: 200, right: 100, bottom: 150 };
        assert_eq!(move_monitor_rect((-1820, 100, 600, 400), src, empty), (100, 200, 1, 1));
        assert_eq!(move_monitor_rect((i32::MIN, i32::MIN, i32::MAX, i32::MAX), src, dst), (0, 0, 1280, 720));
    }

    #[test]
    fn chromium_classes_cover_browsers_electron_cef_and_webview2() {
        for name in [
            "Chrome_WidgetWin_1",
            "Chrome_WidgetWin_0",
            "Chrome_RenderWidgetHostHWND",
            "CefBrowserWindow",
            "WebView2Host",
        ] {
            assert!(is_chromium_class(name), "{name} should match is_chromium_class");
        }
        for name in ["Notepad", "HwndWrapper[App;;123]", "ApplicationFrameWindow", "MozillaWindowClass", "Qt620QWindowIcon"] {
            assert!(!is_chromium_class(name), "{name} should not match is_chromium_class");
        }
        assert!(is_chromium_input_class("Chrome_WidgetWin_1"));
        assert!(is_chromium_input_class("CefBrowserWindow"));
        assert!(!is_chromium_input_class("Chrome_RenderWidgetHostHWND"));
        assert!(!is_chromium_input_class("Intermediate D3D Window"));
        assert!(is_chromium_non_input_child("Intermediate D3D Window"));
        assert!(is_chromium_non_input_child("Chrome_RenderWidgetHostHWND"));
    }

    #[test]
    fn no_activate_exstyle_pairs_and_restores_appwindow_only_when_appropriate() {
        // Paint / Snipping Tool (0x00200100) and Notepad (0x00000110): unowned non-tool without WS_EX_APPWINDOW.
        for orig in [0x0020_0100_isize, 0x0000_0110_isize] {
            let (applied, added_appwindow) = compute_no_activate_exstyle(orig, false).unwrap();
            assert!(added_appwindow);
            assert_eq!(applied, orig | WS_EX_NOACTIVATE as isize | WS_EX_APPWINDOW as isize);
            assert_eq!(restore_no_activate_exstyle(applied, added_appwindow), Some(orig));
            // Unrelated style bits set meanwhile by the app are preserved on restore.
            let with_extra = applied | 0x0000_0200;
            assert_eq!(restore_no_activate_exstyle(with_extra, added_appwindow), Some(orig | 0x0000_0200));
        }

        // Window already having WS_EX_APPWINDOW keeps it on restore.
        let has_app = 0x0004_0100_isize;
        let (applied_app, added_app) = compute_no_activate_exstyle(has_app, false).unwrap();
        assert!(!added_app);
        assert_eq!(applied_app, has_app | WS_EX_NOACTIVATE as isize);
        assert_eq!(restore_no_activate_exstyle(applied_app, added_app), Some(has_app));

        // Tool window or owned dialog must NOT get a spurious taskbar button via WS_EX_APPWINDOW.
        let tool = 0x0000_0100_isize | WS_EX_TOOLWINDOW as isize;
        let (applied_tool, added_tool) = compute_no_activate_exstyle(tool, false).unwrap();
        assert!(!added_tool);
        assert_eq!(applied_tool, tool | WS_EX_NOACTIVATE as isize);
        assert_eq!(restore_no_activate_exstyle(applied_tool, added_tool), Some(tool));

        let (applied_owned, added_owned) = compute_no_activate_exstyle(0x0000_0100, true).unwrap();
        assert!(!added_owned);
        assert_eq!(applied_owned, 0x0000_0100 | WS_EX_NOACTIVATE as isize);
        assert_eq!(restore_no_activate_exstyle(applied_owned, added_owned), Some(0x0000_0100));

        // Already having WS_EX_NOACTIVATE is a no-op.
        assert_eq!(compute_no_activate_exstyle(0x0020_0100 | WS_EX_NOACTIVATE as isize, false), None);
        // Restore with none of the targeted bits set is a no-op.
        assert_eq!(restore_no_activate_exstyle(0x0020_0100, true), None);
        assert_eq!(restore_no_activate_exstyle(0x0004_0100, false), None);
    }

    #[test]
    fn no_activate_list_round_trips_and_skips_bad_lines() {
        let held = vec![
            (1234, 56, "MSPaintApp".to_string(), true),
            (98765, 4321, "Intermediate D3D Window".to_string(), false),
        ];
        assert_eq!(parse_no_activate(&no_activate_lines(&held)), held);
        let valid_hex = encode_hex("Notepad");
        let noisy = format!(
            "12 34 {valid_hex}\n\
             15 36 {valid_hex} 1\n\
             16 37 {valid_hex} 0\n\
             zero\n\
             0 5 {valid_hex} 1\n\
             7 8\n\
             12 34 nothex 1\n\
             12 34 abc 0\n\
             8 9 {valid_hex} 2\n\
             8 9 {valid_hex} 1 extra\n\
             -1 2 {valid_hex} 1\n"
        );
        assert_eq!(
            parse_no_activate(&noisy),
            vec![
                (12, 34, "Notepad".to_string(), false),
                (15, 36, "Notepad".to_string(), true),
                (16, 37, "Notepad".to_string(), false),
            ]
        );
        assert!(parse_no_activate("").is_empty());
    }

    fn base_sample(now_ms: u64, guard_front: Hwnd, front_root: Hwnd, front_is_target: bool) -> FocusSample {
        FocusSample {
            now_ms,
            guard_front,
            guard_is_target: false,
            guard_put_away: false,
            front_root,
            front_is_target,
            front_is_shell: false,
            mouse_down: false,
            mouse_edge: false,
            pointer_root: 0,
            pointer_is_shell: false,
            switch_key_down: false,
            switch_key_edge: false,
        }
    }

    #[test]
    fn focus_tracker_allows_quick_click_between_samples() {
        let mut tracker = FocusTracker::default();
        assert_eq!(tracker.observe(base_sample(10, 100, 100, true)), FocusDecision::Same);
        // User clicked and released quickly on B (200) between 2 ms samples.
        let mut click = base_sample(12, 100, 200, true);
        click.mouse_edge = true;
        click.pointer_root = 200;
        assert_eq!(tracker.observe(click), FocusDecision::ChosenByPerson(200));
    }

    #[test]
    fn focus_tracker_allows_delayed_activation_after_click_on_target_or_taskbar() {
        for (pointer_root, pointer_is_shell) in [(200, false), (900, true)] {
            let mut tracker = FocusTracker::default();
            let mut click = base_sample(10, 100, 100, false);
            click.guard_front = 100;
            click.front_root = 100;
            click.mouse_edge = true;
            click.pointer_root = pointer_root;
            click.pointer_is_shell = pointer_is_shell;
            assert_eq!(tracker.observe(click), FocusDecision::Same);

            // Windows activates B 30 ms later after the mouse button is already up.
            let activate = base_sample(40, 100, 200, true);
            assert_eq!(tracker.observe(activate), FocusDecision::ChosenByPerson(200));
        }
    }

    #[test]
    fn focus_tracker_allows_alt_tab_held_and_quick_alt_tab_release() {
        // Alt+Tab still held while switcher UI shows, then released onto B.
        let mut tracker = FocusTracker::default();
        let mut alt_ui = base_sample(10, 100, 777, false);
        alt_ui.front_is_shell = true;
        alt_ui.switch_key_down = true;
        alt_ui.switch_key_edge = true;
        assert_eq!(tracker.observe(alt_ui), FocusDecision::OtherApp);

        let released_b = base_sample(180, 100, 200, true);
        assert_eq!(tracker.observe(released_b), FocusDecision::ChosenByPerson(200));

        // Very quick Alt+Tab / Win+number completed between samples before polling caught the hold.
        let mut fast = FocusTracker::default();
        let mut fast_switch = base_sample(50, 100, 200, true);
        fast_switch.switch_key_edge = true;
        assert_eq!(fast.observe(fast_switch), FocusDecision::ChosenByPerson(200));
    }

    #[test]
    fn focus_tracker_rejects_self_focus_steal_even_while_typing_in_a() {
        let mut tracker = FocusTracker::default();
        let initial = FocusSample { pointer_root: 100, ..base_sample(10, 100, 100, false) };
        assert_eq!(tracker.observe(initial), FocusDecision::Same);

        // User clicks and types in A (100), then B (200) pushes forward on its own.
        let mut click_a = base_sample(20, 100, 100, false);
        click_a.mouse_edge = true;
        click_a.pointer_root = 100;
        assert_eq!(tracker.observe(click_a), FocusDecision::Same);

        let mut steal = base_sample(30, 100, 200, true);
        steal.pointer_root = 100;
        assert_eq!(tracker.observe(steal), FocusDecision::StoleFocus);
    }

    #[test]
    fn a_window_the_person_puts_away_is_not_brought_back() {
        let mut tracker = FocusTracker::default();
        // The person clicks the minimize button of A (100): a click on A, not on B.
        let click = FocusSample { mouse_edge: true, pointer_root: 100, ..base_sample(10, 100, 100, false) };
        assert_eq!(tracker.observe(click), FocusDecision::Same);
        // Windows minimizes A and brings the next window forward, which is the agent's.
        let next = FocusSample { guard_put_away: true, pointer_root: 200, ..base_sample(14, 100, 200, true) };
        assert_eq!(tracker.observe(next), FocusDecision::ChosenByPerson(200));

        // Back in A, B taking the front on its own is still caught.
        let back = FocusSample { guard_is_target: true, mouse_edge: true, pointer_root: 900, pointer_is_shell: true, ..base_sample(5000, 200, 100, false) };
        assert_eq!(tracker.observe(back), FocusDecision::ChosenByPerson(100));
        assert_eq!(tracker.observe(base_sample(9000, 100, 100, false)), FocusDecision::Same);
        assert_eq!(tracker.observe(base_sample(9002, 100, 200, true)), FocusDecision::StoleFocus);

        // Another app coming forward instead is left alone, as before.
        let other = FocusSample { guard_put_away: true, ..base_sample(9100, 100, 300, false) };
        assert_eq!(FocusTracker::default().observe(other), FocusDecision::OtherApp);
    }

    #[test]
    fn focus_tracker_rejects_steal_under_drag_started_in_a() {
        let mut tracker = FocusTracker::default();
        let mut drag_a = base_sample(10, 100, 100, false);
        drag_a.mouse_down = true;
        drag_a.pointer_root = 100;
        assert_eq!(tracker.observe(drag_a), FocusDecision::Same);

        // B steals foreground under the cursor while mouse is still held down from A.
        let mut pop_b = base_sample(20, 100, 200, true);
        pop_b.mouse_down = true;
        pop_b.pointer_root = 200;
        assert_eq!(tracker.observe(pop_b), FocusDecision::StoleFocus);
    }

    #[test]
    fn focus_tracker_tracks_person_leaving_chosen_target_for_other_app() {
        let mut tracker = FocusTracker::default();
        let mut choose_b = base_sample(10, 100, 200, true);
        choose_b.mouse_edge = true;
        choose_b.pointer_root = 200;
        assert_eq!(tracker.observe(choose_b), FocusDecision::ChosenByPerson(200));

        // Transient zero foreground should not wipe the chosen target state.
        assert_eq!(tracker.observe(base_sample(15, 200, 0, false)), FocusDecision::Same);
        assert!(tracker.recent_switch_to(200, 15));

        // Guard is now B (guard_is_target = true); user goes back to A (non-target, non-shell)
        // via taskbar click or Alt+Tab. Switch evidence for leaving B must be disarmed so an
        // immediate self-steal by B right afterward is still caught and restored to A.
        let mut leave_to_a = base_sample(30, 200, 100, false);
        leave_to_a.guard_is_target = true;
        leave_to_a.mouse_edge = true;
        leave_to_a.pointer_root = 900;
        leave_to_a.pointer_is_shell = true;
        assert_eq!(tracker.observe(leave_to_a), FocusDecision::ChosenByPerson(100));
        assert!(!tracker.recent_switch_to(200, 30));

        let steal_after_leave = base_sample(80, 100, 200, true);
        assert_eq!(tracker.observe(steal_after_leave), FocusDecision::StoleFocus);

        // Same check when leaving B back to A with Alt+Tab / Win+key.
        let mut choose_b2 = base_sample(100, 100, 200, true);
        choose_b2.switch_key_edge = true;
        assert_eq!(tracker.observe(choose_b2), FocusDecision::ChosenByPerson(200));

        let mut leave_alt = base_sample(120, 200, 100, false);
        leave_alt.guard_is_target = true;
        leave_alt.switch_key_edge = true;
        assert_eq!(tracker.observe(leave_alt), FocusDecision::ChosenByPerson(100));

        let steal_after_alt_leave = base_sample(160, 100, 200, true);
        assert_eq!(tracker.observe(steal_after_alt_leave), FocusDecision::StoleFocus);
    }

    #[test]
    fn latch_bits_releases_press_and_prime_true_keeps_recent_click() {
        let mut tracker = FocusTracker::default();
        // Press starts on A (100), then releases before next watch_step: must not stick press_began_on.
        let down = SwitchKeyBits { mouse_down: true, mouse_edge: true, switch_key_down: false, switch_key_edge: false };
        tracker.latch_bits(down, 100, false, 10);
        let up = SwitchKeyBits { mouse_down: false, mouse_edge: false, switch_key_down: false, switch_key_edge: false };
        tracker.latch_bits(up, 100, false, 15);
        assert!(tracker.press_began_on.is_none());

        // Subsequent quick click on B (200) must latch onto B and survive prime(..., true).
        let click_b = SwitchKeyBits { mouse_down: false, mouse_edge: true, switch_key_down: false, switch_key_edge: false };
        tracker.latch_bits(click_b, 200, false, 20);
        tracker.prime(100, true);
        assert!(tracker.recent_switch_to(200, 30));
        assert_eq!(tracker.observe(base_sample(30, 100, 200, true)), FocusDecision::ChosenByPerson(200));
    }

    #[test]
    fn start_guard_and_idle_switch_handle_idle_switches_and_steals() {
        assert_eq!(decide_start_guard(0, true, false, Some(100), false), StartAction::GuardCurrentAsPerson(0));
        assert_eq!(decide_start_guard(100, false, false, Some(100), false), StartAction::GuardCurrentAsPerson(100));
        assert_eq!(decide_start_guard(200, true, false, None, false), StartAction::AdoptTarget(200));
        assert_eq!(decide_start_guard(200, true, false, Some(200), false), StartAction::AdoptTarget(200));
        assert_eq!(decide_start_guard(200, true, false, Some(100), true), StartAction::AdoptTarget(200));
        assert_eq!(decide_start_guard(200, true, false, Some(100), false), StartAction::RestorePerson(100));
        // Task-switcher / shell surface in front must never become the person's guarded window.
        assert_eq!(decide_start_guard(0x51092, false, true, Some(100), false), StartAction::PreservePriorWhileSwitching(100));
        assert_eq!(decide_start_guard(0x51092, false, true, None, false), StartAction::PreservePriorWhileSwitching(0));

        // Input tick advanced while idle even if another app consumed GetAsyncKeyState bit 0.
        assert!(idle_switch_detected(Some(1000), 1200, false, false));
        // Input tick unchanged and no switch gesture bits: treat as unattended idle steal.
        assert!(!idle_switch_detected(Some(1000), 1000, false, false));
        // Switch key/mouse bit or recent switch while tick unchanged still counts as user switch.
        assert!(idle_switch_detected(Some(1000), 1000, true, false));
        assert!(idle_switch_detected(Some(1000), 1000, false, true));
    }

    #[test]
    fn shell_switch_classes_cover_taskbar_thumbnails_and_alt_tab() {
        for name in [
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "TaskListThumbnailWnd",
            "XamlExplorerHostIslandWindow",
            "MultitaskingViewFrame",
            "TaskSwitcherWnd",
            "TaskSwitcherOverlayWnd",
            "ForegroundStaging",
        ] {
            assert!(is_shell_switch_class(name), "{name} should be recognized as switch surface");
        }
        assert!(!is_shell_switch_class("Windows.UI.Core.CoreWindow"));
        assert!(!is_shell_switch_class("Notepad"));
    }

    #[test]
    fn shell_switch_observed_detects_seq_advance_and_grace_window() {
        assert!(!shell_switch_observed(5, 5, None, 1000));
        // Sequence counter advancing always proves a shell switch occurred, even past grace window.
        assert!(shell_switch_observed(5, 6, None, 1000));
        assert!(shell_switch_observed(5, 6, Some(10), 5000));
        // Same sequence counter still honors recent shell switch within SWITCH_GRACE_MS (including t=0).
        assert!(shell_switch_observed(5, 5, Some(0), 0));
        assert!(shell_switch_observed(5, 5, Some(1000), 1000 + SWITCH_GRACE_MS));
        assert!(!shell_switch_observed(5, 5, Some(1000), 1000 + SWITCH_GRACE_MS + 1));
    }

    #[test]
    fn ghost_unminimize_mode_clears_visible_style_when_no_activate_is_held() {
        assert_eq!(choose_ghost_unminimize_mode(false, true), GhostUnminimizeMode::NotMinimized);
        assert_eq!(choose_ghost_unminimize_mode(false, false), GhostUnminimizeMode::NotMinimized);
        assert_eq!(choose_ghost_unminimize_mode(true, true), GhostUnminimizeMode::ClearVisibleStyleThenShowNoActivate);
        assert_eq!(choose_ghost_unminimize_mode(true, false), GhostUnminimizeMode::ShowNoActivateOnly);
    }

    #[test]
    fn taskbar_active_tab_choice_restores_person_or_clears_desktop_without_fighting_switches() {
        // Person's real window is foreground: resync Explorer's active tab to person's window.
        assert_eq!(choose_taskbar_active_tab(200, 100, false, false), Some(100));
        // Desktop or null foreground: clear active tab highlight (0 => NULL).
        assert_eq!(choose_taskbar_active_tab(200, 0, false, false), Some(0));
        assert_eq!(choose_taskbar_active_tab(200, 300, false, true), Some(0));
        // Person already switched to target or is inside a shell switcher: never override.
        assert_eq!(choose_taskbar_active_tab(200, 200, false, false), None);
        assert_eq!(choose_taskbar_active_tab(200, 400, true, false), None);
        assert_eq!(choose_taskbar_active_tab(200, 0, true, false), None);
    }

    #[test]
    fn ghost_drop_plan_preserves_window_when_user_adopted_target_mid_stroke() {
        // Normal minimized ghost restores minimized state and z-order, clearing WS_EX_NOACTIVATE first.
        assert_eq!(
            choose_ghost_drop_plan(true, true, false, false, true, true, false),
            GhostDropPlan {
                clear_noactivate_first: true,
                re_minimize: true,
                restore_position: false,
                restore_z_order: true,
                demote_topmost_only: false,
                restore_layered: true,
            }
        );
        // Normal moved off-screen ghost restores position and z-order.
        assert_eq!(
            choose_ghost_drop_plan(false, false, true, false, true, true, false),
            GhostDropPlan {
                clear_noactivate_first: false,
                re_minimize: false,
                restore_position: true,
                restore_z_order: true,
                demote_topmost_only: false,
                restore_layered: true,
            }
        );
        // User Alt+Tab'd to a minimized/moved target mid-stroke: keep it visible, on-screen, and in
        // front; only clear WS_EX_NOACTIVATE, restore opacity, and demote temporary topmost.
        assert_eq!(
            choose_ghost_drop_plan(true, true, true, false, true, true, true),
            GhostDropPlan {
                clear_noactivate_first: true,
                re_minimize: false,
                restore_position: false,
                restore_z_order: false,
                demote_topmost_only: true,
                restore_layered: true,
            }
        );
        // Originally topmost window adopted by user does not get demoted out of topmost.
        assert_eq!(
            choose_ghost_drop_plan(false, false, false, true, true, true, true),
            GhostDropPlan {
                clear_noactivate_first: true,
                re_minimize: false,
                restore_position: false,
                restore_z_order: false,
                demote_topmost_only: false,
                restore_layered: true,
            }
        );
    }

    #[test]
    fn pen_loan_switch_and_finish_loan_detect_user_switches_without_adopting_shell() {
        // Steady foreground on person's window (100) while target is 200 -> no switch.
        assert!(!pen_loan_saw_switch(100, 200, 100, false, false, false, false));
        // Target came forward on its own with no Alt/Win or shell surface -> not counted as user switch.
        assert!(!pen_loan_saw_switch(100, 200, 200, true, false, false, false));
        // Alt/Win held or edge during stroke -> user switched.
        assert!(pen_loan_saw_switch(100, 200, 100, false, false, true, false));
        assert!(pen_loan_saw_switch(100, 200, 100, false, false, false, true));
        // Task-switcher / taskbar became foreground -> user switched.
        assert!(pen_loan_saw_switch(100, 200, 0x51092, false, true, false, false));
        // Foreground moved to unrelated third window 300 -> user switched.
        assert!(pen_loan_saw_switch(100, 200, 300, false, false, false, false));

        // finish_synthetic_loan must never adopt a shell/task-switcher surface and must preserve
        // switch-key evidence while Alt/Win or switcher is active.
        assert_eq!(
            decide_finish_synthetic_loan(0x51092, true, true, true, true, true),
            FinishLoanAction::PreserveSwitchEvidence
        );
        assert_eq!(
            decide_finish_synthetic_loan(200, false, true, false, true, false),
            FinishLoanAction::PreserveSwitchEvidence
        );
        assert_eq!(
            decide_finish_synthetic_loan(200, false, true, false, false, true),
            FinishLoanAction::PreserveSwitchEvidence
        );
        assert_eq!(
            decide_finish_synthetic_loan(200, false, true, true, false, false),
            FinishLoanAction::AdoptFront
        );
        assert_eq!(
            decide_finish_synthetic_loan(200, false, false, true, false, false),
            FinishLoanAction::ResetTransient
        );
        assert_eq!(
            decide_finish_synthetic_loan(100, false, true, false, false, false),
            FinishLoanAction::ResetTransient
        );
    }

    #[test]
    fn only_pointer_only_engines_need_the_pen_and_plain_win32_windows_get_posted_mouse() {
        for plain in ["WindowsForms10.Window.8.app.0.34f5582_r6_ad1", "Notepad", "Static", "ULWTest", "Edit", "SDL_app", "Chrome_WidgetWin_1", "Qt5152QWindowIcon", "MozillaWindowClass"] {
            assert!(!class_ignores_posted_mouse(plain), "{plain} must take posted mouse");
        }
        for pointer_only in ["ApplicationFrameWindow", "Windows.UI.Core.CoreWindow", "WinUIDesktopWin32WindowClass", "HwndWrapper[App;;123]", "Microsoft.UI.Content.DesktopChildSiteBridge", "Windows.UI.Composition.DesktopWindowContentBridge"] {
            assert!(class_ignores_posted_mouse(pointer_only), "{pointer_only} needs the pen");
        }
    }

    #[test]
    fn ghost_ulw_windows_are_only_allowed_on_screen_and_keep_their_marker_across_recovery_lines() {
        assert!(ghost_ulw_allowed(false));
        assert!(!ghost_ulw_allowed(true));
        let saved = GhostSaved {
            hwnd: 0x77,
            owner_pid: 9,
            class_name: "WinUIDesktopULWTest".into(),
            orig_exstyle: 0xc0000,
            had_layered: true,
            orig_key: 0,
            orig_alpha: 255,
            orig_layered_flags: GHOST_ULW_FLAGS,
            orig_transitions_disabled: false,
            z_anchors: vec![],
            was_topmost: false,
            was_minimized: false,
            unminimized: false,
            moved: false,
            raised: true,
            orig_rect: (200, 200, 600, 500),
            orig_placement_flags: 0,
            orig_placement_show: 1,
            orig_min_pos: (-1, -1),
            orig_max_pos: (-1, -1),
            orig_normal_rect: (200, 200, 600, 500),
            has_rgn: true,
        };
        let lines = ghost_lines(std::slice::from_ref(&saved));
        assert_eq!(parse_ghost(&lines), vec![saved]);
    }

    #[test]
    fn ghost_saved_round_trips_and_skips_malformed_lines() {
        let records = vec![
            GhostSaved {
                hwnd: 0x12345,
                owner_pid: 4242,
                class_name: "MSPaintApp".into(),
                orig_exstyle: 0x0004_0100,
                had_layered: false,
                orig_key: 0,
                orig_alpha: 255,
                orig_layered_flags: 0,
                orig_transitions_disabled: false,
                z_anchors: vec![0x54321, 0x54320, 0x54319],
                was_topmost: false,
                was_minimized: false,
                unminimized: false,
                moved: true,
                raised: true,
                orig_rect: (-400, 120, 600, 820),
                orig_placement_flags: 0,
                orig_placement_show: 1,
                orig_min_pos: (-1, -1),
                orig_max_pos: (-1, -1),
                orig_normal_rect: (-400, 120, 600, 820),
                has_rgn: true,
            },
            GhostSaved {
                hwnd: 0x99999,
                owner_pid: 777,
                class_name: "Custom Class With Spaces".into(),
                orig_exstyle: (WS_EX_LAYERED | WS_EX_TOPMOST) as isize,
                had_layered: true,
                orig_key: 0x00FF_00FF,
                orig_alpha: 200,
                orig_layered_flags: LWA_ALPHA,
                orig_transitions_disabled: true,
                z_anchors: Vec::new(),
                was_topmost: true,
                was_minimized: true,
                unminimized: true,
                moved: false,
                raised: false,
                orig_rect: (-32000, -32000, -31840, -31972),
                orig_placement_flags: WPF_RESTORETOMAXIMIZED,
                orig_placement_show: 2,
                orig_min_pos: (-32000, -32000),
                orig_max_pos: (-8, -8),
                orig_normal_rect: (100, 80, 1100, 780),
                has_rgn: false,
            },
        ];
        let text = ghost_lines(&records);
        assert_eq!(parse_ghost(&text), records);

        let good_hex = encode_hex("Notepad");
        let noisy = format!(
            "bad line\n\
             0 10 {good_hex} 0 0 0 0 0 0 - 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
             {text}\
             123 45 zzz 0 0 0 0 0 0 - 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
             123 45 {good_hex} 0 2 0 0 0 0 - 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
             123 45 {good_hex} 0 0 0 0 0 0 10,0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
             123 45\n\
             {line} extra\n",
            line = text.lines().next().unwrap()
        );
        assert_eq!(parse_ghost(&noisy), records);
        assert!(parse_ghost("").is_empty());
    }

    #[test]
    fn recovery_matches_window_verifies_existence_pid_and_class_name() {
        assert!(recovery_matches_window(4242, "MSPaintApp", true, 4242, "MSPaintApp"));
        assert!(!recovery_matches_window(4242, "MSPaintApp", false, 4242, "MSPaintApp"));
        assert!(!recovery_matches_window(4242, "MSPaintApp", true, 9999, "MSPaintApp"));
        assert!(!recovery_matches_window(4242, "MSPaintApp", true, 4242, "Notepad"));
        assert!(!recovery_matches_window(4242, "", true, 4242, ""));
    }

    #[test]
    fn select_z_order_anchors_filters_irrelevant_siblings_and_stops_at_band_boundary() {
        let sib = |hwnd, pid, owned_by_root, visible, topmost| ZOrderSibling {
            hwnd,
            pid,
            owned_by_root,
            visible,
            topmost,
        };
        let siblings = [
            sib(10, 999, false, true, false),  // deskcrew own overlay -> skip
            sib(11, 200, true, true, false),   // owned popup -> skip
            sib(12, 200, false, false, false), // invisible helper -> skip
            sib(20, 300, false, true, false),  // 1st valid anchor
            sib(21, 301, false, true, false),  // 2nd valid anchor
            sib(22, 302, false, true, false),  // 3rd valid anchor (beyond old 2-anchor limit)
            sib(30, 400, false, true, true),   // topmost band boundary -> stop!
            sib(40, 500, false, true, false),  // past boundary -> not included
        ];
        assert_eq!(select_z_order_anchors(&siblings, 999, false), vec![20, 21, 22]);

        // For a topmost target, collects visible topmost siblings and stops on non-topmost.
        let top_siblings = [
            sib(100, 999, false, true, true),
            sib(101, 200, false, true, true),
            sib(102, 201, false, true, true),
            sib(103, 202, false, true, false),
        ];
        assert_eq!(select_z_order_anchors(&top_siblings, 999, true), vec![101, 102]);
    }

    #[test]
    fn choose_z_order_restore_prefers_nearest_surviving_anchor_else_leaves_without_foreground_or_bottom() {
        // Never raised, un-minimized, or moved: skip restore completely.
        assert_eq!(
            choose_z_order_restore(50, false, false, false, false, &[10, 20], |_| true),
            ZOrderAction::Leave
        );
        // Nearest two saved anchors closed, 3rd survives -> picks 3rd anchor directly.
        assert_eq!(
            choose_z_order_restore(50, false, true, true, false, &[10, 20, 30, 40], |h| h == 30 || h == 40),
            ZOrderAction::Behind { anchor: 30, demote_first: true, promote_first: false }
        );
        // Already non-topmost (no need to demote with HWND_NOTOPMOST) -> demote_first is false.
        assert_eq!(
            choose_z_order_restore(50, false, false, true, true, &[10, 20], |h| h == 20),
            ZOrderAction::Behind { anchor: 20, demote_first: false, promote_first: false }
        );
        // All saved anchors gone while currently topmost -> only demotes out of topmost (never foreground/bottom).
        assert_eq!(
            choose_z_order_restore(50, false, true, true, false, &[10, 20], |_| false),
            ZOrderAction::TopOfNonTopmost { demote_first: true }
        );
        // All saved anchors gone while already non-topmost -> Leave (never moves to foreground or HWND_BOTTOM).
        assert_eq!(
            choose_z_order_restore(50, false, false, true, true, &[10, 20], |_| false),
            ZOrderAction::Leave
        );
        // Originally at the very top of non-topmost (empty anchor list) and parked at bottom -> return to top.
        assert_eq!(
            choose_z_order_restore(50, false, false, true, true, &[], |_| false),
            ZOrderAction::TopOfNonTopmost { demote_first: false }
        );
        // Topmost target lowered while moved -> re-promote behind surviving topmost anchor or TopOfTopmost.
        assert_eq!(
            choose_z_order_restore(50, true, false, true, true, &[100, 101], |h| h == 101),
            ZOrderAction::Behind { anchor: 101, demote_first: false, promote_first: true }
        );
        assert_eq!(
            choose_z_order_restore(50, true, false, true, true, &[100], |_| false),
            ZOrderAction::TopOfTopmost
        );
        // Never chooses self or 0 as anchor.
        assert_eq!(
            choose_z_order_restore(50, false, false, true, false, &[0, 50, 60], |_| true),
            ZOrderAction::Behind { anchor: 60, demote_first: false, promote_first: false }
        );
    }

    #[test]
    fn on_screen_sample_points_handles_off_screen_and_narrow_visible_strips() {
        let single = [(0, 0, 1920, 1080, true)];
        // Completely off-screen: zero sample points.
        assert!(on_screen_sample_points((2500, 200, 800, 600), &single).is_empty());
        assert!(on_screen_sample_points((-900, 100, 800, 600), &single).is_empty());
        // Narrow 20px visible strip at right edge: all sample points fall inside [1900, 1920) x [100, 700).
        let strip = on_screen_sample_points((1900, 100, 800, 600), &single);
        assert!(!strip.is_empty());
        assert!(strip.iter().all(|&(x, y)| (1900..1920).contains(&x) && (100..700).contains(&y)));
        // Narrow 2px visible sliver at left edge: still produces sample points inside [0, 2).
        let sliver = on_screen_sample_points((-798, 100, 800, 600), &single);
        assert!(!sliver.is_empty());
        assert!(sliver.iter().all(|&(x, y)| (0..2).contains(&x) && (100..700).contains(&y)));
    }

    #[test]
    fn write_file_atomic_creates_overwrites_and_cleans_up_temp_files() {
        let dir = std::env::temp_dir().join(format!("deskcrew-atomic-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("state.txt");
        write_file_atomic(&file, "first\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first\n");
        write_file_atomic(&file, "second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "second\n");
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.txt".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restored_exstyle_restores_only_targeted_bits() {
        let extra = 0x0000_0100_isize; // WS_EX_WINDOWEDGE
        let orig_plain = extra;
        let mutated = orig_plain | WS_EX_LAYERED as isize | WS_EX_NOACTIVATE as isize | WS_EX_APPWINDOW as isize | 0x0000_0200;
        // Normal drop leaves WS_EX_NOACTIVATE | WS_EX_APPWINDOW to NoActivate::drop, clears WS_EX_LAYERED, preserves unrelated bits.
        assert_eq!(
            restored_exstyle(mutated, orig_plain, false),
            orig_plain | WS_EX_NOACTIVATE as isize | WS_EX_APPWINDOW as isize | 0x0000_0200
        );
        // Crash/panic recovery clears WS_EX_LAYERED, WS_EX_NOACTIVATE, and paired WS_EX_APPWINDOW.
        assert_eq!(restored_exstyle(mutated, orig_plain, true), orig_plain | 0x0000_0200);

        // Pre-existing WS_EX_LAYERED, WS_EX_NOACTIVATE, and WS_EX_APPWINDOW are preserved.
        let orig_all = extra | WS_EX_LAYERED as isize | WS_EX_NOACTIVATE as isize | WS_EX_APPWINDOW as isize;
        assert_eq!(restored_exstyle(mutated, orig_all, false), orig_all | 0x0000_0200);
        assert_eq!(restored_exstyle(mutated, orig_all, true), orig_all | 0x0000_0200);
    }

    #[test]
    fn compute_on_screen_shift_handles_on_screen_off_screen_and_oversized() {
        let single = [(0, 0, 1920, 1080, true)];
        // Already on screen: zero shift.
        assert_eq!(compute_on_screen_shift((100, 100, 900, 700), &[(200, 200), (500, 400)], &single, Some((0, 0, 1920, 1080))), Some((0, 0)));

        // Partially off right edge: brings entire window cleanly onto screen.
        let shift = compute_on_screen_shift((1500, 100, 2300, 700), &[(1800, 300), (2100, 400)], &single, Some((0, 0, 1920, 1080))).unwrap();
        assert_eq!(shift, (-380, 0));
        assert!(1800 + shift.0 >= 0 && 2100 + shift.0 < 1920);

        // Completely off left edge: shifts window right so all points are on screen.
        let shift_l = compute_on_screen_shift((-1200, 100, -400, 700), &[(-900, 250), (-600, 450)], &single, Some((0, 0, 1920, 1080))).unwrap();
        assert_eq!(shift_l, (1200, 0));
        assert!(-900 + shift_l.0 >= 0 && -600 + shift_l.0 < 1920);

        // Window larger than monitor, off-screen points: shifts points bbox inside monitor with margin.
        let shift_big = compute_on_screen_shift((-500, -500, 2500, 1500), &[(-200, 300), (100, 400)], &single, Some((0, 0, 1920, 1080))).unwrap();
        assert!(-200 + shift_big.0 >= 0 && 100 + shift_big.0 < 1920);
        assert_eq!(shift_big.1, 0);

        // Stroke wider than all monitors combined cannot fit on screen.
        assert_eq!(compute_on_screen_shift((0, 0, 3000, 500), &[(0, 100), (2500, 100)], &single, Some((0, 0, 1920, 1080))), None);

        // Dual monitors: prefers preferred monitor when points fit there.
        let dual = [(0, 0, 1920, 1080, true), (1920, 0, 1920, 1080, false)];
        let shift_d = compute_on_screen_shift((3400, 100, 4200, 700), &[(3700, 300), (4000, 400)], &dual, Some((1920, 0, 1920, 1080))).unwrap();
        assert_eq!(shift_d, (-360, 0));
        assert!(3700 + shift_d.0 >= 1920 && 4000 + shift_d.0 < 3840);
    }

    #[test]
    fn point_rect_and_pinhole_geometry_handle_boundaries_dpi_and_overflow() {
        let rect = (150, 120, 1206, 870);
        assert!(point_in_rect((150, 120), rect));
        assert!(point_in_rect((1205, 869), rect));
        assert!(!point_in_rect((149, 120), rect));
        assert!(!point_in_rect((1206, 120), rect));
        assert!(!point_in_rect((150, 870), rect));
        assert!(point_in_rect((-100, -50), (-200, -100, 0, 0)));

        assert!(point_near_touchdown((300, 400), (300, 400), 24));
        assert!(point_near_touchdown((324, 376), (300, 400), 24));
        assert!(!point_near_touchdown((325, 400), (300, 400), 24));
        assert!(!point_near_touchdown((i32::MAX, i32::MIN), (i32::MIN, i32::MAX), 24));

        // Normal 1.0x DPI pinhole: 9x9 centered at (300 - 150, 400 - 120) = (150, 280).
        assert_eq!(compute_pinhole_rgn_rect(rect, (300, 400), 1.0, 4), Some((146, 276, 155, 285)));
        // Clamped cleanly at top-left and bottom-right edges.
        assert_eq!(compute_pinhole_rgn_rect(rect, (150, 120), 1.0, 4), Some((0, 0, 5, 5)));
        assert_eq!(compute_pinhole_rgn_rect(rect, (1205, 869), 1.0, 4), Some((1051, 745, 1056, 750)));
        // High-DPI app scaling (2.0x) scales window-relative coordinates down cleanly.
        assert_eq!(compute_pinhole_rgn_rect((100, 100, 500, 500), (300, 300), 2.0, 4), Some((96, 96, 105, 105)));
        // Invalid scale falls back to 1.0; out-of-rect point or degenerate rect returns None.
        assert_eq!(compute_pinhole_rgn_rect(rect, (300, 400), f32::NAN, 4), Some((146, 276, 155, 285)));
        assert_eq!(compute_pinhole_rgn_rect(rect, (149, 400), 1.0, 4), None);
        assert_eq!(compute_pinhole_rgn_rect(rect, (1206, 400), 1.0, 4), None);
        assert_eq!(compute_pinhole_rgn_rect((100, 100, 100, 500), (100, 200), 1.0, 4), None);
    }

    fn raise_obs(
        elapsed_ms: u64,
        cursor: Option<(i32, i32)>,
        mouse_button_down: bool,
        mouse_button_edge: bool,
    ) -> GhostRaiseObservation {
        GhostRaiseObservation {
            elapsed_ms,
            cursor,
            target_rect: (150, 120, 1206, 870),
            touchdown: (300, 400),
            mouse_button_down,
            mouse_button_edge,
        }
    }

    #[test]
    fn ghost_raise_gate_raises_immediately_when_idle_outside_rect() {
        let mut gate = GhostRaiseGate::new(None);
        assert_eq!(gate.step(raise_obs(0, Some((50, 50)), false, false)), GhostRaiseGateDecision::RaiseNow);
        // Old click (>= 100 ms) also allows immediate raise.
        let mut old_click = GhostRaiseGate::new(Some(GHOST_CLICK_SETTLE_MS));
        assert_eq!(old_click.step(raise_obs(0, Some((50, 50)), false, false)), GhostRaiseGateDecision::RaiseNow);
        // None cursor (e.g. own synthetic pen cursor filtered out) with no clicks raises immediately.
        let mut own_pen = GhostRaiseGate::new(None);
        assert_eq!(own_pen.step(raise_obs(0, None, false, false)), GhostRaiseGateDecision::RaiseNow);
    }

    #[test]
    fn ghost_raise_gate_waits_for_recent_click_and_button_down() {
        // Pre-existing click 40 ms ago waits until 60 ms more elapse (total 100 ms).
        let mut gate = GhostRaiseGate::new(Some(40));
        assert_eq!(gate.step(raise_obs(0, Some((50, 50)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(gate.step(raise_obs(59, Some((50, 50)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(gate.step(raise_obs(60, Some((50, 50)), false, false)), GhostRaiseGateDecision::RaiseNow);

        // Fresh click edge resets the 100 ms settle window; held button keeps waiting while down.
        let mut click_gate = GhostRaiseGate::new(None);
        assert_eq!(click_gate.step(raise_obs(0, Some((50, 50)), true, true)), GhostRaiseGateDecision::Wait);
        assert_eq!(click_gate.step(raise_obs(50, Some((50, 50)), true, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(click_gate.step(raise_obs(149, Some((50, 50)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(click_gate.step(raise_obs(150, Some((50, 50)), false, false)), GhostRaiseGateDecision::RaiseNow);
    }

    #[test]
    fn ghost_raise_gate_waits_for_cursor_inside_rect_to_leave_or_settle() {
        // Cursor starts inside rect and moves out to click another window -> settles 100 ms after move before raising.
        let mut leave = GhostRaiseGate::new(None);
        assert_eq!(leave.step(raise_obs(0, Some((500, 420)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(leave.step(raise_obs(20, Some((80, 80)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(leave.step(raise_obs(119, Some((80, 80)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(leave.step(raise_obs(120, Some((80, 80)), false, false)), GhostRaiseGateDecision::RaiseNow);

        // Stationary cursor inside rect settles after 100 ms instead of blocking for 2 s.
        let mut stationary = GhostRaiseGate::new(None);
        assert_eq!(stationary.step(raise_obs(0, Some((500, 420)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(stationary.step(raise_obs(99, Some((500, 420)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(stationary.step(raise_obs(100, Some((500, 420)), false, false)), GhostRaiseGateDecision::RaiseNow);

        // Moving cursor inside rect keeps extending settle until it stops or hits max_wait_ms.
        let mut moving = GhostRaiseGate::new(None);
        for step in 0..40 {
            let t = step * 50;
            assert_eq!(moving.step(raise_obs(t, Some((500 + step as i32, 420)), false, false)), GhostRaiseGateDecision::Wait);
        }
        assert_eq!(moving.step(raise_obs(GHOST_RAISE_MAX_WAIT_MS, Some((540, 420)), false, false)), GhostRaiseGateDecision::RaiseNow);
    }

    #[test]
    fn ghost_raise_gate_bounds_50hz_click_storm_and_applies_pinhole_grace() {
        // Continuous 50 Hz clicking away from touchdown waits up to 2000 ms, then raises on the first button-up sample.
        let mut storm = GhostRaiseGate::new(None);
        for i in 0..100 {
            let t = i * 20;
            assert_eq!(storm.step(raise_obs(t, Some((500, 420)), false, true)), GhostRaiseGateDecision::Wait);
        }
        assert_eq!(storm.step(raise_obs(2000, Some((500, 420)), true, true)), GhostRaiseGateDecision::Wait);
        assert_eq!(storm.step(raise_obs(2005, Some((500, 420)), false, false)), GhostRaiseGateDecision::RaiseNow);

        // During the 200 ms post-timeout grace, a cursor sitting on top of the touchdown pinhole waits until it moves off or grace expires.
        let mut pinhole = GhostRaiseGate::new(None);
        assert_eq!(pinhole.step(raise_obs(0, Some((302, 398)), false, true)), GhostRaiseGateDecision::Wait);
        assert_eq!(pinhole.step(raise_obs(2000, Some((302, 398)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(pinhole.step(raise_obs(2199, Some((302, 398)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(pinhole.step(raise_obs(2200, Some((302, 398)), false, false)), GhostRaiseGateDecision::RaiseNow);

        // Moving off the pinhole during grace lets it raise right away.
        let mut move_off = GhostRaiseGate::new(None);
        assert_eq!(move_off.step(raise_obs(0, Some((300, 400)), false, true)), GhostRaiseGateDecision::Wait);
        assert_eq!(move_off.step(raise_obs(2000, Some((300, 400)), false, false)), GhostRaiseGateDecision::Wait);
        assert_eq!(move_off.step(raise_obs(2015, Some((450, 480)), false, false)), GhostRaiseGateDecision::RaiseNow);
    }

    #[test]
    fn parse_ghost_accepts_legacy_29_field_and_new_30_field_records() {
        let hex = encode_hex("MSPaintApp");
        let legacy = format!("111 222 {hex} 2097408 0 0 255 0 0 333,444 0 1 1 0 1 10 20 800 600 0 2 0 0 -1 -1 10 20 800 600\n");
        let with_rgn = format!("111 222 {hex} 2097408 0 0 255 0 0 333,444 0 1 1 0 1 10 20 800 600 0 2 0 0 -1 -1 10 20 800 600 1\n");
        let bad_rgn = format!("111 222 {hex} 2097408 0 0 255 0 0 333,444 0 1 1 0 1 10 20 800 600 0 2 0 0 -1 -1 10 20 800 600 2\n");
        let p_legacy = parse_ghost(&legacy);
        assert_eq!(p_legacy.len(), 1);
        assert!(!p_legacy[0].has_rgn);
        let p_rgn = parse_ghost(&with_rgn);
        assert_eq!(p_rgn.len(), 1);
        assert!(p_rgn[0].has_rgn);
        assert!(parse_ghost(&bad_rgn).is_empty());
    }
}
