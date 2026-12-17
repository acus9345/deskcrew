// Starting apps, and the clipboard. Both go through Windows itself, not through any window.
use crate::win::{self, Hwnd};
use std::{
    collections::HashSet,
    ptr::{copy_nonoverlapping, null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{BHID_EnumItems, IEnumShellItems, IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING},
    },
    core::{HSTRING, PWSTR},
};
use windows_sys::Win32::{
    Foundation::GlobalFree,
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
            RegisterClipboardFormatW, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
    },
    UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNOACTIVATE},
};

const CF_UNICODETEXT: u32 = 13;
const MAX_CLIPBOARD_CHARS: usize = 8000;
const WINDOW_TIMEOUT: Duration = Duration::from_secs(6);
const LAUNCH_WATCH: Duration = Duration::from_millis(20);
/// How long a new window of another program waits for one of the launched program's own.
const OTHER_APP_GRACE: Duration = Duration::from_millis(1200);
const LAUNCH_SETTLE: Duration = Duration::from_millis(2500);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// A path, a URL or a program on PATH: Windows can open these directly.
fn shell_open(file: &str, args: &str) -> Result<(), String> {
    let (verb, file_w, args_w) = (wide("open"), wide(file), wide(args));
    let code = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), file_w.as_ptr(), args_w.as_ptr(), null(), SW_SHOWNOACTIVATE) };
    if code as isize > 32 { Ok(()) } else { Err(format!("Windows could not open '{file}'")) }
}

fn pwstr(value: PWSTR) -> String {
    let text = unsafe { value.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(value.0 as *const _)) };
    text
}

/// Installed apps by display name, including Store apps that have no file to run.
fn start_menu() -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from("shell:AppsFolder"), None) else { return out };
        let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else { return out };
        loop {
            let mut slot = [None];
            let mut got = 0;
            if items.Next(&mut slot, Some(&mut got)).is_err() || got == 0 {
                return out;
            }
            let Some(item) = slot[0].take() else { return out };
            if let (Ok(name), Ok(id)) = (item.GetDisplayName(SIGDN_NORMALDISPLAY), item.GetDisplayName(SIGDN_PARENTRELATIVEPARSING)) {
                out.push((pwstr(name), pwstr(id)));
            }
        }
    }
}

fn start(app: &str, args: &str) -> Result<(), String> {
    let lower = app.to_lowercase();
    let is_path = app.contains('\\') || app.contains('/') || app.contains(':') || lower.ends_with(".exe");
    if is_path {
        return shell_open(app, args);
    }
    // Store apps run through their alias: a direct start misses the libraries they ship with.
    let alias = std::env::var_os("LOCALAPPDATA").map(|root| std::path::Path::new(&root).join("Microsoft\\WindowsApps").join(format!("{lower}.exe")));
    if let Some(alias) = alias.filter(|path| path.exists()) {
        return shell_open(&alias.to_string_lossy(), args);
    }
    // A Start Menu entry opened through Explorer takes no arguments, so with arguments the app's
    // own name (App Paths, PATH) goes first, and an entry that is a program file is run directly.
    if !args.is_empty() && shell_open(app, args).is_ok() {
        return Ok(());
    }
    let apps = start_menu();
    if let Some((_, id)) = apps.iter().find(|(name, _)| name.to_lowercase() == lower) {
        return open_entry(id, args);
    }
    if args.is_empty() && shell_open(app, args).is_ok() {
        return Ok(());
    }
    let close: Vec<&str> = apps.iter().filter(|(name, _)| name.to_lowercase().contains(&lower)).map(|(name, _)| name.as_str()).collect();
    match close.as_slice() {
        [] => Err(format!("no app named '{app}' in the Start Menu or on PATH")),
        [only] => {
            let found = apps.iter().find(|(name, _)| name == only);
            open_entry(found.map_or("", |(_, id)| id), args)
        }
        many => Err(format!("'{app}' could be: {}", many.iter().take(8).copied().collect::<Vec<_>>().join(", "))),
    }
}

/// Open a Start Menu entry: a program file directly, so it gets its arguments, and anything else
/// (Store apps, shortcuts by id) through Explorer.
fn open_entry(id: &str, args: &str) -> Result<(), String> {
    if !args.is_empty() && id.to_lowercase().ends_with(".exe") && std::path::Path::new(id).exists() {
        return shell_open(id, args);
    }
    shell_open("explorer.exe", &format!(r"shell:AppsFolder\{id}"))
}

