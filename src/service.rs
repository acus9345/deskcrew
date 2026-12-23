// The background service. It keeps the cursors on screen between commands, remembers each
// window's refs, and runs agents side by side: one queue per window, one for the real mouse.
use crate::borrow::{CallerLookup, Permission};
use crate::real::{Button, Loan, Modifiers, MouseButton};
use crate::{
    act::{self, NEEDS_REAL, PenRoute, PenRouteInput, PenWalkPlan},
    apps, cdp,
    lines::{self, Seen},
    look, motion,
    overlay::{Overlay, Rect},
    paint,
    pen::Pen,
    pipe::Pipe,
    real,
    shot::{self, Frame, Frames},
    uia::{self, Node, Uia},
    win::{self, FocusGuard, Hwnd},
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// What a picture of a window the agent has not read yet says: reading is far cheaper.
const READ_FIRST: &str = "\nnot read yet: see gives this window's controls and its text with x,y to click, with no picture. Shots are for looking at drawings, not for reading text or checking what was typed.";
const IDLE_EXIT: Duration = Duration::from_secs(30 * 60);
/// If a request hangs forever so `active` never returns to 0, still exit instead of holding the stop hotkey all day.
const HUNG_EXIT: Duration = Duration::from_secs(60 * 60);
const SETTLE_FIRST: Duration = Duration::from_millis(50);
const SETTLE_STEP: Duration = Duration::from_millis(60);
const SETTLE_LEAST: Duration = Duration::from_millis(150);
const SETTLE_MOST: Duration = Duration::from_millis(800);
const BETWEEN_STEPS: Duration = Duration::from_millis(40);
const NAME_WAIT: Duration = Duration::from_millis(600);
const HOLD_MOST_MS: u64 = 10_000;
const MODIFIER_SETTLE: Duration = Duration::from_millis(80);
const PASTE_SETTLE: Duration = Duration::from_millis(120);
const NOTIFICATIONS_OPEN: Duration = Duration::from_secs(2);
const NOTIFICATIONS_SETTLE: Duration = Duration::from_millis(500);
const FIELD_SETTLE: Duration = Duration::from_millis(60);
const SHARED_PIECE: usize = 10;
const SHARED_OVERLAP: usize = 4;
const SHARED_GAP: Duration = Duration::from_millis(3);
const TYPE_CHECK: Duration = Duration::from_millis(350);
const FOCUS_WATCH: Duration = Duration::from_millis(2);
/// How long the keeper stays on watch after the last action: apps can reach for the front a
/// good while after they were pressed.
const FOCUS_LINGER: Duration = Duration::from_secs(3);
/// Chromium fills in its page some time after the first request, in bursts.
const CHROMIUM_STEP: Duration = Duration::from_millis(250);
const CHROMIUM_READS: usize = 16;
const CHROMIUM_STEADY: usize = 3;
const CHROMIUM_NAME_WAIT: Duration = Duration::from_millis(3000);
const WAIT_DEFAULT_MS: u64 = 10_000;
const WAIT_MOST_MS: u64 = 60_000;
const WAIT_STEP: Duration = Duration::from_millis(200);
const MAX_WINDOWS: usize = 40;
const MAX_GET_CHARS: usize = 20_000;
/// How much of a table one reply carries: a few thousand characters, however many rows that is.
const TABLE_CHARS: usize = 6000;
const DIALOG_CLOSE: Duration = Duration::from_secs(3);
const MAX_TABLE_ROWS: usize = 500;
const MAX_TABLE_COLUMNS: usize = 20;
const MAX_CELL_CHARS: usize = 60;
const STOPPED: &str = "stopped by the person with Ctrl+Alt+Esc: ask them before doing more (deskcrew resume clears it)";
const MINIMIZED_POINT: &str = "refused: this window is minimized, and Windows would not let deskcrew show it off screen without it coming forward just now, so x,y are nowhere on screen. Use a control by name, or ask the person to restore it";
const COVERED: &str = "refused: this window is minimized, and browser and Electron apps take no clicks or keys until they are shown again. Windows would not let deskcrew show it without it coming forward just now. Ask the person to restore it, or ask them before adding --real (which brings the window forward and takes their focus)";
/// Commands that act on a window, as opposed to reading it.
const ACTIONS: [&str; 18] = ["click", "hover", "set", "type", "key", "check", "uncheck", "toggle", "expand", "collapse", "clear", "select", "scroll", "show", "drag", "draw", "down", "pick-file"];
/// What the pen route cannot do without touching the person's keyboard or mouse.
const PEN_LIMITS: &str = "refused: this app takes drawing from deskcrew's pen, which has no middle button and cannot hold Shift, Ctrl or Alt without pressing your real keys. Drop --with or --button middle, or use --mouse";
const DRAW_USAGE: &str = "draw [control] \"x,y x,y; rect x,y w,h; circle x,y r\"";
/// Said when nothing is found and deskcrew runs on another desktop than the one on screen.
fn out_of_sight() -> String {
    match crate::pipe::desktop() {
        name if name.is_empty() || name.eq_ignore_ascii_case("Default") => String::new(),
        name => format!(
            "\ndeskcrew runs on the Windows desktop '{name}', not the one on screen, so it cannot see the windows there. Agent apps such as Antigravity run commands in a sandbox desktop like this: use deskcrew through the app's MCP tools instead. deskcrew setup adds them to Antigravity; restart it after."
        ),
    }
}

const NO_WINDOW: &str = "no window yet: run deskcrew windows, then deskcrew see <name>";

pub const HELP: &str = r#"deskcrew: background Windows & CDP browser control. Read once (`see`), batch steps (`do`).
windows [filter] | see [win] [-f] [-a] [--find w] [--from N] | get e3 | table e5 [--from N]
shot [win|e3|name -w win] [-f] [--marks] [--rulers] [--screen [-a]] [--region x,y,w,h] [--changed] [--edge N]
click e3 [e4..]|"Name"|x,y [--right|--double|--triple|--middle|--back|--forward] [--with ctrl+shift] [--hold ms]
hover e3|x,y | check|uncheck|toggle|expand|collapse|clear|show e3 | is e3 on|off|open|closed|selected|enabled|disabled
set e3 "val" | type [e3] "text" [--paste] | key enter [--hold ms --real] | select e3 "Item" | pick-file "path"
scroll [e3] up|down|left|right [n] | wait "text"|ms [--gone] [--ms N] | down shift --real | down left x,y --mouse | up
drag a b | draw [e3] "x,y x,y; line a b; rect x,y w,h; circle x,y r; ellipse x,y rx,ry; arc x,y r a b; bezier a b c d; poly a b c [--close]" [--smooth] [--fill] [--button right|middle] [--with shift|ctrl|alt]
  --fill covers rect, circle, ellipse, poly (even-odd; arc/bezier stay lines). Pen pressure per stroke, inside the quotes: "line a b --pressure 0.2-0.9 --taper" (0..1 or 0..1024; --taper fades both ends; pen routes only, mouse/posted routes ignore it)
do "set Name Ada; select Country Japan; click Submit; click Yes" [--dry] [--risk low|medium|high] [--brief]  (names work as refs; continues into dialogs; replies with changes; --brief replies ok/errors only, without waiting or diffing)
launch app [args] [--front] [--cdp] | focus | close | place x,y,w,h|min|max|restore|left|right|monitor N
cdp [status|on|off|port|tabs|use|goto|back|forward|reload]   (DOM control; -w cdp|t1|cdp:<q>)
apps | screens | notifications [close] | clip [set "text"|clear] | status | resume | quit | setup | mcp
cursor [off|ask|session|always] | quiet [on|off|status]
Flags: -w win, --agent name, --expect "text", --fast, --force, --real (focus last resort), --mouse (cursor last resort). Ctrl+Alt+Esc stops all."#;

/// The text `get` replies with, of `total` characters in all: at most MAX_GET_CHARS, saying so
/// when there were more.
fn clip_get(text: &str, total: usize) -> String {
    let total = total.max(text.chars().count());
    if total <= MAX_GET_CHARS {
        return text.to_string();
    }
    let kept: String = text.chars().take(MAX_GET_CHARS).collect();
    format!("{kept}\n[cut: the first {MAX_GET_CHARS} of {total} characters]")
}

/// Add text to the end of a control through the value it reports, for a control that takes no
/// window messages. None if it has no value that can be set.
fn append_value(node: &Node, root: Hwnd, text: &str) -> Option<Reply> {
    if !node.can.value || node.element.value_read_only() {
        return None;
    }
    let wanted = format!("{}{text}", node.element.value_text());
    Some(act::set(node, root, &wanted).and_then(|route| {
        if node.element.value_text() == wanted { Ok(route) } else { Err("the text did not land: --real brings the window forward and takes the person's focus, so ask the person first".into()) }
    }))
}

/// The window that takes messages for a control: the web page it is in when that page is a window
/// of its own beside the app's (a WinUI app's WebView2), or the app's window.
fn page_window(root: Hwnd, node: &Node, x: i32, y: i32) -> Hwnd {
    win::detached_page_for(root, node.element.process_id(), x, y).unwrap_or(root)
}

/// Replace all the text of the browser field that has the page's focus with Ctrl+A and a lent
/// clipboard's Ctrl+V, as window messages, and read it back. Chromium can drop typed characters
/// while its window is in the back; accessibility would bring the window forward instead. None if
/// the text did not land.
fn replace_in_page(root: Hwnd, node: &Node, wanted: &str) -> Option<Reply> {
    let mut saved = apps::SavedClipboard::take().ok()?;
    saved.lend(wanted).ok()?;
    let _wake = act::wake_page(root);
    let _ = real::chord("ctrl+a").ok().and_then(|all| act::post_key(root, &all, "ctrl+a").ok());
    let sent = real::chord("ctrl+v").ok().and_then(|paste| act::post_key(root, &paste, "ctrl+v").ok());
    let until = Instant::now() + TYPE_CHECK;
    let matches = || node.element.field_text().as_deref() == Some(wanted);
    while sent.is_some() && !matches() && Instant::now() < until {
        thread::sleep(SETTLE_STEP);
    }
    let landed = sent.is_some() && matches();
    if let Err(error) = saved.put_back() {
        return Some(Err(error));
    }
    landed.then(|| Ok("paste message".to_string()))
}

fn map_ghost_raise_err(err: win::GhostRaiseError) -> String {
    match err {
        win::GhostRaiseError::BlockedByTopmost => act::BLOCKED_BY_TOPMOST.into(),
        win::GhostRaiseError::NotHit => act::NEEDS_REAL.into(),
    }
}

fn is_minimized_ghost_pen_target(hwnd: Hwnd) -> bool {
    win::minimized(hwnd)
        && !win::is_chromium(hwnd)
        && !win::is_wpf(hwnd)
        && (win::ignores_posted_mouse(hwnd) || win::is_paint(hwnd) || win::is_store(hwnd))
        && win::can_ghost_target(hwnd)
}

/// The smallest control under a screen point that can be pressed: a button, check box, tab, list
/// item or the like. None where the spot holds only a drawing surface.
fn control_at(view: &View, x: i32, y: i32) -> Option<&Node> {
    let inside = |&(left, top, width, height): &Bounds| width > 0 && height > 0 && x >= left && x < left + width && y >= top && y < top + height;
    view.nodes
        .values()
        .filter(|node| !node.outside && inside(&node.rect) && (node.can.invoke || node.can.toggle || node.can.select || node.can.expand))
        .filter(|node| !node.parts.states.contains(&"disabled"))
        .min_by_key(|node| node.rect.2 as i64 * node.rect.3 as i64)
}

/// A press that needs the window in front, by the quietest way this spot of the app accepts.
fn press_at(root: Hwnd, x: i32, y: i32, flags: &Flags) -> Reply {
    if flags.mouse {
        real::click(x, y, flags.right, flags.double);
        return Ok("mouse".into());
    }
    if !act::needs_pen_at(root, x, y) {
        return act::post_click(root, x, y, flags.right, flags.double);
    }
    let pen = Pen::new().ok_or(act::NO_PEN)?;
    if pen.tap(x, y, flags.right, flags.double) { Ok("pen".into()) } else { Err(act::NO_PEN.into()) }
}

/// Read `DESKCREW_QUIET` at startup (`1`, `true`, `on`, `yes`).
fn env_quiet() -> bool {
    std::env::var("DESKCREW_QUIET")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
        .unwrap_or(false)
}

/// In quiet / background-only mode, refuse any command or flag that steals focus or borrows the
/// person's real mouse/keyboard.
fn quiet_blocked(verb: &str, args: &[String], flags: &Flags, steps: Option<&[Step]>) -> Option<&'static str> {
    if verb == "focus" {
        return Some("refused: quiet mode is on (focus is disabled; run 'deskcrew quiet off' to allow)");
    }
    if verb == "down" {
        return Some("refused: quiet mode is on (down borrows real input; run 'deskcrew quiet off' to allow)");
    }
    if verb == "notifications" && args.first().map(String::as_str) != Some("close") {
        return Some("refused: quiet mode is on (notifications opens Win+N in front; run 'deskcrew quiet off' to allow)");
    }
    if flags.real || steps.is_some_and(|s| s.iter().any(|st| st.flags.real)) {
        return Some("refused: quiet mode is on (--real is disabled; run 'deskcrew quiet off' to allow)");
    }
    if flags.mouse || steps.is_some_and(|s| s.iter().any(|st| st.flags.mouse)) {
        return Some("refused: quiet mode is on (--mouse is disabled; run 'deskcrew quiet off' to allow)");
    }
    if verb == "launch" && flags.front {
        return Some("refused: quiet mode is on (launch --front is disabled; run 'deskcrew quiet off' to allow)");
    }
    None
}

/// Run a classic menu entry without opening the menu, or list what is under it.
fn run_menu_entry(root: Hwnd, entry: &win::MenuEntry) -> Reply {
    if entry.greyed {
        return Err(format!("'{}' is disabled", entry.label));
    }
    if entry.submenu != 0 {
        let labels: Vec<String> = win::menu_entries(entry.submenu).into_iter().map(|e| e.label).collect();
        return Ok(format!("menu: {}", labels.join(", ")));
    }
    act::post_command(root, entry.command)
}

type Reply = Result<String, String>;
type Bounds = (i32, i32, i32, i32);

#[derive(Default)]
struct Refs {
    by_runtime: HashMap<Vec<i32>, u32>,
    by_identity: HashMap<String, Vec<u32>>,
    next: u32,
}

impl Refs {
    /// The same control keeps its number across reads, even if the app rebuilt it.
    fn assign(&mut self, nodes: Vec<Node>) -> BTreeMap<u32, Node> {
        // Controls the app kept claim their numbers first, so a new control with the same role
        // and name never takes the number of one further down the window.
        let mut taken = std::collections::HashSet::new();
        let claimed: Vec<Option<u32>> = nodes
            .iter()
            .map(|node| self.by_runtime.get(&node.runtime).copied().filter(|id| !node.runtime.is_empty() && taken.insert(*id)))
            .collect();
        let mut out: BTreeMap<u32, Node> = BTreeMap::new();
        for (node, known) in nodes.into_iter().zip(claimed) {
            let same = self.by_identity.entry(node.identity.clone()).or_default();
            let id = known.or_else(|| same.iter().copied().find(|id| taken.insert(*id))).unwrap_or_else(|| {
                self.next += 1;
                taken.insert(self.next);
                self.next
            });
            if !same.contains(&id) {
                same.push(id);
            }
            self.by_runtime.insert(node.runtime.clone(), id);
            out.insert(id, node);
        }
        out
    }
}

#[derive(Default)]
struct View {
    refs: Refs,
    nodes: BTreeMap<u32, Node>,
    lines: Seen,
    hidden: usize,
    pids: Vec<u32>,
    known: Option<HashSet<Hwnd>>,
    surfaces: Vec<Hwnd>,
    read_once: bool,
    // The last look at the part with no controls: its picture's fingerprint and what it said.
    blind: Option<(u64, Vec<String>)>,
    // How many times a row was scrolled into view for an action: points taken before are off.
    scrolls: usize,
    // Where the captions left out of the list sit: they are not a part with no controls.
    quiet: Vec<Bounds>,
}

struct Tracked {
    id: u32,
    hwnd: Hwnd,
    identity: (u32, u64),
    content_identity: Mutex<Option<(u32, u64)>>,
    view: Mutex<View>,
    pointer: Mutex<()>,
    // Agents drawing in this window right now. Strokes are cut into turns only when there are two.
    drawers: AtomicUsize,
}

impl Tracked {
    fn same_window(&self) -> bool {
        if win::identity(self.hwnd) != self.identity {
            return false;
        }
        let now_content = win::content_identity(self.hwnd);
        let mut stored = self.content_identity.lock().unwrap();
        match (*stored, now_content) {
            (Some(old), Some(now)) => old == now,
            (None, Some(now)) => {
                *stored = Some(now);
                true
            }
            _ => true,
        }
    }
}

struct LastShot {
    hash: u64,
    frame: Frame,
    frames: Frames,
    /// The picture's size in its own pixels, which x,y must lie in; None when x,y are window pixels.
    size: Option<(i32, i32)>,
    /// Only the changed part was pictured: the next shot shows the whole window again.
    cropped: bool,
}

#[derive(Default)]
struct AgentState {
    current: Option<Hwnd>,
    seen: HashMap<Hwnd, Seen>,
    shots: HashMap<Hwnd, LastShot>,
    // Windows where a reply left changes out: the next plain `see` lists the window in full.
    owed: HashSet<Hwnd>,
}

impl AgentState {
    /// A reply told the agent about this window, all of it or, when `complete` is false, only the
    /// first changes. Either way the next `do` reports against what it now shows, so it stops
    /// replaying the same unchanged lines.
    fn note_seen(&mut self, hwnd: Hwnd, lines: Seen, complete: bool) {
        self.seen.insert(hwnd, lines);
        if !complete {
            self.owed.insert(hwnd);
        }
    }

    /// What a plain `see` compares against: nothing while it still owes the full list.
    fn seen_for_see(&mut self, hwnd: Hwnd) -> Option<Seen> {
        if self.owed.remove(&hwnd) { None } else { self.seen.get(&hwnd).cloned() }
    }
}

// Pixels are only ever touched while the agent map is locked.
unsafe impl Send for AgentState {}

#[derive(Clone, Default)]
struct Flags {
    real: bool,
    mouse: bool,
    fast: bool,
    force: bool,
    full: bool,
    all: bool,
    right: bool,
    double: bool,
    triple: bool,
    middle: bool,
    back: bool,
    forward: bool,
    paste: bool,
    dry: bool,
    marks: bool,
    rulers: bool,
    gone: bool,
    changed: bool,
    screen: bool,
    front: bool,
    cdp: bool,
    smooth: bool,
    fill: bool,
    close: bool,
    brief: bool,
    window: Option<String>,
    find: Option<String>,
    from: usize,
    ms: Option<u64>,
    edge: Option<u32>,
    hold: Option<u64>,
    region: Option<String>,
    with: Option<String>,
    button: Option<MouseButton>,
    flag_error: Option<String>,
    expect: Option<String>,
    risk: Option<String>,
}

impl Flags {
    fn to_cdp(&self) -> Result<cdp::ActionFlags, String> {
        let region = match &self.region {
            Some(text) => Some(lines::parse_rect(text).ok_or("--region takes x,y,w,h")?),
            None => None,
        };
        let button = self.button.map(|b| match b {
            MouseButton::Left => "left".to_string(),
            MouseButton::Right => "right".to_string(),
            MouseButton::Middle => "middle".to_string(),
            MouseButton::Back => "back".to_string(),
            MouseButton::Forward => "forward".to_string(),
        });
        Ok(cdp::ActionFlags {
            full: self.full,
            all: self.all,
            find: self.find.clone(),
            from: self.from,
            right: self.right,
            double: self.double,
            triple: self.triple,
            middle: self.middle,
            back: self.back,
            forward: self.forward,
            hold: self.hold,
            with: self.with.clone(),
            button,
            smooth: self.smooth,
            fill: self.fill,
            close: self.close,
            gone: self.gone,
            ms: self.ms,
            expect: self.expect.clone(),
            force: self.force,
            marks: self.marks,
            rulers: self.rulers,
            changed: self.changed,
            edge: self.edge,
            region,
        })
    }

    fn button(&self) -> Button {
        match (self.middle, self.back, self.forward, self.right) {
            (true, ..) => Button::Middle,
            (_, true, ..) => Button::Back,
            (_, _, true, _) => Button::Forward,
            (.., true) => Button::Right,
            _ => Button::Left,
        }
    }

    fn mouse_button(&self) -> MouseButton {
        if let Some(button) = self.button {
            button
        } else if self.middle {
            MouseButton::Middle
        } else if self.right {
            MouseButton::Right
        } else {
            MouseButton::Left
        }
    }

    fn modifiers(&self) -> Result<Modifiers, String> {
        self.with.as_deref().map(Modifiers::parse).unwrap_or(Ok(Modifiers::NONE))
    }
}

fn take_text(dst: &mut Option<String>, next: Option<String>, flag: &str, err: &mut Option<String>) {
    match next {
        Some(value) => *dst = Some(value),
        None => {
            err.get_or_insert_with(|| format!("{flag} needs a value"));
        }
    }
}

fn take_nonempty_text(dst: &mut Option<String>, next: Option<String>, flag: &str, err: &mut Option<String>) {
    match next {
        Some(value) if !value.trim().is_empty() => *dst = Some(value),
        Some(_) => {
            err.get_or_insert_with(|| format!("{flag} cannot be empty"));
        }
        None => {
            err.get_or_insert_with(|| format!("{flag} needs a value"));
        }
    }
}

fn take_num<T: std::str::FromStr>(next: Option<String>, flag: &str, hint: &str, err: &mut Option<String>) -> Option<T> {
    let parsed = next.and_then(|n| n.parse::<T>().ok());
    if parsed.is_none() {
        err.get_or_insert_with(|| format!("{flag} needs {hint}"));
    }
    parsed
}

fn parse(words: &[String]) -> (Flags, Vec<String>) {
    let tokens: Vec<lines::Token> = words.iter().map(|w| lines::Token { text: w.clone(), quoted: false }).collect();
    parse_tokens(&tokens)
}

fn parse_tokens(tokens: &[lines::Token]) -> (Flags, Vec<String>) {
    let mut flags = Flags::default();
    let mut rest = Vec::new();
    let mut at = 0;
    let mut literal = false;
    while at < tokens.len() {
        let token = &tokens[at];
        let word = token.text.as_str();
        let next = tokens.get(at + 1).map(|t| t.text.clone());
        let mut took_next = false;
        if literal || token.quoted {
            rest.push(word.to_string());
        } else {
            match word {
                "--" => literal = true,
                "--real" => flags.real = true,
                "--mouse" => flags.mouse = true,
                "--fast" => flags.fast = true,
                "--force" => flags.force = true,
                "-f" | "--full" => flags.full = true,
                "-a" | "--all" => flags.all = true,
                "--right" => flags.right = true,
                "--double" => flags.double = true,
                "--triple" => flags.triple = true,
                "--middle" => flags.middle = true,
                "--back" => flags.back = true,
                "--forward" => flags.forward = true,
                "--paste" => flags.paste = true,
                "--dry" => flags.dry = true,
                "--marks" => flags.marks = true,
                "--rulers" => flags.rulers = true,
                "--with" => {
                    take_text(&mut flags.with, next, word, &mut flags.flag_error);
                    took_next = true;
                }
                "--button" => {
                    match next.as_deref().and_then(MouseButton::named) {
                        Some(button @ (MouseButton::Left | MouseButton::Right | MouseButton::Middle)) => flags.button = Some(button),
                        _ => {
                            flags.flag_error.get_or_insert_with(|| "--button takes left, right or middle".into());
                        }
                    }
                    took_next = true;
                }
                "--expect" => {
                    take_nonempty_text(&mut flags.expect, next, word, &mut flags.flag_error);
                    took_next = true;
                }
                "--risk" => {
                    match next.as_deref().map(str::to_ascii_lowercase).as_deref() {
                        Some("low" | "medium" | "high") => flags.risk = next.map(|v| v.to_ascii_lowercase()),
                        _ => {
                            flags.flag_error.get_or_insert_with(|| "--risk takes low, medium or high".into());
                        }
                    }
                    took_next = true;
                }
                "--gone" => flags.gone = true,
                "--changed" => flags.changed = true,
                "--screen" => flags.screen = true,
                "--front" => flags.front = true,
                "--cdp" => flags.cdp = true,
                "--smooth" => flags.smooth = true,
                "--fill" => flags.fill = true,
                "--close" => flags.close = true,
                "--brief" => flags.brief = true,
                "-w" | "--window" => {
                    take_nonempty_text(&mut flags.window, next, word, &mut flags.flag_error);
                    took_next = true;
                }
                "--find" => {
                    take_text(&mut flags.find, next, word, &mut flags.flag_error);
                    took_next = true;
                }
                "--from" => {
                    flags.from = take_num(next, word, "a number", &mut flags.flag_error).unwrap_or(0);
                    took_next = true;
                }
                "--ms" => {
                    flags.ms = take_num(next, word, "milliseconds", &mut flags.flag_error);
                    took_next = true;
                }
                "--hold" => {
                    flags.hold = take_num(next, word, "milliseconds", &mut flags.flag_error);
                    took_next = true;
                }
                "--region" => {
                    take_text(&mut flags.region, next, word, &mut flags.flag_error);
                    took_next = true;
                }
                "--edge" => {
                    flags.edge = take_num(next, word, "pixels", &mut flags.flag_error);
                    took_next = true;
                }
                _ if lines::is_flag_like(word)
                    && !(rest.first().map(String::as_str) == Some("launch") && rest.get(1).is_some_and(|a| !a.trim().is_empty())) =>
                {
                    flags.flag_error.get_or_insert_with(|| lines::unknown_flag_error(&rest, word));
                }
                _ => rest.push(word.to_string()),
            }
        }
        at += if took_next { 2 } else { 1 };
    }
    (flags, rest)
}

/// The roles worth numbering on a picture: things an agent would act on.
// Roles that hold other controls, and so may be a canvas rather than something covering its space.
const CONTAINERS: [&str; 8] = ["list", "tree", "table", "menu", "tabs", "toolbar", "pane", "group"];
// A change thinner than this is a blinking caret, not a result.
const LEAST_CHANGE: u32 = 4;
/// How often a caret is looked for while typing into a control that is not a classic edit box.
const CARET_WATCH: Duration = Duration::from_millis(15);
/// The longest a caret waits for a typed letter to land in its box.
const CARET_SETTLE: Duration = Duration::from_millis(30);
/// How far from the window a popup may be and still belong to its picture, in screen pixels.
const POPUP_MARGIN: i32 = 100;
const MARKED: [&str; 11] = ["button", "edit", "menuitem", "checkbox", "radio", "combobox", "tab", "item", "link", "slider", "spinner"];

#[derive(Default)]
struct Step {
    flags: Flags,
    words: Vec<String>,
}

/// What a failed read after the steps means. Only the window itself being gone is window closed;
/// a call that died while the window is still there is another window of the app closing.
fn read_failure_note(gone: bool, error: &str) -> String {
    if gone {
        "window closed".into()
    } else if uia::is_server_gone(error) {
        "a window of the app closed while it was read: run see".into()
    } else {
        error.to_string()
    }
}

/// Keep what a plain shot of the window left: its fingerprint, picture and where x,y lie. A picture
/// of one control is saved under its own name and leaves all of that alone, so x,y and `unchanged`
/// keep following the window's own shot.
fn record_shot(shots: &mut HashMap<Hwnd, LastShot>, hwnd: Hwnd, control: bool, shot: LastShot) {
    if !control {
        shots.insert(hwnd, shot);
    }
}

/// Whether a plain shot can answer `unchanged`: the window looks as it did, and the last picture
/// showed all of it. After a picture of only the changed part, the whole window is pictured again,
/// so x,y mean its pixels once more.
fn is_unchanged(last: &LastShot, hash: u64) -> bool {
    last.hash == hash && !last.cropped
}

/// Whether x,y lie in a shot of `size` pixels; any point does when x,y are window pixels.
fn in_picture(size: Option<(i32, i32)>, x: i32, y: i32) -> bool {
    size.is_none_or(|(w, h)| x >= 0 && y >= 0 && x < w && y < h)
}

/// Whether a popup lies over or beside the window (within margin pixels), as menus and drop-downs do.
/// A dialog or panel on another monitor is not part of the window's picture.
fn near_window(popup: (i32, i32, i32, i32), window: (i32, i32, i32, i32), margin: i32) -> bool {
    let [px, py, pw, ph] = [popup.0, popup.1, popup.2, popup.3].map(i64::from);
    let [wx, wy, ww, wh] = [window.0, window.1, window.2, window.3].map(i64::from);
    let m = margin as i64;
    pw > 0 && ph > 0 && px < wx + ww + m && px + pw > wx - m && py < wy + wh + m && py + ph > wy - m
}

