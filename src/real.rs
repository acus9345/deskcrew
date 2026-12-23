// The real keyboard, and the real mouse for an agent the person has let borrow it. One agent at a
// time, it waits for a pause in the person's own typing, and it puts focus and the pointer back.
pub use crate::motion::{pace, trace};
use crate::win::{self, Hwnd};
use std::{
    mem::zeroed,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::POINT,
    System::SystemInformation::GetTickCount,
    UI::{
        Input::KeyboardAndMouse::{
            GetLastInputInfo, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
            KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, LASTINPUTINFO, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
            MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE,
            VK_F1, VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NEXT, VK_OEM_COMMA,
            VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PAUSE, VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT,
            VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP, VkKeyScanW,
        },
        WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN},
    },
};

/// Canvases sample the pointer on their own clock, so a press has to last and arrive after the move.
const ARRIVE: Duration = Duration::from_millis(25);
const PRESS: Duration = Duration::from_millis(40);
const HOLD_LIMIT: Duration = Duration::from_secs(30);
/// A window just brought forward drops the first press if it comes too soon.
const FOCUS_SETTLE: Duration = Duration::from_millis(350);
/// The pen needs far less: a pen press reaches a window as soon as it is on top, and strokes
/// arrived whole with no wait at all in WPF; these leave a margin.
const PEN_SETTLE: Duration = Duration::from_millis(50);
const PEN_DRAIN: Duration = Duration::from_millis(30);
/// Input already sent still has to reach the app before focus can move away from it.
pub const DRAIN: Duration = Duration::from_millis(120);
const FOCUS_MOVED: &str = "stopped: focus moved away from that window, so nothing more was typed";
const QUIET_FOR: Duration = Duration::from_millis(350);
const QUIET_TIMEOUT: Duration = Duration::from_secs(3);

/// Shortcuts that end a session or reach the shell: refused unless asked for with --force.
/// Marks our own mouse events, so the shield against hidden ones lets them through.
pub const OURS: usize = 0x6465_736B;

/// Shortcuts that end a session or reach the shell: refused unless asked for with --force.
/// Defined as virtual keys rather than layout-dependent strings so non-Latin layouts cannot bypass them.
const RISKY: [&[VIRTUAL_KEY]; 9] = [
    &[VK_MENU, VK_F1 + 3],              // alt+f4
    &[VK_LWIN, b'L' as u16],            // win+l
    &[VK_LWIN, b'R' as u16],            // win+r
    &[VK_LWIN, b'D' as u16],            // win+d
    &[VK_LWIN, b'X' as u16],            // win+x
    &[VK_MENU, VK_TAB],                 // alt+tab
    &[VK_CONTROL, VK_SHIFT, VK_ESCAPE], // ctrl+shift+esc
    &[VK_LWIN, b'E' as u16],            // win+e
    &[VK_LWIN, b'M' as u16],            // win+m
];

fn send(inputs: &[INPUT]) {
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: OURS } },
    }
}

fn keyboard(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

/// A key as a keyboard sends it, with its scan code, which is all that many games read.
fn key(vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    keyboard(vk, unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16, flags)
}

/// A character, whatever key types it.
fn unicode(unit: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    keyboard(0, unit, KEYEVENTF_UNICODE | flags)
}

/// A real pointer move, which XAML and raw-input apps see and SetCursorPos does not reach.
pub fn move_to(x: i32, y: i32) {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as i64;
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as i64;
        let dx = ((x - left) as i64 * 65536 + width - 1) / width;
        let dy = ((y - top) as i64 * 65536 + height - 1) / height;
        send(&[mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_ABSOLUTE, dx as i32, dy as i32, 0)]);
    }
}

fn press(right: bool, down: bool) {
    let flags = match (right, down) {
        (false, true) => MOUSEEVENTF_LEFTDOWN,
        (false, false) => MOUSEEVENTF_LEFTUP,
        (true, true) => MOUSEEVENTF_RIGHTDOWN,
        (true, false) => MOUSEEVENTF_RIGHTUP,
    };
    send(&[mouse(flags, 0, 0, 0)]);
}