/// Start an app and return its first new window, if one appears in time. Unless `front` is set,
/// the person keeps their window: the new one goes behind it, however often it tries to come up.
/// Chromium browsers by name or path.
fn is_chromium_browser(app: &str) -> bool {
    let name = app.to_lowercase();
    let name = name.rsplit(['\\', '/']).next().unwrap_or(&name);
    ["msedge", "microsoft edge", "chrome", "chromium", "brave", "vivaldi", "opera"].iter().any(|browser| name.starts_with(browser))
}

/// A Chromium browser keeps every click and key while its window is covered all over, and runs
/// them only once part of it shows. Started with its cover check off, it takes them behind the
/// person's windows as it does in front.
fn taking_input_covered(args: &str) -> String {
    const SWITCH: &str = "--disable-features=CalculateNativeWinOcclusion";
    if args.contains("CalculateNativeWinOcclusion") {
        return args.to_string();
    }
    match args.find("--disable-features=") {
        Some(at) => format!("{}{SWITCH},{}", &args[..at], &args[at + "--disable-features=".len()..]),
        None if args.trim().is_empty() => SWITCH.to_string(),
        None => format!("{SWITCH} {args}"),
    }
}

/// The program a launch starts, as its file name without `.exe`: only known when `app` names a
/// program or a path to one, not a Start Menu name.
fn program_name(app: &str) -> Option<String> {
    let lower = app.to_lowercase();
    let stem = std::path::Path::new(&lower).file_stem()?.to_string_lossy().to_string();
    (!stem.is_empty() && !stem.contains(' ')).then_some(stem)
}

pub fn launch(app: &str, args: &str, front: bool) -> Result<Option<Hwnd>, String> {
    let browser = is_chromium_browser(app);
    let args = if browser { taking_input_covered(args) } else { args.to_string() };
    let args = args.as_str();
    let before: HashSet<Hwnd> = win::top_level().into_iter().collect();
    let pids_before: HashSet<u32> = before.iter().map(|hwnd| win::pid(*hwnd)).collect();
    let person = win::FocusGuard::take();
    // Agents run under the app in front, and Windows lets that app's descendants take focus once:
    // the service would pass that on to the first app it opens. A lock stops it ever happening,
    // and Windows lifts the lock by itself the moment the person switches windows.
    let _lock = (!front).then(win::ForegroundLock::take);
    // Hooked before the process starts, so its window goes behind the person's the moment it exists.
    let _behind = (!front && person.front() != 0).then(|| crate::behind::launch_watch(person.front(), &before, program_name(app), crate::behind::process_ids()));
    start(app, args)?;
    let started = Instant::now();
    // Another app can open a window at the same moment: a new window of the program started is
    // the one. A program that hands its window to another process, as Store apps do, has none,
    // so any new window counts once none of its own has shown for a while.
    let wanted = std::path::Path::new(app).file_stem().map(|stem| stem.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut other: Option<(Hwnd, Instant)> = None;
    let mut opened = None;
    while started.elapsed() < WINDOW_TIMEOUT {
        thread::sleep(LAUNCH_WATCH);
        if !front {
            person.hold_against(&before);
        }
        let fresh: Vec<win::Win> = win::list().into_iter().filter(|w| !before.contains(&w.hwnd)).collect();
        if let Some(own) = fresh.iter().find(|w| w.app.to_lowercase() == wanted) {
            opened = Some(own.hwnd);
            break;
        }
        if let Some(first) = fresh.first() {
            let (hwnd, since) = *other.get_or_insert((first.hwnd, Instant::now()));
            if since.elapsed() >= OTHER_APP_GRACE {
                opened = Some(hwnd);
                break;
            }
        }
    }
    let Some(hwnd) = opened.or(other.map(|(hwnd, _)| hwnd)) else { return Ok(None) };
    // The new window is the agent's: its taskbar button is not left flashing for the person.
    win::note_worked_in(hwnd);
    // A browser already running opened this window in its old process, which kept its cover check.
    if browser && win::is_chromium(hwnd) && !pids_before.contains(&win::pid(hwnd)) {
        win::note_takes_input_covered(win::pid(hwnd));
    }
    if !front {
        // Apps keep reaching for the front for a while after their window appears.
        let appeared = Instant::now();
        while appeared.elapsed() < LAUNCH_SETTLE {
            // A Store app's own process shows up inside its frame a moment after the frame.
            win::note_worked_in(hwnd);
            person.hold_against(&before);
            person.keep_behind(hwnd);
            thread::sleep(LAUNCH_WATCH);
        }
    }
    Ok(Some(hwnd))
}

fn open_clipboard() -> Result<(), String> {
    for _ in 0..25 {
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err("another program is holding the clipboard".into())
}

pub const NO_CLIPBOARD_TEXT: &str = "(no text on the clipboard)";

/// Decode NUL-terminated UTF-16 clipboard text up to `max_units`, backing off before a trailing
/// high surrogate so non-BMP characters (e.g. emoji) are never split at the limit.
fn decode_utf16_capped(units: &[u16], max_units: usize) -> String {
    let nul = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let mut take = nul.min(max_units);
    if take > 0 && nul > take && (0xD800..=0xDBFF).contains(&units[take - 1]) {
        take -= 1;
    }
    String::from_utf16_lossy(&units[..take])
}

pub fn clipboard_text() -> Result<String, String> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return Ok(NO_CLIPBOARD_TEXT.into());
        }
        open_clipboard()?;
        let data = GetClipboardData(CF_UNICODETEXT);
        let mut text = String::new();
        if !data.is_null() {
            let locked = GlobalLock(data) as *const u16;
            if !locked.is_null() {
                let units = GlobalSize(data) / 2;
                let slice = std::slice::from_raw_parts(locked, units);
                text = decode_utf16_capped(slice, MAX_CLIPBOARD_CHARS);
                GlobalUnlock(data);
            }
        }
        CloseClipboard();
        Ok(text)
    }
}