/// Pictures of the popups and dialogs of a window that are showing, with where each one's top
/// left lies against the window's picture, in its pixels.
fn popup_parts(surfaces: &[Hwnd], window: (i32, i32, i32, i32), units: f32) -> Vec<(Frame, i32, i32)> {
    let (left, top) = (window.0, window.1);
    let units = if units.is_finite() && units > 0.0 { units } else { 1.0 };
    let offset = |value: i32| (value as f32 / units).round() as i32;
    surfaces
        .iter()
        .filter(|&&surface| win::exists(surface) && win::visible(surface) && !win::minimized(surface))
        .filter_map(|&surface| {
            let at = win::rect(surface);
            if !near_window(at, window, POPUP_MARGIN) {
                return None;
            }
            let (frame, popup_units) = shot::window(surface).ok().filter(|(frame, _)| !frame.is_blank())?;
            // The popup may draw in other units than the window (another monitor's scale).
            let frame = if popup_units.is_finite() && popup_units > 0.0 && (popup_units - units).abs() > 0.01 { frame.rescaled(popup_units / units) } else { frame };
            Some((frame, offset(at.0 - left), offset(at.1 - top)))
        })
        .collect()
}

/// A click step naming several targets, such as `click Filter Blur` (a menu, then its item), is
/// one click per target, in order, as the standalone `click` runs them.
fn expand_clicks(steps: Vec<Step>) -> Vec<Step> {
    let mut out = Vec::with_capacity(steps.len());
    for step in steps {
        if step.words.first().is_some_and(|verb| verb == "click") && step.words.len() > 2 {
            let last = step.words.len() - 1;
            for (at, word) in step.words.iter().enumerate().skip(1) {
                // What the step expects is only there once its last click is done.
                let flags = Flags { expect: if at == last { step.flags.expect.clone() } else { None }, ..step.flags.clone() };
                out.push(Step { flags, words: vec!["click".to_string(), word.clone()] });
            }
        } else {
            out.push(step);
        }
    }
    out
}

fn parse_do(script: &str) -> Result<Vec<Step>, String> {
    let steps: Vec<Step> = lines::parse_do_tokens(script)?
        .into_iter()
        .map(|raw| {
            let (flags, words) = parse_tokens(&raw);
            Step { flags, words }
        })
        .collect();
    let steps = expand_clicks(steps);
    for step in &steps {
        if let Some(error) = &step.flags.flag_error {
            return Err(error.clone());
        }
        if step.words.is_empty() {
            return Err("empty step in do".into());
        }
        lines::validate_step_targets(&step.words)?;
    }
    Ok(steps)
}

/// The step that checks `--expect`: it always waits for the text, even text such as "42" that
/// `wait` would read as milliseconds.
fn expected(flags: &Flags) -> Option<Step> {
    flags.expect.as_ref().map(|text| Step { flags: Flags::default(), words: vec!["expect".to_string(), text.clone()] })
}

fn sleep_ms(text: &str, flags: &Flags) -> Option<u64> {
    (!flags.gone).then(|| text.parse::<u64>().ok()).flatten()
}

enum Target {
    Control(u32),
    Point(i32, i32),
    Menu(win::MenuEntry),
}

/// The rows of a table that no line in view shows: neither a row line with the same cells, nor
/// one band of lines inside the table (the texts of one row of a grid whose cells are lines of
/// their own) holding all of its texts. A row with no text is left out: there is nothing to tell.
fn rows_not_shown<'a>(rows: &'a [Vec<String>], row_lines: &HashSet<&Vec<String>>, bands: &[HashSet<&str>]) -> Vec<&'a Vec<String>> {
    let shown = |row: &Vec<String>| bands.iter().any(|band| row.iter().filter(|cell| !cell.is_empty()).all(|cell| band.contains(cell.as_str())));
    rows.iter().filter(|row| row.iter().any(|cell| !cell.is_empty()) && !row_lines.contains(row) && !shown(row)).collect()
}

/// Windows lists a dialog under its owner too, so the same control can arrive twice: drop what is
/// after `from` and was `met` before, by runtime id. A window that repeats any control was read
/// before as a whole, so its controls without an id (rows of a classic WinForms list) are repeats too.
/// True if it was.
fn drop_repeats<T>(nodes: &mut Vec<T>, from: usize, met: &mut HashSet<Vec<i32>>, runtime: impl Fn(&T) -> &Vec<i32>) -> bool {
    let read = nodes.split_off(from);
    let repeated = read.iter().any(|node| met.contains(runtime(node)));
    nodes.extend(read.into_iter().filter(|node| {
        let id = runtime(node);
        if id.is_empty() { !repeated } else { met.insert(id.clone()) }
    }));
    repeated
}

const CANNOT_SHOW: &str = "that control cannot scroll into view: scroll the list it is in";

/// Where a control lies against the part of the window that shows it: above it (Less), in view
/// (Equal) or below it (Greater), by its middle. None when it has no place on screen.
fn side_of(rect: Bounds, area: Bounds) -> Option<std::cmp::Ordering> {
    if rect.2 <= 0 || rect.3 <= 0 {
        return None;
    }
    let middle = rect.1 + rect.3 / 2;
    Some(if middle < area.1 {
        std::cmp::Ordering::Less
    } else if middle >= area.1 + area.3 {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Equal
    })
}

fn is_ref(word: &str) -> Option<u32> {
    word.strip_prefix('e').and_then(|n| n.parse().ok())
}

fn is_point(word: &str) -> Option<(i32, i32)> {
    let (x, y) = word.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

pub struct Service {
    uia: Uia,
    overlay: Overlay,
    windows: Mutex<(u32, HashMap<Hwnd, Arc<Tracked>>)>,
    agents: Mutex<HashMap<String, AgentState>>,
    real_input: Mutex<()>,
    focus_init: Mutex<()>,
    /// Held by the focus keeper from its look at the front until it has acted on it.
    keeping: Mutex<()>,
    borrow: Permission,
    home: Mutex<Home>,
    keeper: OnceLock<thread::Thread>,
    cdp: cdp::CdpHub,
    stop: Arc<AtomicBool>,
    quiet: AtomicBool,
    last_request: Mutex<Instant>,
    active: AtomicUsize,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Hold {
    #[default]
    Off,
    Starting,
    Held,
    /// Let go of at this moment, which the window still has to hear before focus leaves it.
    Ending(Instant),
}

#[derive(Clone)]
struct PenLoan {
    was_root: Hwnd,
    target_root: Hwnd,
    target_pids: Vec<u32>,
    shell_fg_seq: u64,
    saw_switch: bool,
}

struct PenLoanGuard<'a>(&'a Mutex<Home>);

impl PenLoanGuard<'_> {
    fn saw_switch(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .pen_loan
            .as_ref()
            .is_some_and(|l| l.saw_switch || win::shell_fg_since(l.shell_fg_seq))
    }
}

impl Drop for PenLoanGuard<'_> {
    fn drop(&mut self) {
        let mut home = self.0.lock().unwrap();
        home.on_loan = false;
        home.pen_loan = None;
    }
}

#[derive(Default)]
struct Home {
    agents: usize,
    guard: Option<FocusGuard>,
    pids: Vec<u32>,
    leaving: Option<Instant>,
    on_loan: bool,
    /// Active background synthetic pen loan (`background_pen` / `ghost_pen`) watched by
    /// `keep_focus` for Alt/Win keys, shell switchers, or foreground switches while synthetic
    /// pointer events run.
    pen_loan: Option<PenLoan>,
    /// State while a key or a mouse button is held down with `down`. Focus stays with the window
    /// it is held in until `up`.
    holding: Hold,
    /// That window, with the popups it had.
    held_in: (Hwnd, Vec<Hwnd>),
    /// The notification panel focus is lent to: the loan ends when it closes, however it closes.
    panel: Option<Hwnd>,
    /// The person's window from the last time agents worked, kept after the keeper goes idle.
    person: Option<Hwnd>,
    /// `real::last_input_tick()` captured when the focus keeper went idle after `FOCUS_LINGER`.
    idle_input_tick: Option<u32>,
}

impl Home {
    /// Whether another window came to the front of the one something is held in.
    fn hold_left(&self) -> bool {
        win::foreground() != 0 && !win::front_is(self.held_in.0, &self.held_in.1)
    }

    /// Nothing is held any more. The keeper has its usual time again to hand focus back.
    fn let_go(&mut self) {
        self.holding = Hold::Off;
        if self.agents == 0 {
            self.leaving = Some(Instant::now());
        }
    }
}

fn click_flags(flags: &Flags) -> bool {
    flags.right || flags.double || flags.triple || flags.middle || flags.back || flags.forward || flags.hold.is_some() || flags.with.is_some() || flags.button.is_some()
}

fn reject_step_flags(verb: &str, flags: &Flags, extra: Option<&Flags>) -> Result<(), String> {
    let any = |check: fn(&Flags) -> bool| check(flags) || extra.is_some_and(check);
    if verb == "select" && any(|f| f.real || f.mouse) {
        return Err("select does not take --real or --mouse: click the dropdown and item instead".into());
    }
    if matches!(verb, "check" | "uncheck" | "expand" | "collapse") && any(click_flags) {
        return Err("click flags (--right, --double, --hold, --with, etc.) belong on click".into());
    }
    Ok(())
}

fn node_disabled(node: &Node) -> bool {
    node.element.is_enabled().map(|enabled| !enabled).unwrap_or_else(|| node.parts.states.contains(&"disabled"))
}

fn store_control(root: Hwnd, node: &Node, surfaces: &[Hwnd], (x, y): (i32, i32)) -> bool {
    if !win::is_store(root) {
        return false;
    }
    if node.native != 0 {
        return win::draws_itself(node.native);
    }
    if win::draws_itself(root) || (win::minimized(root) && win::is_store(root)) {
        return true;
    }
    let child = win::child_at(root, x, y).0;
    if child != 0 && child != root {
        return win::draws_itself(child);
    }
    surfaces.iter().any(|&surface| win::inside(surface, x, y) && win::draws_itself(surface))
}

impl Service {
    fn track(&self, hwnd: Hwnd) -> Arc<Tracked> {
        win::note_worked_in(hwnd);
        let mut windows = self.windows.lock().unwrap();
        if let Some(found) = windows.1.get(&hwnd).filter(|found| found.same_window()) {
            return found.clone();
        }
        let identity = win::identity(hwnd);
        let content_identity = win::content_identity(hwnd);
        windows.0 += 1;
        let tracked = Arc::new(Tracked {
            id: windows.0,
            hwnd,
            identity,
            content_identity: Mutex::new(content_identity),
            view: Mutex::new(View::default()),
            pointer: Mutex::new(()),
            drawers: AtomicUsize::new(0),
        });
        windows.1.insert(hwnd, tracked.clone());
        tracked
    }

    fn by_id(&self, id: u32) -> Option<Arc<Tracked>> {
        self.windows.lock().unwrap().1.values().find(|t| t.id == id).cloned()
    }

    /// Resolve a target CDP web page if CDP is enabled and either the spec explicitly names a
    /// CDP target (`cdp`, `t1`, `cdp:...`) or the matched OS window is a CDP-enabled browser page.
    fn cdp_target(&self, who: &str, spec: Option<&str>) -> Result<Option<(String, cdp::TargetInfo)>, String> {
        if !self.cdp.is_enabled() {
            return Ok(None);
        }
        if let Some(spec) = spec {
            if let Some(direct) = self.cdp.pick_direct_spec(who, spec) {
                let target = direct?;
                self.cdp.set_active(who, target.clone());
                self.agents.lock().unwrap().entry(who.to_string()).or_default().current = None;
                return Ok(Some((spec.to_string(), target)));
            }
            let tracked = self.pick(who, Some(spec))?;
            if let Some(target) = self.cdp.target_for_window(&win::title(tracked.hwnd), &win::app(tracked.hwnd), win::is_chromium(tracked.hwnd)) {
                self.cdp.set_active(who, target.clone());
                return Ok(Some((format!("w{}", tracked.id), target)));
            }
            self.cdp.clear_active(who);
            return Ok(None);
        }
        let current = self.agents.lock().unwrap().get(who).and_then(|a| a.current);
        if let Some(hwnd) = current {
            if !win::exists(hwnd) {
                self.cdp.clear_active(who);
                return Ok(None);
            }
            let tracked = self.track(hwnd);
            if let Some(target) = self.cdp.target_for_window(&win::title(hwnd), &win::app(hwnd), win::is_chromium(hwnd)) {
                self.cdp.set_active(who, target.clone());
                return Ok(Some((format!("w{}", tracked.id), target)));
            }
            self.cdp.clear_active(who);
            return Ok(None);
        }
        Ok(self.cdp.active_target(who).map(|t| ("cdp".to_string(), t)))
    }

    fn set_current(&self, who: &str, hwnd: Hwnd) {
        self.agents.lock().unwrap().entry(who.to_string()).or_default().current = Some(hwnd);
    }

    fn pick(&self, who: &str, spec: Option<&str>) -> Result<Arc<Tracked>, String> {
        let Some(spec) = spec else {
            let current = self.agents.lock().unwrap().get(who).and_then(|a| a.current).ok_or(NO_WINDOW)?;
            let reused = self.windows.lock().unwrap().1.get(&current).is_some_and(|known| !known.same_window());
            if !win::exists(current) || reused {
                return Err("that window closed: run deskcrew windows".into());
            }
            return Ok(self.track(current));
        };
        lines::require_window(spec)?;
        if let Some(id) = spec.strip_prefix('w').and_then(|n| n.parse::<u32>().ok()) {
            let found = self.by_id(id).filter(|t| win::exists(t.hwnd) && t.same_window()).ok_or(format!("no window {spec}: run deskcrew windows"))?;
            self.set_current(who, found.hwnd);
            return Ok(found);
        }
        let wanted = spec.to_lowercase();
        let all = win::list();
        let exact: Vec<_> = all.iter().filter(|w| w.title.to_lowercase() == wanted || w.app.to_lowercase() == wanted).collect();
        let mut matches: Vec<_> = if exact.is_empty() {
            all.iter().filter(|w| w.title.to_lowercase().contains(&wanted) || w.app.to_lowercase().contains(&wanted)).collect()
        } else {
            exact
        };
        if matches.len() > 1 {
            // Several match: the one the agent is already working in.
            let current = self.agents.lock().unwrap().get(who).and_then(|a| a.current);
            if let Some(mine) = matches.iter().find(|w| Some(w.hwnd) == current) {
                matches = vec![*mine];
            }
        }
        match matches.as_slice() {
            [] => Err(format!("no window matches '{spec}'{}", out_of_sight())),
            [only] => {
                // A dialog already read as part of its window is worked from that window, so its
                // refs hold and the reply shows what the dialog changed there.
                if let Some(owner) = self.owner_of(only.hwnd) {
                    self.set_current(who, owner.hwnd);
                    return Ok(owner);
                }
                let tracked = self.track(only.hwnd);
                self.set_current(who, only.hwnd);
                Ok(tracked)
            }
            many => {
                let mut out = vec![format!("'{spec}' matches {} windows:", many.len())];
                out.extend(many.iter().take(8).map(|w| format!("w{} \"{}\" {}", self.track(w.hwnd).id, lines::clip(&w.title, 50), w.app)));
                Err(out.join("\n"))
            }
        }
    }

    /// The window this one was read as a dialog or popup of, if any.
    fn owner_of(&self, hwnd: Hwnd) -> Option<Arc<Tracked>> {
        let windows: Vec<Arc<Tracked>> = self.windows.lock().unwrap().1.values().cloned().collect();
        windows.into_iter().find(|t| t.hwnd != hwnd && t.view.try_lock().is_ok_and(|view| view.surfaces.contains(&hwnd)))
    }

    /// Read the window and any popups or dialogs that belong to it.
    fn read(&self, tracked: &Tracked, view: &mut View, all: bool) -> Result<Vec<String>, String> {
        if !win::exists(tracked.hwnd) {
            return Err("window closed".into());
        }
        if view.pids.is_empty() {
            view.pids = win::app_pids(tracked.hwnd);
        }
        let mut notes = Vec::new();
        let open = win::of_processes(&view.pids);
        let first = view.known.is_none();
        let known = view.known.get_or_insert_with(HashSet::new);
        for hwnd in open.iter().copied() {
            if known.insert(hwnd) && !first && hwnd != tracked.hwnd {
                let mut family = view.surfaces.clone();
                family.push(tracked.hwnd);
                if win::belongs(hwnd, &family) {
                    notes.push(format!("+ window \"{}\"", lines::clip(&win::title(hwnd), 50)));
                    view.surfaces.push(hwnd);
                }
            }
        }
        known.retain(|hwnd| open.contains(hwnd));
        view.surfaces.retain(|hwnd| open.contains(hwnd));

        let mut nodes = Vec::new();
        let mut hidden = 0;
        let mut quiet = Vec::new();
        self.uia.read(tracked.hwnd, all, &mut nodes, &mut hidden, &mut quiet)?;
        let mut met = HashSet::new();
        drop_repeats(&mut nodes, 0, &mut met, |node| &node.runtime);
        for hwnd in view.surfaces.clone() {
            let (before, mut more) = (nodes.len(), 0);
            if self.uia.read(hwnd, all, &mut nodes, &mut more, &mut quiet).is_err() {
                nodes.truncate(before);
            } else if !drop_repeats(&mut nodes, before, &mut met, |node| &node.runtime) {
                hidden += more;
            }
        }
        view.quiet = quiet;
        view.nodes = view.refs.assign(nodes);
        view.lines = view.nodes.iter().filter(|(_, node)| all || !node.outside).map(|(id, node)| (*id, lines::line(&node.parts))).collect();
        view.hidden = hidden + view.nodes.len() - view.lines.len();
        Ok(notes)
    }

    /// Chromium builds its tree on first request, so the first read comes back nearly empty.
    fn first_read(&self, tracked: &Tracked, view: &mut View, all: bool) -> Result<(), String> {
        self.read(tracked, view, all)?;
        if !view.read_once && win::is_chromium(tracked.hwnd) {
            let mut steady = 0;
            for _ in 0..CHROMIUM_READS {
                let count = view.lines.len();
                thread::sleep(CHROMIUM_STEP);
                self.read(tracked, view, all)?;
                steady = if view.lines.len() == count { steady + 1 } else { 0 };
                if steady == CHROMIUM_STEADY {
                    break;
                }
            }
        }
        view.read_once = true;
        Ok(())
    }

    /// Read until the window stops changing, so a reply shows the result and not a moment in it.
    fn settle(&self, tracked: &Tracked, view: &mut View) -> Result<Vec<String>, String> {
        let started = Instant::now();
        thread::sleep(SETTLE_FIRST);
        let mut notes = self.read(tracked, view, false)?;
        let mut last = view.lines.clone();
        while started.elapsed() < SETTLE_MOST {
            thread::sleep(SETTLE_STEP);
            notes.extend(self.read(tracked, view, false)?);
            let same = view.lines == last;
            last = view.lines.clone();
            if same && started.elapsed() >= SETTLE_LEAST {
                break;
            }
        }
        Ok(notes)
    }

    /// Record that `hwnd` was explicitly brought forward (`focus`, `launch --front`), so later
    /// actions do not pull focus back to an older window. Never adopts a shell/task-switcher surface.
    fn adopt_front(&self, hwnd: Hwnd) {
        let root = win::root_of(hwnd);
        if root == 0 || win::is_shell_switch_window(root) {
            return;
        }
        let _init = self.focus_init.lock().unwrap();
        {
            let mut home = self.home.lock().unwrap();
            home.person = Some(root);
            home.idle_input_tick = None;
            if home.guard.is_some() {
                home.guard = Some(FocusGuard::of(root));
            }
        }
        win::adopt_front_tracker(root);
    }

    /// Remember the person's window once, however many agents are working. An agent arriving
    /// while another app has just grabbed focus must not mistake that app for the person's.
    fn focus_in(&self, pids: &[u32]) {
        let needs_init = {
            let mut home = self.home.lock().unwrap();
            home.agents += 1;
            home.leaving = None;
            home.pids.extend_from_slice(pids);
            win::note_worked(pids);
            home.guard.is_none()
        };
        if needs_init {
            let _init = self.focus_init.lock().unwrap();
            let idle_wake = {
                let home = self.home.lock().unwrap();
                if home.guard.is_none() {
                    Some((home.pids.clone(), home.person, home.idle_input_tick))
                } else {
                    None
                }
            };
            if let Some((all_pids, prior_person, idle_input_tick)) = idle_wake {
                let current = FocusGuard::take();
                let current_front = current.front();
                let current_is_target = current.is_one_of(&all_pids);
                let current_is_shell = win::is_shell_switch_window(current_front);
                let valid_prior = prior_person.filter(|hwnd| win::exists(*hwnd) && !win::is_shell_switch_window(*hwnd));
                let switched = if !current_is_shell && current_is_target && valid_prior.is_some_and(|p| p != current_front) {
                    win::switched_since_idle(idle_input_tick, current_front)
                } else {
                    false
                };
                let (final_guard, new_person) =
                    match win::decide_start_guard(current_front, current_is_target, current_is_shell, valid_prior, switched) {
                        win::StartAction::GuardCurrentAsPerson(hwnd) => {
                            win::prime_focus_tracker(hwnd, true);
                            (FocusGuard::of(hwnd), Some(hwnd))
                        }
                        win::StartAction::PreservePriorWhileSwitching(prior) => {
                            win::note_switch_activity();
                            (FocusGuard::of(prior), (prior != 0).then_some(prior))
                        }
                        win::StartAction::AdoptTarget(hwnd) => {
                            win::adopt_front_tracker(hwnd);
                            (FocusGuard::of(hwnd), Some(hwnd))
                        }
                        win::StartAction::RestorePerson(person) => {
                            let restored_guard = FocusGuard::of(person);
                            restored_guard.restore(&all_pids);
                            win::prime_focus_tracker(person, false);
                            (restored_guard, Some(person))
                        }
                    };
                {
                    let mut home = self.home.lock().unwrap();
                    if home.guard.is_none() {
                        home.guard = Some(final_guard);
                        if let Some(person) = new_person.filter(|hwnd| *hwnd != 0) {
                            home.person = Some(person);
                        }
                        home.idle_input_tick = None;
                    }
                }
                if let Some(keeper) = self.keeper.get() {
                    keeper.unpark();
                }
            }
        }
    }

    /// Done with this action. The keeper hands focus back, so no agent queues behind a restore.
    fn focus_out(&self) {
        let mut home = self.home.lock().unwrap();
        home.agents -= 1;
        if home.agents == 0 {
            home.leaving = Some(Instant::now());
        }
    }

    /// Have the focus keeper stand aside. It can be in the middle of a look at the front, and would
    /// take the window that comes forward next for one that stole focus: that look is waited out.
    fn stand_aside(&self, lend: impl FnOnce(&mut Home)) {
        lend(&mut self.home.lock().unwrap());
        drop(self.keeping.lock().unwrap());
    }

    /// Watch for apps taking focus while agents work, and hand it straight back. It sleeps
    /// through idle time and is woken when an agent starts.
    fn keep_focus(&self) {
        loop {
            let looking = self.keeping.lock().unwrap();
            let (held, pen_loan, expire) = {
                let mut home = self.home.lock().unwrap();
                if home.on_loan && home.panel.is_some_and(|panel| win::foreground() != panel) {
                    home.on_loan = false;
                    home.panel = None;
                }
                match home.holding {
                    Hold::Held => {
                        // A key still down would type in the window the person went to.
                        if !home.on_loan && real::holding_keys() && home.hold_left() {
                            real::release_all();
                        }
                        if !real::holding() {
                            home.holding = Hold::Ending(Instant::now());
                        }
                    }
                    Hold::Ending(since) if since.elapsed() >= real::DRAIN => {
                        let left = home.hold_left();
                        // The stop keys have Alt in them, which is no sign of a switch either: wait
                        // for it to come up.
                        let stopping = !left && self.stop.load(Ordering::Relaxed) && win::drain_switch_key_edges();
                        if !stopping {
                            // What the agent pressed is no sign of the person switching windows.
                            if !left {
                                win::finish_synthetic_loan(win::foreground(), false);
                            }
                            home.let_go();
                        }
                    }
                    _ => {}
                }
                let paused = home.on_loan || home.holding != Hold::Off;
                let expire = home.agents == 0 && home.holding == Hold::Off && home.leaving.is_some_and(|at| at.elapsed() > FOCUS_LINGER);
                let held = home.guard.clone().filter(|_| !paused).map(|guard| (guard, home.pids.clone()));
                let pen_loan = home.pen_loan.as_ref().filter(|l| !l.saw_switch).cloned();
                (held, pen_loan, expire)
            };
            crate::behind::follow(held.as_ref().map(|(guard, pids)| (guard.front(), pids.as_slice())));
            if let Some((guard, pids)) = held {
                // A window of the app the person picks themself becomes theirs; anything the
                // app pulls forward on its own goes back behind.
                match guard.watch_step(&pids) {
                    win::FocusDecision::ChosenByPerson(theirs) => {
                        let mut home = self.home.lock().unwrap();
                        if home.guard.is_some() {
                            home.guard = Some(FocusGuard::of(theirs));
                            home.person = Some(theirs);
                        }
                    }
                    win::FocusDecision::StoleFocus => {
                        guard.restore(&pids);
                    }
                    win::FocusDecision::Same | win::FocusDecision::OtherApp => {}
                }
                if expire {
                    let mut home = self.home.lock().unwrap();
                    if home.agents == 0 && home.leaving.is_some_and(|at| at.elapsed() > FOCUS_LINGER) {
                        home.guard = None;
                        home.pids.clear();
                        home.leaving = None;
                        home.idle_input_tick = Some(real::last_input_tick());
                    }
                }
                drop(looking);
                thread::sleep(FOCUS_WATCH);
            } else {
                if let Some(loan) = pen_loan {
                    let fg = win::foreground();
                    let fg_root = win::root_of(fg);
                    let fg_is_target = fg != 0
                        && (fg_root == loan.target_root
                            || loan.target_pids.contains(&win::pid(fg))
                            || loan.target_pids.contains(&win::content_pid(fg)));
                    let fg_is_shell = win::is_shell_switch_window(fg) || win::shell_fg_since(loan.shell_fg_seq);
                    let (switch_key_down, switch_key_edge) = win::poll_pen_loan_switch_keys();
                    if win::pen_loan_saw_switch(
                        loan.was_root,
                        loan.target_root,
                        fg_root,
                        fg_is_target,
                        fg_is_shell,
                        switch_key_down,
                        switch_key_edge,
                    ) {
                        let mut home = self.home.lock().unwrap();
                        if let Some(active) = home.pen_loan.as_mut() {
                            active.saw_switch = true;
                        }
                    }
                }
                if expire {
                    let mut home = self.home.lock().unwrap();
                    if home.agents == 0 && home.leaving.is_some_and(|at| at.elapsed() > FOCUS_LINGER) {
                        home.guard = None;
                        home.pids.clear();
                        home.leaving = None;
                        home.idle_input_tick = Some(real::last_input_tick());
                    }
                }
                let wait = {
                    let home = self.home.lock().unwrap();
                    home.on_loan || home.holding != Hold::Off
                };
                drop(looking);
                if wait {
                    thread::sleep(FOCUS_WATCH);
                } else {
                    thread::park();
                }
            }
        }
    }

    fn seen(&self, who: &str, hwnd: Hwnd) -> Option<Seen> {
        self.agents.lock().unwrap().get(who).and_then(|a| a.seen.get(&hwnd).cloned())
    }

    fn remember(&self, who: &str, hwnd: Hwnd, lines: Seen) {
        self.agents.lock().unwrap().entry(who.to_string()).or_default().seen.insert(hwnd, lines);
    }

    fn cursor_on(&self, who: &str, flags: &Flags, rect: Bounds) {
        let (x, y) = act::centre(rect);
        if flags.fast {
            self.overlay.jump(who, x, y);
        } else {
            self.overlay.move_to(who, x, y);
        }
        if rect.2 > 0 && rect.3 > 0 {
            self.overlay.press(who, Rect { x: rect.0, y: rect.1, w: rect.2, h: rect.3 });
        }
    }

    /// The agent's last shot of this window: where it lies on screen now, and its size, which x,y
    /// must lie in (None when x,y are window pixels). Shots keep their place in the window, so x,y
    /// still fit after the window moves, or while a minimized one is shown off screen.
    fn last_shot(&self, who: &str, tracked: &Tracked) -> Option<(Frames, Option<(i32, i32)>)> {
        let (kept, size) = self.agents.lock().unwrap().get(who).and_then(|a| a.shots.get(&tracked.hwnd).map(|s| (s.frames, s.size)))?;
        let (left, top, ..) = win::rect(tracked.hwnd);
        Some((Frames { x: kept.x + left, y: kept.y + top, ..kept }, size))
    }

    fn resolve(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View) -> Result<Target, String> {
        self.resolve_for(word, who, tracked, view, |_| true)
    }

    /// A control by ref, name or point. When a name fits several, the one that can take the action is meant.
    fn resolve_for(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View, fits: impl Fn(&Node) -> bool) -> Result<Target, String> {
        self.resolve_in(word, who, tracked, view, false, fits)
    }