pub fn click(x: i32, y: i32, right: bool, double: bool) {
    move_to(x, y);
    thread::sleep(ARRIVE);
    for _ in 0..if double { 2 } else { 1 } {
        press(right, true);
        thread::sleep(PRESS);
        press(right, false);
        thread::sleep(PRESS);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

pub type MouseButton = Button;

/// Shift, Ctrl and Alt held through a drag or a stroke.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const NONE: Modifiers = Modifiers(0);
    const SHIFT: u8 = 1;
    const CONTROL: u8 = 2;
    const ALT: u8 = 4;

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }

    pub fn virtual_keys(self) -> Vec<VIRTUAL_KEY> {
        [(Self::SHIFT, VK_SHIFT), (Self::CONTROL, VK_CONTROL), (Self::ALT, VK_MENU)].into_iter().filter(|(bit, _)| self.has(*bit)).map(|(_, vk)| vk).collect()
    }

    /// The MK_ bits a mouse message carries. Alt has none: it shows only in the keyboard state.
    pub fn mouse_keys(self) -> usize {
        const MK_SHIFT: usize = 0x4;
        const MK_CONTROL: usize = 0x8;
        (if self.has(Self::SHIFT) { MK_SHIFT } else { 0 }) | (if self.has(Self::CONTROL) { MK_CONTROL } else { 0 })
    }

    /// "shift", "ctrl+alt" and so on.
    pub fn parse(spec: &str) -> Result<Modifiers, String> {
        if spec.trim().is_empty() {
            return Err("--with needs a key: use shift, ctrl or alt, joined with +".into());
        }
        let mut bits = 0;
        for part in spec.split('+').map(str::trim) {
            if part.is_empty() {
                return Err(format!("empty modifier in '{spec}': use shift, ctrl or alt, joined with +"));
            }
            bits |= match part.to_lowercase().as_str() {
                "shift" => Self::SHIFT,
                "ctrl" | "control" => Self::CONTROL,
                "alt" => Self::ALT,
                other => return Err(format!("unknown key '{other}' in --with: use shift, ctrl or alt, joined with +")),
            };
        }
        Ok(Modifiers(bits))
    }
}

impl Button {
    pub fn named(word: &str) -> Option<Button> {
        match word.to_lowercase().as_str() {
            "left" => Some(Button::Left),
            "right" => Some(Button::Right),
            "middle" => Some(Button::Middle),
            "back" => Some(Button::Back),
            "forward" => Some(Button::Forward),
            _ => None,
        }
    }
}

fn press_button(button: Button, down: bool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP};
    let extra = if down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP };
    match button {
        Button::Left => press(false, down),
        Button::Right => press(true, down),
        Button::Middle => send(&[mouse(if down { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP }, 0, 0, 0)]),
        Button::Back => send(&[mouse(extra, 0, 0, 1)]),
        Button::Forward => send(&[mouse(extra, 0, 0, 2)]),
    }
}

pub fn press_times(x: i32, y: i32, button: Button, times: u32) {
    move_to(x, y);
    thread::sleep(ARRIVE);
    for _ in 0..times {
        press_button(button, true);
        thread::sleep(PRESS);
        press_button(button, false);
        thread::sleep(PRESS);
    }
}

#[derive(Clone)]
enum Held {
    Keys(Vec<(VIRTUAL_KEY, bool)>),
    Mouse(Button),
}

/// What is held down, and which agent holds it.
static HELD: Mutex<Vec<(String, Held)>> = Mutex::new(Vec::new());
static HOLDS: AtomicU64 = AtomicU64::new(0);

/// The real keyboard and mouse are shared, so only one agent holds anything at a time: ask this
/// before `hold_keys` and `hold_button`.
pub fn may_hold(who: &str) -> Result<(), String> {
    match HELD.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(holder, _)| holder != who) {
        Some((holder, _)) => Err(format!("{holder} is holding a key or button: wait for it to let go")),
        None => Ok(()),
    }
}

fn hold(who: &str, held: Held) {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).push((who.to_string(), held));
    let this = HOLDS.fetch_add(1, Ordering::Relaxed) + 1;
    let who = who.to_string();
    thread::spawn(move || {
        thread::sleep(HOLD_LIMIT);
        if HOLDS.load(Ordering::Relaxed) == this {
            release_of(&who);
        }
    });
}