pub fn clipboard_seq() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub fn set_clipboard(text: &str) -> Result<(), String> {
    let _loan = CLIPBOARD_LOAN.lock().unwrap_or_else(|e| e.into_inner());
    put_on_clipboard(&[(CF_UNICODETEXT, units_as_bytes(&wide(text)))])
}

fn units_as_bytes(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|u| u.to_le_bytes()).collect()
}

/// Empty the clipboard and put these formats on it, opening it once so no one sees half of it.
/// Returns `Err((message, emptied))`, where `emptied` tells callers whether `EmptyClipboard` ran.
fn put_on_clipboard_checked(formats: &[(u32, Vec<u8>)]) -> Result<(), (String, bool)> {
    unsafe {
        open_clipboard().map_err(|e| (e, false))?;
        EmptyClipboard();
        for (format, bytes) in formats {
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
            if memory.is_null() {
                CloseClipboard();
                return Err(("not enough memory for the clipboard".into(), true));
            }
            let locked = GlobalLock(memory) as *mut u8;
            if locked.is_null() {
                GlobalFree(memory);
                CloseClipboard();
                return Err(("Windows could not lock the clipboard memory".into(), true));
            }
            copy_nonoverlapping(bytes.as_ptr(), locked, bytes.len());
            GlobalUnlock(memory);
            if SetClipboardData(*format, memory).is_null() {
                GlobalFree(memory);
                CloseClipboard();
                return Err(("Windows refused the clipboard text".into(), true));
            }
        }
        CloseClipboard();
        Ok(())
    }
}

fn put_on_clipboard(formats: &[(u32, Vec<u8>)]) -> Result<(), String> {
    put_on_clipboard_checked(formats).map_err(|(e, _)| e)
}

/// Clipboard formats that are a handle to something other than a block of memory (a bitmap, a
/// metafile, a palette, or a private handle), which cannot be copied as bytes. Windows makes the
/// bitmap ones again from the DIB that is kept.
fn handle_format(format: u32) -> bool {
    matches!(format, 2 | 3 | 9 | 14 | 0x80 | 0x82 | 0x83 | 0x8E) || (0x200..=0x3FF).contains(&format)
}