    /// As `resolve_for`; with `all`, controls scrolled out of view count too, and a grid cell by
    /// its text.
    fn resolve_in(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View, all: bool, fits: impl Fn(&Node) -> bool) -> Result<Target, String> {
        lines::require_target(word)?;
        if let Some(id) = is_ref(word) {
            if !view.nodes.contains_key(&id) {
                self.read(tracked, view, all)?;
            }
            return if view.nodes.contains_key(&id) { Ok(Target::Control(id)) } else { Err(format!("e{id} is gone: see")) };
        }
        if let Some((x, y)) = is_point(word) {
            let (frames, size) = self.last_shot(who, tracked).ok_or("x,y are pixels in a shot: take one first")?;
            if let Some((w, h)) = size.filter(|_| !in_picture(size, x, y)) {
                return Err(format!("refused: {word} is outside the last shot, which is {w}x{h}: x,y are pixels in that picture. A plain shot of the whole window lets x,y point anywhere in it"));
            }
            let (x, y) = frames.to_screen(x, y);
            if !win::inside(tracked.hwnd, x, y) {
                return Err(if win::minimized(tracked.hwnd) { MINIMIZED_POINT.into() } else { format!("refused: {word} is not on this window: x,y are pixels in its last shot") });
            }
            return Ok(Target::Point(x, y));
        }
        let wanted = word.to_lowercase();
        let started = Instant::now();
        loop {
            self.read(tracked, view, all)?;
            let named = |exact: bool| -> Vec<u32> {
                view.nodes
                    .iter()
                    .filter(|(_, node)| {
                        let name = node.parts.name.to_lowercase();
                        // Reading every control, a grid cell counts by its text too: its name
                        // only says where it is ("Row 40, Not sorted.").
                        let text = all && exact && node.parts.role == "row" && node.parts.value.as_ref().is_some_and(|v| v.to_lowercase() == wanted);
                        text || if exact { name == wanted } else { name.contains(&wanted) }
                    })
                    .map(|(id, _)| *id)
                    .collect()
            };
            let mut hits = named(true);
            if hits.is_empty() {
                hits = named(false);
            } else if !hits.iter().any(|id| fits(&view.nodes[id])) {
                // A label named exactly so, while a longer name belongs to a control that can take
                // the action, such as a menu entry "Gemini 4 Hydrogen Extra New": that one is meant.
                let able: Vec<u32> = named(false).into_iter().filter(|id| fits(&view.nodes[id])).collect();
                if !able.is_empty() {
                    hits = able;
                }
            }
            match hits.as_slice() {
                [only] => return Ok(Target::Control(*only)),
                [] => {
                    if let Some(entry) = win::find_menu(win::menu_bar(tracked.hwnd), word) {
                        return Ok(Target::Menu(entry));
                    }
                    let patience = if win::is_chromium(tracked.hwnd) { CHROMIUM_NAME_WAIT } else { NAME_WAIT };
                    if started.elapsed() >= patience {
                        return Err(format!("no control named '{word}': see"));
                    }
                    thread::sleep(SETTLE_STEP);
                }
                many => {
                    // A label and the control it names share a name: the one that acts is meant.
                    let acting: Vec<u32> = many.iter().copied().filter(|id| !view.nodes[id].parts.role.is_empty()).collect();
                    if let [only] = acting.as_slice() {
                        return Ok(Target::Control(*only));
                    }
                    let able: Vec<u32> = acting.iter().copied().filter(|id| fits(&view.nodes[id])).collect();
                    // A control and the shell around it: the inner one does the work.
                    let inner: Vec<u32> = able.iter().copied().filter(|id| !able.iter().any(|other| uia::encloses(view.nodes[id].rect, view.nodes[other].rect))).collect();
                    if let [only] = inner.as_slice() {
                        return Ok(Target::Control(*only));
                    }
                    let mut out = vec![format!("'{word}' matches {} controls:", many.len())];
                    out.extend(many.iter().take(8).map(|id| format!("e{id} {}", lines::line(&view.nodes[id].parts))));
                    return Err(out.join("\n"));
                }
            }
        }
    }

    /// A control's place on screen now, reading again if it was rebuilt since the last read.
    fn locate(&self, id: u32, tracked: &Tracked, view: &mut View) -> Result<(Node, Bounds), String> {
        let place = |view: &View| -> Result<(Node, Bounds), String> {
            let node = view.nodes.get(&id).cloned().ok_or(format!("e{id} is gone: see"))?;
            let rect = node.element.rect()?;
            Ok((Node { rect, ..node }, rect))
        };
        // Out of its list's view, its place on screen belongs to something else. An earlier step
        // may have scrolled it since the last read, or the window moved.
        let mut found = place(view);
        if found.as_ref().map_or(true, |(node, rect)| node.beyond(*rect) != node.outside) {
            self.read(tracked, view, false)?;
            found = place(view);
        }
        let (node, rect) = found?;
        if !node.beyond(rect) {
            let rect = node.pressed_at(rect);
            return Ok((Node { rect, ..node }, rect));
        }
        if node_disabled(&node) {
            return Err("that control is disabled".into());
        }
        // Judged by where it is after, whatever the app says of the scrolling.
        let _ = self.bring_into_view(tracked, view, id);
        if self.stop.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        view.scrolls += 1;
        self.read(tracked, view, false)?;
        let (node, rect) = place(view)?;
        // A row that stays cut off by its list's edge is pressed on the part that shows.
        let rect = if node.beyond(rect) { node.part_in_view(rect).ok_or(CANNOT_SHOW)? } else { node.pressed_at(rect) };
        Ok((Node { rect, ..node }, rect))
    }

    /// Bring the window forward for work that needs it, and give focus back after. Every point has
    /// to land on this window: a press anywhere else would hit whatever the person has open there.
    fn with_front<T>(&self, tracked: &Tracked, view: &View, points: &[(i32, i32)], work: impl FnOnce() -> T) -> Result<T, String> {
        self.front(tracked, view, points, Loan::Keys, work)
    }

    /// Bring the window forward for this work. The cursor is only borrowed with `mouse`, which the
    /// person has to have allowed.
    fn front<T>(&self, tracked: &Tracked, view: &View, points: &[(i32, i32)], loan: Loan, work: impl FnOnce() -> T) -> Result<T, String> {
        self.front_inner(tracked, view, points, loan, true, work)
    }

    /// Run foreground-only work ONLY when the window is already in front — never brings it forward.
    fn front_if_already<T>(&self, tracked: &Tracked, view: &View, points: &[(i32, i32)], loan: Loan, work: impl FnOnce() -> T) -> Result<T, String> {
        self.front_inner(tracked, view, points, loan, false, work)
    }

    /// Inject synthetic pen input into a visible-but-background window without activating or
    /// raising it, by temporarily setting `WS_EX_NOACTIVATE` on the target window.
    fn background_pen<T>(&self, tracked: &Tracked, view: &View, start_points: &[(i32, i32)], work: impl FnOnce() -> T) -> Result<T, String> {
        if self.quiet.load(Ordering::Relaxed) {
            return Err("refused: quiet mode is on (synthetic pen borrows the cursor; run 'deskcrew quiet off' to allow)".into());
        }
        let mut family = view.surfaces.clone();
        family.push(tracked.hwnd);
        if let Some((x, y)) = start_points.iter().find(|(x, y)| !win::on_screen(*x, *y) || !family.iter().any(|w| win::inside(*w, *x, *y))) {
            return Err(format!("refused: {x},{y} on screen is not on this window"));
        }
        let _turn = self.real_input.lock().unwrap();
        if start_points.iter().any(|&(x, y)| !win::owns_point(&family, x, y)) {
            return Err(act::NEEDS_REAL.into());
        }
        let was_front = win::foreground();
        let was_root = win::root_of(was_front);
        let was_front_is_shell = win::is_shell_switch_window(was_front);
        let target_root = win::root_of(tracked.hwnd);
        let pids = win::app_pids(tracked.hwnd);
        let shell_fg_seq = win::shell_fg_seq();
        let initial_switch = was_front_is_shell || win::has_recent_switch_key() || win::recent_shell_fg();
        let _lock = win::ForegroundLock::try_take();
        let no_activate = win::NoActivate::apply(tracked.hwnd).map_err(|_| act::NEEDS_REAL.to_string())?;
        // Pause focus restore while synthetic pen input runs, but keep watching Alt/Win keys,
        // shell switchers, and foreground changes so a mid-stroke person switch always wins.
        let pen_loan = self.enter_pen_loan(was_root, target_root, pids.clone(), shell_fg_seq, initial_switch);
        let result = work();
        drop(no_activate);
        self.finish_background_pen_focus(tracked, &pids, was_front, was_root, was_front_is_shell, target_root, pen_loan.saw_switch());
        drop(pen_loan);
        Ok(result)
    }