/// Keys stay down across commands, so they let go by themselves if the agent forgets. The window
/// comes to the front for them, and stays there: that is for the caller to undo.
pub fn hold_keys(who: &str, chord: &Chord, root: Hwnd, surfaces: &[Hwnd], stop: &AtomicBool) -> Result<(), String> {
    come_forward(win::key_window(root), FOCUS_SETTLE)?;
    check_front(root, surfaces)?;
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    set_keys(chord, true);
    hold(who, Held::Keys(chord.keys.clone()));
    Ok(())
}

pub fn hold_button(who: &str, x: i32, y: i32, button: Button) {
    move_to(x, y);
    thread::sleep(ARRIVE);
    press_button(button, true);
    hold(who, Held::Mouse(button));
}

pub fn holding() -> bool {
    !HELD.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

pub fn holding_keys() -> bool {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(_, held)| matches!(held, Held::Keys(_)))
}

/// Let go of what one agent holds.
pub fn release_of(who: &str) -> usize {
    release(|holder| holder == who)
}

/// Let go of everything every agent holds.
pub fn release_all() -> usize {
    release(|_| true)
}

fn release(chosen: impl Fn(&str) -> bool) -> usize {
    let held: Vec<Held> = {
        let mut all = HELD.lock().unwrap_or_else(|e| e.into_inner());
        let (gone, kept): (Vec<_>, Vec<_>) = all.drain(..).partition(|(holder, _)| chosen(holder));
        *all = kept;
        gone.into_iter().map(|(_, held)| held).collect()
    };
    for item in held.iter().rev() {
        match item {
            Held::Keys(keys) => set_keys(&Chord { keys: keys.clone(), modified: false }, false),
            Held::Mouse(button) => press_button(*button, false),
        }
    }
    held.len()
}

pub fn wheel(x: i32, y: i32, notches: i32, sideways: bool) {
    const MOUSEEVENTF_HWHEEL: windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS = 0x1000;
    move_to(x, y);
    thread::sleep(ARRIVE);
    let flag = if sideways { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL };
    for chunk in crate::motion::wheel_chunks(notches, crate::motion::MAX_SCROLL_NOTCHES) {
        send(&[mouse(flag, 0, 0, (chunk * 120) as u32)]);
    }
}

/// Press, follow the path, and always let go of the button and any keys held for it.
pub fn stroke(path: &[(f32, f32)], button: Button, modifiers: Modifiers, stop: &AtomicBool, mut moved: impl FnMut(i32, i32)) -> bool {
    let Some(first) = path.first() else { return true };
    let keys = modifiers.virtual_keys();
    move_to(first.0 as i32, first.1 as i32);
    thread::sleep(ARRIVE);
    for vk in &keys {
        send(&[key(*vk, 0)]);
    }
    press_button(button, true);
    thread::sleep(PRESS);
    let finished = pace(path, stop, |at, x, y| {
        move_to(x, y);
        if at % 3 == 0 {
            moved(x, y);
        }
    });
    thread::sleep(PRESS);
    press_button(button, false);
    for vk in keys.iter().rev() {
        send(&[key(*vk, KEYEVENTF_KEYUP)]);
    }
    finished
}

