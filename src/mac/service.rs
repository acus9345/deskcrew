// The background service on a Mac. It keeps the cursors on screen between commands, remembers each
// window's refs, and runs agents side by side: one queue per window.
use super::{
    apps::{self, Window},
    ax::{self, Bounds, Node},
    capture,
    ffi::*,
    input::{self, Button},
};
use crate::{
    cdp,
    lines::{self, Seen},
    look, motion,
    overlay::{self, Overlay, Rect},
    pipe::{self, Pipe},
    shot::{self, Frame, Frames},
};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::c_void,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub const HELP: &str = "\
deskcrew: background macOS & CDP browser control. Read once (`see`), batch steps (`do`).
windows [filter] | see [win] [-f] [-a] [--find w] [--from N] | get e3 | table e3 [--from N]
shot [win|e3|name -w win] [-f] [--marks] [--rulers] [--screen [-a]] [--region x,y,w,h] [--changed] [--edge N]
click e3 [e4..]|\"Name\"|x,y [--right|--double|--triple|--middle|--back|--forward] [--with ctrl+shift] [--hold ms]
hover e3|x,y | check|uncheck|toggle|expand|collapse|clear|show e3 | is e3 on|off|open|closed|selected|enabled|disabled
set e3 \"val\" | type [e3] \"text\" [--paste] | key enter [--hold ms] | select e3 \"Item\" | pick-file \"path\"
scroll [e3] up|down|left|right [n] | wait \"text\"|ms [--gone] [--ms N] | down shift | up (30s)
drag a b | draw e3 \"x,y x,y; line|rect|circle|ellipse|arc|bezier|poly\" [--smooth] [--fill] [--close] (per stroke: --pressure 0.2-0.9 --taper)
do \"click e1; set e2 hi; key enter\" [--dry] [--risk low|medium|high] [--brief: Windows only, ignored here]  (names work as refs; replies with changes)
launch app [args] [--front] [--cdp] | focus | close | place x,y,w,h|min|max|restore|left|right|monitor N
cdp [status|on|off|port|tabs|use|goto|back|forward|reload]   (DOM control; -w cdp|t1|cdp:<q>)
notifications [close] | apps | screens | clip [set \"text\"|clear] | status | cursor | quiet [on|off] | resume | quit | setup | mcp
Flags: -w win, --agent name, --expect \"text\", --fast, --force, --real (focus last resort). Ctrl+Option+Esc stops all.";

/// What a picture of a window the agent has not read yet says: reading is far cheaper.
const READ_FIRST: &str = "\nnot read yet: see gives this window's controls and its text with x,y to click, with no picture. Shots are for looking at drawings, not for reading text or checking what was typed.";
const IDLE_EXIT: Duration = Duration::from_secs(30 * 60);
const SETTLE_FIRST: Duration = Duration::from_millis(60);
const SETTLE_STEP: Duration = Duration::from_millis(80);
const SETTLE_LEAST: Duration = Duration::from_millis(200);
const SETTLE_MOST: Duration = Duration::from_millis(900);
const BETWEEN_STEPS: Duration = Duration::from_millis(40);
const WAIT_DEFAULT_MS: u64 = 10_000;
const WAIT_MOST_MS: u64 = 60_000;
const WAIT_STEP: Duration = Duration::from_millis(200);
const MAX_WINDOWS: usize = 40;
const MAX_GET_CHARS: usize = 20_000;
const TABLE_CHARS: usize = 6000;
const MAX_TABLE_ROWS: usize = 500;
const MAX_TABLE_COLUMNS: usize = 20;
const MAX_CELL_CHARS: usize = 60;
const DIALOG_CLOSE: Duration = Duration::from_secs(3);
const HOLD_MOST: Duration = Duration::from_secs(30);
const FRONT_SETTLE: Duration = Duration::from_millis(80);
const PASTE_SETTLE: Duration = Duration::from_millis(150);
const MENU_OPEN: Duration = Duration::from_millis(200);
const MENU_DEPTH: usize = 3;
const LIST_DEPTH: usize = 4;
/// How far above a matched cell text to look for its selectable row.
const ROW_UP: usize = 3;
const LEAST_CHANGE: u32 = 4;
const STOPPED: &str = "stopped by the person with Ctrl+Option+Esc: ask them before doing more (deskcrew resume clears it)";
const NO_WINDOW: &str = "no window yet: run deskcrew windows, then deskcrew see <name>";
const MINIMIZED: &str = "window is minimized: restore it (place restore) or use --real";
const NO_ACCESS: &str = "deskcrew needs Accessibility permission: System Settings > Privacy & Security > Accessibility, allow the app running your agent (Terminal, iTerm, Cursor...), then try again";
const MARKED: [&str; 11] = ["button", "edit", "menuitem", "checkbox", "radio", "combobox", "tab", "item", "link", "slider", "spinner"];
// Roles that hold other controls, and so may be a canvas rather than something covering its space.
const CONTAINERS: [&str; 2] = ["", "image"];

static STOP: AtomicBool = AtomicBool::new(false);
static ASKED: AtomicBool = AtomicBool::new(false);

type Reply = Result<String, String>;

#[derive(Default)]
struct Refs {
    by_key: HashMap<usize, u32>,
    by_identity: HashMap<String, Vec<u32>>,
    next: u32,
}

impl Refs {
    /// The same control keeps its number across reads, even if the app rebuilt it.
    fn assign(&mut self, nodes: Vec<Node>) -> BTreeMap<u32, Node> {
        // Controls the app kept claim their numbers first, so a new control with the same role
        // and name never takes the number of one further down the window.
        let mut taken = std::collections::HashSet::new();
        let claimed: Vec<Option<u32>> = nodes.iter().map(|node| self.by_key.get(&node.key).copied().filter(|id| taken.insert(*id))).collect();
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
            self.by_key.insert(node.key, id);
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
    quiet: Vec<Bounds>,
    element: Option<Owned>,
    read_once: bool,
    blind: Option<(u64, Vec<String>)>,
}

struct Tracked {
    id: u32,
    window: u32,
    pid: i32,
    view: Mutex<View>,
}

struct LastShot {
    hash: u64,
    frame: Frame,
    frames: Frames,
}

#[derive(Default)]
struct AgentState {
    current: Option<u32>,
    seen: HashMap<u32, Seen>,
    shots: HashMap<u32, LastShot>,
}

#[derive(Clone, Default)]
struct Flags {
    window: Option<String>,
    full: bool,
    all: bool,
    find: Option<String>,
    from: usize,
    right: bool,
    double: bool,
    triple: bool,
    middle: bool,
    back: bool,
    forward: bool,
    /// From --button; an error when the word was not left, right or middle.
    button: Option<Result<input::Button, ()>>,
    flag_error: Option<String>,
    fill: bool,
    close: bool,
    with: Option<String>,
    force: bool,
    front: bool,
    cdp: bool,
    fast: bool,
    real: bool,
    mouse: bool,
    paste: bool,
    smooth: bool,
    gone: bool,
    dry: bool,
    risk: Option<String>,
    marks: bool,
    rulers: bool,
    changed: bool,
    screen: bool,
    region: Option<String>,
    edge: Option<u32>,
    ms: Option<u64>,
    hold: Option<u64>,
    expect: Option<String>,
}

impl Flags {
    fn to_cdp(&self) -> Result<cdp::ActionFlags, String> {
        let region = match &self.region {
            Some(text) => Some(lines::parse_rect(text).ok_or("--region takes x,y,w,h")?),
            None => None,
        };
        let button = match self.button {
            Some(Ok(input::Button::Left)) => Some("left".to_string()),
            Some(Ok(input::Button::Right)) => Some("right".to_string()),
            Some(Ok(input::Button::Middle)) => Some("middle".to_string()),
            Some(Ok(input::Button::Back)) => Some("back".to_string()),
            Some(Ok(input::Button::Forward)) => Some("forward".to_string()),
            Some(Err(())) => return Err("--button takes left, right or middle".into()),
            None => None,
        };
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

    /// A step's own flags, with the command's switched on too.
    fn merged(mut self, outer: &Flags) -> Flags {
        self.right |= outer.right;
        self.double |= outer.double;
        self.triple |= outer.triple;
        self.middle |= outer.middle;
        self.back |= outer.back;
        self.forward |= outer.forward;
        self.button = self.button.or(outer.button);
        self.fill |= outer.fill;
        self.close |= outer.close;
        self.force |= outer.force;
        self.fast |= outer.fast;
        self.real |= outer.real;
        self.mouse |= outer.mouse;
        self.paste |= outer.paste;
        self.smooth |= outer.smooth;
        self.gone |= outer.gone;
        self.with = self.with.or_else(|| outer.with.clone());
        self.ms = self.ms.or(outer.ms);
        self.hold = self.hold.or(outer.hold);
        self
    }

    fn mouse_button(&self) -> Result<input::Button, String> {
        Ok(if let Some(button) = self.button {
            button.map_err(|_| "--button takes left, right or middle".to_string())?
        } else if self.middle {
            input::Button::Middle
        } else if self.right {
            input::Button::Right
        } else if self.back {
            input::Button::Back
        } else if self.forward {
            input::Button::Forward
        } else {
            input::Button::Left
        })
    }
}

#[derive(Default)]
struct Step {
    flags: Flags,
    words: Vec<String>,
}

fn parse_do(script: &str) -> Result<Vec<Step>, String> {
    let steps: Vec<Step> = lines::parse_do_tokens(script)?
        .into_iter()
        .map(|raw| {
            let (flags, words) = parse_tokens(&raw);
            Step { flags, words }
        })
        .collect();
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
    while at < tokens.len() {
        let token = &tokens[at];
        let word = &token.text;
        if token.quoted {
            rest.push(word.clone());
            at += 1;
            continue;
        }
        if word == "--" {
            rest.extend(tokens[at + 1..].iter().map(|t| t.text.clone()));
            break;
        }
        let next = tokens.get(at + 1).map(|t| t.text.clone());
        let mut took = true;
        match word.as_str() {
            "-w" | "--window" => take_nonempty_text(&mut flags.window, next, word, &mut flags.flag_error),
            "--find" => take_text(&mut flags.find, next, word, &mut flags.flag_error),
            "--region" => take_text(&mut flags.region, next, word, &mut flags.flag_error),
            "--expect" => take_nonempty_text(&mut flags.expect, next, word, &mut flags.flag_error),
            "--with" => take_text(&mut flags.with, next, word, &mut flags.flag_error),
            "--button" => match next.as_deref().and_then(input::Button::named) {
                Some(button @ (input::Button::Left | input::Button::Right | input::Button::Middle)) => flags.button = Some(Ok(button)),
                _ => {
                    flags.button = Some(Err(()));
                    flags.flag_error.get_or_insert_with(|| "--button takes left, right or middle".into());
                }
            },
            "--risk" => match next.as_deref().map(str::to_ascii_lowercase).as_deref() {
                Some("low" | "medium" | "high") => flags.risk = next.map(|v| v.to_ascii_lowercase()),
                _ => {
                    flags.flag_error.get_or_insert_with(|| "--risk takes low, medium or high".into());
                }
            },
            "--from" => flags.from = take_num::<u64>(next, word, "a number", &mut flags.flag_error).unwrap_or(0).min(usize::MAX as u64) as usize,
            "--edge" => flags.edge = take_num::<u64>(next, word, "pixels", &mut flags.flag_error).map(|n| n.min(u32::MAX as u64) as u32),
            "--ms" | "--timeout" => flags.ms = take_num::<u64>(next, word, "milliseconds", &mut flags.flag_error),
            "--hold" => flags.hold = take_num::<u64>(next, word, "milliseconds", &mut flags.flag_error),
            _ => took = false,
        }
        if took {
            at += 2;
            continue;
        }
        match word.as_str() {
            "-f" | "--full" => flags.full = true,
            "-a" | "--all" => flags.all = true,
            "--right" => flags.right = true,
            "--double" => flags.double = true,
            "--triple" => flags.triple = true,
            "--middle" => flags.middle = true,
            "--back" => flags.back = true,
            "--forward" => flags.forward = true,
            "--fill" => flags.fill = true,
            "--close" => flags.close = true,
            "--force" => flags.force = true,
            "--front" => flags.front = true,
            "--cdp" => flags.cdp = true,
            "--fast" => flags.fast = true,
            // Windows only: a brief reply. Accepted so one command line works everywhere.
            "--brief" => {}
            "--real" => flags.real = true,
            "--mouse" => flags.mouse = true,
            "--paste" => flags.paste = true,
            "--smooth" => flags.smooth = true,
            "--gone" => flags.gone = true,
            "--dry" => flags.dry = true,
            "--marks" => flags.marks = true,
            "--rulers" => flags.rulers = true,
            "--changed" => flags.changed = true,
            "--screen" => flags.screen = true,
            _ if lines::is_flag_like(word)
                && !(rest.first().map(String::as_str) == Some("launch") && rest.get(1).is_some_and(|a| !a.trim().is_empty())) =>
            {
                flags.flag_error.get_or_insert_with(|| lines::unknown_flag_error(&rest, word));
            }
            _ => rest.push(word.clone()),
        }
        at += 1;
    }
    (flags, rest)
}

fn is_ref(word: &str) -> Option<u32> {
    word.strip_prefix('e').and_then(|n| n.parse().ok())
}

fn is_point(word: &str) -> Option<(i32, i32)> {
    let (x, y) = word.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

fn centre(rect: Bounds) -> (i32, i32) {
    (rect.0.saturating_add(rect.2 / 2), rect.1.saturating_add(rect.3 / 2))
}

fn screen_for(rect: Bounds) -> Bounds {
    let (cx, cy) = centre(rect);
    let screens = apps::screens();
    if let Some((bounds, main)) = screens
        .iter()
        .find(|((sx, sy, sw, sh), _)| cx >= *sx && cy >= *sy && cx < sx.saturating_add(*sw) && cy < sy.saturating_add(*sh))
    {
        if *main {
            return apps::work_area();
        }
        return *bounds;
    }
    apps::work_area()
}

enum Target {
    Control(u32),
    Point(i32, i32),
}

/// Modifier keys one agent holds down in one app.
struct Held {
    pid: i32,
    flags: u64,
    since: Instant,
}

struct Service {
    held: Mutex<HashMap<String, Held>>,
    real_input: Mutex<()>,
    windows: Mutex<(u32, HashMap<u32, Arc<Tracked>>)>,
    agents: Mutex<HashMap<String, AgentState>>,
    overlay: Overlay,
    cdp: cdp::CdpHub,
    last_used: Mutex<Instant>,
    quiet: AtomicBool,
    quit: AtomicBool,
}

fn env_quiet() -> bool {
    std::env::var("DESKCREW_QUIET")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
        .unwrap_or(false)
}

fn quiet_blocked(verb: &str, flags: &Flags, steps: Option<&[Step]>) -> Option<&'static str> {
    if verb == "focus" {
        return Some("refused: quiet mode is on (focus is disabled; run 'deskcrew quiet off' to allow)");
    }
    if verb == "down" {
        return Some("refused: quiet mode is on (down borrows real input; run 'deskcrew quiet off' to allow)");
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

impl Service {
    fn track(&self, window: &Window) -> Arc<Tracked> {
        let mut windows = self.windows.lock().unwrap();
        let (next, known) = &mut *windows;
        known
            .entry(window.id)
            .or_insert_with(|| {
                *next += 1;
                Arc::new(Tracked { id: *next, window: window.id, pid: window.pid, view: Mutex::new(View::default()) })
            })
            .clone()
    }

    fn by_id(&self, id: u32) -> Option<Arc<Tracked>> {
        self.windows.lock().unwrap().1.values().find(|t| t.id == id).cloned()
    }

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
            if let Ok(win) = self.window_of(&tracked)
                && let Some(target) = self.cdp.target_for_window(&win.title, &win.app, false)
            {
                self.cdp.set_active(who, target.clone());
                return Ok(Some((format!("w{}", tracked.id), target)));
            }
            self.cdp.clear_active(who);
            return Ok(None);
        }
        let current = self.agents.lock().unwrap().get(who).and_then(|a| a.current);
        if let Some(wid) = current {
            let tracked = self.windows.lock().unwrap().1.get(&wid).cloned();
            let Some(tracked) = tracked else {
                self.cdp.clear_active(who);
                return Ok(None);
            };
            let Ok(win) = self.window_of(&tracked) else {
                self.cdp.clear_active(who);
                return Ok(None);
            };
            if let Some(target) = self.cdp.target_for_window(&win.title, &win.app, false) {
                self.cdp.set_active(who, target.clone());
                return Ok(Some((format!("w{}", tracked.id), target)));
            }
            self.cdp.clear_active(who);
            return Ok(None);
        }
        Ok(self.cdp.active_target(who).map(|t| ("cdp".to_string(), t)))
    }

    fn set_current(&self, who: &str, window: u32) {
        self.agents.lock().unwrap().entry(who.to_string()).or_default().current = Some(window);
    }

    fn pick(&self, who: &str, spec: Option<&str>) -> Result<Arc<Tracked>, String> {
        let Some(spec) = spec else {
            let current = self.agents.lock().unwrap().get(who).and_then(|a| a.current).ok_or(NO_WINDOW)?;
            let tracked = self.windows.lock().unwrap().1.get(&current).cloned().ok_or(NO_WINDOW)?;
            if apps::find(tracked.window).is_none() {
                return Err("that window closed: run deskcrew windows".into());
            }
            return Ok(tracked);
        };
        lines::require_window(spec)?;
        if let Some(id) = spec.strip_prefix('w').and_then(|n| n.parse::<u32>().ok()) {
            let tracked = self.by_id(id).ok_or(format!("no window w{id}: run deskcrew windows"))?;
            if apps::find(tracked.window).is_none() {
                return Err("that window closed: run deskcrew windows".into());
            }
            self.set_current(who, tracked.window);
            return Ok(tracked);
        }
        let wanted = spec.to_lowercase();
        let listed = apps::list();
        let exact: Vec<&Window> = listed.iter().filter(|w| w.title.to_lowercase() == wanted || w.app.to_lowercase() == wanted).collect();
        let mut matches: Vec<&Window> = if exact.is_empty() {
            listed.iter().filter(|w| w.title.to_lowercase().contains(&wanted) || w.app.to_lowercase().contains(&wanted)).collect()
        } else {
            exact
        };
        if matches.len() > 1 {
            // The window the agent is already working in, then the only one with a title: apps
            // open untitled panels for autocomplete and the like, which share the app's name.
            let current = self.agents.lock().unwrap().get(who).and_then(|a| a.current);
            if let Some(mine) = matches.iter().find(|w| Some(w.id) == current) {
                matches = vec![*mine];
            } else if matches.iter().filter(|w| !w.title.is_empty()).count() == 1 {
                matches.retain(|w| !w.title.is_empty());
            }
        }
        match matches.as_slice() {
            [] => Err(format!("no window matches '{spec}'")),
            [one] => {
                let tracked = self.track(one);
                self.set_current(who, one.id);
                Ok(tracked)
            }
            many => {
                let mut out = vec![format!("'{spec}' matches {} windows:", many.len())];
                out.extend(many.iter().take(8).map(|w| format!("w{} \"{}\" {}", self.track(w).id, lines::clip(&w.title, 50), w.app)));
                Err(out.join("\n"))
            }
        }
    }

    fn window_of(&self, tracked: &Tracked) -> Result<Window, String> {
        apps::find(tracked.window).ok_or_else(|| "that window closed: run deskcrew windows".to_string())
    }

    fn read(&self, tracked: &Tracked, view: &mut View, all: bool) -> Result<(), String> {
        if !ax::trusted(false) {
            // macOS's own prompt, once: asking on every read would bury the person in dialogs.
            if !ASKED.swap(true, Ordering::Relaxed) {
                ax::trusted(true);
            }
            return Err(NO_ACCESS.into());
        }
        let window = self.window_of(tracked)?;
        if view.element.is_none() {
            view.element = apps::element(&window);
        }
        let element = view.element.as_ref().ok_or("that window does not answer accessibility requests")?;
        let (nodes, hidden, quiet) = ax::read(tracked.pid, element, window.rect, all);
        view.quiet = quiet;
        view.nodes = view.refs.assign(nodes);
        view.lines = view.nodes.iter().map(|(id, node)| (*id, lines::line(&node.parts))).collect();
        view.hidden = hidden;
        view.read_once = true;
        Ok(())
    }

    /// Read until the window stops changing, so a reply shows the result and not a moment in it.
    fn settle(&self, tracked: &Tracked, view: &mut View) -> Result<(), String> {
        let started = Instant::now();
        thread::sleep(SETTLE_FIRST);
        self.read(tracked, view, false)?;
        let mut last = view.lines.clone();
        while started.elapsed() < SETTLE_MOST {
            thread::sleep(SETTLE_STEP);
            self.read(tracked, view, false)?;
            let same = view.lines == last;
            last = view.lines.clone();
            if same && started.elapsed() >= SETTLE_LEAST {
                break;
            }
        }
        Ok(())
    }

    fn seen(&self, who: &str, window: u32) -> Option<Seen> {
        self.agents.lock().unwrap().get(who).and_then(|a| a.seen.get(&window).cloned())
    }

    fn remember(&self, who: &str, window: u32, lines: Seen) {
        self.agents.lock().unwrap().entry(who.to_string()).or_default().seen.insert(window, lines);
    }

    /// Where the agent's last shot of this window lies on screen now. Shots store their offset
    /// relative to the window's top-left so x,y stays valid even after the window moves.
    fn shot_frames(&self, who: &str, tracked: &Tracked) -> Option<Frames> {
        let kept = self.agents.lock().unwrap().get(who).and_then(|a| a.shots.get(&tracked.window).map(|s| s.frames))?;
        let rect = self.window_of(tracked).ok()?.rect;
        Some(resolve_shot_frames(kept, rect))
    }

    fn resolve(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View) -> Result<Target, String> {
        self.resolve_for(word, who, tracked, view, |_| true)
    }

    fn resolve_for(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View, fits: impl Fn(&Node) -> bool) -> Result<Target, String> {
        lines::require_target(word)?;
        if let Some((x, y)) = is_point(word) {
            let frames = self.shot_frames(who, tracked).ok_or("x,y are points in a shot: take one first")?;
            let (sx, sy) = frames.to_screen(x, y);
            let window = self.window_of(tracked)?.rect;
            validate_point_in_window(word, (sx, sy), window)?;
            return Ok(Target::Point(sx, sy));
        }
        if let Some(id) = is_ref(word) {
            if !view.nodes.contains_key(&id) {
                self.read(tracked, view, false)?;
            }
            return if view.nodes.contains_key(&id) { Ok(Target::Control(id)) } else { Err(format!("e{id} is gone: see")) };
        }
        let wanted = word.to_lowercase();
        for attempt in 0..2 {
            if attempt == 1 || !view.read_once {
                self.read(tracked, view, false)?;
            }
            let named = |exact: bool| -> Vec<u32> {
                view.nodes
                    .iter()
                    .filter(|(_, n)| {
                        let name = n.parts.name.to_lowercase();
                        if exact { name == wanted } else { name.contains(&wanted) }
                    })
                    .map(|(id, _)| *id)
                    .collect()
            };
            let mut hits = named(true);
            if hits.is_empty() {
                hits = named(false);
            } else if !hits.iter().any(|id| fits(&view.nodes[id])) {
                let able: Vec<u32> = named(false).into_iter().filter(|id| fits(&view.nodes[id])).collect();
                if !able.is_empty() {
                    hits = able;
                }
            }
            if hits.len() > 1 {
                let able: Vec<u32> = hits.iter().copied().filter(|id| fits(&view.nodes[id])).collect();
                if !able.is_empty() {
                    hits = able;
                }
            }
            if hits.len() > 1 {
                let acting: Vec<u32> = hits.iter().copied().filter(|id| MARKED.contains(&view.nodes[id].parts.role.as_str())).collect();
                if !acting.is_empty() {
                    hits = acting;
                }
            }
            if hits.len() > 1 {
                let inner: Vec<u32> = hits
                    .iter()
                    .copied()
                    .filter(|id| !hits.iter().any(|other| other != id && ax::encloses(view.nodes[id].rect, view.nodes[other].rect)))
                    .collect();
                if inner.len() == 1 {
                    hits = inner;
                }
            }
            match hits.as_slice() {
                [] => continue,
                [one] => return Ok(Target::Control(*one)),
                many => {
                    let shown: Vec<String> = many.iter().take(6).map(|id| format!("e{id} {}", view.lines[id])).collect();
                    return Err(format!("'{word}' matches {} controls:\n{}", many.len(), shown.join("\n")));
                }
            }
        }
        Err(format!("no control named '{word}': see"))
    }

    fn point_of(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View) -> Result<(i32, i32), String> {
        match self.resolve(word, who, tracked, view)? {
            Target::Point(x, y) => Ok((x, y)),
            Target::Control(id) => Ok(centre(ax::rect(&view.nodes[&id].element).unwrap_or(view.nodes[&id].rect))),
        }
    }

    fn cursor_on(&self, who: &str, flags: &Flags, tracked: &Tracked, x: i32, y: i32) {
        self.overlay.over(who, tracked.window);
        if flags.fast {
            self.overlay.jump(who, x, y);
        } else {
            self.overlay.move_to(who, x, y);
        }
    }

    /// A control's box now, and its element, for acting on it.
    fn control(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View) -> Result<(u32, Bounds, Owned), String> {
        self.control_for(word, who, tracked, view, |_| true)
    }

    fn control_for(&self, word: &str, who: &str, tracked: &Tracked, view: &mut View, fits: impl Fn(&Node) -> bool) -> Result<(u32, Bounds, Owned), String> {
        match self.resolve_for(word, who, tracked, view, fits)? {
            Target::Control(id) => {
                let node = &view.nodes[&id];
                Ok((id, ax::rect(&node.element).unwrap_or(node.rect), node.element.clone()))
            }
            Target::Point(..) => Err("that needs a control".into()),
        }
    }

    fn pressed(&self, who: &str, rect: Bounds) {
        self.overlay.press(who, Rect { x: rect.0, y: rect.1, w: rect.2, h: rect.3 });
    }

    /// Run a background action while ensuring the target app does not keep focus if it tried to
    /// self-activate on a posted event or accessibility call. Skips restoration if the person
    /// interacted with the mouse/keyboard during the call so intentional app switches stay put.
    fn keep_behind<T>(&self, tracked: &Tracked, flags: &Flags, work: impl FnOnce() -> T) -> T {
        let before = (!flags.real).then(apps::front_pid).flatten();
        let started = Instant::now();
        let result = work();
        let elapsed = started.elapsed().as_secs_f64();
        if let Some(prev) = before
            && should_restore_behind(prev, tracked.pid, apps::front_pid(), apps::idle_seconds(), apps::switch_idle_seconds(), elapsed)
        {
            apps::activate(prev);
        }
        result
    }

    /// Draw in a minimized window by drawing in the covered one: take it out of the Dock without
    /// activating its app, check it came back behind the person's front window, run `work`, and
    /// minimize it again. If it cannot be kept behind, put it back at once and say so.
    fn while_unminimized<T>(&self, tracked: &Tracked, flags: &Flags, element: &Owned, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let minimize_again = || {
            let _ = self.keep_behind(tracked, flags, || ax::set_bool(element, "AXMinimized", true));
        };
        let restore = || self.keep_behind(tracked, flags, || ax::set_bool(element, "AXMinimized", false));
        if flags.real {
            restore().map_err(|_| MINIMIZED.to_string())?;
            let result = work();
            minimize_again();
            return result;
        }
        // The front app is the one being covered for. Without one, or when it is this very app,
        // the window would show on its own.
        let front = apps::front_pid().filter(|&pid| pid != tracked.pid).ok_or(MINIMIZED)?;
        restore().map_err(|_| MINIMIZED.to_string())?;
        let order = || apps::list().iter().map(|w| (w.id, w.pid)).collect::<Vec<_>>();
        let started = Instant::now();
        while !order().iter().any(|w| w.0 == tracked.window) && started.elapsed() < Duration::from_millis(1200) {
            thread::sleep(Duration::from_millis(30));
        }
        if !stays_behind(&order(), tracked.window, front)
            && let Some(over) = order().iter().find(|w| w.1 == front).map(|w| w.0)
        {
            // Only works for windows the system lets us order; the check below says if it did.
            super::sky::order_below(tracked.window, over);
            thread::sleep(Duration::from_millis(80));
        }
        if !stays_behind(&order(), tracked.window, front) {
            minimize_again();
            return Err(MINIMIZED.into());
        }
        let result = work();
        minimize_again();
        result
    }

    /// Bring the app forward for `work`, then give the front back to whatever had it. Agents take
    /// turns here, because only one app can be in front.
    fn front<T>(&self, tracked: &Tracked, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let _turn = self.real_input.lock().unwrap();
        let before = apps::front_pid();
        if before != Some(tracked.pid) && !apps::activate(tracked.pid) {
            return Err("macOS would not bring that app forward".into());
        }
        if let Some(window) = apps::find(tracked.window).and_then(|w| apps::element(&w)) {
            let _ = ax::perform(&window, "AXRaise");
        }
        thread::sleep(FRONT_SETTLE);
        let result = work();
        thread::sleep(FRONT_SETTLE);
        if let Some(pid) = should_restore_front(before, tracked.pid, apps::front_pid()) {
            apps::activate(pid);
        }
        result
    }

    /// Modifier keys this agent holds down in this app, let go of after 30 seconds.
    fn held_flags(&self, who: &str, pid: i32) -> u64 {
        self.held.lock().unwrap().get(who).filter(|held| held.pid == pid).map_or(0, |held| held.flags)
    }

    /// Let go of held keys: everyone's, or only those held too long or since Ctrl+Option+Esc.
    fn release(&self, all: bool) -> Vec<String> {
        self.release_where(|_| all)
    }

    /// Let go of the keys of agents `chosen` picks, and of any held too long or since Ctrl+Option+Esc.
    fn release_where(&self, chosen: impl Fn(&str) -> bool) -> Vec<String> {
        let stopped = STOP.load(Ordering::Relaxed);
        let mut held = self.held.lock().unwrap();
        let mut gone = Vec::new();
        held.retain(|who, keys| {
            let keep = !chosen(who) && !stopped && keys.since.elapsed() < HOLD_MOST;
            if !keep {
                let _ = input::modifiers_changed(keys.pid, keys.flags, false);
                gone.push(who.clone());
            }
            keep
        });
        gone
    }

    fn click(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str) -> Reply {
        let button = flags.mouse_button()?;
        let count = if flags.triple { 3 } else if flags.double { 2 } else { 1 };
        let hold = Duration::from_millis(flags.hold.unwrap_or(0).min(HOLD_MOST.as_millis() as u64));
        let with = match &flags.with {
            Some(spec) => input::modifiers(spec)?,
            None => 0,
        } | self.held_flags(who, tracked.pid);
        let (rect, element, ax_role) = match self.resolve(word, who, tracked, view) {
            Ok(Target::Point(x, y)) => ((x - 6, y - 6, 12, 12), None, String::new()),
            Ok(Target::Control(id)) => {
                let node = &view.nodes[&id];
                (ax::rect(&node.element).unwrap_or(node.rect), Some(node.element.clone()), node.ax_role.clone())
            }
            Err(err) => {
                // Fall back to the app's AXMenuBar when clicking a menu or menu item by name.
                if is_ref(word).is_none()
                    && is_point(word).is_none()
                    && button == Button::Left
                    && with == 0
                    && count == 1
                    && hold.is_zero()
                    && let Some(found) = ax::find_menu_bar_item(tracked.pid, word)
                {
                    return match found {
                        ax::MenuBarMatch::Disabled(title) => Err(format!("'{title}' is disabled")),
                        ax::MenuBarMatch::Submenu(labels) => Ok(format!("menu: {}", labels.join(", "))),
                        ax::MenuBarMatch::Item(item) => {
                            self.keep_behind(tracked, flags, || ax::perform(&item, "AXPress"))?;
                            Ok("menu command".into())
                        }
                    };
                }
                return Err(err);
            }
        };
        let (x, y) = centre(rect);
        self.cursor_on(who, flags, tracked, x, y);
        self.pressed(who, rect);
        // An action the app performs itself works behind other windows and takes no focus.
        // For coordinate clicks without a named control, try background AX hit-testing on the
        // target app first so covered Electron/SwiftUI/AppKit controls still press silently.
        let ax_target = element.clone().or_else(|| {
            if with == 0 && count == 1 && hold.is_zero() && !flags.real {
                ax::element_at(tracked.pid, x as f32, y as f32)
            } else {
                None
            }
        });
        if let Some(element) = &ax_target
            && with == 0
            && count == 1
            && hold.is_zero()
            && !flags.real
        {
            let action = match button {
                Button::Left => Some("AXPress"),
                Button::Right => Some("AXShowMenu"),
                _ => None,
            };
            if let Some(action) = action {
                let before_surfaces: std::collections::HashSet<usize> = view
                    .element
                    .as_ref()
                    .map(|win| ax::popup_surfaces(tracked.pid, win).into_iter().map(|s| unsafe { CFHash(s.0) }).collect())
                    .unwrap_or_default();
                let performed = self.keep_behind(tracked, flags, || ax::perform(element, action).is_ok());
                if performed {
                    return Ok(if button == Button::Right { "menu".into() } else { "press".into() });
                }
                // A button that opens a modal dialog/sheet blocks AXPress until timeout even though
                // the dialog is now open: report success instead of sending a duplicate raw click.
                if let Some(win) = view.element.as_ref() {
                    let after_surfaces: Vec<usize> = ax::popup_surfaces(tracked.pid, win).into_iter().map(|s| unsafe { CFHash(s.0) }).collect();
                    if has_new_surface(&before_surfaces, &after_surfaces) {
                        return Ok(if button == Button::Right { "menu".into() } else { "press".into() });
                    }
                }
                // AppKit AXRow elements select via AXSelected rather than AXPress.
                if button == Button::Left
                    && (ax_role == "AXRow" || ax::text(element, "AXRole").as_deref() == Some("AXRow"))
                    && ax::settable(element, "AXSelected")
                    && self.keep_behind(tracked, flags, || ax::set_bool(element, "AXSelected", true).is_ok())
                {
                    return Ok("select".into());
                }
            }
        }
        let send = || input::click(tracked.pid, tracked.window, (x as f64, y as f64), button, count, with, hold);
        if flags.real {
            self.front(tracked, send)?;
            Ok("real".into())
        } else {
            self.keep_behind(tracked, flags, send)?;
            Ok("event".into())
        }
    }

    fn hover(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str) -> Reply {
        let (x, y) = self.point_of(word, who, tracked, view)?;
        self.cursor_on(who, flags, tracked, x, y);
        self.keep_behind(tracked, flags, || input::hover(tracked.pid, tracked.window, x as f64, y as f64))?;
        Ok("hover".into())
    }

    fn set(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str, value: &str) -> Reply {
        let (_, rect, element) = self.control(word, who, tracked, view)?;
        let (x, y) = centre(rect);
        self.cursor_on(who, flags, tracked, x, y);
        if ax::settable(&element, "AXValue") {
            self.overlay.typing(who, value.chars().count());
            self.keep_behind(tracked, flags, || ax::set_text(&element, value))?;
            self.pressed(who, rect);
            return Ok("value".into());
        }
        if ax::settable(&element, "AXSelectedText") {
            self.overlay.typing(who, value.chars().count());
            self.keep_behind(tracked, flags, || -> Result<(), String> {
                let _ = ax::focus(&element);
                let mut selected_all = ax::select_all_text(&element);
                if !selected_all && ax::text(&element, "AXValue").is_some_and(|t| t.is_empty()) {
                    selected_all = true;
                }
                if !selected_all
                    && let Ok(all) = input::chord("cmd+a")
                {
                    let _ = input::press(input::To::App(tracked.pid), &all, 0, Duration::ZERO);
                    thread::sleep(SETTLE_FIRST);
                    if let Some(full) = ax::text(&element, "AXValue") {
                        selected_all = full.is_empty() || ax::selected_text(&element).as_deref() == Some(full.as_str());
                    }
                }
                if !selected_all {
                    return Err("could not select all text in that control: try type or --real".into());
                }
                ax::insert_selected_text(&element, value)
            })?;
            self.pressed(who, rect);
            return Ok("selected text".into());
        }
        Err("that control's text can't be set: try type".into())
    }

    /// Leave a checkbox or switch alone if it is already that way, or press it once.
    fn ensure(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str, wanted: Option<&'static str>) -> Reply {
        let (id, rect, element) = self.control(word, who, tracked, view)?;
        if let Some(wanted) = wanted
            && view.nodes[&id].parts.states.contains(&wanted)
        {
            return Ok(format!("already {wanted}"));
        }
        let (x, y) = centre(rect);
        self.cursor_on(who, flags, tracked, x, y);
        self.pressed(who, rect);
        self.keep_behind(tracked, flags, || ax::perform(&element, "AXPress"))?;
        Ok("toggle".into())
    }

    fn expand(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str, open: bool) -> Reply {
        let (id, rect, element) = self.control(word, who, tracked, view)?;
        let wanted = if open { "open" } else { "closed" };
        if view.nodes[&id].parts.states.contains(&wanted) {
            return Ok(format!("already {wanted}"));
        }
        let (x, y) = centre(rect);
        self.cursor_on(who, flags, tracked, x, y);
        self.pressed(who, rect);
        self.keep_behind(tracked, flags, || {
            if ax::settable(&element, "AXExpanded") {
                ax::set_bool(&element, "AXExpanded", open)
            } else if open && view.nodes[&id].parts.role == "combobox" {
                ax::perform(&element, "AXShowMenu").or_else(|_| ax::perform(&element, "AXPress"))
            } else {
                ax::perform(&element, "AXPress").map_err(|_| format!("that control cannot be {}", if open { "expanded" } else { "collapsed" }))
            }
        })?;
        Ok("expand".into())
    }

    fn show(&self, who: &str, tracked: &Tracked, view: &mut View, word: &str) -> Reply {
        let (_, _, element) = self.control(word, who, tracked, view)?;
        self.keep_behind(tracked, &Flags::default(), || ax::perform(&element, "AXScrollToVisible"))
            .map_err(|_| "that control cannot scroll into view".to_string())?;
        Ok("scroll".into())
    }

    /// Pick an entry: from a pop-up button's menu, by typing into a combo box, or in a list.
    fn select(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, word: &str, item: &str) -> Reply {
        if item.trim().is_empty() {
            return Err("select item cannot be empty".into());
        }
        let (id, rect, element) = self.control(word, who, tracked, view)?;
        let (x, y) = centre(rect);
        self.cursor_on(who, flags, tracked, x, y);
        self.pressed(who, rect);
        let ax_role = view.nodes[&id].ax_role.clone();
        if ax_role == "AXComboBox" && ax::settable(&element, "AXValue") {
            self.keep_behind(tracked, flags, || ax::set_text(&element, item))?;
            return Ok("value".into());
        }
        if ax_role == "AXPopUpButton" || ax_role == "AXMenuButton" {
            // AppKit pop-up buttons often run a modal menu tracking loop inside AXShowMenu/AXPress,
            // which can time out even though the menu is open and ready for AXPress on its item.
            let opened = self.keep_behind(tracked, flags, || {
                ax::perform(&element, "AXShowMenu").or_else(|_| ax::perform(&element, "AXPress"))
            });
            if opened.is_ok() {
                thread::sleep(MENU_OPEN);
            }
            let found = ax::find_named(&element, item, MENU_DEPTH).or_else(|| {
                view.element.as_ref().and_then(|win| {
                    ax::popup_surfaces(tracked.pid, win)
                        .into_iter()
                        .find_map(|surface| ax::find_named(&surface, item, MENU_DEPTH))
                })
            });
            if let Some(entry) = found {
                self.keep_behind(tracked, flags, || ax::perform(&entry, "AXPress"))?;
                return Ok("select".into());
            }
            ax::cancel_menu(&element);
            let _ = self.keep_behind(tracked, flags, || input::press(input::To::App(tracked.pid), &input::chord("esc")?, 0, Duration::ZERO));
            return Err(if opened.is_err() {
                "that dropdown did not answer".into()
            } else {
                format!("no entry named '{item}'")
            });
        }
        let entry = ax::find_named(&element, item, LIST_DEPTH).ok_or(format!("no entry named '{item}'"))?;
        // A table or outline row has no text of its own: the match is the text in one of its
        // cells, and the row around it is what gets selected.
        let mut row = Some(entry.clone());
        for _ in 0..ROW_UP {
            match row {
                Some(ref at) if !ax::settable(at, "AXSelected") => row = ax::attribute(at, "AXParent"),
                _ => break,
            }
        }
        self.keep_behind(tracked, flags, || match row.filter(|at| ax::settable(at, "AXSelected")) {
            Some(at) => ax::set_bool(&at, "AXSelected", true),
            None => ax::perform(&entry, "AXPress"),
        })?;
        Ok("select".into())
    }

    fn type_text(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Reply {
        let (target, text) = match words {
            [text] => (None, text.as_str()),
            [target, text] => (Some(target.as_str()), text.as_str()),
            _ => return Err("type [control] \"text\"".into()),
        };
        let mut field = None;
        if let Some(word) = target {
            let (_, rect, element) = self.control(word, who, tracked, view)?;
            let (x, y) = centre(rect);
            self.cursor_on(who, flags, tracked, x, y);
            let _ = self.keep_behind(tracked, flags, || ax::focus(&element));
            field = Some(element);
        }
        self.overlay.typing(who, text.chars().count());
        // For rich editors in the background (contenteditable, Monaco, Slack, Discord, Notion)
        // that expose AXSelectedText without AXValue, insert directly through AXSelectedText so
        // we never double-paste or depend on background CGEvent key acceptance.
        if !flags.real
            && let Some(field) = &field
            && ax::text(field, "AXValue").is_none()
            && apps::front_pid() != Some(tracked.pid)
            && ax::settable(field, "AXSelectedText")
            && self.keep_behind(tracked, flags, || ax::insert_selected_text(field, text).is_ok())
        {
            return Ok("selected text".into());
        }
        if flags.paste {
            let focused_or_field = field.clone().or_else(|| ax::focused_element(tracked.pid, tracked.window, view.element.as_ref()));
            let before = focused_or_field.as_ref().and_then(|f| ax::text(f, "AXValue"));
            let mut saved = apps::SavedClipboard::take();
            if let Err(error) = saved.lend(text) {
                let _ = saved.put_back();
                return Err(error);
            }
            let paste = input::chord("cmd+v");
            let sent = paste.and_then(|paste| {
                if flags.real {
                    self.front(tracked, || input::press(input::To::Front, &paste, 0, Duration::ZERO))
                } else {
                    // Prefer the app's own Edit -> Paste menu item via AXPress when this window is
                    // the app's main (or only) window, so multi-window apps never paste into the
                    // wrong window.
                    if ax::is_main_or_only_window(tracked.pid, tracked.window)
                        && let Some(Ok(_)) = self.keep_behind(tracked, flags, || ax::press_menu_shortcut(tracked.pid, Some('v'), paste.key, paste.flags))
                    {
                        Ok(())
                    } else {
                        self.keep_behind(tracked, flags, || input::press(input::To::App(tracked.pid), &paste, 0, Duration::ZERO))
                    }
                }
            });
            thread::sleep(PASTE_SETTLE);
            saved.put_back()?;
            sent?;
            // If the background app ignored both menu Paste and Cmd+V, insert directly via AX.
            if let (Some(target_el), Some(before)) = (&focused_or_field, before)
                && !flags.real
                && ax::text(target_el, "AXValue").as_deref() == Some(before.as_str())
            {
                if ax::settable(target_el, "AXSelectedText") {
                    self.keep_behind(tracked, flags, || ax::insert_selected_text(target_el, text))?;
                    return Ok("selected text".into());
                }
                if ax::settable(target_el, "AXValue") {
                    self.keep_behind(tracked, flags, || ax::set_text(target_el, &(before + text)))?;
                    return Ok("value".into());
                }
            }
            return Ok("paste".into());
        }
        let explicit_target = field.is_some();
        let field = if should_resolve_focused_field(explicit_target, flags.real) {
            ax::focused_element(tracked.pid, tracked.window, view.element.as_ref())
        } else {
            field
        };
        let before = field.as_ref().and_then(|f| ax::text(f, "AXValue"));
        let stop = || STOP.load(Ordering::Relaxed);
        // Chromium and Electron apps ignore keys while they are behind other windows, or take only
        // the first. A field that did not get every letter gets the rest through accessibility,
        // which needs no focus. For an untargeted (implicitly resolved) field, only fall back when
        // AXValue did not change at all and prefer AXSelectedText so mid-text carets are preserved.
        let mut rest = text;
        if let (Some(field), Some(before_val)) = (&field, &before)
            && !flags.real
            && let Some(first) = text.chars().next()
        {
            self.keep_behind(tracked, flags, || input::type_text(input::To::App(tracked.pid), &first.to_string(), &stop))?;
            thread::sleep(SETTLE_FIRST);
            let wanted = before_val.clone() + text;
            let now = ax::text(field, "AXValue").unwrap_or_default();
            if now == *before_val {
                match choose_type_fallback(
                    explicit_target,
                    before_val,
                    &now,
                    &wanted,
                    ax::settable(field, "AXValue"),
                    ax::settable(field, "AXSelectedText"),
                ) {
                    TypeFallback::FillValue => {
                        return self.keep_behind(tracked, flags, || fill(field, before_val.clone(), &wanted, &stop));
                    }
                    TypeFallback::InsertSelectedText => {
                        self.keep_behind(tracked, flags, || ax::insert_selected_text(field, text))?;
                        return Ok("selected text".into());
                    }
                    TypeFallback::None => {}
                }
            }
            rest = &text[first.len_utf8()..];
        }
        let typed = if flags.real {
            self.front(tracked, || input::type_text(input::To::Front, rest, &stop))?
        } else {
            self.keep_behind(tracked, flags, || input::type_text(input::To::App(tracked.pid), rest, &stop))?
        };
        if typed < rest.chars().count() {
            let first = text.chars().count() - rest.chars().count();
            return Err(format!("{STOPPED} (typed {} of {} characters)", first + typed, text.chars().count()));
        }
        if let (Some(field), Some(before_val)) = (field, before)
            && !flags.real
        {
            thread::sleep(SETTLE_FIRST);
            let wanted = before_val.clone() + text;
            let now = ax::text(&field, "AXValue").unwrap_or_default();
            match choose_type_fallback(
                explicit_target,
                &before_val,
                &now,
                &wanted,
                ax::settable(&field, "AXValue"),
                ax::settable(&field, "AXSelectedText"),
            ) {
                TypeFallback::FillValue => {
                    // Keep what did land, as far as it matches, and put the rest in.
                    let kept: String = now.chars().zip(wanted.chars()).take_while(|(a, b)| a == b).map(|(a, _)| a).collect();
                    return self.keep_behind(tracked, flags, || fill(&field, kept, &wanted, &stop));
                }
                TypeFallback::InsertSelectedText => {
                    self.keep_behind(tracked, flags, || ax::insert_selected_text(&field, text))?;
                    return Ok("selected text".into());
                }
                TypeFallback::None => {}
            }
        }
        Ok(if flags.real { "keyboard".into() } else { "keys".into() })
    }

    fn key(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &View, spec: &str) -> Reply {
        let chord = input::chord(spec)?;
        if input::is_risky(&chord) && !flags.force {
            return Err(format!("'{spec}' can quit or close things: ask the person, then add --force"));
        }
        let hold = Duration::from_millis(flags.hold.unwrap_or(0).min(HOLD_MOST.as_millis() as u64));
        let held = self.held_flags(who, tracked.pid);
        if flags.real {
            self.front(tracked, || input::press(input::To::Front, &chord, held, hold))?;
            return Ok("keyboard".into());
        }
        let all_flags = chord.flags | held;
        let key_ch = chord.key.and_then(input::key_char);
        let cmd_only = all_flags == kCGEventFlagMaskCommand;
        // Background shortcut delivery: prefer triggering the app's own AXMenuBar item via AXPress,
        // which executes in the app's responder chain without bringing the window to front.
        if hold.is_zero() && all_flags != 0 {
            let clip_before = (cmd_only && matches!(key_ch, Some('c' | 'x'))).then(apps::clipboard);
            let focused = (cmd_only && matches!(key_ch, Some('c' | 'x' | 'v' | 'a')))
                .then(|| ax::focused_element(tracked.pid, tracked.window, view.element.as_ref()))
                .flatten();
            let val_before = if cmd_only && key_ch == Some('v') {
                focused.as_ref().and_then(|el| ax::text(el, "AXValue"))
            } else {
                None
            };
            if ax::is_main_or_only_window(tracked.pid, tracked.window)
                && let Some(Ok(route)) = self.keep_behind(tracked, flags, || ax::press_menu_shortcut(tracked.pid, key_ch, chord.key, all_flags))
            {
                if let Some(before) = clip_before {
                    thread::sleep(PASTE_SETTLE);
                    if apps::clipboard() != before {
                        return Ok(route);
                    }
                    // Menu Copy/Cut fired but clipboard didn't change: fall back to AXSelectedText.
                    if let Some(ref el) = focused
                        && let Some(sel) = ax::selected_text(el)
                    {
                        if key_ch == Some('x') {
                            if ax::settable(el, "AXSelectedText") {
                                apps::set_clipboard(Some(&sel))?;
                                self.keep_behind(tracked, flags, || ax::insert_selected_text(el, ""))?;
                                return Ok("cut selection".into());
                            }
                        } else {
                            apps::set_clipboard(Some(&sel))?;
                            return Ok("selected text".into());
                        }
                    }
                } else if cmd_only && key_ch == Some('v') {
                    thread::sleep(PASTE_SETTLE);
                    if let (Some(el), Some(before)) = (&focused, &val_before)
                        && ax::text(el, "AXValue").as_deref() == Some(before.as_str())
                        && let Some(clip) = apps::clipboard()
                        && ax::settable(el, "AXSelectedText")
                    {
                        self.keep_behind(tracked, flags, || ax::insert_selected_text(el, &clip))?;
                        return Ok("selected text".into());
                    }
                }
                return Ok(route);
            }
            // No matching menu item: try direct AX fallbacks for Copy, Cut, Paste, and Select All
            // before/after CGEventPostToPid so unfocused apps never need to come forward.
            if cmd_only && key_ch == Some('a')
                && let Some(ref el) = focused
                && self.keep_behind(tracked, flags, || ax::select_all_text(el))
            {
                return Ok("select all".into());
            }
            self.keep_behind(tracked, flags, || input::press(input::To::App(tracked.pid), &chord, held, hold))?;
            if let Some(before) = clip_before {
                thread::sleep(PASTE_SETTLE);
                if apps::clipboard() == before
                    && let Some(ref el) = focused
                    && let Some(sel) = ax::selected_text(el)
                {
                    if key_ch == Some('x') {
                        if ax::settable(el, "AXSelectedText") {
                            apps::set_clipboard(Some(&sel))?;
                            self.keep_behind(tracked, flags, || ax::insert_selected_text(el, ""))?;
                            return Ok("cut selection".into());
                        }
                    } else {
                        apps::set_clipboard(Some(&sel))?;
                        return Ok("selected text".into());
                    }
                }
            } else if cmd_only && key_ch == Some('v')
                && let (Some(el), Some(before)) = (&focused, &val_before)
            {
                thread::sleep(PASTE_SETTLE);
                if ax::text(el, "AXValue").as_deref() == Some(before.as_str())
                    && let Some(clip) = apps::clipboard()
                    && ax::settable(el, "AXSelectedText")
                {
                    self.keep_behind(tracked, flags, || ax::insert_selected_text(el, &clip))?;
                    return Ok("selected text".into());
                }
            }
            return Ok("keys".into());
        }
        self.keep_behind(tracked, flags, || input::press(input::To::App(tracked.pid), &chord, held, hold))?;
        Ok("keys".into())
    }

    /// Hold modifier keys for this agent's later clicks and keys in this app, until `up`.
    fn down(&self, who: &str, tracked: &Tracked, words: &[String]) -> Reply {
        let [spec] = words else { return Err("down shift (or ctrl, alt, cmd)".into()) };
        if matches!(spec.as_str(), "left" | "right" | "middle") {
            return Err("holding a mouse button needs the real mouse, which the Mac version does not borrow".into());
        }
        let chord = input::chord(spec)?;
        if chord.key.is_some() {
            return Err("on a Mac, down holds modifier keys: shift, ctrl, alt or cmd".into());
        }
        input::modifiers_changed(tracked.pid, chord.flags, true)?;
        let mut held = self.held.lock().unwrap();
        // One agent holds keys in one app at a time: keys it held in another app go up first.
        if let Some(old) = held.get(who).filter(|h| h.pid != tracked.pid) {
            let _ = input::modifiers_changed(old.pid, old.flags, false);
        }
        let flags = held.get(who).filter(|h| h.pid == tracked.pid).map_or(0, |h| h.flags) | chord.flags;
        held.insert(who.to_string(), Held { pid: tracked.pid, flags, since: Instant::now() });
        Ok("held".into())
    }

    fn scroll(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Reply {
        let is_dir = |w: &String| matches!(w.as_str(), "up" | "down" | "left" | "right");
        let at = words.iter().position(is_dir).ok_or("scroll [control] up|down|left|right [n]")?;
        let direction = words[at].as_str();
        let sideways = matches!(direction, "left" | "right");
        let down = matches!(direction, "down" | "right");
        let amount = motion::parse_scroll_count(words.get(at + 1).map(String::as_str), 3)?;
        let target_word = words[..at].first().map(String::as_str);
        let (element, (x, y)) = match target_word {
            Some(word) => match self.resolve(word, who, tracked, view)? {
                Target::Control(id) => {
                    let node = &view.nodes[&id];
                    (Some(node.element.clone()), centre(ax::rect(&node.element).unwrap_or(node.rect)))
                }
                Target::Point(x, y) => (None, (x, y)),
            },
            None => {
                if let Some((_, node)) = view.nodes.iter().find(|(_, n)| n.parts.states.contains(&"scroll")) {
                    (Some(node.element.clone()), centre(ax::rect(&node.element).unwrap_or(node.rect)))
                } else {
                    (None, centre(self.window_of(tracked)?.rect))
                }
            }
        };
        self.cursor_on(who, flags, tracked, x, y);
        if !flags.real
            && let Some(el) = &element
            && ax::scroll_bar(el, sideways, down, amount).unwrap_or(false)
        {
            return Ok("scroll".into());
        }
        let lines = match direction {
            "up" | "left" => amount,
            "down" | "right" => -amount,
            _ => return Err("scroll [control] up|down|left|right [n]".into()),
        };
        self.keep_behind(tracked, flags, || input::scroll(tracked.pid, tracked.window, x as f64, y as f64, lines, sideways))?;
        Ok("event".into())
    }

    /// Press, follow each stroke and let go, with the drawn cursor following along.
    fn strokes(&self, who: &str, flags: &Flags, tracked: &Tracked, strokes: &[Vec<(f32, f32)>], button: input::Button, with: u64) -> Reply {
        let window = self.window_of(tracked)?.rect;
        if !strokes.iter().flatten().all(|p| motion::point_in_rect(*p, window)) {
            return Err("refused: that stroke leaves the window".into());
        }
        let first = strokes.iter().flatten().next().ok_or("nothing to draw")?;
        // The pen pressure this draw asked for, if any: one entry per non-empty stroke.
        let plan = motion::take_pressure_plan();
        let element = apps::element(&self.window_of(tracked)?);
        let minimized = element.as_ref().and_then(ax::minimized).unwrap_or(false);
        self.cursor_on(who, flags, tracked, first.0 as i32, first.1 as i32);
        let stop = || STOP.load(Ordering::Relaxed);
        let draw_all = || -> Result<bool, String> {
            if minimized && apps::find(tracked.window).map(|w| w.rect) != Some(window) {
                return Err("the window moved while it was minimized: take a new shot".into());
            }
            for (nth, stroke) in strokes.iter().filter(|s| !s.is_empty()).enumerate() {
                let points: Vec<(f64, f64)> = stroke.iter().map(|p| (p.0 as f64, p.1 as f64)).collect();
                let mut moved = |at: usize, x: f64, y: f64| {
                    if at.is_multiple_of(3) {
                        self.overlay.jump(who, x as i32, y as i32);
                    }
                };
                let pen = pen_for(&plan, nth, stroke);
                if !input::stroke(tracked.pid, tracked.window, &points, button, with, pen, &stop, &mut moved)? {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        let run = || if flags.real { self.front(tracked, draw_all) } else { self.keep_behind(tracked, flags, draw_all) };
        let finished = match (minimized, &element) {
            (true, Some(element)) => self.while_unminimized(tracked, flags, element, run)?,
            _ => run()?,
        };
        if !finished {
            return Err(STOPPED.into());
        }
        Ok(if flags.real { "real".into() } else { "event".into() })
    }

    fn drag(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, from: &str, to: &str) -> Reply {
        let a = self.point_of(from, who, tracked, view)?;
        let b = self.point_of(to, who, tracked, view)?;
        let path = motion::trace(&[a, b], flags.smooth);
        let button = flags.mouse_button()?;
        let with = match &flags.with {
            Some(spec) => input::modifiers(spec)?,
            None => 0,
        } | self.held_flags(who, tracked.pid);
        self.strokes(who, flags, tracked, &[path], button, with)
    }

    fn plan_draw(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Result<Vec<Vec<(f32, f32)>>, String> {
        let (word, script) = match words {
            [] => return Err("draw [control] \"x,y x,y; rect x,y w,h; circle x,y r\"".into()),
            // A first word that is neither a point nor a shape names the control to draw on.
            [first, rest @ ..] if !rest.is_empty() && is_point(first).is_none() && !motion::is_shape(first) => (Some(first.clone()), rest.join(" ")),
            _ => (None, words.join(" ")),
        };
        let origin = match word {
            Some(ref word) => Some(self.control(word, who, tracked, view)?.1),
            None => None,
        };
        let frames = self.shot_frames(who, tracked);
        let (offset, scale) = match (origin, frames) {
            (Some(rect), _) => ((rect.0 as f32, rect.1 as f32), 1.0_f32),
            (None, Some(frames)) => ((frames.x as f32, frames.y as f32), frames.scale),
            (None, None) => return Err("draw on a control, or take a shot first".into()),
        };

        let mut strokes = Vec::new();
        let mut pressures = Vec::new();
        for stroke in script.split(';').filter(|s| !s.trim().is_empty()) {
            let (stroke, pressure) = motion::split_pressure(stroke.trim())?;
            let stroke = stroke.as_str();
            if let Some(shape) = motion::parse_shape(stroke)? {
                let transformed = shape.with_flags(flags.fill, flags.close).transform(offset, scale);
                strokes.extend(motion::generate_shape(&transformed));
            } else {
                let mut points = Vec::new();
                for word in stroke.split_whitespace() {
                    let (x, y) = is_point(word).ok_or(format!("'{word}' is not x,y"))?;
                    points.push(match (origin, frames) {
                        (Some(rect), _) => (rect.0 + x, rect.1 + y),
                        (None, Some(frames)) => frames.to_screen(x, y),
                        (None, None) => return Err("draw on a control, or take a shot first".into()),
                    });
                }
                if !points.is_empty() {
                    strokes.push(motion::trace(&points, flags.smooth));
                }
            }
            pressures.resize(strokes.len(), pressure);
        }
        if strokes.is_empty() || strokes.iter().map(Vec::len).sum::<usize>() == 0 {
            return Err("nothing to draw".into());
        }
        motion::set_pressure_plan(&strokes, &pressures);
        Ok(strokes)
    }

    /// Strokes of x,y points in the last shot, or from a control's top left.
    fn draw(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, words: &[String]) -> Reply {
        let _plan = motion::PlanGuard;
        let strokes = self.plan_draw(who, flags, tracked, view, words)?;
        let button = flags.mouse_button()?;
        let with = match &flags.with {
            Some(spec) => input::modifiers(spec)?,
            None => 0,
        } | self.held_flags(who, tracked.pid);
        self.strokes(who, flags, tracked, &strokes, button, with)
    }

    fn wait(&self, flags: &Flags, tracked: &Tracked, view: &mut View, text: &str, allow_ms: bool) -> Reply {
        lines::require_wait_text(text)?;
        if allow_ms && !flags.gone && let Ok(ms) = text.parse::<u64>() {
            let limit = Duration::from_millis(ms.min(WAIT_MOST_MS));
            let started = Instant::now();
            while started.elapsed() < limit {
                if STOP.load(Ordering::Relaxed) {
                    return Err(STOPPED.into());
                }
                thread::sleep(Duration::from_millis(50).min(limit.saturating_sub(started.elapsed())));
            }
            return Ok("waited".into());
        }
        let limit = Duration::from_millis(flags.ms.unwrap_or(WAIT_DEFAULT_MS).min(WAIT_MOST_MS));
        let wanted = text.to_lowercase();
        let started = Instant::now();
        loop {
            self.read(tracked, view, false)?;
            let shows = view.lines.values().any(|line| line.to_lowercase().contains(&wanted));
            if shows != flags.gone {
                return Ok(if flags.gone { "gone" } else if started.elapsed() < WAIT_STEP { "found" } else { "waited" }.into());
            }
            if started.elapsed() >= limit {
                return Err(lines::wait_timed_out(text, flags.gone));
            }
            if STOP.load(Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            thread::sleep(WAIT_STEP);
        }
    }

    fn pick_file(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, path: &str) -> Reply {
        // Support both Open (existing file) and Save (non-existent destination in an existing folder).
        let input_path = std::path::Path::new(path);
        let resolved = if let Ok(canon) = std::fs::canonicalize(input_path) {
            canon
        } else if let (Some(parent), Some(name)) = (input_path.parent(), input_path.file_name()) {
            let parent_dir = if parent.as_os_str().is_empty() { std::path::Path::new(".") } else { parent };
            std::fs::canonicalize(parent_dir)
                .map(|dir| dir.join(name))
                .map_err(|_| format!("no file or parent folder for '{path}'"))?
        } else {
            return Err(format!("no file at '{path}'"));
        };
        let full = resolved.to_string_lossy().into_owned();
        let window = self.window_of(tracked)?;
        let win_el = view.element.clone().or_else(|| apps::element(&window)).ok_or("that window does not answer accessibility requests")?;
        let before_surfaces = ax::popup_surfaces(tracked.pid, &win_el);
        let before_hashes: std::collections::HashSet<usize> = before_surfaces.iter().map(|s| unsafe { CFHash(s.0) }).collect();
        let dialog = before_surfaces
            .into_iter()
            .find(|s| {
                let r = ax::text(s, "AXRole").unwrap_or_default();
                let sub = ax::text(s, "AXSubrole").unwrap_or_default();
                matches!(r.as_str(), "AXSheet" | "AXDialog") || matches!(sub.as_str(), "AXDialog" | "AXSheet" | "AXSystemDialog")
            })
            .ok_or("no file dialog is open in this window")?;
        // Open macOS "Go to the folder" sheet inside NSOpenPanel/NSSavePanel via Cmd+Shift+G,
        // and ONLY write into a newly opened sheet/dialog so a dropped Cmd+Shift+G can never
        // overwrite the panel's Search bar or Save-As filename box.
        let go_to_folder = input::chord("cmd+shift+g")?;
        let _ = self.keep_behind(tracked, flags, || input::press(input::To::App(tracked.pid), &go_to_folder, 0, Duration::ZERO));
        thread::sleep(Duration::from_millis(250));
        let after_surfaces = ax::popup_surfaces(tracked.pid, &win_el);
        let path_field = after_surfaces
            .into_iter()
            .filter(|s| !before_hashes.contains(&unsafe { CFHash(s.0) }))
            .rev()
            .find_map(|surface| ax::editable_in_surface(&surface, 8));
        let Some(field) = path_field else {
            return Err("the 'Go to the folder' sheet did not open in the file dialog (try --real)".into());
        };
        self.keep_behind(tracked, flags, || ax::set_text(&field, &full))?;
        thread::sleep(Duration::from_millis(120));
        let enter = input::chord("enter")?;
        let _ = self.keep_behind(tracked, flags, || input::press(input::To::App(tracked.pid), &enter, 0, Duration::ZERO));
        thread::sleep(Duration::from_millis(250));
        // Press the dialog's default Open / Save / Choose button if the panel is still open.
        if let Some(default_btn) = ax::attribute(&dialog, "AXDefaultButton") {
            let _ = self.keep_behind(tracked, flags, || ax::perform(&default_btn, "AXPress"));
        } else {
            self.read(tracked, view, false)?;
            if let Some(btn) = view.nodes.values().find(|n| {
                n.parts.role == "button"
                    && matches!(n.parts.name.to_lowercase().as_str(), "open" | "save" | "choose" | "ok" | "select")
            }) {
                let _ = self.keep_behind(tracked, flags, || ax::perform(&btn.element, "AXPress"));
            }
        }
        let started = Instant::now();
        while started.elapsed() < DIALOG_CLOSE {
            if ax::popup_surfaces(tracked.pid, &win_el).is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
        let _ = who;
        Ok("pick-file".into())
    }

    fn step(&self, who: &str, flags: &Flags, tracked: &Tracked, view: &mut View, step: &Step) -> Reply {
        if let Some(error) = &step.flags.flag_error {
            return Err(error.clone());
        }
        if step.flags.window.is_some() {
            return Err("a step cannot pick another window: a do runs in one, so run another command for that window".into());
        }
        if matches!(step.flags.risk.as_deref(), Some("medium" | "high")) && !flags.force && !step.flags.force {
            return Err("declared risky: ask the person, then add --force".into());
        }
        let merged = step.flags.clone().merged(flags);
        if merged.mouse {
            return Err("refused: the Mac version never borrows the person's cursor (try without --mouse, or --real for keyboard)".into());
        }
        let words = &step.words;
        let (command, args) = words.split_first().ok_or("empty step")?;
        let route = match (command.as_str(), args) {
            ("click", [word]) => self.click(who, &merged, tracked, view, word),
            ("hover", [word]) => self.hover(who, &merged, tracked, view, word),
            ("set", [word, value]) => self.set(who, &merged, tracked, view, word, value),
            ("clear", [word]) => self.set(who, &merged, tracked, view, word, ""),
            ("check", [word]) => self.ensure(who, &merged, tracked, view, word, Some("on")),
            ("uncheck", [word]) => self.ensure(who, &merged, tracked, view, word, Some("off")),
            ("toggle", [word]) => self.ensure(who, &merged, tracked, view, word, None),
            ("expand", [word]) => self.expand(who, &merged, tracked, view, word, true),
            ("collapse", [word]) => self.expand(who, &merged, tracked, view, word, false),
            ("show", [word]) => self.show(who, tracked, view, word),
            ("select", [word, item]) => self.select(who, &merged, tracked, view, word, item),
            ("type", rest) => self.type_text(who, &merged, tracked, view, rest),
            ("key", [spec]) => self.key(who, &merged, tracked, view, spec),
            ("down", rest) => self.down(who, tracked, rest),
            ("scroll", rest) => self.scroll(who, &merged, tracked, view, rest),
            ("drag", [from, to]) => self.drag(who, &merged, tracked, view, from, to),
            ("draw", rest) => self.draw(who, &merged, tracked, view, rest),
            ("wait", [text]) => self.wait(&merged, tracked, view, text, true),
            ("expect", [text]) => self.wait(&merged, tracked, view, text, false),
            ("pick-file", [path]) => self.pick_file(who, &merged, tracked, view, path),
            _ => Err(format!("can't do '{}': see deskcrew help", words.join(" "))),
        }?;
        if let Some(text) = &step.flags.expect {
            let waiting = Flags { ms: merged.ms, ..Flags::default() };
            self.wait(&waiting, tracked, view, text, false)?;
        }
        Ok(route)
    }

    /// Where the window's picture changed since `before`, as x,y point at it, ignoring a caret.
    fn picture_change(&self, who: &str, tracked: &Tracked, size: (i32, i32), (before, units): &(Frame, f32)) -> Option<String> {
        let (after, _) = capture::window(tracked.window, size).ok()?;
        let change = after.changed_from(before)?;
        // Smaller than a caret in points, whatever the display's pixels per point.
        let points = |value: u32| (value as f32 * units).round() as i32;
        if points(change.2) < LEAST_CHANGE as i32 || points(change.3) < LEAST_CHANGE as i32 {
            return None;
        }
        let (left, top, ..) = self.window_of(tracked).ok()?.rect;
        let (x, y, w, h) = crate::shot::change_at(change, (after.w, after.h), *units, (left, top), self.shot_frames(who, tracked));
        Some(format!("controls unchanged; the picture changed at {x},{y} {w}x{h}"))
    }

    /// Run steps against one window, then report the result as a single set of changes.
    fn act(&self, who: &str, flags: &Flags, steps: &[Step]) -> Reply {
        if steps.is_empty() {
            return Err("do needs at least one step".into());
        }
        for step in steps {
            lines::validate_step_targets(&step.words)?;
        }
        if STOP.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        let tracked = self.pick(who, flags.window.as_deref())?;
        let mut guard = tracked.view.lock().unwrap();
        let view = &mut *guard;
        if !view.read_once {
            self.read(&tracked, view, false)?;
        }
        let before = self.seen(who, tracked.window).unwrap_or_else(|| view.lines.clone());
        let rect = self.window_of(&tracked)?.rect;
        let size = (rect.2, rect.3);
        let picture_before = if unsafe { CGPreflightScreenCaptureAccess() } { capture::window(tracked.window, size).ok().filter(|(f, _)| !f.is_blank()) } else { None };
        let mut routes = Vec::new();
        let mut failure = None;
        for step in steps {
            if STOP.load(Ordering::Relaxed) {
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
        let settled = if idle { Ok(()) } else { self.settle(&tracked, view) };
        let mut out = vec![if routes.len() > 1 { format!("ok {} steps", routes.len()) } else { format!("ok {}", routes.first().map_or("", String::as_str)) }];
        match settled {
            // A first step that failed did nothing: its error is the whole reply.
            _ if routes.is_empty() => {}
            Ok(()) => {
                let (changes, complete) = lines::change_report(&before, &view.lines);
                let nothing = changes.is_empty();
                out.extend(changes);
                if complete {
                    self.remember(who, tracked.window, view.lines.clone());
                }
                let picture = if nothing && !idle { picture_before.as_ref().map(|b| self.picture_change(who, &tracked, size, b)) } else { None };
                match picture {
                    Some(Some(note)) => out.push(note),
                    Some(None) => out.push("nothing changed, on screen either".into()),
                    None if nothing && routes.iter().any(|r| r == "event" || r == "keys" || r == "real" || r == "keyboard") => out.push("nothing changed: check with shot".into()),
                    None => {}
                }
            }
            Err(error) => out.push(error),
        }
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

    fn windows_list(&self, who: &str, filter: Option<&String>) -> Reply {
        let wanted = filter.map(|f| f.to_lowercase());
        let current = self.agents.lock().unwrap().get(who).and_then(|a| a.current);
        let listed = apps::list();
        self.windows.lock().unwrap().1.retain(|id, _| listed.iter().any(|w| w.id == *id));
        let mut shown: Vec<String> = listed
            .iter()
            .filter(|w| wanted.as_ref().is_none_or(|f| w.title.to_lowercase().contains(f) || w.app.to_lowercase().contains(f)))
            .take(MAX_WINDOWS)
            .map(|w| {
                let mark = if current == Some(w.id) { "*" } else { "" };
                format!("w{}{mark} \"{}\" {}", self.track(w).id, lines::clip(&w.title, 50), w.app)
            })
            .collect();
        shown.extend(self.cdp.window_lines(who, wanted.as_deref()));
        Ok(if shown.is_empty() { "no windows".into() } else { shown.join("\n") })
    }

    fn see(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let spec = words.first().map(String::as_str).or(flags.window.as_deref());
        let tracked = self.pick(who, spec)?;
        let mut guard = tracked.view.lock().unwrap();
        let view = &mut *guard;
        self.read(&tracked, view, flags.all)?;
        let filtered = flags.find.is_some() || flags.from > 0;
        let seen = self.seen(who, tracked.window).filter(|_| !flags.full && !filtered && !flags.all);
        if let Some(seen) = seen {
            let changes = lines::changes(&seen, &view.lines);
            if changes.len() * 2 <= view.lines.len().max(1) {
                self.remember(who, tracked.window, view.lines.clone());
                return Ok(if changes.is_empty() { "no change".into() } else { changes.join("\n") });
            }
        }
        if !filtered {
            self.remember(who, tracked.window, view.lines.clone());
        }
        let window = self.window_of(&tracked)?;
        let hidden = if view.hidden > 0 { format!(", {} off screen", view.hidden) } else { String::new() };
        let mut out = vec![format!("w{} \"{}\" {} controls{hidden}", tracked.id, lines::clip(&window.title, 50), view.lines.len())];
        out.extend(lines::page(&view.lines, flags.find.as_deref(), flags.from));
        if !filtered {
            out.extend(self.blind_spot(who, &tracked, &window, view));
        }
        Ok(out.join("\n"))
    }

    /// Point out the largest part of the window with no controls in it, and read any text there.
    fn blind_spot(&self, who: &str, tracked: &Tracked, window: &Window, view: &mut View) -> Vec<String> {
        if !unsafe { CGPreflightScreenCaptureAccess() } {
            return Vec::new();
        }
        let rect = window.rect;
        let rects: Vec<_> = view
            .nodes
            .values()
            .map(|n| (n.rect, CONTAINERS.contains(&n.parts.role.as_str()) && n.parts.name.is_empty()))
            .chain(view.quiet.iter().map(|r| (*r, false)))
            .collect();
        let Some((x, y, w, h)) = look::empty_area(rect, &rects) else { return Vec::new() };
        let Ok((frame, units)) = capture::window(tracked.window, (rect.2, rect.3)) else { return Vec::new() };
        let inside = |value: i32| ((value as f32 / units).round().max(0.0)) as u32;
        let part = frame.crop(inside(x - rect.0), inside(y - rect.1), inside(w).max(1), inside(h).max(1));
        if !part.busy() {
            return Vec::new();
        }
        let hash = part.hash();
        if let Some((seen, said)) = &view.blind
            && *seen == hash
        {
            return said.clone();
        }
        let (left, top) = (x - rect.0, y - rect.1);
        let picture = format!("shot --region {x},{y},{w},{h}");
        let texts = look::read_text(&part).unwrap_or_default();
        let said = if texts.is_empty() {
            vec![format!("no controls in {left},{top} {w}x{h}, only drawing: {picture}")]
        } else {
            let mut said = vec![format!("no controls in {left},{top} {w}x{h}; text read there (x,y for click):")];
            for text in &texts {
                let (tx, ty, tw, th) = text.rect;
                let middle = |at: i32, size: i32, offset: i32| offset + ((at as f32 + size as f32 / 2.0) * units).round() as i32;
                said.push(format!("\"{}\" {},{}", lines::clip(&text.text, 60), middle(tx, tw, left), middle(ty, th, top)));
            }
            said.push(format!("for drawings: {picture}"));
            // These x,y are window points: clicks read them relative to the window until the next shot.
            let mut agents = self.agents.lock().unwrap();
            let state = agents.entry(who.to_string()).or_default();
            let frames = Frames { x: 0, y: 0, scale: 1.0 };
            match state.shots.get_mut(&tracked.window) {
                Some(last) => {
                    last.frames = frames;
                    last.hash = 0;
                }
                None => {
                    state.shots.insert(tracked.window, LastShot { hash: 0, frame: Frame { w: 0, h: 0, pixels: Vec::new() }, frames });
                }
            }
            said
        };
        view.blind = Some((hash, said.clone()));
        said
    }

    fn get(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let word = words.first().ok_or("get needs a control")?;
        let tracked = self.pick(who, flags.window.as_deref())?;
        let mut view = tracked.view.lock().unwrap();
        if !view.read_once {
            self.read(&tracked, &mut view, false)?;
        }
        let Target::Control(id) = self.resolve(word, who, &tracked, &mut view)? else { return Err("get needs a control".into()) };
        if view.nodes[&id].parts.states.contains(&"password") {
            return Err("that is a password field: its text stays hidden".into());
        }
        Ok(ax::full_text(&view.nodes[&id].element).chars().take(MAX_GET_CHARS).collect())
    }

    fn table(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let word = words.first().ok_or("table needs a control")?;
        let tracked = self.pick(who, flags.window.as_deref())?;
        let mut view = tracked.view.lock().unwrap();
        if !view.read_once {
            self.read(&tracked, &mut view, false)?;
        }
        let (_, _, element) = self.control_for(word, who, &tracked, &mut view, |n| matches!(n.parts.role.as_str(), "table" | "list" | "item"))?;
        let skip = flags.from.saturating_sub(1);
        let grid = ax::table(&element, skip, MAX_TABLE_ROWS, MAX_TABLE_COLUMNS)?;
        let cell = |text: &str| lines::clip(text, MAX_CELL_CHARS).replace('\t', " ");
        let mut out = vec![format!("{} rows, {} columns", grid.total_rows, grid.total_columns)];
        if !grid.headers.is_empty() {
            out.push(grid.headers.iter().map(|h| cell(h)).collect::<Vec<_>>().join("\t"));
        }
        let mut chars: usize = out.iter().map(String::len).sum();
        let mut shown = 0;
        for row in &grid.rows {
            let line = row.iter().map(|c| cell(c)).collect::<Vec<_>>().join("\t");
            if shown > 0 && chars + line.len() > TABLE_CHARS {
                break;
            }
            chars += line.len() + 1;
            out.push(line);
            shown += 1;
        }
        let last = skip + shown;
        if last < grid.total_rows {
            out.push(format!("rows {}-{last} of {} shown: table {word} --from {} reads on", skip + 1, grid.total_rows, last + 1));
        }
        Ok(out.join("\n"))
    }

    fn notifications(&self, close: bool) -> Reply {
        let Some(pid) = apps::pid_of_app("NotificationCenter") else {
            return Ok(if close { "ok".into() } else { "no notifications".into() });
        };
        let items = ax::notifications(pid);
        if close {
            for (_, btn) in items {
                if let Some(btn) = btn {
                    let _ = ax::perform(&btn, "AXPress");
                }
            }
            return Ok("ok".into());
        }
        if items.is_empty() {
            return Ok("no notifications".into());
        }
        Ok(items.into_iter().map(|(text, _)| text).collect::<Vec<_>>().join("\n"))
    }

    fn shot(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let edge = flags.edge.unwrap_or(shot::DEFAULT_EDGE);
        if let Some(region) = &flags.region {
            let Some((x, y, w, h)) = lines::parse_rect(region) else {
                return Err("--region x,y,w,h (width and height >= 1)".into());
            };
            self.overlay.aside(true);
            let taken = capture::screen(x, y, w, h);
            self.overlay.aside(false);
            let (frame, units) = taken?;
            let (small, scale) = frame.shrink(edge);
            let path = shot::path_for(who, 0);
            small.save(&path)?;
            return Ok(format!("{} {}x{} scale {:.2}", path.display(), small.w, small.h, scale * units));
        }
        if flags.screen {
            let screens = apps::screens();
            let main = screens.iter().find(|(_, main)| *main).map(|(r, _)| *r).unwrap_or((0, 0, 1, 1));
            let (x, y, w, h) = if flags.all {
                let left = screens.iter().map(|(r, _)| r.0).min().unwrap_or(0);
                let top = screens.iter().map(|(r, _)| r.1).min().unwrap_or(0);
                let right = screens.iter().map(|(r, _)| r.0 + r.2).max().unwrap_or(1);
                let bottom = screens.iter().map(|(r, _)| r.1 + r.3).max().unwrap_or(1);
                (left, top, right - left, bottom - top)
            } else {
                main
            };
            self.overlay.aside(true);
            let taken = capture::screen(x, y, w, h);
            self.overlay.aside(false);
            let (frame, units) = taken?;
            let (small, scale) = frame.shrink(edge);
            let path = shot::path_for(who, 0);
            small.save(&path)?;
            return Ok(format!("{} {}x{} scale {:.2}", path.display(), small.w, small.h, scale * units));
        }
        let word = words.first();
        let control = word.and_then(|w| is_ref(w));
        // With -w naming the window, a word is a control in it, by name.
        let named = word.filter(|w| is_ref(w).is_none() && flags.window.as_deref().is_some_and(|window| !window.eq_ignore_ascii_case(w)));
        let tracked = self.pick(who, if control.is_some() || named.is_some() { flags.window.as_deref() } else { word.map(String::as_str).or(flags.window.as_deref()) })?;
        let control = match named {
            Some(name) => match self.resolve(name, who, &tracked, &mut tracked.view.lock().unwrap())? {
                Target::Control(id) => Some(id),
                Target::Point(..) => return Err("shot takes a control by ref or name, or a window".into()),
            },
            None => control,
        };
        let window = self.window_of(&tracked)?;
        let (left, top, width, height) = window.rect;
        let (mut frame, units) = capture::window(tracked.window, (width, height))?;
        let mut origin = (left, top);
        if let Some(id) = control {
            let mut view = tracked.view.lock().unwrap();
            if !view.nodes.contains_key(&id) {
                self.read(&tracked, &mut view, false)?;
            }
            let node = view.nodes.get(&id).ok_or(format!("e{id} is gone: see"))?;
            let rect = ax::rect(&node.element).unwrap_or(node.rect);
            if rect.2 <= 0 || rect.3 <= 0 {
                return Err(format!("e{id} has no visible size"));
            }
            let rx0 = rect.0.max(left);
            let ry0 = rect.1.max(top);
            let vw = rect.0.saturating_add(rect.2).saturating_sub(rx0);
            let vh = rect.1.saturating_add(rect.3).saturating_sub(ry0);
            if vw <= 0 || vh <= 0 {
                return Err(format!("e{id} is outside the window picture"));
            }
            let inside = |value: i32| ((value as f32 / units).round().max(0.0)) as u32;
            frame = frame.crop(inside(rx0 - left), inside(ry0 - top), inside(vw).max(1), inside(vh).max(1));
            if frame.w == 0 || frame.h == 0 {
                return Err(format!("e{id} is outside the window picture"));
            }
            origin = (rx0, ry0);
        }
        let hash = frame.hash();
        // The view before the agents: every other command takes the two locks in that order.
        let marked: Vec<(u32, Bounds)> = if flags.marks {
            let view = tracked.view.lock().unwrap();
            view.nodes.iter().filter(|(_, node)| MARKED.contains(&node.parts.role.as_str())).map(|(id, node)| (*id, node.rect)).collect()
        } else {
            Vec::new()
        };
        let mut agents = self.agents.lock().unwrap();
        let state = agents.entry(who.to_string()).or_default();
        let last = state.shots.get(&tracked.window);
        if control.is_none() && !flags.full && !flags.marks && !flags.rulers && last.is_some_and(|l| l.hash == hash) {
            return Ok("unchanged".into());
        }
        let crop = if flags.changed && control.is_none() { last.and_then(|l| frame.changed_from(&l.frame)) } else { None };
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
                small.mark(to_image(x, origin.0), to_image(y, origin.1), (w as f32 / per_pixel) as i32, (h as f32 / per_pixel) as i32, id);
            }
        }
        if flags.rulers {
            small.rulers();
        }
        let path = shot::path_for(who, tracked.id);
        small.save(&path)?;
        let frames = Frames { x: origin.0 - left, y: origin.1 - top, scale: per_pixel };
        if control.is_none() {
            state.shots.insert(tracked.window, LastShot { hash, frame, frames });
        } else if let Some(last) = state.shots.get_mut(&tracked.window) {
            last.frames = frames;
        } else {
            state.shots.insert(tracked.window, LastShot { hash: 0, frame: Frame { w: 0, h: 0, pixels: Vec::new() }, frames });
        }
        // An agent taking pictures of a window it has never read is pointed to the cheaper way.
        let unread = if control.is_none() && !flags.marks && !state.seen.contains_key(&tracked.window) { READ_FIRST } else { "" };
        let part = if crop.is_some() { " changed part" } else { "" };
        Ok(format!("{} {}x{} scale {per_pixel:.2}{part}", path.display(), small.w, small.h) + unread)
    }

    fn launch(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        if STOP.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        let app = lines::require_app(words.first().ok_or("launch needs an app")?)?;
        let raw_args = words[1..].join(" ");
        let mut launch_args: Vec<String> = words[1..].to_vec();
        let cdp_port = if flags.cdp {
            let port = cdp::allocate_port()?;
            if let Some(existing) = cdp::extract_debugging_port(&raw_args) {
                Some(existing)
            } else {
                let mut prefixed = vec![format!("--remote-debugging-port={port}")];
                if !raw_args.contains("--user-data-dir") {
                    let dir = cdp::profile_dir(app);
                    let _ = std::fs::create_dir_all(&dir);
                    prefixed.push(format!("--user-data-dir={}", dir.display()));
                }
                prefixed.extend(launch_args);
                launch_args = prefixed;
                Some(port)
            }
        } else {
            cdp::extract_debugging_port(&raw_args)
        };
        if let Some(port) = cdp_port {
            self.cdp.register_port(port, app);
        }
        let Some(window) = apps::launch(app, &launch_args, flags.front)? else { return Ok(format!("started {app}; no new window yet")) };
        let tracked = self.track(&window);
        self.set_current(who, window.id);
        let note = cdp_port.map_or(String::new(), |p| format!(" (cdp port {p})"));
        Ok(format!("w{} \"{}\" {}{note}", tracked.id, lines::clip(&window.title, 50), window.app))
    }

    fn status(&self) -> Reply {
        let agents: Vec<String> = self.agents.lock().unwrap().keys().cloned().collect();
        let mut agents = agents;
        agents.sort();
        let stopped = if STOP.load(Ordering::Relaxed) { "; stopped by Ctrl+Option+Esc" } else { "" };
        let quiet = if self.quiet.load(Ordering::Relaxed) { "; quiet: on" } else { "" };
        let access = if ax::trusted(false) { "" } else { "; needs Accessibility permission" };
        Ok(format!("deskcrew {} running; agents: {}{stopped}{quiet}{access}", env!("CARGO_PKG_VERSION"), agents.join(", ")))
    }

    fn is(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let [word, state] = words else { return Err("is e3 on|off|open|closed|selected|enabled|disabled".into()) };
        lines::require_target(word)?;
        let state = lines::parse_state(state)?;
        let tracked = self.pick(who, flags.window.as_deref())?;
        let mut view = tracked.view.lock().unwrap();
        self.read(&tracked, &mut view, false)?;
        let Target::Control(id) = self.resolve(word, who, &tracked, &mut view)? else { return Err("is needs a control".into()) };
        let states = &view.nodes.get(&id).ok_or(format!("e{id} is gone: see"))?.parts.states;
        let yes = lines::check_state(states, state)?;
        Ok(if yes { "yes" } else { "no" }.into())
    }

    fn place(&self, who: &str, flags: &Flags, words: &[String]) -> Reply {
        let tracked = self.pick(who, flags.window.as_deref())?;
        let window = self.window_of(&tracked)?;
        let element = apps::element(&window).ok_or("that window does not answer accessibility requests")?;
        let word = words.first().ok_or("place x,y,w,h|min|max|restore|left|right|monitor N")?;
        let joined = words.join(" ");
        let joined = joined.trim();
        match word.as_str() {
            "min" => ax::set_bool(&element, "AXMinimized", true)?,
            "restore" | "show" => {
                let _ = ax::set_bool(&element, "AXFullScreen", false);
                ax::set_bool(&element, "AXMinimized", false)?;
            }
            "max" => {
                let (x, y, w, h) = screen_for(window.rect);
                ax::set_position(&element, x, y)?;
                ax::set_size(&element, w, h)?;
            }
            "left" | "right" => {
                let (x, y, w, h) = screen_for(window.rect);
                let half = w / 2;
                let nx = if word == "right" { x + half } else { x };
                let nw = if word == "right" { w - half } else { half };
                ax::set_position(&element, nx, y)?;
                ax::set_size(&element, nw, h)?;
            }
            _ if joined == "monitor" || joined.starts_with("monitor ") => {
                let index: usize = joined["monitor".len()..].trim().parse().ok().ok_or("place monitor N (see deskcrew screens)")?;
                let screens = apps::screens();
                let (raw_dst, _) = screens.get(index).ok_or(format!("no monitor {index}: run deskcrew screens"))?;
                let dst = screen_for(*raw_dst);
                let (_, _, cur_w, cur_h) = window.rect;
                let w = cur_w.min(dst.2).max(100.min(dst.2.max(1)));
                let h = cur_h.min(dst.3).max(100.min(dst.3.max(1)));
                let x = dst.0 + (dst.2 - w) / 2;
                let y = dst.1 + (dst.3 - h) / 2;
                ax::set_position(&element, x, y)?;
                ax::set_size(&element, w, h)?;
            }
            _ => {
                let Some((x, y, w, h)) = lines::parse_rect(joined) else {
                    return Err("place x,y,w,h|min|max|restore|left|right|monitor N".into());
                };
                ax::set_position(&element, x, y)?;
                ax::set_size(&element, w, h)?;
            }
        }
        Ok("ok".into())
    }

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

    fn handle(&self, who: &str, words: &[String]) -> Reply {
        let (flags, rest) = parse(words);
        if let Some(error) = &flags.flag_error {
            return Err(error.clone());
        }
        let (command, args) = rest.split_first().ok_or(HELP)?;
        let changes = matches!(command.as_str(), "focus" | "close" | "place")
            || (command == "clip" && !args.is_empty())
            || (matches!(command.as_str(), "quiet" | "background-only") && args.first().map(String::as_str) == Some("off"));
        if changes && STOP.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        if self.quiet.load(Ordering::Relaxed) && command != "do"
            && let Some(msg) = quiet_blocked(command, &flags, None)
        {
            return Err(msg.into());
        }
        if !(command == "do" && flags.dry) && matches!(flags.risk.as_deref(), Some("medium" | "high")) && !flags.force {
            return Err("declared risky: ask the person, then add --force".into());
        }
        let with_expect = |mut steps: Vec<Step>| {
            if let Some(text) = &flags.expect {
                steps.push(Step { flags: Flags::default(), words: vec!["expect".to_string(), text.clone()] });
            }
            steps
        };
        let window_spec = || args.first().map(String::as_str).or(flags.window.as_deref());
        match command.as_str() {
            "help" => Ok(HELP.into()),
            "windows" => self.windows_list(who, args.first()),
            "cdp" => {
                if matches!(args.first().map(String::as_str), Some("goto" | "back" | "forward" | "reload")) && STOP.load(Ordering::Relaxed) {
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
            "is" => {
                if let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    let [word, state] = args else { return Err("is e3 on|off|open|closed|selected|enabled|disabled".into()) };
                    return self.cdp.is_state(&target, word, state);
                }
                self.is(who, &flags, args)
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
            "status" => self.status(),
            "focus" => {
                let tracked = self.pick(who, window_spec())?;
                if !apps::activate(tracked.pid) {
                    return Err("macOS would not bring that app forward".into());
                }
                if let Some(element) = apps::find(tracked.window).and_then(|w| apps::element(&w)) {
                    let _ = ax::perform(&element, "AXRaise");
                }
                Ok("ok".into())
            }
            "close" => {
                let tracked = self.pick(who, window_spec())?;
                let window = self.window_of(&tracked)?;
                let element = apps::element(&window).ok_or("that window does not answer accessibility requests")?;
                let button = ax::attribute(&element, "AXCloseButton").ok_or("that window has no close button")?;
                ax::perform(&button, "AXPress").map(|_| "ok".to_string())
            }
            "place" => self.place(who, &flags, args),
            "clip" => match args {
                [] => Ok(apps::clipboard().unwrap_or_else(|| "(no text on the clipboard)".into())),
                [set, text] if set == "set" => apps::set_clipboard(Some(text)).map(|_| "ok".to_string()),
                [clear] if clear == "clear" => apps::set_clipboard(None).map(|_| "ok".to_string()),
                _ => Err("clip, clip set \"text\", or clip clear".into()),
            },
            "screens" => Ok(apps::screens()
                .iter()
                .enumerate()
                .map(|(at, ((x, y, w, h), main))| format!("{at}: {x},{y} {w}x{h}{}", if *main { " primary" } else { "" }))
                .collect::<Vec<_>>()
                .join("\n")),
            "apps" => {
                let mut names: Vec<String> = apps::list().into_iter().map(|w| w.app).collect();
                names.sort_unstable();
                names.dedup();
                Ok(names.join("\n"))
            }
            "up" => {
                let gone = self.release_where(|holder| holder == who);
                Ok(if gone.iter().any(|holder| holder == who) { "let go".into() } else { "nothing was held".into() })
            }
            "cursor" => match args {
                [] => Ok("cursor: off (the Mac version never borrows the person's cursor)".into()),
                _ => Err("the Mac version never borrows the cursor, so there is nothing to set".into()),
            },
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
            "notifications" => self.notifications(args.first().map(String::as_str) == Some("close")),
            "resume" => {
                STOP.store(false, Ordering::Relaxed);
                Ok("ok".into())
            }
            "quit" => {
                self.release(true);
                pipe::remove();
                self.quit.store(true, Ordering::Relaxed);
                Ok("bye".into())
            }
            "do" => {
                let script = args.join(" ");
                let steps = parse_do(&script)?;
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
                        self.read(&tracked, &mut view, false)?;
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
                    if step.flags.window.is_some() {
                        return Err("a step cannot pick another window: a do runs in one, so run another command for that window".into());
                    }
                    if matches!(step.flags.risk.as_deref(), Some("medium" | "high")) && !flags.force && !step.flags.force {
                        return Err("declared risky: ask the person, then add --force".into());
                    }
                }
                if self.quiet.load(Ordering::Relaxed) {
                    if let Some(msg) = quiet_blocked("do", &flags, Some(&steps)) {
                        return Err(msg.into());
                    }
                    for step in &steps {
                        let step_verb = step.words.first().map_or("", String::as_str);
                        if let Some(msg) = quiet_blocked(step_verb, &step.flags, None) {
                            return Err(msg.into());
                        }
                    }
                }
                let steps = with_expect(steps);
                let all_cdp = !flags.real
                    && steps.iter().all(|s| {
                        !s.flags.real && s.words.first().is_some_and(|v| cdp::CDP_ACTIONS.contains(&v.as_str()) || v == "expect")
                    });
                if all_cdp && let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    if STOP.load(Ordering::Relaxed) {
                        return Err(STOPPED.into());
                    }
                    let cdp_steps: Result<Vec<cdp::ActionStep>, String> = steps
                        .iter()
                        .map(|s| Ok(cdp::ActionStep { flags: s.flags.to_cdp()?, words: s.words.clone() }))
                        .collect();
                    return self.cdp.run_steps(who, &target, &flags.to_cdp()?, &cdp_steps?, &STOP);
                }
                self.act(who, &flags, &steps)
            }
            "click" if args.len() > 1 => {
                for word in args {
                    lines::require_target(word)?;
                }
                let steps = with_expect(args.iter().map(|word| Step { flags: Flags::default(), words: vec!["click".to_string(), word.clone()] }).collect());
                if !flags.real && let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    if STOP.load(Ordering::Relaxed) {
                        return Err(STOPPED.into());
                    }
                    let cdp_steps: Result<Vec<cdp::ActionStep>, String> = steps
                        .iter()
                        .map(|s| Ok(cdp::ActionStep { flags: s.flags.to_cdp()?, words: s.words.clone() }))
                        .collect();
                    return self.cdp.run_steps(who, &target, &flags.to_cdp()?, &cdp_steps?, &STOP);
                }
                self.act(who, &flags, &steps)
            }
            "click" | "hover" | "set" | "clear" | "check" | "uncheck" | "toggle" | "expand" | "collapse" | "show" | "select" | "type" | "key"
            | "down" | "scroll" | "drag" | "draw" | "wait" | "pick-file" => {
                let mut words = vec![command.clone()];
                words.extend(args.iter().cloned());
                let steps = with_expect(vec![Step { flags: Flags::default(), words }]);
                if !flags.real && cdp::CDP_ACTIONS.contains(&command.as_str()) && let Some((_, target)) = self.cdp_target(who, flags.window.as_deref())? {
                    if STOP.load(Ordering::Relaxed) {
                        return Err(STOPPED.into());
                    }
                    let cdp_steps: Result<Vec<cdp::ActionStep>, String> = steps
                        .iter()
                        .map(|s| Ok(cdp::ActionStep { flags: s.flags.to_cdp()?, words: s.words.clone() }))
                        .collect();
                    return self.cdp.run_steps(who, &target, &flags.to_cdp()?, &cdp_steps?, &STOP);
                }
                self.act(who, &flags, &steps)
            }
            other => Err(format!("unknown command '{other}': deskcrew help")),
        }
    }

    fn serve(&self, pipe: Pipe) {
        let Ok(message) = pipe.receive() else { return };
        *self.last_used.lock().unwrap() = Instant::now();
        let text = String::from_utf8_lossy(&message).into_owned();
        let mut words: Vec<String> = text.split('\0').map(str::to_string).collect();
        let who = if words.is_empty() { "your agent".to_string() } else { words.remove(0) };
        let quitting = words.first().is_some_and(|word| word == "quit");
        let reply = self.handle(&who, &words);
        let (code, body) = match reply {
            Ok(body) => (0u8, body),
            Err(body) => (1u8, body),
        };
        let mut bytes = vec![code];
        bytes.extend_from_slice(body.as_bytes());
        let _ = pipe.send(&bytes);
        if quitting && code == 0 {
            // `deskcrew quit` returns once this closes, when the process has ended.
            pipe.hold_until_exit();
        } else {
            pipe.finish();
        }
    }
}

static STOP_TAP: std::sync::atomic::AtomicPtr<c_void> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Ctrl+Option+Esc, seen by a listen-only tap: it can never block or change the person's keys.
extern "C" fn watch_keys(_proxy: *mut c_void, kind: u32, event: CGEventRef, _info: *mut c_void) -> CGEventRef {
    // macOS switches a tap off when it thinks it is slow: turn it straight back on, or the stop
    // keys would quietly stop working.
    if kind == kCGEventTapDisabledByTimeout || kind == kCGEventTapDisabledByUserInput {
        let tap = STOP_TAP.load(Ordering::Relaxed);
        if !tap.is_null() {
            unsafe { CGEventTapEnable(tap, true) };
        }
        return event;
    }
    if kind == kCGEventKeyDown && !event.is_null() {
        let code = unsafe { CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) };
        let flags = unsafe { CGEventGetFlags(event) };
        let wanted = kCGEventFlagMaskControl | kCGEventFlagMaskAlternate;
        if code == 53 && flags & wanted == wanted {
            STOP.store(true, Ordering::Relaxed);
        }
    }
    event
}

fn watch_stop_keys() {
    unsafe {
        let tap = CGEventTapCreate(kCGSessionEventTap, kCGHeadInsertEventTap, kCGEventTapOptionListenOnly, 1 << kCGEventKeyDown, watch_keys, std::ptr::null_mut());
        if tap.is_null() {
            return;
        }
        STOP_TAP.store(tap, Ordering::Relaxed);
        let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
        if !source.is_null() {
            CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopCommonModes);
        }
    }
}

pub fn run() {
    let Ok(listener) = Pipe::bind() else { return };
    // Pictures named for windows of earlier services are never replaced: old ones go.
    thread::spawn(crate::shot::prune_old);
    let (overlay, inbox) = Overlay::new();
    let service = Arc::new(Service {
        held: Mutex::new(HashMap::new()),
        real_input: Mutex::new(()),
        windows: Mutex::new((0, HashMap::new())),
        agents: Mutex::new(HashMap::new()),
        overlay,
        cdp: cdp::CdpHub::new(),
        last_used: Mutex::new(Instant::now()),
        quiet: AtomicBool::new(env_quiet()),
        quit: AtomicBool::new(false),
    });
    let server = service.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let worker = server.clone();
            thread::spawn(move || worker.serve(Pipe::from_stream(stream)));
        }
    });
    watch_stop_keys();
    let keeper = service.clone();
    overlay::run(inbox, &move || {
        // Held keys go after 30 seconds, and at once on Ctrl+Option+Esc.
        keeper.release(false);
        keeper.quit.load(Ordering::Relaxed) || keeper.last_used.lock().unwrap().elapsed() > IDLE_EXIT
    });
    service.release(true);
    // Give the last reply a moment to leave before the process goes.
    thread::sleep(Duration::from_millis(100));
    pipe::remove();
}

/// Put text into a field one letter at a time through accessibility, from what it holds now to
/// what it should hold, at the typing speed.
fn fill(field: &Owned, mut value: String, wanted: &str, stop: &dyn Fn() -> bool) -> Reply {
    let total = wanted.chars().count();
    for letter in wanted.chars().skip(value.chars().count()) {
        if stop() {
            return Err(format!("{STOPPED} (typed {} of {total} characters)", value.chars().count()));
        }
        value.push(letter);
        ax::set_text(field, &value)?;
        thread::sleep(motion::KEY_EVERY);
    }
    Ok("value".into())
}

const MAC_SWITCH_GRACE_SECS: f64 = 0.60;

/// True when the target app pushed forward after a background action with no recent switch input.
/// The pen pressure of the `nth` non-empty stroke, when the draw asked for it for exactly this path.
fn pen_for<'a>(plan: &'a motion::PressurePlan, nth: usize, path: &[(f32, f32)]) -> Option<&'a [u32]> {
    plan.get(nth)?.as_ref().filter(|(planned, _)| planned.as_slice() == path).map(|(_, curve)| curve.as_slice())
}

/// True when `target` is on screen below the front app's first window, so it is covered.
/// `order` is (window, pid), front first.
fn stays_behind(order: &[(u32, i32)], target: u32, front: i32) -> bool {
    let (Some(at), Some(over)) = (order.iter().position(|w| w.0 == target), order.iter().position(|w| w.1 == front)) else {
        return false;
    };
    over < at
}

fn should_restore_behind(prev: i32, target_pid: i32, front_after: Option<i32>, idle_seconds: f64, switch_idle_seconds: f64, elapsed: f64) -> bool {
    prev != target_pid
        && front_after == Some(target_pid)
        && idle_seconds >= elapsed
        && switch_idle_seconds >= elapsed + MAC_SWITCH_GRACE_SECS
}

/// Only hand focus back after a `--real` action if our target app is still the one in front:
/// if the person switched to another app during the action, leave their chosen app in front.
fn should_restore_front(before: Option<i32>, target_pid: i32, front_after: Option<i32>) -> Option<i32> {
    let prev = before?;
    (prev != target_pid && front_after == Some(target_pid)).then_some(prev)
}

/// Resolve window-relative `LastShot` frames against the window's current top-left origin.
fn resolve_shot_frames(kept: Frames, window_rect: Bounds) -> Frames {
    Frames { x: kept.x.saturating_add(window_rect.0), y: kept.y.saturating_add(window_rect.1), scale: kept.scale }
}

/// Refuse coordinate clicks/drags that fall outside the target window's current bounds.
fn validate_point_in_window(word: &str, point: (i32, i32), window: Bounds) -> Result<(i32, i32), String> {
    if !motion::point_in_rect((point.0 as f32, point.1 as f32), window) {
        return Err(format!("refused: {word} is not on this window: x,y are points in its last shot"));
    }
    Ok(point)
}

/// Resolve the window's currently focused AX element for background `type` without an explicit
/// target so the AXSelectedText fallback works if the app ignores background `CGEvent`s.
fn should_resolve_focused_field(has_target: bool, real: bool) -> bool {
    !has_target && !real
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TypeFallback {
    None,
    FillValue,
    InsertSelectedText,
}

/// Decide whether background `type` should fall back to AX after posting `CGEvent` keys.
/// - Explicitly targeted fields keep `main`'s behaviour (rewrite `AXValue` when `now != wanted`,
///   else insert via `AXSelectedText` if unchanged).
/// - Implicitly resolved (untargeted) fields fall back ONLY when `AXValue` did not change at all,
///   inserting at the caret via `AXSelectedText` so mid-text caret edits are never overwritten.
fn choose_type_fallback(
    explicit_target: bool,
    before: &str,
    now: &str,
    wanted: &str,
    can_value: bool,
    can_selected: bool,
) -> TypeFallback {
    if explicit_target {
        if now == wanted {
            return TypeFallback::None;
        }
        if can_value {
            return TypeFallback::FillValue;
        }
        if now == before && can_selected {
            return TypeFallback::InsertSelectedText;
        }
        TypeFallback::None
    } else {
        if now != before {
            return TypeFallback::None;
        }
        if can_selected {
            TypeFallback::InsertSelectedText
        } else if can_value && before.is_empty() {
            TypeFallback::FillValue
        } else {
            TypeFallback::None
        }
    }
}

/// True when `after` contains at least one popup surface hash not present in `before`.
fn has_new_surface(before: &std::collections::HashSet<usize>, after: &[usize]) -> bool {
    after.iter().any(|h| !before.contains(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_behind_respects_user_focus_and_recent_switch_gestures() {
        // B already in front when work started: never restore.
        assert!(!should_restore_behind(200, 200, Some(200), 10.0, 10.0, 0.05));
        // Person clicked Dock/B or pressed Cmd+Tab just before or during work: keep B in front.
        assert!(!should_restore_behind(100, 200, Some(200), 0.25, 0.25, 0.05));
        assert!(!should_restore_behind(100, 200, Some(200), 0.02, 10.0, 0.05));
        // Person was idle or merely typing regular keys in A (no click/Cmd+Tab) and B stole focus: restore A.
        assert!(should_restore_behind(100, 200, Some(200), 5.0, 5.0, 0.05));
        assert!(should_restore_behind(100, 200, Some(200), 0.20, 5.0, 0.05));
        // Target didn't actually end up in front: nothing to restore.
        assert!(!should_restore_behind(100, 200, Some(300), 5.0, 5.0, 0.05));
    }

    #[test]
    fn should_restore_front_never_yanks_after_user_switches_away() {
        // Target is still front after `--real`: restore previous front app.
        assert_eq!(should_restore_front(Some(100), 200, Some(200)), Some(100));
        // Person switched to a third app (300) during `--real`: do NOT yank back to 100.
        assert_eq!(should_restore_front(Some(100), 200, Some(300)), None);
        // Target was already front before `--real`: nothing to restore.
        assert_eq!(should_restore_front(Some(200), 200, Some(200)), None);
        // No previous front app recorded.
        assert_eq!(should_restore_front(None, 200, Some(200)), None);
    }

    #[test]
    fn a_restored_window_counts_as_covered_only_below_the_front_apps_window() {
        // (window, pid), front first: pid 1 is the person's app.
        let order = [(10, 1), (11, 1), (20, 2)];
        assert!(stays_behind(&order, 20, 1));
        // On top of the person's window: not covered.
        assert!(!stays_behind(&[(20, 2), (10, 1)], 20, 1));
        // Not on screen at all, or nothing of the front app to be behind.
        assert!(!stays_behind(&[(10, 1)], 20, 1));
        assert!(!stays_behind(&[(20, 2)], 20, 1));
    }

    #[test]
    fn pen_pressure_follows_a_stroke_only_for_its_own_path() {
        let a = vec![(0.0, 0.0), (10.0, 0.0)];
        let b = vec![(0.0, 5.0), (10.0, 5.0)];
        let plan: motion::PressurePlan = vec![None, Some((b.clone(), vec![100, 900]))];
        assert_eq!(pen_for(&plan, 0, &a), None);
        assert_eq!(pen_for(&plan, 1, &b), Some(&[100u32, 900][..]));
        // A plan for another path never bends this one.
        assert_eq!(pen_for(&plan, 1, &a), None);
        assert_eq!(pen_for(&plan, 5, &a), None);
    }

    #[test]
    fn parse_and_quiet_handle_mouse_flag_and_steps() {
        let words: Vec<String> = ["click", "120,320", "--mouse"].into_iter().map(String::from).collect();
        let (flags, rest) = parse(&words);
        assert!(flags.mouse);
        assert_eq!(rest, vec!["click", "120,320"]);
        assert!(quiet_blocked("click", &flags, None).is_some_and(|m| m.contains("--mouse")));

        let step = Step { flags: Flags { mouse: true, ..Flags::default() }, words: vec!["click".into(), "e1".into()] };
        assert!(quiet_blocked("do", &Flags::default(), Some(&[step])).is_some_and(|m| m.contains("--mouse")));
        assert!(quiet_blocked("focus", &Flags::default(), None).is_some());
        assert!(quiet_blocked("down", &Flags::default(), None).is_some());
        assert!(quiet_blocked("launch", &Flags { front: true, ..Flags::default() }, None).is_some());
        assert!(quiet_blocked("click", &Flags::default(), None).is_none());
    }

    #[test]
    fn validate_point_in_window_refuses_outside_and_tracks_moved_window() {
        let kept = Frames { x: 10, y: 20, scale: 0.5 };
        // Window moved from (100, 100) to (300, 250): shot coordinates follow it.
        let moved = resolve_shot_frames(kept, (300, 250, 640, 420));
        assert_eq!(moved.to_screen(40, 60), (330, 300));
        assert!(validate_point_in_window("40,60", (330, 300), (300, 250, 640, 420)).is_ok());
        let err = validate_point_in_window("4000,4000", (2310, 2270), (300, 250, 640, 420)).unwrap_err();
        assert!(err.contains("refused"), "{err}");
    }

    #[test]
    fn has_new_surface_detects_modal_dialog_after_press_timeout() {
        let before: std::collections::HashSet<usize> = [11, 22].into_iter().collect();
        assert!(!has_new_surface(&before, &[11, 22]));
        assert!(!has_new_surface(&before, &[]));
        assert!(has_new_surface(&before, &[11, 22, 33]));
    }

    #[test]
    fn focused_field_fallback_runs_for_untargeted_background_type_only() {
        assert!(should_resolve_focused_field(false, false));
        assert!(!should_resolve_focused_field(true, false));
        assert!(!should_resolve_focused_field(false, true));
        assert!(!should_resolve_focused_field(true, true));
    }

    #[test]
    fn choose_type_fallback_preserves_mid_text_caret_for_untargeted_type() {
        // Untargeted, AXValue unchanged -> insert at caret via AXSelectedText (even when AXValue is settable).
        assert_eq!(
            choose_type_fallback(false, "hello world", "hello world", "hello world!", true, true),
            TypeFallback::InsertSelectedText
        );
        // Untargeted, AXValue changed (e.g. keys landed mid-text at caret) -> never rewrite AXValue.
        assert_eq!(
            choose_type_fallback(false, "hello world", "hello MID world", "hello worldMID ", true, true),
            TypeFallback::None
        );
        // Untargeted, AXValue unchanged, AXSelectedText unavailable: only fill when empty.
        assert_eq!(
            choose_type_fallback(false, "hello", "hello", "hello!", true, false),
            TypeFallback::None
        );
        assert_eq!(
            choose_type_fallback(false, "", "", "hello", true, false),
            TypeFallback::FillValue
        );
        // Explicitly targeted fields keep main's behaviour.
        assert_eq!(
            choose_type_fallback(true, "hello", "hello!", "hello!", true, true),
            TypeFallback::None
        );
        assert_eq!(
            choose_type_fallback(true, "hello", "heXllo", "helloX", true, true),
            TypeFallback::FillValue
        );
        assert_eq!(
            choose_type_fallback(true, "hello", "hello", "hello!", false, true),
            TypeFallback::InsertSelectedText
        );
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

        let (flags, rest) = parse(&["launch".into(), "Google Chrome".into(), "--remote-debugging-port=9222".into(), "--cdp".into()]);
        assert!(flags.flag_error.is_none());
        assert!(flags.cdp);
        assert_eq!(rest, vec!["launch", "Google Chrome", "--remote-debugging-port=9222"]);

        let (flags, rest) = parse(&["place".into(), "-1920,0,800,600".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["place", "-1920,0,800,600"]);

        let (flags, rest) = parse(&["type".into(), "e3".into(), "--".into(), "-foo".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["type", "e3", "-foo"]);

        let (flags, rest) = parse(&["set".into(), "e3".into(), "--".into(), "--x".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["set", "e3", "--x"]);

        for text in ["-foo bar", "--- divider", "-- sql comment"] {
            let (flags, rest) = parse(&["type".into(), text.into()]);
            assert!(flags.flag_error.is_none(), "unexpected error for {text:?}: {:?}", flags.flag_error);
            assert_eq!(rest, vec!["type", text]);
        }

        let (flags, rest) = parse(&["scroll".into(), "e3".into(), "down".into(), "-3".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["scroll", "e3", "down", "-3"]);
        let (flags, rest) = parse(&["key".into(), "ctrl+-".into()]);
        assert!(flags.flag_error.is_none());
        assert_eq!(rest, vec!["key", "ctrl+-"]);

        let (flags, _) = parse(&["type".into(), "e3".into(), "-Hunter2pass".into()]);
        let err = flags.flag_error.as_deref().unwrap();
        assert!(!err.contains("Hunter2pass"), "{err}");
        assert!(err.contains("--"), "{err}");

        let (flags, _) = parse(&["set".into(), "Password".into(), "--Secret99".into()]);
        let err = flags.flag_error.as_deref().unwrap();
        assert!(!err.contains("Secret99"), "{err}");
        assert!(err.contains("--"), "{err}");

        let (flags, _) = parse(&["-w".into(), "".into(), "click".into(), "e3".into()]);
        assert!(flags.flag_error.as_deref().is_some_and(|e| e.contains("-w")));
        let (flags, _) = parse(&["click".into(), "e3".into(), "--expect".into(), "".into()]);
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

        let quoted = parse_do("type '-foo bar'; type '--- divider'; type '-- sql comment'; type e3 '-Hunter2pass'; set e3 '--real'; set e3 ''").unwrap();
        assert_eq!(quoted.len(), 6);
        assert_eq!(quoted[0].words, vec!["type", "-foo bar"]);
        assert_eq!(quoted[3].words, vec!["type", "e3", "-Hunter2pass"]);
        assert_eq!(quoted[4].words, vec!["set", "e3", "--real"]);
        assert!(!quoted[4].flags.real);
        assert_eq!(quoted[5].words, vec!["set", "e3", ""]);

        let secret_err = parse_do("click e3; type e4 -Hunter2pass").err().unwrap();
        assert!(!secret_err.contains("Hunter2pass"), "{secret_err}");
        assert!(secret_err.contains("--"), "{secret_err}");

        assert!(parse_do("click e3; click ''").is_err());
        assert!(parse_do("click e3; set '' 'Ada'").is_err());
        assert!(parse_do("click e3; type '' 'hello'").is_err());
        assert!(parse_do("click e3; wait ''").is_err());

        let steps = parse_do("click e3; wait Ready").unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].words, vec!["click", "e3"]);
        assert_eq!(steps[1].words, vec!["wait", "Ready"]);
    }
}