    fn enter_pen_loan(
        &self,
        was_root: Hwnd,
        target_root: Hwnd,
        target_pids: Vec<u32>,
        shell_fg_seq: u64,
        initial_switch: bool,
    ) -> PenLoanGuard<'_> {
        self.stand_aside(|home| {
            home.on_loan = true;
            home.panel = None;
            home.pen_loan = Some(PenLoan {
                was_root,
                target_root,
                target_pids,
                shell_fg_seq,
                saw_switch: initial_switch,
            });
        });
        if let Some(keeper) = self.keeper.get() {
            keeper.unpark();
        }
        PenLoanGuard(&self.home)
    }

    fn active_pen_loan_saw_switch(&self) -> bool {
        self.home
            .lock()
            .unwrap()
            .pen_loan
            .as_ref()
            .is_some_and(|l| l.saw_switch || win::shell_fg_since(l.shell_fg_seq))
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_background_pen_focus(
        &self,
        tracked: &Tracked,
        pids: &[u32],
        was_front: Hwnd,
        was_root: Hwnd,
        was_front_is_shell: bool,
        target_root: Hwnd,
        saw_switch_so_far: bool,
    ) {
        let now = win::foreground();
        let now_root = win::root_of(now);
        let now_is_shell = win::is_shell_switch_window(now);
        let same_app = now == tracked.hwnd || pids.contains(&win::pid(now)) || pids.contains(&win::content_pid(now));
        let (switch_key_down, switch_key_edge) = win::poll_pen_loan_switch_keys();
        let person_switched = saw_switch_so_far
            || win::pen_loan_saw_switch(was_root, target_root, now_root, same_app, now_is_shell, switch_key_down, switch_key_edge)
            || win::person_switching();
        match act::decide_pen_end_focus(act::PenEndFocusInput {
            target_root,
            was_front,
            was_root,
            was_front_is_shell,
            now_root,
            now_is_shell,
            now_is_same_app: same_app,
            person_switched,
        }) {
            act::PenEndFocusAction::RestorePrevious => {
                if !win::bring_forward(was_front) {
                    win::stop_flashing(was_front);
                }
                win::lower_behind(tracked.hwnd, was_front);
                if now != tracked.hwnd && now != 0 {
                    win::lower_behind(now, was_front);
                }
                win::stop_flashing(tracked.hwnd);
                let final_root = win::root_of(win::foreground());
                if win::finish_synthetic_loan(final_root, true) {
                    self.adopt_front(final_root);
                }
            }
            act::PenEndFocusAction::AdoptCurrent(chosen) => {
                win::stop_flashing(tracked.hwnd);
                let _ = win::finish_synthetic_loan(chosen, false);
                self.adopt_front(chosen);
            }
            act::PenEndFocusAction::KeepCurrent => {
                win::stop_flashing(tracked.hwnd);
                let final_root = win::root_of(win::foreground());
                if win::finish_synthetic_loan(final_root, true) {
                    self.adopt_front(final_root);
                } else if person_switched {
                    win::note_switch_activity();
                }
            }
        }
    }

    /// Inject synthetic pen input into a covered, off-screen, or minimized window via Ghost-Target:
    /// temporarily sets `WS_EX_LAYERED` (alpha=1), `WS_EX_NOACTIVATE`, and disables DWM transitions,
    /// un-minimizes / moves on-screen if needed, raises `HWND_TOPMOST` only across `POINTER_DOWN`,
    /// lowers back immediately, and restores every changed attribute.
    fn ghost_pen<T>(&self, tracked: &Tracked, work: impl FnOnce(&mut win::GhostTarget) -> Result<T, String>) -> Result<T, String> {
        if self.quiet.load(Ordering::Relaxed) {
            return Err("refused: quiet mode is on (synthetic pen borrows the cursor; run 'deskcrew quiet off' to allow)".into());
        }
        let _turn = self.real_input.lock().unwrap();
        let was_front = win::foreground();
        let was_root = win::root_of(was_front);
        let was_front_is_shell = win::is_shell_switch_window(was_front);
        let target_root = win::root_of(tracked.hwnd);
        let pids = win::app_pids(tracked.hwnd);
        let shell_fg_seq = win::shell_fg_seq();
        let initial_switch = was_front_is_shell || win::has_recent_switch_key() || win::recent_shell_fg();
        struct AsideReset<'a>(&'a Overlay);
        impl Drop for AsideReset<'_> {
            fn drop(&mut self) {
                self.0.aside(false);
            }
        }
        self.overlay.aside(true);
        let _aside = AsideReset(&self.overlay);
        // Pause focus restore while Ghost-Target runs, while still monitoring Alt/Win keys,
        // shell switchers, and foreground changes so a mid-stroke person switch always wins.
        let pen_loan = self.enter_pen_loan(was_root, target_root, pids.clone(), shell_fg_seq, initial_switch);
        let mut ghost = win::GhostTarget::enter(tracked.hwnd).map_err(|_| act::NEEDS_REAL.to_string())?;
        let result = work(&mut ghost);
        let (switch_key_down, switch_key_edge) = win::poll_pen_loan_switch_keys();
        let fg_before_drop = win::foreground();
        let fg_before_root = win::root_of(fg_before_drop);
        let fg_before_same = fg_before_drop == tracked.hwnd
            || pids.contains(&win::pid(fg_before_drop))
            || pids.contains(&win::content_pid(fg_before_drop));
        let switched_before_drop = ghost.is_user_adopted()
            || pen_loan.saw_switch()
            || win::pen_loan_saw_switch(
                was_root,
                target_root,
                fg_before_root,
                fg_before_same,
                win::is_shell_switch_window(fg_before_drop),
                switch_key_down,
                switch_key_edge,
            )
            || win::has_recent_switch_key()
            || win::person_switching();
        if switched_before_drop && fg_before_root == target_root {
            ghost.mark_user_adopted();
        }
        drop(ghost);
        let saw_switch = pen_loan.saw_switch() || switched_before_drop;
        self.finish_background_pen_focus(tracked, &pids, was_front, was_root, was_front_is_shell, target_root, saw_switch);
        drop(pen_loan);
        drop(_aside);
        result
    }

    fn run_ghost_strokes(
        &self,
        ghost: &mut win::GhostTarget,
        family: &[Hwnd],
        strokes: &[Vec<(f32, f32)>],
        button: MouseButton,
    ) -> Result<bool, String> {
        let points: Vec<(i32, i32)> = strokes.iter().flatten().map(|p| (p.0.round() as i32, p.1.round() as i32)).collect();
        if let Some((bx, by)) = points.iter().find(|&&(px, py)| !family.iter().any(|w| win::inside(*w, px, py))) {
            return Err(format!("refused: {bx},{by} on screen is not on this window"));
        }
        let (dx, dy) = ghost.ensure_on_screen(&points).map_err(|_| act::NEEDS_REAL.to_string())?;
        let shifted: Vec<Vec<(f32, f32)>> = if dx == 0 && dy == 0 {
            strokes.to_vec()
        } else {
            strokes
                .iter()
                .map(|s| s.iter().map(|&(px, py)| (px + dx as f32, py + dy as f32)).collect())
                .collect()
        };
        let pen = Pen::new().ok_or(act::NO_PEN)?;
        let mut finished = true;
        let target_root = ghost.hwnd();
        for path in &shifted {
            let Some(first) = path.first() else { continue };
            let (sx, sy) = (first.0.round() as i32, first.1.round() as i32);
            ghost.wait_for_safe_raise(sx, sy, |cx, cy| pen.owns_cursor_pos(cx, cy), || self.active_pen_loan_saw_switch());
            {
                let ghost_cell = std::cell::RefCell::new(&mut *ghost);
                pen.put_down_ghost(
                    path,
                    button,
                    || ghost_cell.borrow_mut().raise_topmost(family, sx, sy).map_err(map_ghost_raise_err),
                    || ghost_cell.borrow_mut().lower_back(),
                )?;
            }
            win::drain_mouse_button_edges();
            let drawn = pen.draw_on(path, button, &self.stop, |_, _| {
                if !ghost.is_user_adopted()
                    && win::root_of(win::foreground()) == target_root
                    && (self.active_pen_loan_saw_switch() || win::has_recent_switch_key() || win::recent_shell_fg())
                {
                    ghost.adopt_visible();
                }
            });
            if !drawn {
                finished = false;
                break;
            }
        }
        drop(pen);
        Ok(finished)
    }

    fn front_inner<T>(&self, tracked: &Tracked, view: &View, points: &[(i32, i32)], loan: Loan, allow_bring_forward: bool, work: impl FnOnce() -> T) -> Result<T, String> {
        if self.quiet.load(Ordering::Relaxed) {
            return Err("refused: quiet mode is on (real keyboard/pointer input is disabled; run 'deskcrew quiet off' to allow)".into());
        }
        // A point off the window, or off every screen, is refused before focus moves at all.
        let mut family = view.surfaces.clone();
        family.push(tracked.hwnd);
        if let Some((x, y)) = points.iter().find(|(x, y)| !win::on_screen(*x, *y) || !family.iter().any(|w| win::inside(*w, *x, *y))) {
            return Err(format!("refused: {x},{y} on screen is not on this window, so a real press there would hit something else"));
        }
        let _turn = self.real_input.lock().unwrap();
        // The focus keeper stands aside while focus is on loan, or it would take it straight back.
        self.stand_aside(|home| {
            home.on_loan = true;
            home.panel = None;
        });
        let result = (|| {
            let _borrowed = if allow_bring_forward {
                real::borrow(tracked.hwnd, &view.pids, loan)?
            } else {
                real::borrow_if_front(tracked.hwnd, &view.surfaces, &view.pids, loan)?
            };
            if let Some((x, y)) = points.iter().find(|(x, y)| !win::owns_point(&family, *x, *y)) {
                return Err(format!("refused: {x},{y} on screen is not on this window, so a real press there would hit something else"));
            }
            Ok(work())
        })();
        self.home.lock().unwrap().on_loan = false;
        let now_root = win::root_of(win::foreground());
        if win::finish_synthetic_loan(now_root, true) {
            self.adopt_front(now_root);
        }
        result
    }

    /// The window that a click, a turn of the wheel or a hover on this control is posted to: the
    /// dialog or popup it is in, or the tracked window, also when only a point is known.
    fn window_of(&self, tracked: &Tracked, node: Option<&Node>) -> Hwnd {
        let home = node.map_or(tracked.hwnd, |node| node.element.window(&self.uia, tracked.hwnd));
        // Popups of WinUI apps take no posted clicks, which their class does not tell: the app's
        // own window does, and the reply then asks for --real.
        if win::class(home).contains("PopupWindowSiteBridge") { tracked.hwnd } else { home }
    }

    fn click(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str) -> Reply {
        let extra = flags.triple || flags.middle || flags.back || flags.forward;
        let plain = !flags.right && !flags.double && !extra && flags.with.is_none();
        // Coordinate click on a minimized WinUI/Paint window: un-minimize invisibly via Ghost-Target
        // before resolving the window-relative shot point.
        if !flags.real
            && !flags.mouse
            && flags.hold.is_none()
            && flags.with.is_none()
            && !extra
            && is_point(word).is_some()
            && is_minimized_ghost_pen_target(tracked.hwnd)
        {
            return self.ghost_pen(tracked, |ghost| {
                let Target::Point(x, y) = self.resolve(word, who, tracked, view)? else {
                    return Err(act::NEEDS_REAL.into());
                };
                if !act::needs_pen_at(tracked.hwnd, x, y) {
                    return act::post_click(tracked.hwnd, x, y, flags.right, flags.double);
                }
                let mut family = view.surfaces.clone();
                family.push(tracked.hwnd);
                let (dx, dy) = ghost.ensure_on_screen(&[(x, y)]).map_err(|_| act::NEEDS_REAL.to_string())?;
                let (sx, sy) = (x + dx, y + dy);
                let pen = Pen::new().ok_or(act::NO_PEN)?;
                ghost.wait_for_safe_raise(sx, sy, |cx, cy| pen.owns_cursor_pos(cx, cy), || self.active_pen_loan_saw_switch());
                let ghost_cell = std::cell::RefCell::new(&mut *ghost);
                let ok = pen.tap_ghost(
                    sx,
                    sy,
                    flags.right,
                    flags.double,
                    || ghost_cell.borrow_mut().raise_topmost(&family, sx, sy).map_err(map_ghost_raise_err),
                    || ghost_cell.borrow_mut().lower_back(),
                )?;
                win::drain_mouse_button_edges();
                drop(pen);
                if ok { Ok("ghost-pen".into()) } else { Err(act::NEEDS_REAL.into()) }
            });
        }
        let (node, (x, y)) = match self.resolve(word, who, tracked, view)? {
            Target::Menu(entry) => return run_menu_entry(tracked.hwnd, &entry),
            Target::Point(x, y) => {
                if !win::minimized(tracked.hwnd) {
                    self.cursor_on(who, flags, (x, y, 0, 0));
                }
                (None, (x, y))
            }
            Target::Control(id) => {
                let (node, rect) = self.locate(id, tracked, view)?;
                if node_disabled(&node) {
                    return Err("that control is disabled".into());
                }
                if !win::minimized(tracked.hwnd) {
                    self.cursor_on(who, flags, rect);
                }
                (Some(node), act::centre(rect))
            }
        };
        if let Some(ms) = flags.hold {
            if flags.mouse || extra || flags.double || flags.with.is_some() {
                return Err("--hold is a long press of the left or right button: leave out the other click flags".into());
            }
            let hold = Duration::from_millis(ms.min(HOLD_MOST_MS));
            let home = self.window_of(tracked, node.as_ref());
            let press = || act::post_long_press(home, x, y, flags.right, hold);
            return if flags.real { self.with_front(tracked, view, &[(x, y)], press)? } else { press() };
        }
        if flags.mouse {
            let times = if flags.triple { 3 } else if flags.double { 2 } else { 1 };
            let held = flags.with.as_deref().map(real::chord).transpose()?;
            if let (Some(chord), Some(spec)) = (&held, &flags.with) {
                refuse_risky(chord, spec, flags)?;
            }
            return self.front(tracked, view, &[(x, y)], Loan::Mouse, || {
                if let (Some(chord), Some(spec)) = (&held, &flags.with) {
                    refuse_risky(chord, spec, flags)?;
                }
                if let Some(chord) = &held {
                    real::set_keys(chord, true);
                }
                real::press_times(x, y, flags.button(), times);
                if let Some(chord) = &held {
                    real::set_keys(chord, false);
                }
                Ok("mouse".to_string())
            })?;
        }
        if let Some(with) = &flags.with {
            let chord = real::chord(with)?;
            refuse_risky(&chord, with, flags)?;
            let times = if flags.triple { 3 } else if flags.double { 2 } else { 1 };
            let home = self.window_of(tracked, node.as_ref());
            if !flags.real {
                return act::post_press(home, x, y, flags.button(), times, chord.mouse_keys(), &chord.modifiers());
            }
            return self.with_front(tracked, view, &[(x, y)], || {
                refuse_risky(&chord, with, flags)?;
                real::set_keys(&chord, true);
                // Posted messages overtake real input, so the app has to see the modifier first.
                thread::sleep(MODIFIER_SETTLE);
                let result = act::post_press(home, x, y, flags.button(), times, 0, &[]);
                thread::sleep(MODIFIER_SETTLE);
                real::set_keys(&chord, false);
                result
            })?;
        }
        if extra {
            let times = if flags.triple { 3 } else if flags.double { 2 } else { 1 };
            let home = self.window_of(tracked, node.as_ref());
            let post = || act::post_press(home, x, y, flags.button(), times, 0, &[]);
            return if flags.real { self.with_front(tracked, view, &[(x, y)], post)? } else { post() };
        }
        if flags.real {
            let home = self.window_of(tracked, node.as_ref());
            return self.with_front(tracked, view, &[(x, y)], || press_at(home, x, y, flags))?;
        }
        if let Some(node) = &node {
            if plain && let Some(result) = act::post_button(node, tracked.hwnd) {
                return result;
            }
            if plain && let Some(result) = act::flip_self_drawn(node) {
                return result;
            }
            if plain && node.parts.role == "menuitem" && let Some(entry) = win::find_menu(win::menu_bar(tracked.hwnd), &node.parts.name) {
                return run_menu_entry(tracked.hwnd, &entry);
            }
            // An entry of an open classic popup menu, such as a right-click menu, is picked with
            // its command, sent to the menu's owner: a click on it would need the real mouse.
            if plain && node.parts.role == "menuitem"
                && let Some(result) = win::popup_menus(&view.pids).into_iter().find_map(|popup| act::choose_in_popup(popup, &node.parts.name))
            {
                return result;
            }
        }
        // Accessibility makes a browser, and any app seen to do the same, pull its window over the
        // person's. A window message never does, covered or not.
        // Qt runs a dialog that a button or menu entry opens inside the accessibility call, and
        // answers no one until it is closed; a posted click returns at once. It goes to whichever
        // of the app's windows is on top there, such as a dialog or a menu over this one.
        let qt = win::is_qt(tracked.hwnd).then(|| win::own_window_at(tracked.hwnd, x, y));
        if let (Some(window), Some(node), true) = (qt, &node, plain)
            && matches!(node.parts.role.as_str(), "button" | "menuitem")
            && win::inside(window, x, y)
        {
            return act::post_click(window, x, y, flags.right, flags.double);
        }
        let store_control = node.as_ref().is_some_and(|n| store_control(tracked.hwnd, n, &view.surfaces, (x, y)));
        let by_message = win::is_chromium_at(tracked.hwnd, x, y)
            || (win::pulls_forward(&view.pids)
                && !win::draws_itself(tracked.hwnd)
                && !store_control
                && view.surfaces.is_empty()
                && node.as_ref().is_some_and(|node| node.parts.role != "menuitem"));
        // A row of a classic list in a dialog read with this window is clicked in that dialog.
        if let Some(row) = node.as_ref().filter(|node| node.shows.is_some()) {
            let home = self.window_of(tracked, Some(row));
            if home != tracked.hwnd && act::is_classic_row(row, home) {
                return act::post_click(home, x, y, flags.right, flags.double);
            }
        }
        let control = node;
        let node = control.as_ref().filter(|node| !act::is_classic_row(node, tracked.hwnd) && !by_message);
        if let (Some(node), true) = (node, plain) {
            let classic = !act::needs_pen_at(tracked.hwnd, x, y) && !store_control;
            let (pressed, tried_mouse) = if classic {
                self.overlay.shielded(|| act::press_behind(node, tracked.hwnd))
            } else {
                (act::press_behind(node, tracked.hwnd), false)
            };
            if tried_mouse {
                return Err(act::NEEDS_MOUSE.into());
            }
            match pressed {
                Some(Ok(route)) => return Ok(route),
                Some(Err(error)) if error.contains("administrator") || store_control => return Err(error),
                _ => {}
            }
        }
        // A click on a WPF text box puts the caret there, for the keys that follow.
        if let (Some(node), true) = (node, plain)
            && win::is_wpf(tracked.hwnd)
            && matches!(node.parts.role.as_str(), "edit" | "document" | "combobox")
        {
            return act::focus_wpf_field(tracked.hwnd, node);
        }
        // A spot in an app that draws itself takes no posted click, but the control drawn there
        // can still be pressed through its own action.
        if node.is_none() && plain && act::needs_pen_at(tracked.hwnd, x, y) {
            self.read(tracked, view, false)?;
            if let Some(found) = control_at(view, x, y)
                && let Some(pressed) = act::press_behind(found, tracked.hwnd)
            {
                return pressed.map(|route| format!("{route} on '{}' under {word}", found.parts.name));
            }
        }
        // WinUI 3 / Store / Paint coordinate clicks: front uncovered -> `FrontPen`; background
        // uncovered -> `BackgroundNoActivatePen`; covered/off-screen -> `GhostPen`.
        if act::needs_pen_at(tracked.hwnd, x, y) && !act::posts_with_capture(tracked.hwnd) && !win::minimized(tracked.hwnd) && win::inside(tracked.hwnd, x, y) {
            if self.quiet.load(Ordering::Relaxed) {
                return Err("refused: quiet mode is on (synthetic pen borrows the cursor; run 'deskcrew quiet off' to allow)".into());
            }
            let mut family = view.surfaces.clone();
            family.push(tracked.hwnd);
            let is_front = win::front_is(tracked.hwnd, &view.surfaces);
            let on_screen = win::on_screen(x, y);
            let uncovered = win::owns_point(&family, x, y);
            let fully_hidden = if on_screen && uncovered {
                false
            } else {
                win::is_fully_hidden(tracked.hwnd, &family)
            };
            let tap = || {
                let pen = Pen::new().ok_or(act::NO_PEN)?;
                if pen.tap(x, y, flags.right, flags.double) { Ok("pen".into()) } else { Err(act::NEEDS_REAL.into()) }
            };
            return match act::choose_pen_route(PenRouteInput {
                minimized: false,
                is_front,
                points_on_screen: on_screen,
                starts_uncovered: uncovered,
                all_uncovered: uncovered,
                fully_hidden,
                is_paint: false,
                allow_paint_paste: false,
                paint_fits_canvas: false,
                can_ghost: win::can_ghost_target(tracked.hwnd),
            }) {
                PenRoute::FrontPen => self.front_if_already(tracked, view, &[(x, y)], Loan::Pen, tap)?,
                PenRoute::BackgroundNoActivatePen => self.background_pen(tracked, view, &[(x, y)], tap)?,
                PenRoute::GhostPen => self.ghost_pen(tracked, |ghost| {
                    let (dx, dy) = ghost.ensure_on_screen(&[(x, y)]).map_err(|_| act::NEEDS_REAL.to_string())?;
                    let (sx, sy) = (x + dx, y + dy);
                    let pen = Pen::new().ok_or(act::NO_PEN)?;
                    ghost.wait_for_safe_raise(sx, sy, |cx, cy| pen.owns_cursor_pos(cx, cy), || self.active_pen_loan_saw_switch());
                    let ghost_cell = std::cell::RefCell::new(&mut *ghost);
                    let ok = pen.tap_ghost(
                        sx,
                        sy,
                        flags.right,
                        flags.double,
                        || ghost_cell.borrow_mut().raise_topmost(&family, sx, sy).map_err(map_ghost_raise_err),
                        || ghost_cell.borrow_mut().lower_back(),
                    )?;
                    win::drain_mouse_button_edges();
                    drop(pen);
                    if ok { Ok("ghost-pen".into()) } else { Err(act::NEEDS_REAL.into()) }
                }),
                PenRoute::Minimized => Err(MINIMIZED_POINT.into()),
                PenRoute::PaintPaste | PenRoute::NeedsReal => Err(act::NEEDS_REAL.into()),
            };
        }
        // A browser's plain clicks go to its own window, popups of its pages included.
        let target = match qt {
            Some(window) => window,
            None if plain && win::is_chromium_at(tracked.hwnd, x, y) => tracked.hwnd,
            None => self.window_of(tracked, control.as_ref()),
        };
        act::post_click(target, x, y, flags.right, flags.double)
    }

    /// Check, uncheck, expand or collapse, leaving a control that is already that way alone.
    fn ensure(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str, (wanted, opposite): (&str, &str)) -> Reply {
        if click_flags(flags) {
            return Err("click flags (--right, --double, --hold, --with, etc.) belong on click".into());
        }
        let Target::Control(id) = self.resolve_for(word, who, tracked, view, |n| {
            if matches!(wanted, "open" | "closed") { n.can.expand } else { n.can.toggle }
        })? else {
            return Err("that needs a control".into());
        };
        self.read(tracked, view, false)?;
        let states = view.nodes.get(&id).ok_or(format!("e{id} is gone: see"))?.parts.states.clone();
        if states.contains(&wanted) {
            return Ok(format!("already {wanted}"));
        }
        if !states.contains(&opposite) {
            return Err(format!("that control cannot be {wanted}"));
        }
        if flags.real || flags.mouse {
            return self.click(who, flags, tracked, view, &format!("e{id}"));
        }
        if matches!(wanted, "open" | "closed") {
            let (node, rect) = self.locate(id, tracked, view)?;
            if node_disabled(&node) {
                return Err("that control is disabled".into());
            }
            self.cursor_on(who, flags, rect);
            if wanted == "open"
                && let Some(opened) = self.open_submenu(tracked, view, id)
            {
                return opened;
            }
            let (x, y) = act::centre(rect);
            let classic = !act::needs_pen_at(tracked.hwnd, x, y) && !store_control(tracked.hwnd, &node, &view.surfaces, (x, y));
            let (expanded, tried_mouse) = if classic {
                self.overlay.shielded(|| act::expand_behind(&node, tracked.hwnd, wanted == "open"))
            } else {
                (act::expand_behind(&node, tracked.hwnd, wanted == "open"), false)
            };
            return if tried_mouse { Err(act::NEEDS_MOUSE.into()) } else { expanded };
        }
        self.click(who, flags, tracked, view, &format!("e{id}"))
    }

    /// Text put in through the clipboard, which is faster for a lot of it. The clipboard is put back.
    fn paste(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Reply {
        let (target, text) = match words {
            [text] => (None, text),
            [target, text] => (Some(target), text),
            _ => return Err("type [control] \"text\" --paste".into()),
        };
        if text.is_empty() {
            return Err("nothing to type: to empty a field, use clear".into());
        }
        // A classic text box pastes when asked to, with no keyboard and no focus.
        let mut field = None;
        let mut target_node: Option<(uia::Node, (i32, i32))> = None;
        let mut target_chromium = win::is_chromium(tracked.hwnd);
        let mut page = tracked.hwnd;
        if let Some(word) = target
            && let Target::Control(id) = self.resolve(word, who, tracked, view)?
        {
            let (node, rect) = self.locate(id, tracked, view)?;
            if act::is_read_only(&node) && !node.can.range {
                return Err(act::READ_ONLY.into());
            }
            self.cursor_on(who, flags, rect);
            let (cx, cy) = act::centre(rect);
            page = page_window(tracked.hwnd, &node, cx, cy);
            target_chromium = win::is_chromium_at(page, cx, cy);
            field = act::native_window(&node, tracked.hwnd).filter(|hwnd| !flags.real && !win::draws_itself(*hwnd) && !target_chromium);
            // A control the app draws itself gets the text added to the end of its own, with no
            // clipboard and no keyboard. A browser would come forward for that, so it does not.
            if field.is_none() && !flags.real && !target_chromium
                && let Some(done) = append_value(&node, tracked.hwnd, text)
            {
                return done;
            }
            target_node = Some((node, (cx, cy)));
        }
        let mut saved = apps::SavedClipboard::take()?;
        saved.lend(text)?;
        let route = (|| {
            // A browser takes Ctrl+V as window messages too, once a click has put its page's focus in
            // the field. The field is read back where it can be, and ValuePattern/keyboard is fallback.
            if !flags.real && target_chromium {
                if let Some(route) = self.paste_in_page(who, tracked, view, target, page) {
                    return Ok(route);
                }
                if let Some((ref node, _)) = target_node
                    && (!win::front_thread(tracked.hwnd) || win::foreground() == tracked.hwnd)
                    && let Some(done) = append_value(node, tracked.hwnd, text)
                {
                    return done;
                }
            }
            if let Some(hwnd) = field {
                let route = act::post_paste(hwnd)?;
                thread::sleep(PASTE_SETTLE);
                return Ok(route);
            }
            // Background Ctrl+V into non-classic apps (WPF, Qt, Firefox) without UIA SetFocus,
            // which can trigger focus steals and taskbar flashing on Qt/WPF/WinUI windows.
            // When a named target was requested, only post Ctrl+V if we actually focused it (WPF or
            // posted-mouse target) so we never paste into an unrelated focused field.
            if !flags.real && !target_chromium {
                let before = target_node.as_ref().and_then(|(n, _)| n.element.field_text());
                let focused_target = match target_node {
                    None => true,
                    Some((ref node, (cx, cy))) => {
                        if win::is_wpf(tracked.hwnd) {
                            act::focus_wpf_field(tracked.hwnd, node).is_ok()
                        } else if win::reads_posted_mouse(tracked.hwnd) {
                            let ok = act::post_click(tracked.hwnd, cx, cy, false, false).is_ok();
                            if ok {
                                thread::sleep(FIELD_SETTLE);
                            }
                            ok
                        } else {
                            false
                        }
                    }
                };
                if focused_target
                    && let Ok(chord) = real::chord("ctrl+v")
                {
                    let check_changed = |before: &Option<String>| -> bool {
                        let (Some(before), Some((node, _))) = (before, &target_node) else {
                            return target_node.is_none() || before.is_none();
                        };
                        let until = Instant::now() + TYPE_CHECK;
                        while node.element.field_text().as_deref() == Some(before.as_str()) && Instant::now() < until {
                            thread::sleep(SETTLE_STEP);
                        }
                        node.element.field_text().as_deref() != Some(before.as_str())
                    };
                    if let Ok(route) = act::post_key(tracked.hwnd, &chord, "ctrl+v") {
                        thread::sleep(PASTE_SETTLE);
                        if check_changed(&before) {
                            return Ok(route);
                        }
                    }
                }
            }
            // If the window is already in front (and quiet mode is off), paste directly into it
            // without moving focus, matching `type` and `key` on foreground windows.
            if !flags.real && !self.quiet.load(Ordering::Relaxed) && win::front_is(tracked.hwnd, &view.surfaces) {
                let points: Vec<(i32, i32)> = target_node.as_ref().map(|(_, p)| *p).into_iter().collect();
                let chord = real::chord("ctrl+v")?;
                return self.front_if_already(tracked, view, &points, Loan::Keys, || {
                    if let Some((node, (cx, cy))) = &target_node {
                        press_at(self.window_of(tracked, Some(node)), *cx, *cy, flags)?;
                    }
                    real::check_front(tracked.hwnd, &view.surfaces)?;
                    real::press_chord(&chord);
                    thread::sleep(PASTE_SETTLE);
                    Ok::<String, String>("paste".into())
                })?;
            }
            if !flags.real {
                return Err(act::NEEDS_REAL.into());
            }
            if let Some(word) = target {
                self.click(who, &Flags { real: true, ..Flags::default() }, tracked, view, word)?;
            }
            let chord = real::chord("ctrl+v")?;
            self.with_front(tracked, view, &[], || {
                real::check_front(tracked.hwnd, &view.surfaces)?;
                real::press_chord(&chord);
                thread::sleep(PASTE_SETTLE);
                Ok::<(), String>(())
            })??;
            Ok("paste".to_string())
        })();
        saved.put_back()?;
        route
    }

    /// Ctrl+End and Ctrl+V as window messages into a browser page, after a posted click in the
    /// field if one is named. `page` is the window that takes the messages: the app's, or the
    /// page's own. None if the paste could not be sent or did not show in the field.
    fn paste_in_page(&self, who: &str, tracked: &Tracked, view: &mut View, target: Option<&String>, page: Hwnd) -> Option<String> {
        let _wake = act::wake_page(page);
        let mut node = None;
        if let Some(word) = target {
            let Ok(Target::Control(id)) = self.resolve(word, who, tracked, view) else { return None };
            let (found, rect) = self.locate(id, tracked, view).ok()?;
            let (x, y) = act::centre(rect);
            act::post_click(page, x, y, false, false).ok()?;
            thread::sleep(FIELD_SETTLE);
            node = Some(found);
        }
        let before = node.as_ref().and_then(|n| n.element.field_text());
        if node.is_some() {
            let _ = real::chord("ctrl+end").ok().and_then(|end| act::post_key(page, &end, "ctrl+end").ok());
        }
        let route = act::post_key(page, &real::chord("ctrl+v").ok()?, "ctrl+v").ok()?;
        thread::sleep(PASTE_SETTLE);
        if let (Some(before), Some(node)) = (before, &node) {
            let until = Instant::now() + TYPE_CHECK;
            while node.element.field_text().as_deref() == Some(before.as_str()) && Instant::now() < until {
                thread::sleep(SETTLE_STEP);
            }
            // A field that changed at all took the paste, even if it reformats or masks what it
            // shows: pasting again by keyboard would put the text in twice.
            if node.element.field_text().as_deref() == Some(before.as_str()) {
                return None;
            }
        }
        Some(route)
    }

    /// Press something and keep it down until `up`. Handing focus back would end the press, so the
    /// window keeps it until then, and the focus keeper hands it back.
    fn keep_down(&self, who: &str, tracked: &Tracked, view: &View, press: impl FnOnce() -> Result<(), String>) -> Reply {
        // The real mouse and keyboard are shared: agents take turns with them.
        let _turn = self.real_input.lock().unwrap();
        real::may_hold(who)?;
        real::wait_for_quiet();
        if self.stop.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        self.stand_aside(|home| home.holding = Hold::Starting);
        let mut result = press();
        // The stop keys let go of what is held at that moment, which this may not have been yet.
        if self.stop.load(Ordering::Relaxed) {
            real::release_of(who);
            result = Err(STOPPED.into());
        }
        // A held Alt or Windows key is the agent's, not the person switching windows.
        win::drain_switch_key_edges();
        let mut home = self.home.lock().unwrap();
        // A press that failed leaves alone what the agent already held in another window.
        if result.is_ok() || !real::holding() {
            home.held_in = (tracked.hwnd, view.surfaces.clone());
        }
        home.holding = Hold::Held;
        result.map(|()| "held, and the window keeps focus: run up within 30 s".into())
    }

    /// Let go of everything before the service ends, and hand focus back, which the focus keeper no
    /// longer can.
    fn end_holds(&self) {
        if real::release_all() == 0 {
            return;
        }
        thread::sleep(real::DRAIN);
        let (guard, pids) = {
            let home = self.home.lock().unwrap();
            (home.guard.clone(), home.pids.clone())
        };
        if let Some(guard) = guard {
            guard.restore(&pids);
        }
    }

    fn press_down(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Reply {
        let what = words.first().ok_or("down shift --real, or down left x,y --mouse")?;
        if let Some(button) = Button::named(what) {
            if !flags.mouse {
                return Err("holding a mouse button needs --mouse, which asks to borrow the person's cursor".into());
            }
            let word = words.get(1).ok_or("down left x,y --mouse")?;
            let (x, y) = self.point_of(word, who, tracked, view)?;
            if !win::inside(tracked.hwnd, x, y) {
                return Err("refused: that point is not on the window".into());
            }
            if !win::on_screen(x, y) {
                return Err("refused: that point is off screen".into());
            }
            self.cursor_on(who, flags, (x, y, 0, 0));
            return self.keep_down(who, tracked, view, || {
                if !win::bring_forward(tracked.hwnd) {
                    return Err("Windows would not bring that window forward".into());
                }
                // It presses only where this window really is in front.
                let mut family = view.surfaces.clone();
                family.push(tracked.hwnd);
                if !win::owns_point(&family, x, y) {
                    return Err(format!("refused: {x},{y} on screen is not on this window, so a real press there would hit something else"));
                }
                real::hold_button(who, x, y, button);
                Ok(())
            });
        }
        if !flags.real {
            return Err("holding a key needs --real (which brings the window forward and takes the person's focus, so ask the person first)".into());
        }
        let chord = real::chord(what)?;
        refuse_risky(&chord, what, flags)?;
        self.keep_down(who, tracked, view, || {
            refuse_risky(&chord, what, flags)?;
            real::hold_keys(who, &chord, tracked.hwnd, &view.surfaces, &self.stop)
        })
    }

    /// What a do script would touch, without touching it.
    fn dry_run(&self, tracked: &Tracked, view: &View, steps: &[Step]) -> String {
        let name = |word: &str| is_ref(word).and_then(|id| view.nodes.get(&id)).map(|node| lines::line(&node.parts));
        steps
            .iter()
            .enumerate()
            .map(|(at, step)| {
                let named: Vec<String> = step.words.iter().map(|word| name(word).map_or(word.clone(), |line| format!("{word} ({line})"))).collect();
                format!("{}. {}", at + 1, named.join(" "))
            })
            .chain(Some(format!("nothing done in w{}", tracked.id)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Open the notification panel and list it: it is a window of its own, so its refs work as usual.
    fn notifications(&self, who: &str, words: &[String]) -> Reply {
        let chord = real::chord("win+n")?;
        if words.first().is_some_and(|word| word == "close") {
            let _turn = self.real_input.lock().unwrap();
            let open = {
                let home = self.home.lock().unwrap();
                home.panel.is_some() || home.on_loan
            };
            if open {
                real::press_chord(&chord);
            }
            {
                let mut home = self.home.lock().unwrap();
                home.on_loan = false;
                home.panel = None;
            }
            let now_root = win::root_of(win::foreground());
            if win::finish_synthetic_loan(now_root, true) {
                self.adopt_front(now_root);
            }
            return Ok("ok".into());
        }
        // The panel closes the moment it loses focus, so the focus keeper stands aside until close.
        let front = {
            let _turn = self.real_input.lock().unwrap();
            self.stand_aside(|home| {
                home.on_loan = true;
                home.panel = None;
            });
            let before = win::foreground();
            real::press_chord(&chord);
            let until = Instant::now() + NOTIFICATIONS_OPEN;
            while win::foreground() == before && Instant::now() < until {
                thread::sleep(FIELD_SETTLE);
            }
            let front = win::foreground();
            if front == 0 || front == before || act::is_shell_window(front) {
                {
                    let mut home = self.home.lock().unwrap();
                    home.on_loan = false;
                    home.panel = None;
                }
                let now_root = win::root_of(win::foreground());
                if win::finish_synthetic_loan(now_root, true) {
                    self.adopt_front(now_root);
                }
                return Err("the notification panel did not open".into());
            }
            win::finish_synthetic_loan(before, false);
            let mut home = self.home.lock().unwrap();
            home.on_loan = true;
            home.panel = Some(front);
            front
        };
        thread::sleep(NOTIFICATIONS_SETTLE);
        let tracked = self.track(front);
        self.set_current(who, front);
        let mut view = tracked.view.lock().unwrap();
        self.first_read(&tracked, &mut view, false)?;
        Ok(view.lines.iter().map(|(id, line)| format!("e{id} {line}")).collect::<Vec<_>>().join("\n"))
    }

    fn is(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let [word, state] = words else { return Err("is e3 on|off|open|closed|selected|enabled|disabled".into()) };
        lines::require_target(word)?;
        let state = lines::parse_state(state)?;
        let tracked = self.pick(who, flags.window.as_deref())?;
        // A covered browser window is drawn and takes input while an agent works in it.
        let _drawn = win::keep_drawn(tracked.hwnd, false);
        let mut view = tracked.view.lock().unwrap();
        self.first_read(&tracked, &mut view, false)?;
        let Target::Control(id) = self.resolve(word, who, &tracked, &mut view)? else { return Err("is needs a control".into()) };
        let states = &view.nodes.get(&id).ok_or(format!("e{id} is gone: see"))?.parts.states;
        let yes = lines::check_state(states, state)?;
        Ok(if yes { "yes" } else { "no" }.into())
    }

    /// Open the submenu of an entry in a browser or Electron menu with the menu's own keys: Home,
    /// Down to the entry, then Right. These menus open a submenu on the real mouse hovering, which a
    /// posted move cannot hold, and accessibility would bring the window forward. None if this is
    /// not such an entry.
    fn open_submenu(&self, tracked: &Tracked, view: &mut View, id: u32) -> Option<Reply> {
        let node = view.nodes.get(&id)?;
        if !win::is_chromium(tracked.hwnd) || node.parts.role != "menuitem" || !node.parts.states.contains(&"closed") {
            return None;
        }
        // The entries of the same menu, in order: the ones after the nearest menu before this one.
        let menu = view.nodes.range(..id).rev().find(|(_, n)| n.parts.role == "menu").map(|(at, _)| *at)?;
        let entries: Vec<u32> = view
            .nodes
            .range(menu + 1..)
            .take_while(|(_, n)| n.parts.role != "menu")
            .filter(|(_, n)| n.parts.role == "menuitem" && !n.parts.states.contains(&"disabled"))
            .map(|(at, _)| *at)
            .collect();
        let downs = entries.iter().position(|at| *at == id)?;
        let _wake = act::wake_page(tracked.hwnd);
        let press = |spec: &str| real::chord(spec).and_then(|chord| act::post_key(tracked.hwnd, &chord, spec));
        let pressed = (|| {
            press("home")?;
            for _ in 0..downs {
                press("down")?;
            }
            press("right")
        })();
        if let Err(error) = pressed {
            return Some(Err(error));
        }
        let until = Instant::now() + Duration::from_millis(1500);
        loop {
            thread::sleep(SETTLE_STEP);
            if self.read(tracked, view, false).is_ok() && view.nodes.get(&id).is_some_and(|n| n.parts.states.contains(&"open")) {
                return Some(Ok("menu keys".into()));
            }
            if Instant::now() >= until {
                return Some(Err("the submenu did not open with the menu's keys: try click on the entry first, then key right".into()));
            }
        }
    }

    fn hover(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str) -> Reply {
        // A name that fits several things means the menu entry with a submenu, when one is open.
        let (node, (x, y)) = match self.resolve_for(word, who, tracked, view, |n| n.parts.role == "menuitem" && n.parts.states.contains(&"closed"))? {
            Target::Point(x, y) => (None, (x, y)),
            Target::Control(id) => {
                let (node, rect) = self.locate(id, tracked, view)?;
                if !flags.mouse
                    && let Some(opened) = self.open_submenu(tracked, view, id)
                {
                    self.cursor_on(who, flags, rect);
                    return opened;
                }
                (Some(node), act::centre(rect))
            }
            Target::Menu(_) => return Err("hover needs a control or x,y".into()),
        };
        self.cursor_on(who, flags, (x, y, 0, 0));
        if flags.mouse {
            self.front(tracked, view, &[(x, y)], Loan::Mouse, || real::move_to(x, y))?;
            return Ok("mouse".into());
        }
        act::post_hover(self.window_of(tracked, node.as_ref()), x, y)
    }

    fn set(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str, value: &str) -> Reply {
        let Target::Control(id) = self.resolve_for(word, who, tracked, view, |n| n.can.value || n.can.range)? else { return Err("set needs a control".into()) };
        let (node, rect) = self.locate(id, tracked, view)?;
        if act::is_read_only(&node) && !node.can.range {
            return Err(act::READ_ONLY.into());
        }
        self.cursor_on(who, flags, rect);
        self.overlay.typing(who, value.chars().count());
        if flags.real {
            let (x, y) = act::centre(rect);
            let all = real::chord("ctrl+a")?;
            let loan = if flags.mouse { Loan::Mouse } else { Loan::Keys };
            return self.front(tracked, view, &[(x, y)], loan, || {
                press_at(self.window_of(tracked, Some(&node)), x, y, flags)?;
                real::check_front(tracked.hwnd, &view.surfaces)?;
                real::press_chord(&all);
                if !real::type_text(value, tracked.hwnd, &view.surfaces, &self.stop)? {
                    return Err(STOPPED.to_string());
                }
                Ok("keyboard".to_string())
            })?;
        }
        // A browser raises its window when accessibility changes a field, so the field is filled
        // the way a person would, by window messages. Accessibility is only the last resort.
        let (cx, cy) = act::centre(rect);
        let page = page_window(tracked.hwnd, &node, cx, cy);
        if win::is_chromium_at(page, cx, cy)
            && (node.can.value || node.can.range || node.element.field_text().is_some())
            && !node.element.value_read_only()
        {
            if let Some(done) = self.fill_in_page(page, &node, rect, value) {
                return done;
            }
            if let Some(done) = replace_in_page(page, &node, value) {
                return done;
            }
            if win::front_thread(tracked.hwnd) && win::foreground() != tracked.hwnd {
                return Err(NEEDS_REAL.into());
            }
        }
        act::set(&node, tracked.hwnd, value)
    }

    /// Select everything in a browser field with a triple click, type over it, and read it back.
    /// None if the text did not land.
    fn fill_in_page(&self, root: Hwnd, node: &Node, rect: Bounds, value: &str) -> Option<Reply> {
        let _wake = act::wake_page(root);
        let (x, y) = act::centre(rect);
        act::post_press(root, x, y, Button::Left, 3, 0, &[]).ok()?;
        thread::sleep(FIELD_SETTLE);
        let field = win::chromium_render_window(root).unwrap_or_else(|| win::child_at(root, x, y).0);
        if value.is_empty() {
            let bs = real::chord("backspace").ok()?;
            if let Err(error) = act::post_key(root, &bs, "backspace") {
                return Some(Err(error));
            }
        } else if let Err(error) = act::post_text(field, value, &self.stop) {
            return Some(Err(error));
        }
        let until = Instant::now() + TYPE_CHECK;
        while node.element.field_text().as_deref() != Some(value) && Instant::now() < until {
            thread::sleep(SETTLE_STEP);
        }
        if node.element.field_text().as_deref() != Some(value) {
            return None;
        }
        // A number field tells the page only when it loses focus, so focus moves on with Tab.
        if node.can.range {
            let _ = act::post_key(root, &real::chord("tab").ok()?, "tab");
        }
        Some(Ok("message".into()))
    }

    fn type_text(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Reply {
        let (target, text) = match words {
            [text] => (None, text),
            [word, text] => (Some(word), text),
            _ => return Err("type [control] \"text\"".into()),
        };
        if text.is_empty() {
            return Err("nothing to type: to empty a field, use clear".into());
        }
        let mut place = None;
        let mut hwnd = None;
        let mut field = None;
        if let Some(word) = target {
            let Target::Control(id) = self.resolve_for(word, who, tracked, view, |n| n.can.value)? else { return Err("type needs a control".into()) };
            let (node, rect) = self.locate(id, tracked, view)?;
            if act::is_read_only(&node) && !node.can.range {
                return Err(act::READ_ONLY.into());
            }
            self.cursor_on(who, flags, rect);
            place = Some(act::centre(rect));
            hwnd = act::native_window(&node, tracked.hwnd);
            field = Some(node);
        }
        // A classic edit box follows its caret exactly as each letter goes in; anything else that
        // says where its caret is gets watched while the text goes in.
        let classic = hwnd.and_then(win::caret_in).is_some();
        let watched = (!classic).then(|| field.as_ref().map(|node| node.element.clone()));
        // An app that takes typing only with focus inside itself, in front already, has that focus
        // and the keyboard: typing reaches it with nothing moving, as --real would (unless quiet mode is on).
        let already_front = !flags.real && !self.quiet.load(Ordering::Relaxed) && target.is_none() && win::keys_need_focus(tracked.hwnd) && win::front_is(tracked.hwnd, &view.surfaces);
        self.watching_caret(who, tracked.hwnd, watched, || {
            if hwnd.and_then(win::caret_in).is_none() {
                self.overlay.typing(who, text.chars().count());
            }
            if flags.real || already_front {
                let points: Vec<(i32, i32)> = place.into_iter().collect();
                let to_end = real::chord("ctrl+end")?;
                let loan = if flags.mouse && place.is_some() { Loan::Mouse } else { Loan::Keys };
                let send = || {
                    if let Some((x, y)) = place {
                        press_at(self.window_of(tracked, field.as_ref()), x, y, flags)?;
                        // A click lands mid-text; typing adds to the end, as it does without --real.
                        real::press_chord(&to_end);
                    }
                    if !real::type_text(text, tracked.hwnd, &view.surfaces, &self.stop)? {
                        return Err(STOPPED.to_string());
                    }
                    Ok("keyboard".to_string())
                };
                return if flags.real {
                    self.front(tracked, view, &points, loan, send)?
                } else {
                    self.front_if_already(tracked, view, &points, loan, send)?
                };
            }
            let page = match (&field, place) {
                (Some(node), Some((x, y))) => page_window(tracked.hwnd, node, x, y),
                _ => tracked.hwnd,
            };
            if let Some((x, y)) = place
                && win::is_chromium_at(page, x, y)
            {
                let _wake = act::wake_page(page);
                // The page has to know which field has focus, and a click inside it says so.
                act::post_click(page, x, y, false, false)?;
                thread::sleep(FIELD_SETTLE);
                let before = field.as_ref().and_then(|node| node.element.field_text());
                let target_hwnd = win::chromium_render_window(page).unwrap_or_else(|| win::child_at(page, x, y).0);
                let route = act::post_text(target_hwnd, text, &self.stop)?;
                // Chromium can drop characters while its window is not active, and says nothing. A
                // field that can be read (ValuePattern or contenteditable TextPattern) is read
                // back, and pasted in the background if the text did not land.
                if let (Some(before), Some(node)) = (before, &field) {
                    let wanted = format!("{before}{text}");
                    let until = Instant::now() + TYPE_CHECK;
                    while node.element.field_text().as_deref() != Some(wanted.as_str()) && Instant::now() < until {
                        thread::sleep(SETTLE_STEP);
                    }
                    if node.element.field_text().as_deref() != Some(wanted.as_str()) {
                        if let Some(done) = replace_in_page(page, node, &wanted) {
                            return done;
                        }
                        if !win::front_thread(tracked.hwnd) || win::foreground() == tracked.hwnd {
                            return act::set(node, tracked.hwnd, &wanted);
                        }
                    }
                }
                return Ok(route);
            }
            // In a classic edit box the cursor turns into a caret that follows the text in. It moves to
            // where each letter will end just before the letter goes in, so it is never behind. A
            // posted letter lands a moment later, so the box is given time to take the last one first.
            let mut last: Option<Option<usize>> = None;
            let follow = |box_hwnd: Hwnd, letter: u16| {
                let until = Instant::now() + CARET_SETTLE;
                while last.is_some_and(|was| win::caret_index(box_hwnd) == was) && Instant::now() < until {
                    thread::sleep(Duration::from_millis(1));
                }
                last = Some(win::caret_index(box_hwnd));
                let Some((x, y, h)) = win::caret_in(box_hwnd) else { return };
                let ahead = if matches!(letter, 10 | 13) { 0 } else { win::letter_width(box_hwnd, letter).unwrap_or(0) };
                self.overlay.caret(who, x + ahead, y, h);
            };
            match (target, hwnd) {
                // A control the app draws itself takes no window messages, but one that says what
                // its text is can be given its text with this added at the end.
                (Some(_), None) => match field.as_ref().and_then(|node| append_value(node, tracked.hwnd, text)) {
                    Some(done) => done,
                    None => match field.as_ref().filter(|node| win::is_wpf(tracked.hwnd) && !node.can.value && matches!(node.parts.role.as_str(), "edit" | "document" | "combobox")) {
                        Some(node) => {
                            act::focus_wpf_field(tracked.hwnd, node)?;
                            match act::post_text_focused(tracked.hwnd, text, &self.stop) {
                                Err(why) if why.contains(act::IN_FRONT) && !self.quiet.load(Ordering::Relaxed) && win::front_is(tracked.hwnd, &view.surfaces) => {
                                    self.front_if_already(tracked, view, &[], Loan::Keys, || {
                                        if !real::type_text(text, tracked.hwnd, &view.surfaces, &self.stop)? {
                                            return Err(STOPPED.to_string());
                                        }
                                        Ok("keyboard".to_string())
                                    })?
                                }
                                other => other,
                            }
                        }
                        None => Err(NEEDS_REAL.into()),
                    },
                },
                (Some(_), Some(hwnd)) => {
                    // A rich text box keeps its caret where it was, often at the start: typing adds to
                    // the end, as it does elsewhere.
                    if act::is_rich_text(hwnd) {
                        act::caret_to_end(hwnd)?;
                    }
                    act::post_text_watched(hwnd, text, &self.stop, follow)
                }
                (None, _) if win::is_chromium(tracked.hwnd) => {
                    let _wake = act::wake_page(tracked.hwnd);
                    let target_hwnd = win::chromium_render_window(tracked.hwnd).unwrap_or(tracked.hwnd);
                    act::post_text(target_hwnd, text, &self.stop)
                }
                (None, _) if win::keys_need_focus(tracked.hwnd) => act::post_text_focused(tracked.hwnd, text, &self.stop),
                (None, _) => act::post_text_watched(win::keyboard_target(tracked.hwnd), text, &self.stop, follow),
            }
    
        })
    }


    /// Run some typing while the agent's cursor shows as a caret wherever the control says its caret
    /// is: `Some(None)` watches whatever has focus in the window, `None` watches nothing.
    fn watching_caret(&self, who: &str, window: Hwnd, control: Option<Option<uia::Element>>, work: impl FnOnce() -> Reply) -> Reply {
        let Some(control) = control else { return work() };
        let done = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                uia::enter_com();
                let mut shown = None;
                loop {
                    let finished = done.load(Ordering::Relaxed);
                    // A named control gets text added at its end; otherwise the focused one's caret.
                    let place = match &control {
                        Some(element) => {
                            // Its own caret when it has one inside it, else the end of its text,
                            // kept within its edges when the text runs past them.
                            let bounds = element.rect().ok();
                            let inside = |&(x, y, _): &(i32, i32, i32)| bounds.is_none_or(|(bx, by, bw, bh)| x >= bx && x <= bx + bw && y >= by - 2 && y <= by + bh);
                            element.caret().filter(inside).or_else(|| element.text_end()).map(|caret| clamp_caret(caret, bounds))
                        }
                        None => self.uia.focused_in(window, &[]).and_then(|element| element.caret()),
                    };
                    if let Some((x, y, h)) = place.filter(|&at| Some(at) != shown) {
                        self.overlay.caret(who, x, y, h);
                        shown = Some((x, y, h));
                    }
                    if finished {
                        break;
                    }
                    thread::sleep(CARET_WATCH);
                }
            });
            let reply = work();
            done.store(true, Ordering::Relaxed);
            reply
        })
    }
    /// Store apps read Enter, Escape, Backspace and Delete only from the real keyboard: as window
    /// messages they take none of them, even in front. Where the app has a button that does what the
    /// key does, as Calculator does, that button is pressed through accessibility instead, in the back.
    fn key_by_button(&self, tracked: &Tracked, chord: &real::Chord) -> Option<Reply> {
        const BUTTONS: [(u16, &str); 4] = [(0x0D, "equalButton"), (0x1B, "clearButton"), (0x08, "backSpaceButton"), (0x2E, "clearEntryButton")];
        if chord.modified || chord.keys.len() != 1 || win::class(tracked.hwnd) != "ApplicationFrameWindow" {
            return None;
        }
        // A window found once to have none of these buttons is not read again for them.
        static WITHOUT: Mutex<std::collections::BTreeSet<Hwnd>> = Mutex::new(std::collections::BTreeSet::new());
        let (_, id) = BUTTONS.iter().find(|(vk, _)| *vk == chord.keys[0].0)?;
        if WITHOUT.lock().unwrap().contains(&tracked.hwnd) {
            return None;
        }
        let (mut nodes, mut hidden, mut quiet) = (Vec::new(), 0, Vec::new());
        self.uia.read(tracked.hwnd, false, &mut nodes, &mut hidden, &mut quiet).ok()?;
        if !nodes.iter().any(|node| BUTTONS.iter().any(|(_, id)| node.control_id == *id)) {
            WITHOUT.lock().unwrap().insert(tracked.hwnd);
            return None;
        }
        let node = nodes.iter().find(|node| node.control_id == *id)?;
        Some(act::press_behind(node, tracked.hwnd)?.map(|route| format!("{route} on '{}'", node.parts.name)))
    }

    fn key(&self, flags: &Flags, tracked: &Tracked, view: &View, spec: &str) -> Reply {
        let chord = real::chord(spec)?;
        refuse_risky(&chord, spec, flags)?;
        let hold = flags.hold.map(|ms| Duration::from_millis(ms.min(HOLD_MOST_MS)));
        let keyboard = |allow_bring: bool| -> Reply {
            let run = |work: Box<dyn FnOnce() -> Result<(), String>>| -> Result<Result<(), String>, String> {
                if allow_bring {
                    self.front(tracked, view, &[], Loan::Keys, work)
                } else {
                    self.front_if_already(tracked, view, &[], Loan::Keys, work)
                }
            };
            match hold {
                Some(hold) => run(Box::new(|| {
                    refuse_risky(&chord, spec, flags)?;
                    real::check_front(tracked.hwnd, &view.surfaces).map(|_| real::hold_chord(&chord, hold))
                }))??,
                None => run(Box::new(|| {
                    refuse_risky(&chord, spec, flags)?;
                    real::check_front(tracked.hwnd, &view.surfaces).map(|_| real::press_chord(&chord))
                }))??,
            }
            Ok("keyboard".into())
        };
        if flags.real {
            return keyboard(true);
        }
        if hold.is_none() {
            if act::is_shell_win_shortcut(&chord) && self.quiet.load(Ordering::Relaxed) {
                return Err(format!("refused: quiet mode is on ({spec} opens foreground shell UI; run 'deskcrew quiet off' to allow)"));
            }
            if let Some(direct) = act::win_shortcut(&chord, Some(tracked.hwnd)) {
                return direct;
            }
        }
        if hold.is_none()
            && let Some(pressed) = self.key_by_button(tracked, &chord)
        {
            return pressed;
        }
        let _wake = act::wake_page(tracked.hwnd);
        let ctrl_letter = (hold.is_none()
            && chord.modified
            && chord.keys.len() == 2
            && chord.keys[0].0 == windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_CONTROL)
            .then(|| chord.keys[1].0 as u8);
        let clip_before = matches!(ctrl_letter, Some(b'C' | b'X')).then(apps::clipboard_seq);
        let focused_before = matches!(ctrl_letter, Some(b'C' | b'X' | b'A' | b'V'))
            .then(|| self.uia.focused_in(tracked.hwnd, &view.surfaces))
            .flatten();
        let val_before = (ctrl_letter == Some(b'V'))
            .then(|| focused_before.as_ref().filter(|el| !el.value_read_only()).map(|el| el.value_text()))
            .flatten();
        let posted = match hold {
            Some(hold) => act::post_hold(tracked.hwnd, &chord, hold, &self.stop),
            None => act::post_key(tracked.hwnd, &chord, spec),
        };
        // UIA fallbacks for copy, cut, select-all, and paste (only when `focused_in` proves the
        // focused control belongs to this exact window/surface, never another window of the app).
        if let Some(letter) = ctrl_letter {
            match letter {
                b'C' | b'X' => {
                    if posted.is_ok() {
                        thread::sleep(PASTE_SETTLE);
                    }
                    if let Some(seq_before) = clip_before
                        && apps::clipboard_seq() == seq_before
                        && let Some(focused) = focused_before.or_else(|| self.uia.focused_in(tracked.hwnd, &view.surfaces))
                        && let Some(selected) = focused.selected_text()
                    {
                        if letter == b'X' {
                            let full = focused.value_text();
                            if !focused.value_read_only() && selected == full {
                                apps::set_clipboard(&selected)?;
                                act::behind(tracked.hwnd, || focused.set_value(""))?;
                                return Ok("cut selection".into());
                            }
                        } else {
                            apps::set_clipboard(&selected)?;
                            return Ok("text selection".into());
                        }
                    }
                }
                b'A' => {
                    if posted.is_ok() {
                        thread::sleep(FIELD_SETTLE);
                    }
                    if let Some(focused) = focused_before.or_else(|| self.uia.focused_in(tracked.hwnd, &view.surfaces))
                        && (posted.is_err() || focused.selected_text().is_none())
                        && act::behind(tracked.hwnd, || focused.select_all())
                    {
                        return Ok("select all".into());
                    }
                }
                b'V' => {
                    if posted.is_ok() {
                        thread::sleep(PASTE_SETTLE);
                    }
                    if let Some(focused) = focused_before.or_else(|| self.uia.focused_in(tracked.hwnd, &view.surfaces))
                        && !focused.value_read_only()
                        && (posted.is_err() || val_before.as_deref() == Some(focused.value_text().as_str()))
                        && let Ok(clip) = apps::clipboard_text()
                        && clip != apps::NO_CLIPBOARD_TEXT
                    {
                        let current = focused.value_text();
                        let replace_all = current.is_empty() || focused.selected_text().as_deref() == Some(current.as_str());
                        if replace_all && act::behind(tracked.hwnd, || focused.set_value(&clip)).is_ok() {
                            return Ok("value paste".into());
                        }
                    }
                }
                _ => {}
            }
        }
        // A window the person has in front shares their keyboard, so its keys cannot be posted with
        // the app's own keyboard state. It already has the keyboard, which reaches it with nothing
        // moving; `allow_bring = false` guarantees we never steal focus if the person switched away.
        match posted {
            Err(why) if why.contains(act::IN_FRONT) && !self.quiet.load(Ordering::Relaxed) && win::front_is(tracked.hwnd, &view.surfaces) => keyboard(false),
            other => other,
        }
    }

    fn select(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str, item: &str) -> Reply {
        if flags.real || flags.mouse {
            return Err("select does not take --real or --mouse: click the dropdown and item instead".into());
        }
        if item.trim().is_empty() {
            return Err("select item cannot be empty".into());
        }
        let Target::Control(id) = self.resolve_for(word, who, tracked, view, |n| n.can.expand || n.can.select || matches!(n.parts.role.as_str(), "combobox" | "list"))? else { return Err("select needs a control".into()) };
        let (node, rect) = self.locate(id, tracked, view)?;
        if node_disabled(&node) {
            return Err("that control is disabled".into());
        }
        self.cursor_on(who, flags, rect);
        let classic = !win::draws_itself(tracked.hwnd) && !store_control(tracked.hwnd, &node, &view.surfaces, act::centre(rect));
        let (result, tried_mouse) = if classic {
            self.overlay.shielded(|| act::select_item(&node, item, &self.uia, tracked.hwnd, &view.surfaces))
        } else {
            (act::select_item(&node, item, &self.uia, tracked.hwnd, &view.surfaces), false)
        };
        if tried_mouse { Err(act::NEEDS_MOUSE.into()) } else { result }
    }

    fn scroll(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Reply {
        let direction = |word: &String| matches!(word.as_str(), "up" | "down" | "left" | "right");
        let at = words.iter().position(direction).ok_or("scroll [control] up|down|left|right [n]")?;
        let sideways = words[at] == "left" || words[at] == "right";
        let down = words[at] == "down" || words[at] == "right";
        let times = crate::motion::parse_scroll_count(words.get(at + 1).map(String::as_str), 1)?;
        let id = match words[..at].first() {
            Some(word) => match self.resolve(word, who, tracked, view)? {
                Target::Control(id) => Some(id),
                _ => return Err("scroll needs a control".into()),
            },
            None => view.nodes.iter().find(|(_, node)| node.parts.states.contains(&"scroll")).map(|(id, _)| *id),
        };
        let Some(id) = id else { return Err("nothing here scrolls: name a control".into()) };
        let (node, rect) = self.locate(id, tracked, view)?;
        self.cursor_on(who, flags, rect);
        let (x, y) = act::centre(rect);
        // A wheel turned down scrolls down, but a sideways one turned positive scrolls right.
        let notches = if down != sideways { -times } else { times };
        if flags.mouse {
            self.front(tracked, view, &[(x, y)], Loan::Mouse, || real::wheel(x, y, notches, sideways))?;
            return Ok("mouse".into());
        }
        if flags.real {
            let page = real::chord(match (sideways, down) {
                (false, true) => "pagedown",
                (false, false) => "pageup",
                (true, true) => "right",
                (true, false) => "left",
            })?;
            self.with_front(tracked, view, &[(x, y)], || {
                for _ in 0..times {
                    if self.stop.load(Ordering::Relaxed) {
                        return Err(STOPPED.into());
                    }
                    real::press_chord(&page);
                }
                Ok::<(), String>(())
            })??;
            return Ok("keyboard".into());
        }
        if node.can.scroll {
            for _ in 0..times {
                if self.stop.load(Ordering::Relaxed) {
                    return Err(STOPPED.into());
                }
                node.element.scroll(down, true, sideways)?;
            }
            return Ok("scroll".into());
        }
        act::post_wheel(self.window_of(tracked, Some(&node)), x, y, notches, sideways)
    }

    /// Scroll a control into view. By name it may be one of the controls scrolled out of view,
    /// which only `see -a` lists.
    fn show(&self, who: &str, tracked: &Tracked, view: &mut View, word: &str) -> Reply {
        let found = self.resolve_in(word, who, tracked, view, true, |_| true);
        let done = match found {
            Ok(Target::Control(id)) => self.bring_into_view(tracked, view, id),
            Ok(_) => Err("show needs a control".into()),
            Err(error) => Err(error),
        };
        // Every control was read only to find this one: the view other steps and agents compare
        // with stays the controls in view.
        self.read(tracked, view, false)?;
        done
    }

    fn bring_into_view(&self, tracked: &Tracked, view: &View, id: u32) -> Reply {
        let node = &view.nodes[&id];
        if node.can.scroll_item { node.element.bring_into_view().map(|_| "show".to_string()) } else { self.scroll_into_view(tracked, view, id) }
    }

    /// Scroll the list holding a control that cannot scroll itself into view, such as a row of a
    /// classic list, through the list's own scrolling until it shows. A list it never shows in
    /// is put back where it was. Grids that only the wheel moves (WinForms) are left alone: their
    /// cells out of view may never say where they are.
    fn scroll_into_view(&self, tracked: &Tracked, view: &View, id: u32) -> Reply {
        use std::cmp::Ordering::{Equal, Greater, Less};
        const MOST_STEPS: usize = 200;
        let node = &view.nodes[&id];
        let list = node.element.scroller(&self.uia, tracked.hwnd);
        // Where it can show: the part of the list on screen, which stays put as the list scrolls
        // the controls inside it; with no list, the part every control above it leaves.
        let area = match &list {
            Some(list) => list.rect().ok().zip(list.shown_within(&self.uia, tracked.hwnd)).and_then(|(own, above)| uia::cut(own, above)),
            None => node.element.shown_within(&self.uia, tracked.hwnd),
        };
        // Up or down of the part on screen by its middle; in view only when sideways too, and
        // out of it only sideways says nothing of up or down.
        let side = |rect: Bounds| {
            let area = area?;
            side_of(rect, area).filter(|at| *at != Equal || (area.0..area.0 + area.2).contains(&act::centre(rect).0))
        };
        let at = || node.element.rect().ok().and_then(side);
        let shown = || at() == Some(Equal) && !node.element.offscreen();
        let Some(list) = list else {
            // Nothing scrolls it: in view already, or out of reach.
            return if shown() { Ok("show".into()) } else { Err(CANNOT_SHOW.into()) };
        };
        // Down, up, or both in turn when it has no place on screen to tell by.
        let ways: &[bool] = match at() {
            Some(Equal) if shown() => return Ok("show".into()),
            Some(Equal) => &[true, false],
            Some(Greater) => &[true],
            Some(Less) => &[false],
            None => &[true, false],
        };
        let start = list.vertical_percent();
        for &down in ways {
            let mut last = start;
            for _ in 0..MOST_STEPS {
                if self.stop.load(Ordering::Relaxed) {
                    return Err(STOPPED.into());
                }
                // A list at its end does not move, or refuses.
                let moved = list.scroll(down, false, false).is_ok();
                let now = list.vertical_percent();
                if !moved || (now.is_some() && now == last) {
                    break;
                }
                last = now;
                match at() {
                    Some(Equal) => return Ok("scroll".into()),
                    // Past it: it lies the other way.
                    Some(Less) if down => break,
                    Some(Greater) if !down => break,
                    _ => {}
                }
            }
            // Each way starts from where the list was, and it is left there if it never shows.
            if let Some(percent) = start {
                let _ = list.set_vertical_percent(percent);
            }
        }
        Err(CANNOT_SHOW.into())
    }

    fn point_of(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View) -> Result<(i32, i32), String> {
        Ok(self.place_of(word, who, tracked, view)?.0)
    }

    /// A point, and the control it is the middle of, if any.
    fn place_of(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View) -> Result<((i32, i32), Option<Node>), String> {
        match self.resolve(word, who, tracked, view)? {
            Target::Point(x, y) => Ok(((x, y), None)),
            Target::Control(id) => self.locate(id, tracked, view).map(|(node, rect)| (act::centre(rect), Some(node))),
            Target::Menu(_) => Err("that is a menu entry, not a place".into()),
        }
    }

    /// Both ends of a drag. Scrolling the second into view may take the first away, and the press
    /// would then pick up whatever took its place.
    fn drag_ends(&self, who: &str, tracked: &Tracked, view: &mut View, from: &str, to: &str) -> Result<[(i32, i32); 2], String> {
        let before = view.scrolls;
        let (start, held) = self.place_of(from, who, tracked, view)?;
        let between = view.scrolls;
        let (end, _) = self.place_of(to, who, tracked, view)?;
        // A point is a place in a picture taken before anything scrolled.
        let still = |node: Node| node.element.rect().is_ok_and(|rect| act::centre(node.pressed_at(rect)) == start);
        let lost = view.scrolls != between && !held.is_some_and(still) || between != before && is_point(to).is_some();
        if lost {
            return Err(format!("refused: bringing one end into view moved the list under the other: '{from}' and '{to}' must both show at once"));
        }
        Ok([start, end])
    }

    /// Strokes by the quietest way the app accepts: messages to a classic window, the pen for one
    /// that draws itself (using `WS_EX_NOACTIVATE` in the background when uncovered, or UIA +
    /// transparent PNG paste for covered Windows 11 Paint), and the real mouse only when allowed.
    fn walk(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &View, strokes: Vec<Vec<(f32, f32)>>, allow_paint_paste: bool) -> Reply {
        let (button, modifiers) = (flags.mouse_button(), flags.modifiers()?);
        if strokes.iter().flatten().any(|p| !p.0.is_finite() || !p.1.is_finite()) {
            return Err("refused: stroke coordinates must be finite".into());
        }
        let points: Vec<(i32, i32)> = strokes.iter().flatten().map(|p| (p.0.round() as i32, p.1.round() as i32)).collect();
        let (x, y) = *points.first().ok_or("nothing to draw")?;
        let jump = |x: i32, y: i32| self.overlay.jump(who, x, y);
        let (route, finished) = if flags.mouse {
            let done = self.front(tracked, view, &points, Loan::Mouse, || strokes.iter().all(|path| real::stroke(path, button, modifiers, &self.stop, jump)))?;
            ("mouse", done)
        } else if act::needs_pen_at(tracked.hwnd, x, y) && (flags.real || !act::posts_with_capture(tracked.hwnd)) {
            let paint_paste_ok = allow_paint_paste && !flags.real && button == MouseButton::Left && modifiers.is_empty();
            let draw = || -> Result<bool, String> {
                let pen = Pen::new().ok_or(act::NO_PEN)?;
                strokes.iter().try_fold(true, |done, path| Ok::<bool, String>(done && pen.stroke(path, button, &self.stop, jump)?))
            };
            let mut family = view.surfaces.clone();
            family.push(tracked.hwnd);
            if flags.real {
                if self.quiet.load(Ordering::Relaxed) {
                    return Err("refused: quiet mode is on (synthetic pen borrows the cursor; run 'deskcrew quiet off' to allow)".into());
                }
                if !modifiers.is_empty() || button == MouseButton::Middle {
                    return Err(PEN_LIMITS.into());
                }
                let done = self.front(tracked, view, &points, Loan::Pen, draw)??;
                ("pen", done)
            } else {
                let start_points: Vec<(i32, i32)> = strokes
                    .iter()
                    .filter_map(|s| s.first().map(|p| (p.0.round() as i32, p.1.round() as i32)))
                    .collect();
                let points_inside = points.iter().all(|&(px, py)| family.iter().any(|w| win::inside(*w, px, py)));
                let points_on_screen = points_inside && points.iter().all(|&(px, py)| win::on_screen(px, py));
                let starts_uncovered = !start_points.is_empty() && start_points.iter().all(|&(px, py)| win::owns_point(&family, px, py));
                let all_uncovered = points.iter().all(|&(px, py)| win::owns_point(&family, px, py));
                let is_paint = win::is_paint(tracked.hwnd);
                let is_minimized = win::minimized(tracked.hwnd);
                let is_front = win::front_is(tracked.hwnd, &view.surfaces);
                let can_ghost = win::can_ghost_target(tracked.hwnd);
                let paint_fits_canvas = !is_minimized
                    && !points_on_screen
                    && is_paint
                    && paint_paste_ok
                    && paint::strokes_fit_canvas(tracked.hwnd, &self.uia, &strokes);
                let fully_hidden = if is_minimized {
                    true
                } else if (is_front && points_on_screen && all_uncovered) || (!is_front && points_on_screen && starts_uncovered) {
                    false
                } else {
                    win::is_fully_hidden(tracked.hwnd, &family)
                };
                let route_input = PenRouteInput {
                    minimized: is_minimized,
                    is_front,
                    points_on_screen,
                    starts_uncovered,
                    all_uncovered,
                    fully_hidden,
                    is_paint,
                    allow_paint_paste: paint_paste_ok,
                    paint_fits_canvas,
                    can_ghost,
                };
                let pen_limits_violated = !modifiers.is_empty() || button == MouseButton::Middle;
                match act::resolve_walk_pen_plan(
                    route_input,
                    self.quiet.load(Ordering::Relaxed),
                    pen_limits_violated,
                    points_inside,
                ) {
                    PenWalkPlan::FrontPen => {
                        let done = self.front_if_already(tracked, view, &points, Loan::Pen, draw)??;
                        ("pen", done)
                    }
                    PenWalkPlan::BackgroundNoActivatePen => {
                        match self.background_pen(tracked, view, &start_points, draw).and_then(|inner| inner) {
                            Ok(done) => ("pen", done),
                            Err(_) if is_paint && paint_paste_ok => {
                                let route = paint::draw_via_paste(tracked.hwnd, &self.uia, &view.pids, &strokes, flags.fill)?;
                                return Ok(route);
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    PenWalkPlan::PaintPaste => {
                        let route = paint::draw_via_paste(tracked.hwnd, &self.uia, &view.pids, &strokes, flags.fill)?;
                        return Ok(route);
                    }
                    PenWalkPlan::GhostPen => {
                        let done = self.ghost_pen(tracked, |ghost| self.run_ghost_strokes(ghost, &family, &strokes, button))?;
                        ("ghost-pen", done)
                    }
                    PenWalkPlan::RefuseQuiet => {
                        return Err("refused: quiet mode is on (synthetic pen borrows the cursor; run 'deskcrew quiet off' to allow)".into());
                    }
                    PenWalkPlan::RefusePenLimits => return Err(PEN_LIMITS.into()),
                    PenWalkPlan::RefuseOutsideWindow => {
                        if let Some((bx, by)) = points.iter().find(|&&(px, py)| !family.iter().any(|w| win::inside(*w, px, py))) {
                            return Err(format!("refused: {bx},{by} on screen is not on this window"));
                        }
                        return Err("refused: stroke points are outside this window".into());
                    }
                    PenWalkPlan::RefuseMinimized => return Err(MINIMIZED_POINT.into()),
                    PenWalkPlan::RefuseNeedsReal => return Err(act::NEEDS_REAL.into()),
                }
            }
        } else {
            if let Some((x, y)) = points.iter().find(|(x, y)| !win::inside(tracked.hwnd, *x, *y)) {
                if win::minimized(tracked.hwnd) {
                    return Err(MINIMIZED_POINT.into());
                }
                return Err(format!("refused: {x},{y} on screen is not on this window"));
            }
            let send = || {
                let _lock = (!flags.real && win::is_background(tracked.hwnd)).then(win::ForegroundLock::take);
                let out = strokes.iter().try_fold(true, |done, path| Ok::<bool, String>(done && act::post_stroke(tracked.hwnd, path, button, modifiers, &self.stop, jump)?));
                win::stop_flashing(tracked.hwnd);
                out
            };
            let done = if flags.real { self.with_front(tracked, view, &points, send)?? } else { send()? };
            ("message", done)
        };
        if finished { Ok(route.into()) } else { Err(STOPPED.into()) }
    }

    fn drag(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, from: &str, to: &str) -> Reply {
        if !flags.real && !flags.mouse && is_minimized_ghost_pen_target(tracked.hwnd) {
            let (button, modifiers) = (flags.mouse_button(), flags.modifiers()?);
            if self.quiet.load(Ordering::Relaxed) {
                return Err("refused: quiet mode is on (synthetic pen borrows the cursor; run 'deskcrew quiet off' to allow)".into());
            }
            if !modifiers.is_empty() || button == MouseButton::Middle {
                return Err(PEN_LIMITS.into());
            }
            let finished = self.ghost_pen(tracked, |ghost| {
                let ends = self.drag_ends(who, tracked, view, from, to)?;
                let mut family = view.surfaces.clone();
                family.push(tracked.hwnd);
                let strokes = vec![real::trace(&ends, false)];
                self.run_ghost_strokes(ghost, &family, &strokes, button)
            })?;
            return if finished { Ok("ghost-pen".into()) } else { Err(STOPPED.into()) };
        }
        let ends = self.drag_ends(who, tracked, view, from, to)?;
        self.overlay.move_to(who, ends[0].0, ends[0].1);
        self.walk(who, flags, tracked, view, vec![real::trace(&ends, false)], false)
    }

    fn draw(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Reply {
        let _plan = motion::PlanGuard;
        if !flags.real && !flags.mouse && is_minimized_ghost_pen_target(tracked.hwnd) {
            let (button, modifiers) = (flags.mouse_button(), flags.modifiers()?);
            if self.quiet.load(Ordering::Relaxed) {
                return Err("refused: quiet mode is on (synthetic pen borrows the cursor; run 'deskcrew quiet off' to allow)".into());
            }
            if !modifiers.is_empty() || button == MouseButton::Middle {
                return Err(PEN_LIMITS.into());
            }
            let finished = self.ghost_pen(tracked, |ghost| {
                let strokes = self.plan_draw(who, flags, tracked, view, words)?;
                if strokes.iter().flatten().any(|p| !p.0.is_finite() || !p.1.is_finite()) {
                    return Err("refused: stroke coordinates must be finite".into());
                }
                let mut family = view.surfaces.clone();
                family.push(tracked.hwnd);
                self.run_ghost_strokes(ghost, &family, &strokes, button)
            })?;
            return if finished { Ok("ghost-pen".into()) } else { Err(STOPPED.into()) };
        }
        let strokes = self.plan_draw(who, flags, tracked, view, words)?;
        let first = strokes[0][0];
        self.overlay.move_to(who, first.0 as i32, first.1 as i32);
        self.walk(who, flags, tracked, view, strokes, true)
    }

    /// Several agents drawing in one browser or Electron window. An app has one pointer, so strokes
    /// are cut into pieces short enough that turns between agents look like drawing at once.
    fn draw_together(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let _plan = motion::PlanGuard;
        if self.stop.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        let tracked = self.pick(who, flags.window.as_deref())?;
        // A covered browser window is drawn and takes input while an agent works in it.
        let _drawn = win::keep_drawn(tracked.hwnd, true);
        if win::minimized(tracked.hwnd) && win::is_chromium(tracked.hwnd) {
            return Err(COVERED.into());
        }
        let (strokes, pids) = {
            let mut guard = tracked.view.lock().unwrap();
            let view = &mut *guard;
            if !view.read_once {
                self.first_read(&tracked, view, false)?;
            }
            let strokes = self.plan_draw(who, flags, &tracked, view, words)?;
            if let Some(bad) = strokes.iter().flatten().find(|p| !p.0.is_finite() || !p.1.is_finite() || !win::inside(tracked.hwnd, p.0.round() as i32, p.1.round() as i32)) {
                return Err(format!("refused: {},{} on screen is not on this window", bad.0.round() as i32, bad.1.round() as i32));
            }
            (strokes, view.pids.clone())
        };
        let first = strokes[0][0];
        self.overlay.over(who, tracked.hwnd);
        self.overlay.move_to(who, first.0 as i32, first.1 as i32);
        self.focus_in(&pids);
        let _draw_lock = win::is_background(tracked.hwnd).then(win::ForegroundLock::take);
        tracked.drawers.fetch_add(1, Ordering::Relaxed);
        let mut result = Ok(true);
        let button = flags.mouse_button();
        let modifiers = flags.modifiers()?;
        'strokes: for stroke in &strokes {
            let mut start = 0;
            while start + 1 < stroke.len() {
                // Each press makes a browser ask to come forward, which flashes its taskbar button,
                // so one agent alone draws each stroke in one press.
                let piece = if tracked.drawers.load(Ordering::Relaxed) > 1 { SHARED_PIECE } else { stroke.len() };
                let end = (start + piece).min(stroke.len() - 1);
                let done = {
                    let _turn = tracked.pointer.lock().unwrap();
                    act::post_stroke(tracked.hwnd, &stroke[start..=end], button, modifiers, &self.stop, |x, y| self.overlay.jump(who, x, y))
                };
                win::stop_flashing(tracked.hwnd);
                match done {
                    Ok(true) => {}
                    other => {
                        result = other;
                        break 'strokes;
                    }
                }
                if end + 1 == stroke.len() {
                    break;
                }
                // Brushes lose the first few pixels of a press, so each piece starts back over the last.
                start = end - SHARED_OVERLAP;
                // Leave the pointer free long enough for the next agent to get a turn.
                thread::sleep(SHARED_GAP);
            }
        }
        tracked.drawers.fetch_sub(1, Ordering::Relaxed);
        drop(_draw_lock);
        self.focus_out();
        win::stop_flashing(tracked.hwnd);
        match result? {
            true => Ok("ok message".into()),
            false => Err(STOPPED.into()),
        }
    }

    fn plan_draw(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Result<Vec<Vec<(f32, f32)>>, String> {
        let (word, script) = match words {
            [] => return Err(DRAW_USAGE.into()),
            // A first word that is neither a point nor a shape names the control to draw on.
            [first, rest @ ..] if !rest.is_empty() && is_point(first).is_none() && !motion::is_shape(first) => (Some(first.clone()), rest.join(" ")),
            _ => (None, words.join(" ")),
        };
        let origin = match word {
            Some(ref word) => match self.resolve(word, who, tracked, view)? {
                Target::Control(id) => Some(self.locate(id, tracked, view)?.1),
                _ => return Err("draw needs a control".into()),
            },
            None => None,
        };
        let shot = self.last_shot(who, tracked);
        let frames = shot.map(|(frames, _)| frames);
        let (offset, scale) = match (origin, frames) {
            (Some(rect), _) => ((rect.0 as f32, rect.1 as f32), 1.0_f32),
            (None, Some(frames)) => ((frames.x as f32, frames.y as f32), frames.scale),
            (None, None) => return Err("draw on a control, or take a shot first".into()),
        };
        // Points in the last shot's pixels must lie in that picture, as for a click.
        let picture = if origin.is_none() { shot.and_then(|(_, size)| size) } else { None };
        let outside = |x: f32, y: f32| picture.is_some_and(|(w, h)| x < 0.0 || y < 0.0 || x >= w as f32 || y >= h as f32);
        let refuse = |(w, h): (i32, i32)| format!("refused: the drawing reaches outside the last shot, which is {w}x{h}: x,y are pixels in that picture. A plain shot of the whole window lets x,y point anywhere in it");

        let mut strokes = Vec::new();
        let mut pressures = Vec::new();
        for stroke in script.split(';').filter(|s| !s.trim().is_empty()) {
            let (stroke, pressure) = motion::split_pressure(stroke.trim())?;
            let stroke = stroke.as_str();
            if let Some(shape) = motion::parse_shape(stroke)? {
                let shape = shape.with_flags(flags.fill, flags.close);
                if let Some(size) = picture
                    && motion::generate_shape(&shape).iter().flatten().any(|p| outside(p.0, p.1))
                {
                    return Err(refuse(size));
                }
                let transformed = shape.transform(offset, scale);
                strokes.extend(motion::generate_shape(&transformed));
            } else {
                let mut points = Vec::new();
                for word in stroke.split_whitespace() {
                    let (x, y) = is_point(word).ok_or(format!("'{word}' is not x,y"))?;
                    if let Some(size) = picture.filter(|_| outside(x as f32, y as f32)) {
                        return Err(refuse(size));
                    }
                    points.push(match (origin, frames) {
                        (Some(rect), _) => (rect.0 + x, rect.1 + y),
                        (None, Some(frames)) => frames.to_screen(x, y),
                        (None, None) => return Err("draw on a control, or take a shot first".into()),
                    });
                }
                if !points.is_empty() {
                    strokes.push(real::trace(&points, flags.smooth));
                }
            }
            pressures.resize(strokes.len(), pressure);
        }
        if strokes.iter().map(Vec::len).sum::<usize>() == 0 {
            return Err("nothing to draw".into());
        }
        motion::set_pressure_plan(&strokes, &pressures);
        Ok(strokes)
    }

    fn wait(&self, flags: &Flags, tracked: &Tracked, view: &mut View, text: &str) -> Reply {
        lines::require_wait_text(text)?;
        if let Some(ms) = sleep_ms(text, flags) {
            let limit = Duration::from_millis(ms.min(WAIT_MOST_MS));
            let started = Instant::now();
            while started.elapsed() < limit {
                if self.stop.load(Ordering::Relaxed) {
                    return Err(STOPPED.into());
                }
                thread::sleep(WAIT_STEP.min(limit.saturating_sub(started.elapsed())));
            }
            return Ok("waited".into());
        }
        self.wait_text(flags, tracked, view, text)
    }

    /// Wait until the text shows in the window, or is gone with --gone.
    fn wait_text(&self, flags: &Flags, tracked: &Tracked, view: &mut View, text: &str) -> Reply {
        lines::require_wait_text(text)?;
        let wanted = text.to_lowercase();
        let until = Instant::now() + Duration::from_millis(flags.ms.unwrap_or(WAIT_DEFAULT_MS).min(WAIT_MOST_MS));
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            self.read(tracked, view, false)?;
            let present = view.lines.values().any(|line| line.to_lowercase().contains(&wanted));
            if present != flags.gone {
                return Ok(if flags.gone { "gone" } else { "found" }.into());
            }
            if Instant::now() >= until {
                return Err(lines::wait_timed_out(text, flags.gone));
            }
            if self.stop.load(Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            thread::sleep(WAIT_STEP);
        }
    }

    /// One step of a do, with the flags it may carry itself: its own --expect is checked after it,
    /// and flags that would need another window or another go-ahead are refused, not dropped.
    fn step(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, step: &Step) -> Reply {
        let own = &step.flags;
        if let Some(error) = &own.flag_error {
            return Err(error.clone());
        }
        if own.window.is_some() {
            return Err("a step cannot pick another window: a do runs in one, so run another command for that window".into());
        }
        if matches!(own.risk.as_deref(), Some("medium" | "high")) && !flags.force && !own.force {
            return Err("declared risky: ask the person, then add --force".into());
        }
        let verb = step.words.first().map_or("", String::as_str);
        reject_step_flags(verb, flags, Some(own))?;
        let merged = Flags {
            real: flags.real || own.real,
            mouse: flags.mouse || own.mouse,
            fast: flags.fast || own.fast,
            force: flags.force || own.force,
            right: flags.right || own.right,
            double: flags.double || own.double,
            triple: flags.triple || own.triple,
            middle: flags.middle || own.middle,
            back: flags.back || own.back,
            forward: flags.forward || own.forward,
            paste: flags.paste || own.paste,
            with: own.with.clone().or_else(|| flags.with.clone()),
            button: own.button.or(flags.button),
            hold: own.hold.or(flags.hold),
            gone: flags.gone || own.gone,
            smooth: flags.smooth || own.smooth,
            fill: flags.fill || own.fill,
            close: flags.close || own.close,
            ms: own.ms.or(flags.ms),
            ..Flags::default()
        };
        let route = self.run_step(who, &merged, tracked, view, &step.words)?;
        if let Some(text) = &own.expect {
            let waiting = Flags { ms: merged.ms, ..Flags::default() };
            self.wait_text(&waiting, tracked, view, text)?;
        }
        Ok(route)
    }

    fn run_step(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Reply {
        self.overlay.over(who, tracked.hwnd);
        let verb = words.first().map_or("", String::as_str);
        reject_step_flags(verb, flags, None)?;
        let rest = words.get(1..).unwrap_or(&[]);
        let direct_win = verb == "key"
            && rest.len() == 1
            && real::chord(&rest[0]).is_ok_and(|c| act::WinShortcut::from_chord(&c).is_some());
        // A minimized browser or Electron window drops or holds its input until it is shown again,
        // even one started to take input while covered. It is shown off screen while an agent works
        // in it, so this only happens when that could not be done. Direct Win shortcuts resize the
        // window or launch system shells without sending keystrokes to Chromium.
        if !flags.real && !flags.mouse && !direct_win && ACTIONS.contains(&verb) && win::is_chromium(tracked.hwnd) && win::minimized(tracked.hwnd) {
            return Err(COVERED.into());
        }
        match (verb, rest) {
            ("click", [word]) => self.click(who, flags, tracked, view, word),
            ("hover", [word]) => self.hover(who, flags, tracked, view, word),
            ("set", [word, value]) => self.set(who, flags, tracked, view, word, value),
            ("type", _) if flags.paste => self.paste(who, flags, tracked, view, rest),
            ("type", _) => self.type_text(who, flags, tracked, view, rest),
            ("clear", [word]) => self.set(who, flags, tracked, view, word, ""),
            ("toggle", [word]) => self.click(who, flags, tracked, view, word),
            ("check", [word]) => self.ensure(who, flags, tracked, view, word, ("on", "off")),
            ("uncheck", [word]) => self.ensure(who, flags, tracked, view, word, ("off", "on")),
            ("expand", [word]) => self.ensure(who, flags, tracked, view, word, ("open", "closed")),
            ("collapse", [word]) => self.ensure(who, flags, tracked, view, word, ("closed", "open")),
            ("down", _) => self.press_down(who, flags, tracked, view, rest),
            ("key", [spec]) => self.key(flags, tracked, view, spec),
            ("select", [word, item]) => self.select(who, flags, tracked, view, word, item),
            ("scroll", _) => self.scroll(who, flags, tracked, view, rest),
            ("show", [word]) => self.show(who, tracked, view, word),
            ("drag", [from, to]) => self.drag(who, flags, tracked, view, from, to),
            ("draw", _) => self.draw(who, flags, tracked, view, rest),
            ("wait", [text]) => self.wait(flags, tracked, view, text),
            ("expect", [text]) => self.wait_text(flags, tracked, view, text),
            ("pick-file", [path]) => self.pick_file(who, flags, tracked, view, path),
            _ => Err(format!("can't do '{}': see deskcrew help", words.join(" "))),
        }
    }

    /// Run steps against one window, then report the result as a single set of changes.
    fn act(&self, who: &str, flags: &Flags, steps: &[Step]) -> Reply {
        if steps.is_empty() {
            return Err("do needs at least one step".into());
        }
        for step in steps {
            lines::validate_step_targets(&step.words)?;
        }
        if self.stop.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        let tracked = self.pick(who, flags.window.as_deref())?;
        // A covered browser window is drawn and takes input while an agent works in it.
        // Minimized WinUI/Paint targets for draw/drag/click use Ghost-Target directly instead of
        // `show_off_screen` (which moves the window to HWND_BOTTOM and skips alpha=1 / Z-order restore).
        let wants_pixels = steps.iter().any(|step| step.words.first().is_some_and(|verb| verb == "draw") || step.words.iter().skip(1).any(|word| is_point(word).is_some()));
        let defer_to_ghost = !flags.real
            && !flags.mouse
            && is_minimized_ghost_pen_target(tracked.hwnd)
            && steps.iter().all(|step| matches!(step.words.first().map(String::as_str), Some("draw" | "drag" | "click")));
        let _drawn = win::keep_drawn(tracked.hwnd, wants_pixels && !defer_to_ghost);
        let mut guard = tracked.view.lock().unwrap();
        let view = &mut *guard;
        if !view.read_once {
            self.first_read(&tracked, view, false)?;
        }
        let before = self.seen(who, tracked.hwnd).unwrap_or_else(|| view.lines.clone());
        let title_before = win::title(tracked.hwnd);
        // A brief reply has no picture check, so no picture is taken to compare with.
        let picture_before = if flags.brief { None } else { shot::window(tracked.hwnd).ok().map(|(frame, _)| frame).filter(|frame| !frame.is_blank()) };
        self.focus_in(&view.pids);
        let mut routes = Vec::new();
        let mut failure = None;
        for step in steps {
            if self.stop.load(Ordering::Relaxed) {
                failure = Some(STOPPED.to_string());
                break;
            }
            match self.step(who, flags, &tracked, view, step) {
                Ok(route) => routes.push(route),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
            thread::sleep(BETWEEN_STEPS);
        }
        // Steps that only waited, or found nothing to do, leave nothing to settle or to look for;
        // neither does a first step that failed, whose error is the whole reply.
        let idle = routes.iter().all(|r| lines::idle_route(r)) && (failure.is_none() || routes.is_empty());
        // A brief reply skips waiting for the window to settle and reading it again.
        let settled = if idle || flags.brief { Ok(Vec::new()) } else { self.settle(&tracked, view) };
        self.focus_out();
        win::stop_flashing(tracked.hwnd);

        let mut out = Vec::new();
        out.push(if routes.len() > 1 { format!("ok {} steps", routes.len()) } else { format!("ok {}", routes.first().map_or("", String::as_str)) });
        // A dialog that closed itself stays a window for a moment, hidden, and reading it throws.
        let gone = !win::exists(tracked.hwnd) || !win::visible(tracked.hwnd);
        match settled {
            // A first step that failed did nothing: its error is the whole reply, and what the
            // agent saw last stays what later replies compare with.
            _ if flags.brief || routes.is_empty() => {}
            Ok(_) if gone => out.push("window closed".into()),
            Err(error) if gone || uia::is_server_gone(&error) => out.push(read_failure_note(gone, &error)),
            Ok(notes) => {
                let (changes, complete) = lines::change_report(&before, &view.lines);
                let title = win::title(tracked.hwnd);
                let retitled = title != title_before && !title.is_empty();
                let nothing = changes.is_empty() && notes.is_empty() && !retitled;
                out.extend(notes);
                out.extend(changes);
                // Many apps show what an action did in their title: a file name, a saved mark.
                if retitled {
                    out.push(format!("~ title \"{}\"", lines::clip(&title, 80)));
                }
                // Always the new baseline, or a big window replays the same unchanged lines after
                // every step; a plain `see` still lists what was left out.
                self.agents.lock().unwrap().entry(who.to_string()).or_default().note_seen(tracked.hwnd, view.lines.clone(), complete);
                // The controls tell nothing: the picture still can, without sending one.
                let picture = if nothing && !idle && !routes.iter().any(|r| r.starts_with("dialog") || r == "focus") { picture_before.as_ref().map(|before| self.picture_change(who, &tracked, before)) } else { None };
                match picture {
                    Some(Some(note)) => out.push(note),
                    Some(None) if routes.iter().any(|r| r == "message") => out.push("nothing changed, on screen either: ask the person before trying --real (which brings the window forward and takes their focus)".into()),
                    Some(None) => out.push("nothing changed, on screen either".into()),
                    // A minimized window has no picture to tell by, and --real would restore it.
                    None if nothing && win::minimized(tracked.hwnd) => out.push("no control changed; the window is minimized, so its picture could not be checked".into()),
                    None if nothing && routes.iter().any(|r| r == "message") => out.push("nothing changed: ask the person before trying --real (which brings the window forward and takes their focus)".into()),
                    None if nothing && routes.iter().any(|r| r == "pen" || r == "ghost-pen" || r == "mouse" || r == "keyboard") => out.push("nothing changed: check with shot".into()),
                    None => {}
                }
            }
            Err(error) => out.push(error),
        }
        let failure = failure.map(|error| if gone && uia::is_server_gone(&error) { "window closed".to_string() } else { error });
        match failure {
            Some(error) if steps.len() == 1 => Err(error),
            Some(error) if routes.is_empty() => Err(format!("failed at step 1: {error}")),
            Some(error) => {
                out.push(format!("failed at step {}: {error}", routes.len() + 1));
                Err(out.join("\n"))
            }
            None => Ok(out.join("\n")),
        }
    }

    /// Where the window's picture changed since `before`, as x,y point at it, ignoring a caret.
    fn picture_change(&self, who: &str, tracked: &Tracked, before: &Frame) -> Option<String> {
        let (after, units) = shot::window(tracked.hwnd).ok()?;
        let change = after.changed_from(before)?;
        if change.2 < LEAST_CHANGE || change.3 < LEAST_CHANGE {
            return None;
        }
        let (left, top, ..) = win::rect(tracked.hwnd);
        let last = self.last_shot(who, tracked);
        let (x, y, w, h) = shot::change_at(change, (after.w, after.h), units, (left, top), last.map(|(frames, _)| frames));
        // Outside a small last picture (shot --changed), x,y cannot point there: tell it in a
        // plain shot, which lets them.
        if let Some((_, size)) = last.filter(|(_, size)| !in_picture(*size, x, y)) {
            let (x, y, w, h) = shot::in_shot(change, after.w, after.h);
            let (sw, sh) = size.unwrap_or_default();
            return Some(format!("controls unchanged; the picture changed at {x},{y} {w}x{h} of a plain shot, outside the last one ({sw}x{sh}): take a plain shot to point there"));
        }
        Some(format!("controls unchanged; the picture changed at {x},{y} {w}x{h}"))
    }

    fn windows_list(&self, who: &str, filter: Option<&String>) -> Reply {
        let wanted = filter.map(|f| f.to_lowercase());
        let current = self.agents.lock().unwrap().get(who).and_then(|a| a.current);
        let listed = win::list();
        self.windows.lock().unwrap().1.retain(|hwnd, _| win::exists(*hwnd));
        let mut shown: Vec<String> = listed
            .iter()
            .filter(|w| wanted.as_ref().is_none_or(|f| w.title.to_lowercase().contains(f) || w.app.to_lowercase().contains(f)))
            .take(MAX_WINDOWS)
            .map(|w| {
                let mark = if current == Some(w.hwnd) { "*" } else { "" };
                format!("w{}{mark} \"{}\" {}", self.track(w.hwnd).id, lines::clip(&w.title, 50), w.app)
            })
            .collect();
        shown.extend(self.cdp.window_lines(who, wanted.as_deref()));
        Ok(if shown.is_empty() { format!("no windows{}", out_of_sight()) } else { shown.join("\n") })
    }

    fn see(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let spec = words.first().map(String::as_str).or(flags.window.as_deref());
        let tracked = self.pick(who, spec)?;
        // A covered browser window is drawn and takes input while an agent works in it.
        let _drawn = win::keep_drawn(tracked.hwnd, false);
        let mut guard = tracked.view.lock().unwrap();
        let view = &mut *guard;
        self.first_read(&tracked, view, flags.all)?;
        // A minimized browser leaves its page out of accessibility until it is shown again.
        let unread = (win::is_chromium(tracked.hwnd) && win::minimized(tracked.hwnd))
            .then_some("the page itself is not read while this window is minimized: Windows would not let deskcrew show it off screen without it coming forward just now. Ask the person to restore it");
        let filtered = flags.find.is_some() || flags.from > 0;
        let seen = if !flags.full && !filtered && !flags.all { self.agents.lock().unwrap().entry(who.to_string()).or_default().seen_for_see(tracked.hwnd) } else { None };
        if let Some(seen) = seen {
            let changes = lines::changes(&seen, &view.lines);
            if changes.len() * 2 <= view.lines.len().max(1) {
                self.remember(who, tracked.hwnd, view.lines.clone());
                let mut said = if changes.is_empty() { vec!["no change".to_string()] } else { changes };
                said.extend(unread.map(String::from));
                return Ok(said.join("\n"));
            }
        }
        if !filtered {
            self.remember(who, tracked.hwnd, view.lines.clone());
        }
        let hidden = if view.hidden > 0 { format!(", {} off screen", view.hidden) } else { String::new() };
        let mut out = vec![format!("w{} \"{}\" {} controls{hidden}", tracked.id, lines::clip(&win::title(tracked.hwnd), 50), view.lines.len())];
        out.extend(lines::page(&view.lines, flags.find.as_deref(), flags.from));
        if !filtered {
            out.extend(self.rows_off_screen(view));
            out.extend(self.blind_spot(who, &tracked, view));
        }
        out.extend(unread.map(String::from));
        Ok(out.join("\n"))
    }

    /// The rows of a table that scrolled out of the list, when they fit in the reply: one read
    /// then holds the whole table, instead of a `table` call after it.
    fn rows_off_screen(&self, view: &View) -> Vec<String> {
        let mut out = Vec::new();
        for (id, node) in view.nodes.iter().filter(|(_, n)| n.parts.role == "table") {
            if node.element.row_count().is_some_and(|rows| rows > MAX_TABLE_ROWS) {
                continue;
            }
            let Ok(table) = node.element.grid(0, MAX_TABLE_ROWS, MAX_TABLE_COLUMNS, &self.uia) else { continue };
            let listed: HashSet<&Vec<String>> = view.nodes.values().filter(|n| n.parts.role == "row" && !n.parts.cells.is_empty()).map(|n| &n.parts.cells).collect();
            // Lines inside the table, by the top of their row: a grid whose cells are lines of their
            // own shows a row as one band of them.
            let mut bands: HashMap<i32, HashSet<&str>> = HashMap::new();
            // By height alone: a last column cut off by the table's edge still belongs to its row.
            let (top, bottom) = (node.rect.1, node.rect.1.saturating_add(node.rect.3));
            let (left, right) = (node.rect.0, node.rect.0.saturating_add(node.rect.2));
            // A last row cut off by its bottom edge is in view too.
            let within = |r: &Bounds| r.3 > 0 && (top..bottom).contains(&r.1) && r.0 < right && r.0.saturating_add(r.2) > left && *r != node.rect;
            // `see -a` lists the rows beyond the table's edge too.
            for inside in view.nodes.iter().filter(|(id, n)| view.lines.contains_key(id) && (n.outside || within(&n.rect))).map(|(_, n)| n) {
                bands.entry(inside.rect.1).or_default().extend(std::iter::once(inside.parts.name.as_str()).chain(inside.parts.value.as_deref()));
            }
            let bands: Vec<HashSet<&str>> = bands.into_values().collect();
            let rest: Vec<String> = rows_not_shown(&table.rows, &listed, &bands).into_iter().map(|row| row.iter().map(|cell| lines::clip(cell, MAX_CELL_CHARS)).collect::<Vec<_>>().join(" | ")).collect();
            if rest.is_empty() || table.rows.len() < table.total_rows && table.total_rows > MAX_TABLE_ROWS {
                continue;
            }
            if rest.iter().map(|line| line.len() + 1).sum::<usize>() > TABLE_CHARS {
                out.push(format!("e{id} table: {} more rows off screen: table e{id} reads them", rest.len()));
                continue;
            }
            out.push(format!("e{id} table, {} more rows off screen:", rest.len()));
            out.extend(rest);
        }
        out
    }

    /// Point out the largest part of the window with no controls in it, and read any text there,
    /// so the agent knows when the list falls short and needs a picture of only that part.
    fn blind_spot(&self, who: &str, tracked: &Tracked, view: &mut View) -> Vec<String> {
        let window = win::rect(tracked.hwnd);
        let mut rects: Vec<_> = view.nodes.values().filter(|n| !n.outside).map(|n| (n.rect, CONTAINERS.contains(&n.parts.role.as_str()))).collect();
        rects.extend(view.quiet.iter().map(|rect| (*rect, false)));
        let Some((x, y, w, h)) = look::empty_area(window, &rects) else { return Vec::new() };
        let Ok((frame, units)) = shot::window(tracked.hwnd) else { return Vec::new() };
        let inside = |value: i32| (value as f32 / units) as u32;
        let part = frame.crop(inside(x - window.0), inside(y - window.1), inside(w).max(1), inside(h).max(1));
        let blank = frame.is_blank();
        if !blank && !part.busy() {
            return Vec::new();
        }
        let hash = part.hash();
        if let Some((seen, said)) = &view.blind
            && *seen == hash
        {
            // Text read there gives x,y in window pixels, again.
            if said.len() > 1 {
                self.use_window_pixels(who, tracked.hwnd);
            }
            return said.clone();
        }
        // The smallest control holding the area, so a picture of it covers the area and little else.
        let holder = view
            .nodes
            .iter()
            .filter(|(_, n)| !n.outside && n.rect.0 <= x + w / 8 && n.rect.1 <= y + h / 8 && n.rect.0 + n.rect.2 >= x + w * 7 / 8 && n.rect.1 + n.rect.3 >= y + h * 7 / 8)
            .min_by_key(|(_, n)| n.rect.2 as i64 * n.rect.3 as i64)
            .map(|(id, _)| *id);
        let picture = holder.map_or_else(|| format!("shot --region {x},{y},{w},{h}"), |id| format!("shot e{id}"));
        let (left, top) = (x - window.0, y - window.1);
        let texts = if blank { Vec::new() } else { look::read_text(&part).unwrap_or_default() };
        let said = if texts.is_empty() {
            vec![format!("no controls in {left},{top} {w}x{h}, only drawing: {picture}")]
        } else {
            let mut said = vec![format!("no controls in {left},{top} {w}x{h}; text read there (x,y for click):")];
            for text in &texts {
                let (tx, ty, tw, th) = text.rect;
                let centre = |at: i32, size: i32, offset: i32| offset + ((at as f32 + size as f32 / 2.0) * units).round() as i32;
                said.push(format!("\"{}\" {},{}", lines::clip(&text.text, 60), centre(tx, tw, left), centre(ty, th, top)));
            }
            said.push(format!("for drawings: {picture}"));
            self.use_window_pixels(who, tracked.hwnd);
            said
        };
        view.blind = Some((hash, said.clone()));
        said
    }

    /// x,y given as window pixels (read text's places): clicks read them that way until the next shot.
    fn use_window_pixels(&self, who: &str, hwnd: Hwnd) {
        let mut agents = self.agents.lock().unwrap();
        let state = agents.entry(who.to_string()).or_default();
        let frames = Frames { x: 0, y: 0, scale: 1.0 };
        match state.shots.get_mut(&hwnd) {
            Some(last) => {
                last.frames = frames;
                last.hash = 0;
                last.size = None;
                last.cropped = false;
            }
            None => {
                state.shots.insert(hwnd, LastShot { hash: 0, frame: Frame { w: 0, h: 0, pixels: Vec::new() }, frames, size: None, cropped: false });
            }
        }
    }

    /// A table or grid as tab-separated rows, headers first, so a list of files or a data grid
    /// reads in one call.
    fn table(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let word = words.first().ok_or("table needs a control")?;
        let tracked = self.pick(who, flags.window.as_deref())?;
        // A covered browser window is drawn and takes input while an agent works in it.
        let _drawn = win::keep_drawn(tracked.hwnd, false);
        let mut view = tracked.view.lock().unwrap();
        if !view.read_once {
            self.first_read(&tracked, &mut view, false)?;
        }
        let Target::Control(id) = self.resolve(word, who, &tracked, &mut view)? else { return Err("table needs a control".into()) };
        // `--from N` starts at row N. As many rows follow as fit in one reply.
        let skip = flags.from.saturating_sub(1);
        let table = view.nodes[&id].element.grid(skip, MAX_TABLE_ROWS, MAX_TABLE_COLUMNS, &self.uia)?;
        // Explorer wraps dates in invisible direction marks, which only cost characters.
        let clip = |cells: &[String]| cells.iter().map(|cell| lines::clip(&cell.replace(['\u{200e}', '\u{200f}'], ""), MAX_CELL_CHARS)).collect::<Vec<_>>().join("\t");
        let mut out = vec![format!("{} rows, {} columns", table.total_rows, table.total_columns)];
        if !table.headers.is_empty() {
            out.push(clip(&table.headers));
        }
        let mut size = out.iter().map(String::len).sum::<usize>();
        let mut shown = 0;
        for row in &table.rows {
            let line = clip(row);
            if size + line.len() > TABLE_CHARS && shown > 0 {
                break;
            }
            size += line.len() + 1;
            out.push(line);
            shown += 1;
        }
        let last = skip + shown;
        if last < table.total_rows {
            out.push(format!("rows {}-{last} of {} shown: table {word} --from {} reads on", skip + 1, table.total_rows, last + 1));
        }
        Ok(out.join("\n"))
    }

    /// Fill a Windows Open or Save dialog's file name and press its Open or Save button. The field
    /// and button are found by their ids, which are the same in every language.
    fn pick_file(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, path: &str) -> Reply {
        self.read(tracked, view, false)?;
        let field = view
            .nodes
            .iter()
            .find(|(_, node)| node.parts.role == "edit" && ["1001", "1148"].contains(&node.control_id.as_str()))
            .map(|(id, _)| *id)
            .ok_or("no Open or Save dialog is showing in this window")?;
        let button = view
            .nodes
            .iter()
            .find(|(_, node)| node.parts.role == "button" && node.control_id == "1")
            .map(|(id, _)| *id)
            .ok_or("that dialog has no Open or Save button")?;
        self.set(who, flags, tracked, view, &format!("e{field}"), path)?;
        self.click(who, flags, tracked, view, &format!("e{button}"))?;
        // The dialog closes a moment after its button is pressed: wait, so the reply shows it gone.
        let started = Instant::now();
        while started.elapsed() < DIALOG_CLOSE {
            thread::sleep(WAIT_STEP);
            self.read(tracked, view, false)?;
            if !view.nodes.contains_key(&field) {
                return Ok("dialog closed".into());
            }
        }
        Ok("dialog still open: see what it asks".into())
    }

    fn get(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let word = words.first().ok_or("get needs a control")?;
        let tracked = self.pick(who, flags.window.as_deref())?;
        // A covered browser window is drawn and takes input while an agent works in it.
        let _drawn = win::keep_drawn(tracked.hwnd, false);
        let mut view = tracked.view.lock().unwrap();
        if !view.read_once {
            self.first_read(&tracked, &mut view, false)?;
        }
        let Target::Control(id) = self.resolve(word, who, &tracked, &mut view)? else { return Err("get needs a control".into()) };
        if view.nodes[&id].parts.states.contains(&"password") {
            return Err("that is a password field: its text stays hidden".into());
        }
        let node = &view.nodes[&id];
        // A text box with a window of its own is read whole with window messages: accessibility
        // can stop short of the end of a long one.
        // Its own text only when it says at least as much: some editors take the name of a text box
        // and answer with their caption.
        let said = node.element.full_text();
        let own_window = Some(node.native).filter(|hwnd| act::is_text_box(*hwnd) && !win::draws_itself(tracked.hwnd));
        match own_window.and_then(|hwnd| act::text_box_text(hwnd, MAX_GET_CHARS + 1)) {
            Some((text, total)) if total >= said.chars().count() => Ok(clip_get(&text, total)),
            _ => Ok(clip_get(&said, 0)),
        }
    }

    fn capture_screen(&self, x: i32, y: i32, w: i32, h: i32) -> Result<Frame, String> {
        self.overlay.aside(true);
        let frame = shot::screen(x, y, w, h);
        self.overlay.aside(false);
        frame
    }

    fn shot(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let edge = flags.edge.unwrap_or(shot::DEFAULT_EDGE);
        let word = words.first();
        let control = word.and_then(|w| is_ref(w));
        // With -w naming the window, a word is a control in it, by name.
        let named = word.filter(|w| is_ref(w).is_none() && flags.window.as_deref().is_some_and(|window| !window.eq_ignore_ascii_case(w)));
        // With a window the region is part of that window's picture. Without one, or with a
        // control, it is a part of the screen.
        let mut window_region = None;
        if let Some(region) = &flags.region {
            let Some(rect) = lines::parse_rect(region) else {
                return Err("--region x,y,w,h (width and height >= 1)".into());
            };
            if control.is_none() && named.is_none() && (word.is_some() || flags.window.is_some()) && !flags.screen {
                window_region = Some(rect);
            } else {
                let (x, y, w, h) = rect;
                let (small, scale) = self.capture_screen(x, y, w, h)?.shrink(edge);
                let path = shot::region_path(who, 0, rect);
                small.save(&path)?;
                return Ok(format!("{} {}x{} scale {scale:.2}", path.display(), small.w, small.h));
            }
        }
        if flags.screen {
            let (mut left, mut top, (mut width, mut height)) = (0, 0, crate::overlay::screen_size());
            if flags.all {
                let all = win::screens();
                left = all.iter().map(|s| s.0).min().unwrap_or(0);
                top = all.iter().map(|s| s.1).min().unwrap_or(0);
                width = all.iter().map(|s| s.0 + s.2).max().unwrap_or(width) - left;
                height = all.iter().map(|s| s.1 + s.3).max().unwrap_or(height) - top;
            }
            let frame = self.capture_screen(left, top, width, height)?;
            let (small, scale) = frame.shrink(edge);
            let path = shot::path_for(who, 0);
            small.save(&path)?;
            return Ok(format!("{} {}x{} scale {scale:.2}", path.display(), small.w, small.h));
        }
        let tracked = self.pick(who, if control.is_some() || named.is_some() { flags.window.as_deref() } else { word.map(String::as_str).or(flags.window.as_deref()) })?;
        let control = match named {
            Some(name) => match self.resolve(name, who, &tracked, &mut tracked.view.lock().unwrap())? {
                Target::Control(id) => Some(id),
                _ => return Err("shot takes a control by ref or name, or a window".into()),
            },
            None => control,
        };
        // A covered browser window is drawn and takes input while an agent works in it.
        let _drawn = win::keep_drawn(tracked.hwnd, true);
        let window_rect = win::rect(tracked.hwnd);
        let (left, top, ..) = window_rect;
        let mut note = "";
        let (mut frame, mut units) = shot::window(tracked.hwnd)?;
        // How far the picture grew left of and above the window, in its pixels, to hold popups.
        let mut grown = (0, 0);
        if !frame.is_blank() {
            // The window's own picture leaves out its popup menus and floating panels: they are
            // windows of their own. Those that `see` lists are drawn in where they sit.
            let surfaces = tracked.view.try_lock().map(|view| view.surfaces.clone()).unwrap_or_default();
            let parts = popup_parts(&surfaces, window_rect, units);
            if !parts.is_empty() {
                let (joined, grown_x, grown_y) = shot::composite(frame, parts);
                frame = joined;
                grown = (grown_x, grown_y);
            }
        }
        if frame.is_blank() {
            // A copy of the screen shows whatever is on top, so it is only worth taking when some
            // of the window is in view.
            if win::fully_covered(tracked.hwnd) {
                note = " (blank: this app draws itself some way a window copy cannot see, and the window is covered, so the screen cannot show it either)";
            } else {
                let (x, y, w, h) = win::rect(tracked.hwnd);
                let copy = self.capture_screen(x, y, w, h)?;
                if !copy.is_blank() {
                    frame = copy;
                    units = 1.0;
                    grown = (0, 0);
                    note = " (copied from the screen: anything covering the window shows)";
                }
            }
        }
        // Where the top left of the picture lies on screen.
        let (pic_left, pic_top) = (left - (grown.0 as f32 * units).round() as i32, top - (grown.1 as f32 * units).round() as i32);
        if let Some((rx, ry, rw, rh)) = window_region {
            let whole = shot::shrink_scale(frame.w, frame.h, edge);
            let (x, y, w, h) = shot::region_in_frame((rx, ry, rw, rh), whole, frame.w, frame.h).ok_or("--region is outside the window picture: it is in the pixels of a plain shot of the window")?;
            let (mut small, scale) = frame.crop(x, y, w, h).shrink(edge);
            if flags.rulers {
                small.rulers();
            }
            let path = shot::region_path(who, tracked.id, (rx, ry, rw, rh));
            small.save(&path)?;
            // A region does not change what x,y mean: they stay the pixels of the last shot.
            return Ok(format!("{} {}x{} scale {scale:.2} region {rx},{ry},{rw},{rh} of the window shot{note}", path.display(), small.w, small.h));
        }
        let mut origin = (pic_left, pic_top);
        if let Some(id) = control {
            let mut view = tracked.view.lock().unwrap();
            if !view.nodes.contains_key(&id) {
                self.read(&tracked, &mut view, false)?;
            }
            let node = view.nodes.get(&id).ok_or(format!("e{id} is gone: see"))?;
            if node.outside {
                return Err(format!("e{id} is scrolled out of view: show e{id} first"));
            }
            let rect = node.element.rect()?;
            if rect.2 <= 0 || rect.3 <= 0 {
                return Err(format!("e{id} has no visible size"));
            }
            let rx0 = rect.0.max(pic_left);
            let ry0 = rect.1.max(pic_top);
            let vw = rect.0.saturating_add(rect.2).saturating_sub(rx0);
            let vh = rect.1.saturating_add(rect.3).saturating_sub(ry0);
            if vw <= 0 || vh <= 0 {
                return Err(format!("e{id} is outside the window picture"));
            }
            let inside = |value: i32| ((value as f32 / units).round().max(0.0)) as u32;
            frame = frame.crop(inside(rx0 - pic_left), inside(ry0 - pic_top), inside(vw).max(1), inside(vh).max(1));
            if frame.w == 0 || frame.h == 0 {
                return Err(format!("e{id} is outside the window picture"));
            }
            origin = (rx0, ry0);
        }

        let hash = frame.hash();
        // The view before the agents: every other command takes the two locks in that order.
        let marked: Vec<(u32, (i32, i32, i32, i32))> = if flags.marks {
            let view = tracked.view.lock().unwrap();
            view.nodes.iter().filter(|(_, node)| !node.outside && MARKED.contains(&node.parts.role.as_str())).map(|(id, node)| (*id, node.rect)).collect()
        } else {
            Vec::new()
        };
        let mut agents = self.agents.lock().unwrap();
        let state = agents.entry(who.to_string()).or_default();
        let last = state.shots.get(&tracked.hwnd);
        if control.is_none() && !flags.full && !flags.marks && !flags.rulers && last.is_some_and(|l| is_unchanged(l, hash)) {
            return Ok("unchanged".into());
        }
        let mut crop = None;
        if flags.changed && control.is_none() {
            crop = last.and_then(|l| frame.changed_from(&l.frame));
        }
        let picture = match crop {
            Some((x, y, w, h)) => {
                origin = (origin.0 + (x as f32 * units) as i32, origin.1 + (y as f32 * units) as i32);
                frame.crop(x, y, w, h)
            }
            None => frame.crop(0, 0, frame.w, frame.h),
        };
        let (mut small, scale) = picture.shrink(edge);
        let per_pixel = scale * units;
        if flags.marks && per_pixel.is_finite() && per_pixel > 0.0 {
            let to_image = |value: i32, from: i32| ((value - from) as f32 / per_pixel) as i32;
            for (id, (x, y, w, h)) in marked {
                small.mark(to_image(x, origin.0), to_image(y, origin.1), ((w as f32) / per_pixel) as i32, ((h as f32) / per_pixel) as i32, id);
            }
        }
        if flags.rulers {
            small.rulers();
        }
        let path = match control {
            Some(id) => shot::control_path(who, tracked.id, id),
            None => shot::path_for(who, tracked.id),
        };
        small.save(&path)?;
        let frames = Frames { x: origin.0 - left, y: origin.1 - top, scale: scale * units };
        record_shot(&mut state.shots, tracked.hwnd, control.is_some(), LastShot { hash, frame, frames, size: Some((small.w as i32, small.h as i32)), cropped: crop.is_some() });
        // An agent taking pictures of a window it has never read is pointed to the cheaper way.
        let unread = if control.is_none() && !flags.marks && !state.seen.contains_key(&tracked.hwnd) { READ_FIRST } else { "" };
        let part = if crop.is_some() { " changed part" } else { "" };
        let about = if control.is_some() { " (a picture of one control: x,y still mean the pixels of the window shot; use click eN or draw eN on the control)" } else { "" };
        Ok(format!("{} {}x{} scale {scale:.2}{part}{note}{about}", path.display(), small.w, small.h) + unread)
    }

    fn launch(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        if self.stop.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        let app = lines::require_app(words.first().ok_or("launch needs an app")?)?;
        let raw_args = words[1..].join(" ");
        let (args, cdp_port) = if flags.cdp {
            let port = cdp::allocate_port()?;
            let (built, used) = cdp::chromium_cdp_args(&raw_args, app, port);
            (built, Some(used))
        } else if let Some(port) = cdp::extract_debugging_port(&raw_args) {
            (raw_args, Some(port))
        } else {
            (raw_args, None)
        };
        if let Some(port) = cdp_port {
            self.cdp.register_port(port, app);
        }
        let opened = apps::launch(app, &args, flags.front)?;
        let Some(hwnd) = opened else { return Ok(format!("started {app}; no new window yet")) };
        if flags.front {
            self.adopt_front(hwnd);
        }
        let tracked = self.track(hwnd);
        self.set_current(who, hwnd);
        let note = cdp_port.map_or(String::new(), |p| format!(" (cdp port {p})"));
        Ok(format!("opened w{} \"{}\"{note}", tracked.id, lines::clip(&win::title(hwnd), 50)))
    }

    fn place(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let tracked = self.pick(who, flags.window.as_deref())?;
        if act::is_shell_window(tracked.hwnd) {
            return Err("refused: that window is the Windows desktop or taskbar".into());
        }
        let word = words.first().ok_or("place x,y,w,h|min|max|restore|left|right|monitor N")?;
        let joined = words.join(" ");
        let joined = joined.trim();
        // A window in the back stays there: Windows' own minimize, maximize and restore activate
        // the window, which would take the person's keyboard. Their own window is theirs to change.
        let front = win::foreground();
        let input_before = real::last_input_tick();
        let theirs = win::root_of(front) == win::root_of(tracked.hwnd);
        let _lock = (!theirs).then(win::ForegroundLock::take);
        let mut said = "ok";
        match word.as_str() {
            "min" => win::place_min(tracked.hwnd, theirs)?,
            "max" if theirs => win::place_max_front(tracked.hwnd)?,
            "max" => {
                if !win::fill_screen_behind(tracked.hwnd)? {
                    said = "ok: it fills the screen in the back; Windows' own maximize would have brought it forward";
                }
            }
            "restore" if theirs => win::place_restore_front(tracked.hwnd)?,
            "restore" | "show" => win::restore_behind(tracked.hwnd)?,
            "left" => win::snap_half(tracked.hwnd, false)?,
            "right" => win::snap_half(tracked.hwnd, true)?,
            _ if joined == "monitor" || joined.starts_with("monitor ") => {
                let index: usize = joined["monitor".len()..].trim().parse().ok().ok_or("place monitor N (see deskcrew screens)")?;
                win::move_to_monitor(tracked.hwnd, index)?;
            }
            _ => {
                let Some((x, y, w, h)) = lines::parse_rect(joined) else {
                    return Err("place x,y,w,h|min|max|restore|left|right|monitor N".into());
                };
                win::place_rect(tracked.hwnd, x, y, w, h)?;
            }
        }
        // Should the app have come forward all the same, the person gets their window back.
        let fg = win::foreground();
        let fg_root = win::root_of(fg);
        let front_root = win::root_of(front);
        let front_is_shell = win::is_shell_switch_window(front);
        let target_root = win::root_of(tracked.hwnd);
        let pids = win::app_pids(tracked.hwnd);
        let same_app = fg == tracked.hwnd || pids.contains(&win::pid(fg)) || pids.contains(&win::content_pid(fg));
        let switched = win::person_switching() || real::last_input_tick() != input_before || win::recent_switch_to(fg_root);
        if !theirs && act::should_restore_background(target_root, front, front_root, front_is_shell, fg_root, same_app, switched) {
            thread::sleep(Duration::from_millis(30));
            let fg_after = win::foreground();
            let fg_after_root = win::root_of(fg_after);
            let switched_after = win::person_switching() || real::last_input_tick() != input_before || win::recent_switch_to(fg_after_root);
            if !switched_after && !front_is_shell && fg_after_root != front_root && !win::bring_forward(front) {
                win::stop_flashing(front);
            }
        }
        win::stop_flashing(tracked.hwnd);
        Ok(said.into())
    }

    fn status(&self) -> Reply {
        let agents = self.agents.lock().unwrap();
        let mut names: Vec<&String> = agents.keys().collect();
        names.sort();
        let names: Vec<&str> = names.iter().map(|n| n.as_str()).collect();
        let mut out = format_status(self.stop.load(Ordering::Relaxed), &names, self.overlay.stop_keys_error());
        if self.quiet.load(Ordering::Relaxed) {
            out.push_str("; quiet: on");
        }
        Ok(out)
    }

    fn handle(&self, who: &str, client_pid: Option<u32>, words: &[String]) -> Reply {
        let caller = CallerLookup::new(client_pid);
        let (flags, rest) = parse(words);
        if let Some(err) = &flags.flag_error {
            return Err(err.clone());
        }
        flags.modifiers()?;
        let verb = rest.first().map_or("", String::as_str);
        reject_step_flags(verb, &flags, None)?;
        let args = rest.get(1..).unwrap_or(&[]);
        if stopped_command(verb, args, &flags) && self.stop.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        if self.quiet.load(Ordering::Relaxed) && verb != "do"
            && let Some(msg) = quiet_blocked(verb, args, &flags, None)
        {
            return Err(msg.into());
        }
        if !(verb == "do" && flags.dry) && matches!(flags.risk.as_deref(), Some("medium" | "high")) && !flags.force {
            return Err("declared risky: ask the person, then add --force".into());
        }
        match verb {
            "windows" => self.windows_list(who, args.first()),
            "cdp" => {
                if matches!(args.first().map(String::as_str), Some("goto" | "back" | "forward" | "reload")) && self.stop.load(Ordering::Relaxed) {
                    return Err(STOPPED.into());
                }
                let reply = self.cdp.command(who, args)?;
                if matches!(args.first().map(String::as_str), Some("use"))
                    || args.first().is_some_and(|s| cdp::parse_endpoint(s).is_ok())
                {
                    self.agents.lock().unwrap().entry(who.to_string()).or_default().current = None;
                }
                Ok(reply)
            }
            "see" => {
                let spec = args.first().map(String::as_str).or(flags.window.as_deref());
                if let Some((label, target)) = self.cdp_target(who, spec)? {
                    return self.cdp.see(who, &label, &target, &flags.to_cdp()?);
                }
                self.see(who, &flags, args)
            }
            "get" => {
                if let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    let word = args.first().ok_or("get needs a control")?;
                    return self.cdp.get(&target, word);
                }
                self.get(who, &flags, args)
            }
            "table" => {
                if let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    let word = args.first().ok_or("table needs a control")?;
                    return self.cdp.table(&target, word, flags.from);
                }
                self.table(who, &flags, args)
            }
            "shot" => {
                if !flags.screen && (flags.region.is_none() || flags.window.as_deref().is_some_and(cdp::is_direct_spec)) {
                    let first = args.first().map(String::as_str);
                    let (spec, control) = match first {
                        // With -w naming the window, a word is a control in it.
                        Some(w) if is_ref(w).is_some() || flags.window.as_deref().is_some_and(|window| !window.eq_ignore_ascii_case(w)) => (flags.window.as_deref(), Some(w)),
                        Some(w) => (Some(w), None),
                        None => (flags.window.as_deref(), None),
                    };
                    if let Some((_, target)) = self.cdp_target(who, spec)? {
                        return self.cdp.shot(who, &target, control, &flags.to_cdp()?);
                    }
                }
                self.shot(who, &flags, args)
            }
            "launch" => self.launch(who, &flags, args),
            "focus" => {
                let tracked = self.pick(who, args.first().map(String::as_str).or(flags.window.as_deref()))?;
                if win::bring_forward(tracked.hwnd) {
                    self.adopt_front(tracked.hwnd);
                    Ok("ok".into())
                } else {
                    Err("Windows would not bring that window forward".into())
                }
            }
            "close" => {
                let tracked = self.pick(who, args.first().map(String::as_str).or(flags.window.as_deref()))?;
                act::close_window(tracked.hwnd).map(|_| "ok".to_string())
            }
            "place" => self.place(who, &flags, args),
            "clip" => match args {
                [] => apps::clipboard_text(),
                [set, text] if set == "set" => apps::set_clipboard(text).map(|_| "ok".to_string()),
                [clear] if clear == "clear" => apps::set_clipboard("").map(|_| "ok".to_string()),
                _ => Err("clip, clip set \"text\", or clip clear".into()),
            },
            "is" => {
                if let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    let [word, state] = args else { return Err("is e3 on|off|open|closed|selected|enabled|disabled".into()) };
                    return self.cdp.is_state(&target, word, state);
                }
                self.is(who, &flags, args)
            }
            "cursor" => self.borrow.set(args.first().map(String::as_str)),
            "quiet" | "background-only" => match args.first().map(String::as_str) {
                None | Some("status") => Ok(if self.quiet.load(Ordering::Relaxed) {
                    "quiet: on (focus, --real, --mouse, --front, and down are refused)".into()
                } else {
                    "quiet: off".into()
                }),
                Some("on") => {
                    self.quiet.store(true, Ordering::Relaxed);
                    Ok("quiet: on (focus, --real, --mouse, --front, and down are refused)".into())
                }
                Some("off") => {
                    self.quiet.store(false, Ordering::Relaxed);
                    Ok("quiet: off".into())
                }
                _ => Err("quiet [on|off|status]".into()),
            },
            "up" => {
                // The focus keeper sees that nothing is held any more, and hands focus back.
                Ok(format!("let go of {}", real::release_of(who)))
            }
            "notifications" => self.notifications(who, args),
            "apps" => {
                let list = self.windows_list(who, None)?;
                let mut names: Vec<&str> = list.lines().filter_map(|line| line.rsplit_once("\" ").map(|(_, name)| name.trim())).collect();
                names.sort_unstable();
                names.dedup();
                Ok(names.join("\n"))
            }
            "screens" => Ok(win::screens().iter().enumerate().map(|(at, s)| format!("{at}: {},{} {}x{}{}", s.0, s.1, s.2, s.3, if s.4 { " primary" } else { "" })).collect::<Vec<_>>().join("\n")),
            "status" => self.status(),
            "resume" => {
                self.stop.store(false, Ordering::Relaxed);
                Ok("ok".into())
            }
            "do" => {
                let script = args.first().ok_or("do \"click e1; key enter\"")?;
                let mut steps = parse_do(script)?;
                if flags.dry {
                    if let Some((label, target)) = self.cdp_target(who, flags.window.as_deref())? {
                        let cdp_steps: Result<Vec<cdp::ActionStep>, String> = steps
                            .iter()
                            .map(|s| Ok(cdp::ActionStep { flags: s.flags.to_cdp()?, words: s.words.clone() }))
                            .collect();
                        return self.cdp.dry_run(&label, &target, &cdp_steps?);
                    }
                    let tracked = self.pick(who, flags.window.as_deref())?;
                    let mut view = tracked.view.lock().unwrap();
                    if !view.read_once {
                        self.first_read(&tracked, &mut view, false)?;
                    }
                    return Ok(self.dry_run(&tracked, &view, &steps));
                }
                if matches!(flags.risk.as_deref(), Some("medium" | "high")) && !flags.force {
                    return Err("declared risky: ask the person, then add --force".into());
                }
                for step in &steps {
                    if let Some(error) = &step.flags.flag_error {
                        return Err(error.clone());
                    }
                    step.flags.modifiers()?;
                    if step.flags.window.is_some() {
                        return Err("a step cannot pick another window: a do runs in one, so run another command for that window".into());
                    }
                    if matches!(step.flags.risk.as_deref(), Some("medium" | "high")) && !flags.force && !step.flags.force {
                        return Err("declared risky: ask the person, then add --force".into());
                    }
                    let step_verb = step.words.first().map_or("", String::as_str);
                    reject_step_flags(step_verb, &flags, Some(&step.flags))?;
                }
                if self.quiet.load(Ordering::Relaxed) {
                    if let Some(msg) = quiet_blocked("do", args, &flags, Some(&steps)) {
                        return Err(msg.into());
                    }
                    for step in &steps {
                        let step_verb = step.words.first().map_or("", String::as_str);
                        let step_args = step.words.get(1..).unwrap_or(&[]);
                        if let Some(msg) = quiet_blocked(step_verb, step_args, &step.flags, None) {
                            return Err(msg.into());
                        }
                    }
                }
                if flags.mouse || steps.iter().any(|step| step.flags.mouse) {
                    self.borrow.allow(who, caller.resolve())?;
                }
                steps.extend(expected(&flags));
                let all_cdp = !flags.real
                    && !flags.mouse
                    && steps.iter().all(|s| {
                        !s.flags.real
                            && !s.flags.mouse
                            && s.words.first().is_some_and(|v| cdp::CDP_ACTIONS.contains(&v.as_str()) || v == "expect")
                    });
                if all_cdp && let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    let cdp_steps: Result<Vec<cdp::ActionStep>, String> = steps
                        .iter()
                        .map(|s| Ok(cdp::ActionStep { flags: s.flags.to_cdp()?, words: s.words.clone() }))
                        .collect();
                    return self.cdp.run_steps(who, &target, &flags.to_cdp()?, &cdp_steps?, &self.stop);
                }
                self.act(who, &flags, &steps)
            }
            "click" if !args.is_empty() => {
                for word in args {
                    lines::require_target(word)?;
                }
                if flags.mouse {
                    self.borrow.allow(who, caller.resolve())?;
                }
                let mut steps: Vec<Step> = args.iter().map(|word| Step { flags: Flags::default(), words: vec!["click".to_string(), word.clone()] }).collect();
                steps.extend(expected(&flags));
                if !flags.real && !flags.mouse && let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    let cdp_steps: Result<Vec<cdp::ActionStep>, String> = steps
                        .iter()
                        .map(|s| Ok(cdp::ActionStep { flags: s.flags.to_cdp()?, words: s.words.clone() }))
                        .collect();
                    return self.cdp.run_steps(who, &target, &flags.to_cdp()?, &cdp_steps?, &self.stop);
                }
                self.act(who, &flags, &steps)
            }
            "draw" if !flags.real && !flags.mouse => {
                if let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    let mut steps = vec![Step { flags: Flags::default(), words: rest.clone() }];
                    steps.extend(expected(&flags));
                    let cdp_steps: Result<Vec<cdp::ActionStep>, String> = steps
                        .iter()
                        .map(|s| Ok(cdp::ActionStep { flags: s.flags.to_cdp()?, words: s.words.clone() }))
                        .collect();
                    return self.cdp.run_steps(who, &target, &flags.to_cdp()?, &cdp_steps?, &self.stop);
                }
                if self.pick(who, flags.window.as_deref()).is_ok_and(|t| win::is_chromium(t.hwnd)) {
                    let drawn = self.draw_together(who, &flags, args)?;
                    // --expect is checked here too, as on every other action.
                    return match expected(&flags) {
                        Some(step) => self.act(who, &flags, &[step]).map(|found| format!("{drawn}\n{found}")).map_err(|error| format!("{drawn}\n{error}")),
                        None => Ok(drawn),
                    };
                }
                let mut steps = vec![Step { flags: Flags::default(), words: rest.clone() }];
                steps.extend(expected(&flags));
                self.act(who, &flags, &steps)
            }
            "key" if !flags.real && !flags.mouse && flags.hold.is_none() && flags.window.is_none() && flags.expect.is_none() && args.len() == 1 => {
                let spec = &args[0];
                let chord = real::chord(spec)?;
                if act::is_shell_win_shortcut(&chord) {
                    if self.stop.load(Ordering::Relaxed) {
                        return Err(STOPPED.into());
                    }
                    if self.quiet.load(Ordering::Relaxed) {
                        return Err(format!("refused: quiet mode is on ({spec} opens foreground shell UI; run 'deskcrew quiet off' to allow)"));
                    }
                    refuse_risky(&chord, spec, &flags)?;
                    return act::win_shortcut(&chord, None).unwrap().map(|route| format!("ok {route}"));
                }
                if chord.has_win() && act::WinShortcut::from_chord(&chord).is_none() {
                    refuse_risky(&chord, spec, &flags)?;
                    return Err(format!("{spec} needs the real keyboard: --real brings the window forward and takes the person's focus, so ask the person first"));
                }
                let mut steps = vec![Step { flags: Flags::default(), words: rest.clone() }];
                steps.extend(expected(&flags));
                if let Some((_, target)) = self.cdp_target(who, None)? {
                    let cdp_steps: Result<Vec<cdp::ActionStep>, String> = steps
                        .iter()
                        .map(|s| Ok(cdp::ActionStep { flags: s.flags.to_cdp()?, words: s.words.clone() }))
                        .collect();
                    return self.cdp.run_steps(who, &target, &flags.to_cdp()?, &cdp_steps?, &self.stop);
                }
                self.act(who, &flags, &steps)
            }
            "set" | "type" | "key" | "select" | "scroll" | "show" | "drag" | "draw" | "wait" | "click" | "hover" | "check" | "uncheck" | "toggle" | "expand" | "collapse" | "clear" | "down" | "pick-file" => {
                if flags.mouse
                    && matches!(
                        verb,
                        "click"
                            | "hover"
                            | "set"
                            | "type"
                            | "clear"
                            | "toggle"
                            | "check"
                            | "uncheck"
                            | "expand"
                            | "collapse"
                            | "down"
                            | "scroll"
                            | "drag"
                            | "draw"
                            | "pick-file"
                    )
                {
                    self.borrow.allow(who, caller.resolve())?;
                }
                let mut steps = vec![Step { flags: Flags::default(), words: rest.clone() }];
                steps.extend(expected(&flags));
                if !flags.real && !flags.mouse && cdp::CDP_ACTIONS.contains(&verb) && let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    let cdp_steps: Result<Vec<cdp::ActionStep>, String> = steps
                        .iter()
                        .map(|s| Ok(cdp::ActionStep { flags: s.flags.to_cdp()?, words: s.words.clone() }))
                        .collect();
                    return self.cdp.run_steps(who, &target, &flags.to_cdp()?, &cdp_steps?, &self.stop);
                }
                self.act(who, &flags, &steps)
            }
            "" | "help" => Ok(HELP.to_string()),
            _ => Err(format!("unknown command '{verb}': deskcrew help")),
        }
    }

    fn serve(&self, pipe: Pipe) {
        uia::enter_com();
        let client_pid = pipe.client_pid();
        if let Ok(message) = pipe.receive() {
            let active = ActiveGuard::enter(&self.active, &self.last_request);
            let text = String::from_utf8_lossy(&message);
            let mut words = text.split('\0').map(str::to_string);
            let who = words.next().unwrap_or_default();
            let words: Vec<String> = words.collect();
            let quitting = words.first().is_some_and(|w| w == "quit");
            let reply = if quitting { Ok("ok".to_string()) } else { self.handle(&who, client_pid, &words) };
            let (code, body) = match reply {
                Ok(body) => (0, body),
                Err(body) => (1, body),
            };
            let mut framed = vec![code];
            framed.extend_from_slice(body.as_bytes());
            let _ = pipe.send(&framed);
            pipe.finish();
            drop(active);
            if quitting {
                self.end_holds();
                std::process::exit(0);
            }
        }
    }
}

struct ActiveGuard<'a> {
    active: &'a AtomicUsize,
    last_request: &'a Mutex<Instant>,
}