fn named_key(name: &str) -> Option<(VIRTUAL_KEY, bool)> {
    let lower = name.to_lowercase();
    let found = match lower.as_str() {
        "enter" | "return" => (VK_RETURN, false),
        "tab" => (VK_TAB, false),
        "esc" | "escape" => (VK_ESCAPE, false),
        "space" | "spacebar" => (VK_SPACE, false),
        "backspace" | "back" => (VK_BACK, false),
        "delete" | "del" => (VK_DELETE, true),
        "insert" | "ins" => (VK_INSERT, true),
        "home" => (VK_HOME, true),
        "end" => (VK_END, true),
        "pageup" | "pgup" => (VK_PRIOR, true),
        "pagedown" | "pgdn" => (VK_NEXT, true),
        "left" => (VK_LEFT, true),
        "right" => (VK_RIGHT, true),
        "up" => (VK_UP, true),
        "down" => (VK_DOWN, true),
        "ctrl" | "control" => (VK_CONTROL, false),
        "shift" => (VK_SHIFT, false),
        "alt" => (VK_MENU, false),
        "pause" | "break" => (VK_PAUSE, false),
        "plus" | "equal" | "equals" => (VK_OEM_PLUS, false),
        "minus" => (VK_OEM_MINUS, false),
        "comma" => (VK_OEM_COMMA, false),
        "period" => (VK_OEM_PERIOD, false),
        "win" | "meta" | "cmd" | "windows" | "super" => (VK_LWIN, true),
        _ => {
            if let Some(number) = lower.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
                && (1..=24).contains(&number) {
                    return Some((VK_F1 + number - 1, false));
                }
            let mut chars = lower.chars();
            let (c, None) = (chars.next()?, chars.next()) else { return None };
            if c.is_ascii_lowercase() {
                return Some((c.to_ascii_uppercase() as u16, false));
            }
            if c.is_ascii_digit() {
                return Some((c as u16, false));
            }
            let Ok(unit) = u16::try_from(u32::from(c)) else { return None };
            let scan = unsafe { VkKeyScanW(unit) };
            if scan == -1 {
                return None;
            }
            ((scan as u16) & 0xFF, false)
        }
    };
    Some(found)
}

#[derive(Debug)]
pub struct Chord {
    pub keys: Vec<(VIRTUAL_KEY, bool)>,
    pub modified: bool,
}

impl Chord {
    /// The modifier bits a mouse message carries, for a modified click with no keyboard.
    /// Its Shift, Ctrl and Alt, as virtual keys.
    pub fn modifiers(&self) -> Vec<u16> {
        self.keys.iter().map(|(vk, _)| *vk).filter(|vk| matches!(*vk, VK_SHIFT | VK_CONTROL | VK_MENU)).collect()
    }

    pub fn mouse_keys(&self) -> usize {
        const MK_SHIFT: usize = 0x04;
        const MK_CONTROL: usize = 0x08;
        self.keys.iter().fold(0, |bits, (vk, _)| match *vk {
            VK_SHIFT => bits | MK_SHIFT,
            VK_CONTROL => bits | MK_CONTROL,
            _ => bits,
        })
    }

    pub fn has_win(&self) -> bool {
        self.keys.iter().any(|(vk, _)| matches!(*vk, VK_LWIN | VK_RWIN))
    }

    /// If this chord includes the Windows key, return `(ctrl, shift, alt, main_key)` when there is
    /// at most one non-modifier key (`0` for the Windows key alone).
    pub fn win_pattern(&self) -> Option<(bool, bool, bool, VIRTUAL_KEY)> {
        if !self.has_win() {
            return None;
        }
        let (mut ctrl, mut shift, mut alt) = (false, false, false);
        let mut main = None;
        for &(vk, _) in &self.keys {
            match vk {
                VK_LWIN | VK_RWIN => {}
                VK_CONTROL | VK_LCONTROL | VK_RCONTROL => ctrl = true,
                VK_SHIFT | VK_LSHIFT | VK_RSHIFT => shift = true,
                VK_MENU | VK_LMENU | VK_RMENU => alt = true,
                other => {
                    if main.is_some() && main != Some(other) {
                        return None;
                    }
                    main = Some(other);
                }
            }
        }
        Some((ctrl, shift, alt, main.unwrap_or(0)))
    }
}

pub fn chord(spec: &str) -> Result<Chord, String> {
    if spec.trim().is_empty() {
        return Err("no key given".into());
    }
    let mut keys = Vec::new();
    for part in spec.split('+').map(str::trim) {
        if part.is_empty() {
            return Err(format!("empty key in '{spec}': use 'plus' for '+'"));
        }
        keys.push(named_key(part).ok_or_else(|| format!("unknown key '{part}'"))?);
    }
    Ok(Chord { modified: keys.len() > 1, keys })
}

/// Extra modifiers do not make a shortcut safe, so ctrl+alt+f4 counts as alt+f4. Keys are
/// compared once parsed, so alt+f04 is alt+f4 too.
#[cfg(test)]
pub fn is_risky(spec: &str) -> bool {
    chord(spec).is_ok_and(|parsed| is_risky_chord(&parsed))
}

