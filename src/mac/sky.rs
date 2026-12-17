// Private SkyLight calls, looked up at run time, so background strokes reach Chromium, Electron and
// GTK windows that drop events posted the ordinary way. Every call is optional: with a symbol
// missing (or DESKCREW_MAC_NO_SKYLIGHT set) the caller falls back to CGEventPostToPid.
// Nothing here activates an app or raises a window.
use super::ffi::CGEventRef;
use std::{
    ffi::{CString, c_char, c_int, c_void},
    sync::OnceLock,
};

const RTLD_NOW: c_int = 2;
/// `RTLD_DEFAULT`: search every image already loaded.
const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
const SKYLIGHT: &str = "/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

#[repr(C)]
#[derive(Default)]
struct Psn {
    high: u32,
    low: u32,
}

type PostToPid = unsafe extern "C" fn(i32, CGEventRef);
type PostRecord = unsafe extern "C" fn(*const Psn, *const u8) -> i32;
type PsnForPid = unsafe extern "C" fn(i32, *mut Psn) -> i32;
type MainConnection = unsafe extern "C" fn() -> c_int;
type OrderWindow = unsafe extern "C" fn(c_int, u32, c_int, u32) -> i32;

struct Sky {
    post: PostToPid,
    record: Option<(PostRecord, PsnForPid)>,
    order: Option<(MainConnection, OrderWindow)>,
}

fn symbol(handle: *mut c_void, name: &str) -> Option<*mut c_void> {
    let name = CString::new(name).ok()?;
    let found = unsafe { dlsym(handle, name.as_ptr()) };
    (!found.is_null()).then_some(found)
}

fn load() -> Option<Sky> {
    if std::env::var_os("DESKCREW_MAC_NO_SKYLIGHT").is_some() {
        return None;
    }
    let path = CString::new(SKYLIGHT).ok()?;
    let handle = unsafe { dlopen(path.as_ptr(), RTLD_NOW) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: each symbol is cast to the signature the system library documents for it in
    // yabai, Lakr233/bgclick and trycua/cua, which all call them the same way.
    unsafe {
        let post = std::mem::transmute::<*mut c_void, PostToPid>(symbol(handle, "SLEventPostToPid")?);
        let record = match (symbol(handle, "SLPSPostEventRecordTo"), symbol(RTLD_DEFAULT, "GetProcessForPID").or_else(|| symbol(handle, "GetProcessForPID"))) {
            (Some(record), Some(psn)) => Some((std::mem::transmute::<*mut c_void, PostRecord>(record), std::mem::transmute::<*mut c_void, PsnForPid>(psn))),
            _ => None,
        };
        let order = match (symbol(handle, "SLSMainConnectionID"), symbol(handle, "SLSOrderWindow")) {
            (Some(main), Some(order)) => Some((std::mem::transmute::<*mut c_void, MainConnection>(main), std::mem::transmute::<*mut c_void, OrderWindow>(order))),
            _ => None,
        };
        Some(Sky { post, record, order })
    }
}

fn sky() -> Option<&'static Sky> {
    static SKY: OnceLock<Option<Sky>> = OnceLock::new();
    SKY.get_or_init(load).as_ref()
}

/// Whether strokes can go out through SkyLight.
pub fn available() -> bool {
    sky().is_some()
}

/// Post an event to one app through SkyLight. False when SkyLight is not there: the caller posts
/// it the ordinary way. The event is not released here.
pub fn post_to_pid(pid: i32, event: CGEventRef) -> bool {
    match sky() {
        Some(sky) => {
            unsafe { (sky.post)(pid, event) };
            true
        }
        None => false,
    }
}

/// The 248-byte record that makes a window the app's key window (`focus`) or takes that away,
/// without bringing the app or the window forward.
pub fn focus_record(window: u32, focus: bool) -> [u8; 248] {
    let mut bytes = [0u8; 248];
    bytes[0x04] = 0xf8;
    bytes[0x08] = if focus { 0x01 } else { 0x02 };
    bytes[0x3a] = 0x10;
    bytes[0x20..0x30].fill(0xff);
    bytes[0x3c..0x40].copy_from_slice(&window.to_le_bytes());
    bytes
}

/// Unused: the record layout is unverified and posting it made the hosted test form vanish.
#[allow(dead_code)]
/// Make `window` key in its app (or not) without raising it. Silent no-op without SkyLight.
pub fn focus_without_raise(pid: i32, window: u32, focus: bool) {
    let Some((record, psn_for)) = sky().and_then(|s| s.record) else { return };
    let mut psn = Psn::default();
    if unsafe { psn_for(pid, &mut psn) } != 0 {
        return;
    }
    let bytes = focus_record(window, focus);
    unsafe { record(&psn, bytes.as_ptr()) };
}

/// Ask the window server to put `window` just below `relative`. macOS only allows this for
/// windows the caller owns, so the answer can be a quiet no; callers check where the window ended up.
pub fn order_below(window: u32, relative: u32) -> bool {
    let Some((main, order)) = sky().and_then(|s| s.order) else { return false };
    unsafe { order(main(), window, -1, relative) == 0 }
}

/// Chromium, Electron and similar apps drop a first event that arrives without a click before it,
/// so a click off the window primes them. Matched by whole words of the app's name.
pub fn needs_decoy(app: &str) -> bool {
    const KNOWN: [&str; 17] = [
        "chrome", "chromium", "edge", "brave", "opera", "vivaldi", "arc", "electron", "slack", "discord", "code", "cursor", "teams", "notion", "figma", "obsidian", "signal",
    ];
    app.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|word| KNOWN.contains(&word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_focus_record_names_the_window_and_the_direction() {
        let on = focus_record(0x0102_0304, true);
        assert_eq!(on.len(), 248);
        assert_eq!((on[0x04], on[0x08], on[0x3a]), (0xf8, 0x01, 0x10));
        assert_eq!(&on[0x3c..0x40], &[4, 3, 2, 1]);
        assert!(on[0x20..0x30].iter().all(|&b| b == 0xff));
        assert_eq!(focus_record(7, false)[0x08], 0x02);
        assert_eq!(on[0x30], 0);
    }

    #[test]
    fn decoys_go_to_chromium_family_apps_only() {
        assert!(needs_decoy("Google Chrome"));
        assert!(needs_decoy("Visual Studio Code"));
        assert!(needs_decoy("Slack"));
        assert!(!needs_decoy("Archive Utility"));
        assert!(!needs_decoy("TextEdit"));
        assert!(!needs_decoy("Codec Tester"));
    }
}