impl<'a> ActiveGuard<'a> {
    fn enter(active: &'a AtomicUsize, last_request: &'a Mutex<Instant>) -> Self {
        active.fetch_add(1, Ordering::SeqCst);
        *last_request.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        Self { active, last_request }
    }
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        *self.last_request.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn should_idle_exit(active: usize, idle: Duration) -> bool {
    (active == 0 && idle > IDLE_EXIT) || idle > HUNG_EXIT
}

fn format_status(stopped: bool, names: &[&str], stop_keys_error: Option<u32>) -> String {
    let state = if stopped { "stopped by the person" } else { "running" };
    let stop_keys = match stop_keys_error {
        None => String::new(),
        Some(windows_sys::Win32::Foundation::ERROR_HOTKEY_ALREADY_REGISTERED) => {
            "; Ctrl+Alt+Esc stop keys unavailable: another process holds them".into()
        }
        Some(code) => format!("; Ctrl+Alt+Esc stop keys unavailable (error {code})"),
    };
    format!(
        "deskcrew {} {state}; agents: {}{stop_keys}",
        env!("CARGO_PKG_VERSION"),
        if names.is_empty() { "none".into() } else { names.join(", ") }
    )
}

pub fn run() {
    crate::overlay::make_aware();
    uia::enter_com();
    // Claim the singleton pipe first so a second `deskcrew service` process exits immediately and
    // never runs crash recovery against windows actively ghosted by the live service.
    let Ok(mut listening) = Pipe::listen(true) else { return };
    // A window left ghosted or unable to take focus by a deskcrew that crashed or was killed gets
    // its original style/z-order/placement back, and a panic now restores windows before aborting.
    win::recover_ghost_targets();
    win::recover_no_activate();
    // Pictures named for windows of earlier services are never replaced: old ones go.
    thread::spawn(shot::prune_old);
    let earlier = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        win::release_all_foreground_locks();
        win::release_all_ghost_targets();
        win::release_all_no_activate();
        earlier(info);
    }));
    let Ok(uia) = Uia::new() else { return };
    let stop = Arc::new(AtomicBool::new(false));
    let service = Arc::new(Service {
        uia,
        overlay: Overlay::start(stop.clone()),
        windows: Mutex::new((0, HashMap::new())),
        agents: Mutex::new(HashMap::new()),
        real_input: Mutex::new(()),
        focus_init: Mutex::new(()),
        keeping: Mutex::new(()),
        borrow: Permission::default(),
        home: Mutex::new(Home::default()),
        keeper: OnceLock::new(),
        cdp: cdp::CdpHub::new(),
        stop,
        quiet: AtomicBool::new(env_quiet()),
        last_request: Mutex::new(Instant::now()),
        active: AtomicUsize::new(0),
    });

    win::watch_flashes();
    let keeper = service.clone();
    let _ = service.keeper.set(thread::spawn(move || keeper.keep_focus()).thread().clone());

    let watcher = service.clone();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(30));
            let idle = watcher.last_request.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
            if should_idle_exit(watcher.active.load(Ordering::SeqCst), idle) {
                real::release_all();
                std::process::exit(0);
            }
        }
    });

    loop {
        if listening.accept().is_err() {
            break;
        }
        // The next instance exists before this one is handed off, so the name never lapses and
        // a caller can never conclude the service is down and start a second one.
        let Ok(next) = Pipe::listen(false) else {
            break;
        };
        let current = std::mem::replace(&mut listening, next);
        let worker = service.clone();
        thread::spawn(move || worker.serve(current));
    }
    drop(listening);
    real::release_all();
    std::process::exit(0);
}