fn normalize_vk(vk: VIRTUAL_KEY) -> VIRTUAL_KEY {
    match vk {
        VK_LWIN | VK_RWIN => VK_LWIN,
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => VK_CONTROL,
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => VK_SHIFT,
        VK_MENU | VK_LMENU | VK_RMENU => VK_MENU,
        other => other,
    }
}

/// Whether pressing this chord, with any keys agents already hold down, makes a risky shortcut.
pub fn is_risky_chord(pressed: &Chord) -> bool {
    let mut down: Vec<VIRTUAL_KEY> = pressed.keys.iter().map(|(vk, _)| normalize_vk(*vk)).collect();
    for (_, held) in HELD.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        if let Held::Keys(keys) = held {
            down.extend(keys.iter().map(|(vk, _)| normalize_vk(*vk)));
        }
    }
    RISKY.iter().any(|risky| risky.iter().all(|vk| down.contains(vk)))
}

/// Real keys go to whatever has focus, so they are only sent while the target still has it.
pub fn check_front(root: Hwnd, surfaces: &[Hwnd]) -> Result<(), String> {
    if win::front_is(root, surfaces) { Ok(()) } else { Err(FOCUS_MOVED.into()) }
}

pub fn press_chord(chord: &Chord) {
    hold_chord(chord, PRESS);
}

pub fn set_keys(chord: &Chord, down: bool) {
    let extended = |e: bool| if e { KEYEVENTF_EXTENDEDKEY } else { 0 };
    if down {
        for (vk, e) in &chord.keys {
            send(&[key(*vk, extended(*e))]);
        }
    } else {
        for (vk, e) in chord.keys.iter().rev() {
            send(&[key(*vk, extended(*e) | KEYEVENTF_KEYUP)]);
        }
    }
}

/// Keep the keys down for this long, then let go in reverse order.
pub fn hold_chord(chord: &Chord, hold: Duration) {
    set_keys(chord, true);
    thread::sleep(hold);
    set_keys(chord, false);
}

/// False if stopped on the way. Fails, having sent what it reports, if focus moves away.
pub fn type_text(text: &str, root: Hwnd, surfaces: &[Hwnd], stop: &AtomicBool) -> Result<bool, String> {
    for (sent, step) in crate::motion::text_typing_steps(text).into_iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        if !win::front_is(root, surfaces) {
            return Err(format!("{FOCUS_MOVED}: {sent} characters had been typed"));
        }
        match step {
            crate::motion::TypingStep::Enter => {
                send(&[key(VK_RETURN, 0), key(VK_RETURN, KEYEVENTF_KEYUP)]);
            }
            crate::motion::TypingStep::Units(units, len) => {
                if len == 2 {
                    send(&[
                        unicode(units[0], 0),
                        unicode(units[1], 0),
                        unicode(units[0], KEYEVENTF_KEYUP),
                        unicode(units[1], KEYEVENTF_KEYUP),
                    ]);
                } else {
                    send(&[unicode(units[0], 0), unicode(units[0], KEYEVENTF_KEYUP)]);
                }
            }
        }
        thread::sleep(crate::motion::KEY_EVERY);
    }
    Ok(true)
}

/// Tick count of the person's most recent physical keyboard or mouse input.
pub fn last_input_tick() -> u32 {
    unsafe {
        let mut info: LASTINPUTINFO = zeroed();
        info.cbSize = size_of::<LASTINPUTINFO>() as u32;
        GetLastInputInfo(&mut info);
        info.dwTime
    }
}

fn idle_for() -> Duration {
    Duration::from_millis(unsafe { GetTickCount() }.wrapping_sub(last_input_tick()) as u64)
}

/// Wait for a gap in the person's own input, so their click cannot land in the middle of ours.
pub fn wait_for_quiet() {
    let started = Instant::now();
    while idle_for() < QUIET_FOR && started.elapsed() < QUIET_TIMEOUT {
        thread::sleep(Duration::from_millis(20));
    }
}