/// Clipboard text that clipboard history, cloud clipboard and clipboard managers leave out.
fn quiet_format() -> u32 {
    let name = wide("ExcludeClipboardContentFromMonitorProcessing");
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

/// Registered `"PNG"` clipboard format (preserves 8-bit alpha in Windows 11 Paint).
pub fn png_clipboard_format() -> u32 {
    let name = wide("PNG");
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

/// Serializes clipboard loans across concurrent agents so one agent's paste cannot overwrite
/// another agent's lent text or corrupt the person's saved clipboard.
static CLIPBOARD_LOAN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Everything that was on the clipboard before an agent borrowed it to paste: text, pictures,
/// copied files, all of it. Automatically restores on drop if `put_back` was not reached.
pub struct SavedClipboard {
    _loan: std::sync::MutexGuard<'static, ()>,
    formats: Vec<(u32, Vec<u8>)>,
    /// Which change of the clipboard the agent's own text was, once it is put there.
    lent: Option<u32>,
    restored: bool,
}

impl SavedClipboard {
    pub fn take() -> Result<SavedClipboard, String> {
        let loan = CLIPBOARD_LOAN.lock().unwrap_or_else(|e| e.into_inner());
        let mut formats = Vec::new();
        unsafe {
            open_clipboard()?;
            let mut format = 0;
            loop {
                format = EnumClipboardFormats(format);
                if format == 0 {
                    break;
                }
                if handle_format(format) {
                    continue;
                }
                let data = GetClipboardData(format);
                if data.is_null() {
                    continue;
                }
                let locked = GlobalLock(data) as *const u8;
                if locked.is_null() {
                    continue;
                }
                let size = GlobalSize(data);
                let copy = if size == 0 { Vec::new() } else { std::slice::from_raw_parts(locked, size).to_vec() };
                formats.push((format, copy));
                GlobalUnlock(data);
            }
            CloseClipboard();
        }
        Ok(SavedClipboard { _loan: loan, formats, lent: None, restored: false })
    }

    fn write_kept(&self) -> Result<(), String> {
        if self.formats.is_empty() {
            return put_on_clipboard(&[]);
        }
        let quiet = quiet_format();
        let mut formats = self.formats.clone();
        if quiet != 0 && !formats.iter().any(|(format, _)| *format == quiet) {
            formats.push((quiet, vec![0; 4]));
        }
        put_on_clipboard(&formats)
    }

    /// Put the agent's text on the clipboard, kept out of the person's clipboard history.
    pub fn lend(&mut self, text: &str) -> Result<(), String> {
        self.lend_format(CF_UNICODETEXT, &units_as_bytes(&wide(text)))
    }

    /// Put raw bytes in a single clipboard format on the clipboard, kept out of clipboard history.
    pub fn lend_format(&mut self, format: u32, bytes: &[u8]) -> Result<(), String> {
        let quiet = quiet_format();
        let entry = (format, bytes.to_vec());
        let res = if quiet != 0 {
            put_on_clipboard_checked(&[entry, (quiet, vec![0; 4])])
        } else {
            put_on_clipboard_checked(&[entry])
        };
        if let Err((err, emptied)) = res {
            if emptied {
                let _ = self.write_kept();
            }
            return Err(err);
        }
        self.lent = Some(unsafe { GetClipboardSequenceNumber() });
        Ok(())
    }

    fn restore_inner(&mut self) -> Result<(), String> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        if self.lent.is_none() {
            return Ok(());
        }
        if self.lent.is_some_and(|lent| unsafe { GetClipboardSequenceNumber() } != lent) {
            return Ok(());
        }
        // Putting it back is not a new copy, so history does not get it twice.
        let res = self.write_kept();
        if res.is_ok() {
            self.formats.clear();
        }
        res
    }

    /// Put the person's clipboard back, unless they copied something new in the meantime.
    pub fn put_back(mut self) -> Result<(), String> {
        self.restore_inner()
    }
}

impl Drop for SavedClipboard {
    fn drop(&mut self) {
        let _ = self.restore_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsers_get_their_cover_check_turned_off() {
        assert!(is_chromium_browser("msedge") && is_chromium_browser(r"C:\Program Files\Google\Chrome\Application\chrome.exe"));
        assert!(!is_chromium_browser("notepad"));
        assert_eq!(taking_input_covered(""), "--disable-features=CalculateNativeWinOcclusion");
        assert_eq!(taking_input_covered("--new-window x"), "--disable-features=CalculateNativeWinOcclusion --new-window x");
        assert_eq!(taking_input_covered("--disable-features=Foo x"), "--disable-features=CalculateNativeWinOcclusion,Foo x");
    }

    #[test]
    fn decode_utf16_capped_respects_nul_and_surrogate_pairs() {
        assert_eq!(decode_utf16_capped(&[], 10), "");
        assert_eq!(decode_utf16_capped(&[b'a' as u16, 0, b'b' as u16], 10), "a");
        // Non-BMP emoji U+1F600 encodes as [0xD83D, 0xDE00]; capping at 1 unit must not leave a lone surrogate.
        let emoji: Vec<u16> = "a\u{1F600}b".encode_utf16().collect();
        assert_eq!(decode_utf16_capped(&emoji, 2), "a");
        assert_eq!(decode_utf16_capped(&emoji, 3), "a\u{1F600}");
        assert_eq!(decode_utf16_capped(&emoji, 4), "a\u{1F600}b");
    }
}