/// Verbs that change windows or the clipboard outside an action's own checks: refused after the
/// person pressed the stop keys, like every action. Closing the notification panel stays allowed.
fn changes_things(verb: &str, args: &[String]) -> bool {
    match verb {
        "focus" | "close" | "place" => true,
        "clip" => !args.is_empty(),
        "notifications" => args.first().is_none_or(|word| word != "close"),
        _ => false,
    }
}

/// Every command that acts on windows or state and should refuse before prompting if stopped.
fn stopped_command(verb: &str, args: &[String], flags: &Flags) -> bool {
    changes_things(verb, args)
        || (verb == "do" && !flags.dry)
        || (verb == "cursor" && args.first().is_some_and(|w| matches!(w.as_str(), "ask" | "session" | "always")))
        || (matches!(verb, "quiet" | "background-only") && args.first().map(String::as_str) == Some("off"))
        || matches!(
            verb,
            "launch"
                | "set"
                | "type"
                | "key"
                | "select"
                | "scroll"
                | "show"
                | "drag"
                | "draw"
                | "wait"
                | "click"
                | "hover"
                | "check"
                | "uncheck"
                | "toggle"
                | "expand"
                | "collapse"
                | "clear"
                | "down"
                | "pick-file"
        )
}

/// Shortcuts that end the session or open the shell need --force, however they are written and
/// whatever keys are already held.
fn refuse_risky(chord: &real::Chord, spec: &str, flags: &Flags) -> Result<(), String> {
    if real::is_risky_chord(chord) && !flags.force {
        return Err(format!("{spec} is refused: it can end the session or open the shell (--force to allow)"));
    }
    Ok(())
}