/// Everything a front action borrows, handed back when it ends. The pointer is only ever
/// borrowed for --mouse.
pub struct Borrowed {
    pointer: Option<POINT>,
    drain: Duration,
    guard: win::FocusGuard,
    root_pids: Vec<u32>,
}

/// What focus is borrowed for: the keyboard, the person's own mouse, or deskcrew's pen.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Loan {
    Keys,
    Mouse,
    Pen,
}

pub fn borrow(root: Hwnd, pids: &[u32], loan: Loan) -> Result<Borrowed, String> {
    borrow_inner(root, &[], pids, loan, true)
}

/// Borrow input only if `root` (or one of `surfaces`) is ALREADY the foreground window. Never
/// calls `bring_forward`, so background actions without `--real` cannot race and steal focus.
pub fn borrow_if_front(root: Hwnd, surfaces: &[Hwnd], pids: &[u32], loan: Loan) -> Result<Borrowed, String> {
    borrow_inner(root, surfaces, pids, loan, false)
}

/// Bring a window to the front, unless it is there, and give it time to take input.
fn come_forward(front: Hwnd, settle: Duration) -> Result<(), String> {
    if win::foreground() != front {
        if !win::bring_forward(front) {
            return Err("Windows would not bring that window forward".into());
        }
        thread::sleep(settle);
    }
    Ok(())
}

fn borrow_inner(root: Hwnd, surfaces: &[Hwnd], pids: &[u32], loan: Loan, allow_bring_forward: bool) -> Result<Borrowed, String> {
    let mouse = loan == Loan::Mouse;
    wait_for_quiet();
    let mut pointer = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut pointer) };
    let pointer = mouse.then_some(pointer);
    let guard = win::FocusGuard::take();
    // A dialog the window opened over itself takes its input, and is what comes forward: the
    // window itself is disabled until it closes, and keys would go nowhere if it came forward.
    let front = win::key_window(root);
    let already_front = win::foreground() == front || (!allow_bring_forward && win::front_is(root, surfaces));
    if !already_front {
        if !allow_bring_forward {
            return Err(crate::act::NEEDS_REAL.into());
        }
        come_forward(front, if loan == Loan::Pen { PEN_SETTLE } else { FOCUS_SETTLE })?;
    }
    let drain = if loan == Loan::Pen { PEN_DRAIN } else { DRAIN };
    Ok(Borrowed { pointer, drain, guard, root_pids: pids.to_vec() })
}

impl Drop for Borrowed {
    fn drop(&mut self) {
        thread::sleep(self.drain);
        if let Some(pointer) = self.pointer {
            move_to(pointer.x, pointer.y);
        }
        self.guard.restore(&self.root_pids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_parse_and_unknown_ones_are_named() {
        assert!(!chord("enter").unwrap().modified);
        assert!(chord("ctrl+shift+s").unwrap().modified);
        assert_eq!(chord("f5").unwrap().keys[0].0, VK_F1 + 4);
        assert!(chord("nonsense").unwrap_err().contains("nonsense"));
    }

    /// Games read the scan code, and take a key without one for no key at all.
    #[test]
    fn real_keys_carry_their_scan_codes() {
        let sent = |spec: &str| {
            let chord = chord(spec).unwrap();
            let (vk, far) = chord.keys[0];
            unsafe { key(vk, if far { KEYEVENTF_EXTENDEDKEY } else { 0 }).Anonymous.ki }
        };
        for spec in ["w", "a", "1", "space", "enter", "esc", "shift", "ctrl", "alt", "tab", "up", "left", "f5", "delete", "win"] {
            assert_ne!(sent(spec).wScan, 0, "{spec}");
        }
        assert_eq!((sent("space").wScan, sent("esc").wScan, sent("up").wScan), (0x39, 0x01, 0x48));
        assert_eq!((sent("space").wVk, sent("up").dwFlags), (VK_SPACE, KEYEVENTF_EXTENDEDKEY));
        let letter = unsafe { unicode('é' as u16, 0).Anonymous.ki };
        assert_eq!((letter.wVk, letter.wScan, letter.dwFlags), (0, 'é' as u16, KEYEVENTF_UNICODE));
    }

    #[test]
    fn dangerous_shortcuts_are_recognised() {
        assert!(is_risky("Alt+F4"));
        assert!(is_risky("ctrl+shift+escape"));
        assert!(!is_risky("ctrl+s"));
        assert!(is_risky("shift+alt+f4"));
        assert!(is_risky("ctrl+win+l"));
        assert!(is_risky("cmd+r"));
        assert!(!is_risky("alt+f5"));
        assert!(is_risky("alt+f04"));
        assert!(is_risky("super+r"));
        assert!(is_risky("win+m"));
        assert!(is_risky("win+shift+m"));
        let rwin_l = Chord { keys: vec![(VK_RWIN, true), (b'L' as u16, false)], modified: true };
        assert!(is_risky_chord(&rwin_l));
        let lmenu_f4 = Chord { keys: vec![(VK_LMENU, false), (VK_F1 + 3, false)], modified: true };
        assert!(is_risky_chord(&lmenu_f4));
    }

    #[test]
    fn a_stroke_is_walked_in_small_steps_and_ends_on_its_last_point() {
        let path = trace(&[(0, 0), (60, 0)], false);
        assert_eq!(path.len(), 11);
        assert_eq!(path[1], (6.0, 0.0));
        assert_eq!(*path.last().unwrap(), (60.0, 0.0));
    }

    #[test]
    fn a_smooth_stroke_still_passes_through_its_points() {
        let path = trace(&[(0, 0), (60, 60), (120, 0)], true);
        assert!(path.iter().any(|p| (p.0 - 60.0).abs() < 0.01 && (p.1 - 60.0).abs() < 0.01));
        assert_eq!(*path.last().unwrap(), (120.0, 0.0));
    }

    #[test]
    fn win_chords_parse_and_normalize() {
        assert_eq!(chord("pause").unwrap().keys[0].0, VK_PAUSE);
        assert_eq!(chord("break").unwrap().keys[0].0, VK_PAUSE);
        assert_eq!(chord("win+plus").unwrap().keys[1].0, VK_OEM_PLUS);
        assert!(chord("win").unwrap().has_win());
        assert!(!chord("ctrl+c").unwrap().has_win());
        assert_eq!(chord("win").unwrap().win_pattern(), Some((false, false, false, 0)));
        assert_eq!(chord("cmd+shift+m").unwrap().win_pattern(), Some((false, true, false, b'M' as u16)));
        assert_eq!(chord("shift+super+left").unwrap().win_pattern(), Some((false, true, false, VK_LEFT)));
        assert_eq!(chord("ctrl+win+o").unwrap().win_pattern(), Some((true, false, false, b'O' as u16)));
        assert_eq!(chord("win+a+b").unwrap().win_pattern(), None);
        assert!(chord("win++").is_err());
        assert!(chord("ctrl++").is_err());
        assert!(chord("win+").is_err());
        assert!(chord("  ").is_err());
        assert!(chord("\u{10061}").is_err());
        assert_eq!(chord("ctrl + s").unwrap().keys, chord("ctrl+s").unwrap().keys);
        assert_eq!(chord("pgup").unwrap().keys[0].0, VK_PRIOR);
        assert_eq!(chord("pgdn").unwrap().keys[0].0, VK_NEXT);
        assert_eq!(chord("ins").unwrap().keys[0].0, VK_INSERT);
        assert_eq!(chord("back").unwrap().keys[0].0, VK_BACK);
        assert_eq!(chord("spacebar").unwrap().keys[0].0, VK_SPACE);
        assert_eq!(chord("minus").unwrap().keys[0].0, VK_OEM_MINUS);
        assert_eq!(chord("equal").unwrap().keys[0].0, VK_OEM_PLUS);
        assert_eq!(chord("comma").unwrap().keys[0].0, VK_OEM_COMMA);
        assert_eq!(chord("period").unwrap().keys[0].0, VK_OEM_PERIOD);
        assert!(Modifiers::parse("").is_err());
        assert!(Modifiers::parse("   ").is_err());
        assert!(Modifiers::parse("ctrl+").is_err());
        assert_eq!(Modifiers::parse("ctrl + shift").unwrap().virtual_keys(), vec![VK_SHIFT, VK_CONTROL]);
    }
}