fn clamp_caret((x, y, h): (i32, i32, i32), bounds: Option<(i32, i32, i32, i32)>) -> (i32, i32, i32) {
    match bounds {
        Some((bx, _, bw, _)) if bw > 4 => (x.clamp(bx, bx + bw - 4), y, h),
        Some((bx, _, _, _)) => (bx, y, h),
        None => (x, y, h),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dialog_read_twice_adds_nothing_the_second_time() {
        let read = |batches: &[&[&[i32]]]| {
            let (mut nodes, mut met, mut repeats) = (Vec::new(), HashSet::new(), Vec::new());
            for batch in batches {
                let from = nodes.len();
                nodes.extend(batch.iter().map(|id| id.to_vec()));
                repeats.push(drop_repeats(&mut nodes, from, &mut met, |id| id));
            }
            (nodes, repeats)
        };
        // The dialog [2] with its rows, which have no id, under its owner [1], then on its own.
        let (nodes, repeats) = read(&[&[&[1], &[2], &[], &[]], &[&[2], &[], &[]]]);
        assert_eq!(nodes, [vec![1], vec![2], vec![], vec![]]);
        assert_eq!(repeats, [false, true]);
        // A popup of its own keeps all it holds.
        let (nodes, repeats) = read(&[&[&[1], &[]], &[&[3], &[], &[]]]);
        assert_eq!(nodes, [vec![1], vec![], vec![3], vec![], vec![]]);
        assert_eq!(repeats, [false, false]);
        // What a repeated window shows new is kept.
        assert_eq!(read(&[&[&[1], &[2]], &[&[2], &[4], &[]]]).0, [vec![1], vec![2], vec![4]]);
        // Within one window the same control counts once.
        assert_eq!(read(&[&[&[1], &[1], &[]]]).0, [vec![1], vec![]]);
    }

    #[test]
    fn test_flags_parsing_fill_and_close() {
        let words = vec!["rect".to_string(), "10,10".to_string(), "50,50".to_string(), "--fill".to_string(), "--close".to_string()];
        let (flags, rest) = parse(&words);
        assert!(flags.fill);
        assert!(flags.close);
        assert_eq!(rest, vec!["rect", "10,10", "50,50"]);
    }

    #[test]
    fn active_guard_decrements_on_drop() {
        let active = AtomicUsize::new(0);
        let last_request = Mutex::new(Instant::now() - Duration::from_secs(10));
        {
            let _guard = ActiveGuard::enter(&active, &last_request);
            assert_eq!(active.load(Ordering::SeqCst), 1);
            assert!(last_request.lock().unwrap().elapsed() < Duration::from_secs(1));
        }
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn active_guard_decrements_on_panic() {
        let active = AtomicUsize::new(0);
        let last_request = Mutex::new(Instant::now());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ActiveGuard::enter(&active, &last_request);
            assert_eq!(active.load(Ordering::SeqCst), 1);
            panic!("boom");
        }));
        assert!(outcome.is_err());
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn idle_exit_waits_for_idle_and_bounds_hung_requests() {
        assert!(!should_idle_exit(0, IDLE_EXIT));
        assert!(should_idle_exit(0, IDLE_EXIT + Duration::from_secs(1)));
        assert!(!should_idle_exit(1, IDLE_EXIT + Duration::from_secs(1)));
        assert!(should_idle_exit(1, HUNG_EXIT + Duration::from_secs(1)));
    }

    #[test]
    fn status_reports_when_stop_keys_are_held_elsewhere() {
        let ok = format_status(false, &["Cursor"], None);
        assert!(ok.contains("running") && ok.contains("Cursor") && !ok.contains("unavailable"));

        let held = format_status(false, &[], Some(windows_sys::Win32::Foundation::ERROR_HOTKEY_ALREADY_REGISTERED));
        assert!(held.contains("running") && held.contains("Ctrl+Alt+Esc") && held.contains("another process holds them"));
    }

    #[test]
    fn step_flags_reject_invalid_combinations() {
        let (right, _) = parse(&["--right".into(), "--mouse".into()]);
        let (button, _) = parse(&["--button".into(), "right".into()]);
        let (real, _) = parse(&["--real".into()]);
        let (plain, _) = parse(&[]);

        assert!(click_flags(&right));
        assert!(click_flags(&button));
        assert!(!click_flags(&real));

        for verb in ["check", "uncheck", "expand", "collapse"] {
            assert!(reject_step_flags(verb, &right, None).is_err());
            assert!(reject_step_flags(verb, &plain, Some(&button)).is_err());
            assert!(reject_step_flags(verb, &real, None).is_ok());
        }
        assert!(reject_step_flags("select", &real, None).is_err());
        assert!(reject_step_flags("select", &plain, Some(&right)).is_err());
        assert!(reject_step_flags("select", &plain, None).is_ok());
    }

    #[test]
    fn clamp_caret_handles_zero_and_tiny_bounds_without_panicking() {
        assert_eq!(clamp_caret((50, 20, 16), Some((0, 0, 0, 0))), (0, 20, 16));
        assert_eq!(clamp_caret((50, 20, 16), Some((10, 0, 4, 20))), (10, 20, 16));
        assert_eq!(clamp_caret((50, 20, 16), Some((10, 0, 100, 20))), (50, 20, 16));
        assert_eq!(clamp_caret((200, 20, 16), Some((10, 0, 100, 20))), (106, 20, 16));
    }

    #[test]
    fn parse_rejects_malformed_or_missing_flag_values() {
        let bad_hold = parse(&["key".into(), "win+e".into(), "--hold".into(), "abc".into(), "--force".into()]);
        assert!(bad_hold.0.flag_error.as_deref().is_some_and(|e| e.contains("--hold")));
        let hold_flag_eat = parse(&["key".into(), "win+e".into(), "--hold".into(), "--force".into()]);
        assert!(hold_flag_eat.0.flag_error.as_deref().is_some_and(|e| e.contains("--hold")));
        let missing_win = parse(&["key".into(), "win+e".into(), "-w".into()]);
        assert!(missing_win.0.flag_error.as_deref().is_some_and(|e| e.contains("-w")));
        let ok = parse(&["key".into(), "a".into(), "--hold".into(), "250".into()]);
        assert!(ok.0.flag_error.is_none());
        assert_eq!(ok.0.hold, Some(250));
        let literal_force = parse(&["key".into(), "win+e".into(), "--".into(), "--force".into()]);
        assert!(!literal_force.0.force);
        assert_eq!(literal_force.1, vec!["key", "win+e", "--force"]);
        let upper_risk = parse(&["click".into(), "Delete".into(), "--risk".into(), "HIGH".into()]);
        assert!(upper_risk.0.flag_error.is_none());
        assert_eq!(upper_risk.0.risk.as_deref(), Some("high"));
        let bad_risk = parse(&["click".into(), "Delete".into(), "--risk".into(), "critical".into()]);
        assert!(bad_risk.0.flag_error.as_deref().is_some_and(|e| e.contains("--risk")));
    }

    #[test]
    fn literal_flag_text_is_preserved_without_double_parsing() {
        let words = vec!["type".to_string(), "e3".to_string(), "--".to_string(), "--mouse".to_string(), "--expect".to_string(), "--real".to_string()];
        let (flags, rest) = parse(&words);
        assert!(!flags.mouse);
        assert_eq!(rest, vec!["type", "e3", "--mouse", "--expect", "--real"]);

        let expect_words = vec!["click".to_string(), "e3".to_string(), "--expect".to_string(), "--real".to_string()];
        let (expect_flags, _) = parse(&expect_words);
        let step = expected(&expect_flags).unwrap();
        assert_eq!(step.words, vec!["expect", "--real"]);
        assert!(!step.flags.real);
    }

    #[test]
    fn stopped_commands_are_caught_before_prompting() {
        let flags = Flags::default();
        assert!(stopped_command("click", &[], &flags));
        assert!(stopped_command("do", &[], &flags));
        assert!(!stopped_command("do", &[], &Flags { dry: true, ..Flags::default() }));
        assert!(!stopped_command("see", &[], &flags));
        assert!(stopped_command("cursor", &["ask".into()], &flags));
        assert!(stopped_command("cursor", &["session".into()], &flags));
        assert!(stopped_command("cursor", &["always".into()], &flags));
        assert!(!stopped_command("cursor", &["off".into()], &flags));
        assert!(!stopped_command("cursor", &[], &flags));
        assert!(stopped_command("quiet", &["off".into()], &flags));
        assert!(!stopped_command("quiet", &["on".into()], &flags));
        assert!(!stopped_command("quiet", &[], &flags));
    }

    #[test]
    fn quiet_mode_blocks_focus_and_real_input() {
        let plain = Flags::default();
        assert!(quiet_blocked("focus", &[], &plain, None).is_some());
        assert!(quiet_blocked("down", &[], &plain, None).is_some());
        assert!(quiet_blocked("notifications", &[], &plain, None).is_some());
        assert!(quiet_blocked("notifications", &["close".into()], &plain, None).is_none());
        assert!(quiet_blocked("click", &[], &Flags { real: true, ..Flags::default() }, None).is_some());
        assert!(quiet_blocked("click", &[], &Flags { mouse: true, ..Flags::default() }, None).is_some());
        assert!(quiet_blocked("launch", &[], &Flags { front: true, ..Flags::default() }, None).is_some());
        assert!(quiet_blocked("click", &[], &plain, None).is_none());
        assert!(quiet_blocked("type", &[], &Flags { paste: true, ..Flags::default() }, None).is_none());
        let step_real = vec![Step { flags: Flags { real: true, ..Flags::default() }, words: vec!["click".into(), "e1".into()] }];
        assert!(quiet_blocked("do", &[], &plain, Some(&step_real)).is_some());
    }

    #[test]
    fn numeric_wait_respects_gone_flag() {
        let plain = Flags::default();
        let gone = Flags { gone: true, ..Flags::default() };
        assert_eq!(sleep_ms("1500", &plain), Some(1500));
        assert_eq!(sleep_ms("1500", &gone), None);
        assert_eq!(sleep_ms("Ready", &plain), None);
    }

    #[test]
    fn parse_rejects_unknown_flags_and_empty_window_or_expect() {
        let (flags, _) = parse(&["click".into(), "e3".into(), "--bogus-flag".into()]);
        assert!(flags.flag_error.as_deref().is_some_and(|e| e.contains("--bogus-flag")));

        let (flags, _) = parse(&["--bogus-flag".into(), "click".into(), "e3".into()]);
        assert!(flags.flag_error.as_deref().is_some_and(|e| e.contains("--bogus-flag")));

        let (flags, _) = parse(&["hover".into(), "e3".into(), "-z".into()]);
        assert!(flags.flag_error.as_deref().is_some_and(|e| e.contains("-z")));

        let (flags, _) = parse(&["launch".into(), "--bogus-flag".into()]);
        assert!(flags.flag_error.as_deref().is_some_and(|e| e.contains("--bogus-flag")));
        let (flags, _) = parse(&["launch".into(), "".into(), "--bogus-flag".into()]);
        assert!(flags.flag_error.as_deref().is_some_and(|e| e.contains("--bogus-flag")));
        assert!(lines::require_app("").is_err());
        assert!(lines::require_app("   ").is_err());

        // App arguments after `launch <app>` pass through untouched.
        let (flags, rest) = parse(&["launch".into(), "chrome".into(), "--remote-debugging-port=9222".into(), "--cdp".into()]);
        assert!(flags.flag_error.is_none());
        assert!(flags.cdp);
        assert_eq!(rest, vec!["launch", "chrome", "--remote-debugging-port=9222"]);

        // Negative coordinates/numbers and bare `-` are not treated as flags.
        let (flags, rest) = parse(&["place".into(), "-1920,0,800,600".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["place", "-1920,0,800,600"]);

        let (flags, rest) = parse(&["key".into(), "-".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["key", "-"]);

        // `--` still escapes unknown flags as literal text.
        let (flags, rest) = parse(&["type".into(), "e3".into(), "--".into(), "-foo".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["type", "e3", "-foo"]);

        let (flags, rest) = parse(&["set".into(), "e3".into(), "--".into(), "--x".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["set", "e3", "--x"]);

        // Quoted/spaced dash text passes through without needing `--`.
        for text in ["-foo bar", "--- divider", "-- sql comment"] {
            let (flags, rest) = parse(&["type".into(), text.into()]);
            assert!(flags.flag_error.is_none(), "unexpected error for {text:?}: {:?}", flags.flag_error);
            assert_eq!(rest, vec!["type", text]);
        }

        // Negative scroll counts and key chords with `-` keep working.
        let (flags, rest) = parse(&["scroll".into(), "e3".into(), "down".into(), "-3".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["scroll", "e3", "down", "-3"]);
        let (flags, rest) = parse(&["key".into(), "ctrl+-".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["key", "ctrl+-"]);

        // Unknown flags in text/value positions redact the secret and hint `--`.
        let (flags, _) = parse(&["type".into(), "e3".into(), "-Hunter2pass".into()]);
        let err = flags.flag_error.as_deref().unwrap();
        assert!(!err.contains("Hunter2pass"), "{err}");
        assert!(err.contains("--"), "{err}");

        let (flags, _) = parse(&["set".into(), "Password".into(), "--Secret99".into()]);
        let err = flags.flag_error.as_deref().unwrap();
        assert!(!err.contains("Secret99"), "{err}");
        assert!(err.contains("--"), "{err}");

        // Empty -w / --expect fail during flag parsing.
        let (flags, _) = parse(&["-w".into(), "".into(), "click".into(), "e3".into()]);
        assert!(flags.flag_error.as_deref().is_some_and(|e| e.contains("-w")));
        let (flags, _) = parse(&["click".into(), "e3".into(), "--expect".into(), "   ".into()]);
        assert!(flags.flag_error.as_deref().is_some_and(|e| e.contains("--expect")));
    }

    #[test]
    fn do_step_parsing_rejects_empty_and_unknown_step_flags() {
        assert!(parse_do("").is_err());
        assert!(parse_do(";;;").is_err());
        assert!(parse_do(" ; \n ; ").is_err());
        assert!(parse_do("--real").is_err());
        let err = parse_do("click e3; click e4 --bogus-flag").err().unwrap();
        assert!(err.contains("--bogus-flag") && err.contains("--"), "{err}");
        let err = parse_do("click e3; click e4 --expect ''").err().unwrap();
        assert!(err.contains("--expect"), "{err}");

        // Quoted words in `do` are never treated as flags, even single dash-prefixed tokens.
        let quoted = parse_do("type '-foo bar'; type '--- divider'; type '-- sql comment'; type e3 '-Hunter2pass'; set e3 '--real'; set e3 ''").unwrap();
        assert_eq!(quoted.len(), 6);
        assert_eq!(quoted[0].words, vec!["type", "-foo bar"]);
        assert_eq!(quoted[3].words, vec!["type", "e3", "-Hunter2pass"]);
        assert_eq!(quoted[4].words, vec!["set", "e3", "--real"]);
        assert!(!quoted[4].flags.real);
        assert_eq!(quoted[5].words, vec!["set", "e3", ""]);

        // Unquoted dash-prefixed text in a `type` step is redacted in the error.
        let secret_err = parse_do("click e3; type e4 -Hunter2pass").err().unwrap();
        assert!(!secret_err.contains("Hunter2pass"), "{secret_err}");
        assert!(secret_err.contains("--"), "{secret_err}");

        // Empty targets in later `do` steps fail upfront before any step runs.
        assert!(parse_do("click e3; click ''").is_err());
        assert!(parse_do("click e3; set '' 'Ada'").is_err());
        assert!(parse_do("click e3; type '' 'hello'").is_err());
        assert!(parse_do("click e3; wait ''").is_err());

        let steps = parse_do("click e3; wait Ready").unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].words, vec!["click", "e3"]);
        assert_eq!(steps[1].words, vec!["wait", "Ready"]);
    }

    #[test]
    fn a_do_click_with_several_targets_clicks_each_in_turn() {
        let steps = parse_do("click Filter Blur --expect Done; click Save").unwrap();
        let words: Vec<_> = steps.iter().map(|s| s.words.join(" ")).collect();
        assert_eq!(words, ["click Filter", "click Blur", "click Save"]);
        // What the step expects waits for its last click.
        assert_eq!(steps[0].flags.expect, None);
        assert_eq!(steps[1].flags.expect.as_deref(), Some("Done"));
        assert!(parse_do("click Filter ''").is_err());
        assert_eq!(parse_do("click 'Filter Blur'").unwrap().len(), 1);
        assert_eq!(parse_do("click e1 e2 e3").unwrap().len(), 3);
    }

    #[test]
    fn table_rows_in_view_are_not_counted_as_off_screen() {
        let row = |cells: &[&str]| cells.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        let rows: Vec<Vec<String>> = (1..=10).map(|n| row(&[&format!("Plum {n}"), &n.to_string()])).collect();
        // A grid whose cells are lines of their own, three rows in view.
        let band = |texts: &[&'static str]| texts.iter().copied().collect::<HashSet<&str>>();
        let bands = [band(&["Row 1, Not sorted.", "Plum 1", "1"]), band(&["Row 2, Not sorted.", "Plum 2", "2"]), band(&["Plum 3", "3"])];
        let off = rows_not_shown(&rows, &HashSet::new(), &bands);
        assert_eq!(off.len(), 7);
        assert_eq!(off[0], &row(&["Plum 4", "4"]));
        // A row counts as shown only when one row in view holds all of its texts.
        let yes_no = [row(&["Yes", "1"]), row(&["No", "2"]), row(&["Yes", "2"])];
        let in_view = [band(&["Yes", "1"]), band(&["No", "2"])];
        assert_eq!(rows_not_shown(&yes_no, &HashSet::new(), &in_view), vec![&yes_no[2]]);
        // A grid whose rows read as one line each.
        let first = row(&["Plum 1", "1"]);
        let lines: HashSet<&Vec<String>> = [&first].into_iter().collect();
        assert_eq!(rows_not_shown(&rows, &lines, &[]).len(), 9);
        // Rows with no text say nothing.
        let blank = vec![row(&["", ""]); 60];
        assert!(rows_not_shown(&blank, &HashSet::new(), &[]).is_empty());
    }

    #[test]
    fn a_control_is_above_in_or_below_the_part_that_shows_it() {
        use std::cmp::Ordering::*;
        let area = (0, 100, 300, 200);
        assert_eq!(side_of((10, 120, 100, 20), area), Some(Equal));
        assert_eq!(side_of((10, 60, 100, 20), area), Some(Less));
        assert_eq!(side_of((10, 310, 100, 20), area), Some(Greater));
        assert_eq!(side_of((10, 290, 100, 20), area), Some(Greater), "by its middle");
        assert_eq!(side_of((0, 0, 0, 0), area), None, "out of view it has no place");
    }

    #[test]
    fn a_point_must_lie_in_the_last_shot() {
        // A changed part of 48x13: its own pixels only.
        assert!(in_picture(Some((48, 13)), 0, 0));
        assert!(in_picture(Some((48, 13)), 47, 12));
        assert!(!in_picture(Some((48, 13)), 48, 5), "past its right edge");
        assert!(!in_picture(Some((48, 13)), 300, 290), "a point of the whole window");
        assert!(!in_picture(Some((48, 13)), -1, 0));
        // Text read from a window with no controls gives window pixels.
        assert!(in_picture(None, 300, 290));
        // After a picture of the changed part, a plain shot of the same window is taken again in
        // full rather than answered `unchanged`, so x,y can point anywhere in the window again.
        let picture = |cropped: bool| LastShot { hash: 7, frame: Frame { w: 1, h: 1, pixels: vec![0; 4] }, frames: Frames { x: 0, y: 0, scale: 1.0 }, size: Some((48, 13)), cropped };
        assert!(!is_unchanged(&picture(true), 7));
        assert!(is_unchanged(&picture(false), 7));
        assert!(!is_unchanged(&picture(false), 8), "the window changed");
    }

    #[test]
    fn a_reply_cut_short_says_so() {
        assert_eq!(clip_get("short", 5), "short");
        let long = "x".repeat(MAX_GET_CHARS + 5);
        let cut = clip_get(&long, MAX_GET_CHARS + 5);
        assert!(cut.starts_with(&"x".repeat(MAX_GET_CHARS)));
        assert!(cut.ends_with(&format!("[cut: the first {MAX_GET_CHARS} of {} characters]", MAX_GET_CHARS + 5)));
        // A text box read only in part says how long it is in all.
        assert!(clip_get(&"x".repeat(MAX_GET_CHARS + 1), 90_000).ends_with("of 90000 characters]"));
    }

    #[test]
    fn a_control_shot_leaves_the_window_shot_alone() {
        let window = Frames { x: 0, y: 0, scale: 1.5 };
        let frame = || Frame { w: 2, h: 2, pixels: vec![7; 16] };
        let mut shots = HashMap::new();
        let shot = |hash: u64, frame: Frame, frames: Frames, size: (i32, i32)| LastShot { hash, frame, frames, size: Some(size), cropped: false };
        record_shot(&mut shots, 5, false, shot(42, frame(), window, (2, 2)));
        // A control shot, with its own hash and origin, changes nothing about the window's shot.
        record_shot(&mut shots, 5, true, shot(99, Frame { w: 1, h: 1, pixels: vec![1; 4] }, Frames { x: 300, y: 200, scale: 1.0 }, (1, 1)));
        let last = &shots[&5];
        assert_eq!((last.hash, last.frames, last.frame.w, last.size), (42, window, 2, Some((2, 2))));
        // So a plain shot of the unchanged window is still `unchanged`.
        assert!(shots.get(&5).is_some_and(|l| l.hash == 42));
        // With no window shot yet a control shot records nothing: x,y need a window shot.
        let mut none = HashMap::new();
        record_shot(&mut none, 5, true, shot(99, frame(), window, (2, 2)));
        assert!(none.is_empty());
        let a = shot::control_path("Claude", 3, 12);
        assert_ne!(a, shot::path_for("Claude", 3));
        assert_ne!(a, shot::control_path("Claude", 3, 13));
        assert!(a.file_name().unwrap().to_string_lossy().ends_with("-w3-e12.png"));
    }

    #[test]
    fn only_popups_near_the_window_join_its_picture() {
        let window = (100, 100, 800, 600);
        assert!(near_window((150, 140, 200, 300), window, 100));
        assert!(near_window((850, 90, 300, 200), window, 100));
        assert!(near_window((920, 100, 50, 50), window, 100));
        assert!(!near_window((3000, 100, 400, 300), window, 100));
        assert!(!near_window((-2000, 100, 400, 300), window, 100));
        assert!(!near_window((150, 140, 0, 300), window, 100));
    }

    #[test]
    fn closed_is_said_only_when_the_window_is_gone() {
        let fault = "Windows refused: 0x80010105 The server threw an exception.";
        assert_eq!(read_failure_note(true, fault), "window closed");
        assert_eq!(read_failure_note(true, "anything"), "window closed");
        assert!(read_failure_note(false, fault).contains("run see"));
        assert!(!read_failure_note(false, fault).contains("window closed"));
        assert_eq!(read_failure_note(false, "blocked: the window runs as administrator"), "blocked: the window runs as administrator");
    }
    #[test]
    fn a_truncated_report_still_moves_the_baseline_and_leaves_see_owing_the_list() {
        let mut state = AgentState::default();
        let old: Seen = (1..=50).map(|id| (id, "button \"A\"".to_string())).collect();
        let new: Seen = (1..=50).map(|id| (id, "button \"B\"".to_string())).collect();
        let (report, complete) = lines::change_report(&old, &new);
        assert!(!complete);
        assert_eq!(report.len(), lines::MAX_CHANGES + 1);
        state.note_seen(7, new.clone(), complete);
        // The next do compares with what was just reported, so the same lines are not replayed.
        assert_eq!(state.seen.get(&7), Some(&new));
        assert!(lines::change_report(&state.seen[&7], &new).0.is_empty());
        // A plain see lists in full once, then goes back to changes.
        assert_eq!(state.seen_for_see(7), None);
        assert_eq!(state.seen_for_see(7), Some(new.clone()));
        state.note_seen(7, new.clone(), true);
        assert_eq!(state.seen_for_see(7), Some(new));
    }

    #[test]
    fn the_brief_flag_is_known() {
        let (flags, rest) = parse(&["do".into(), "--brief".into(), "click e1".into()]);
        assert!(flags.brief);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, ["do", "click e1"]);
    }
}
