// The ghost pen on X11: draws with the agents' own pointer in a window that another window covers,
// or that is minimized, without the person's focus or pointer moving.
//
// The window's frame is raised for the moment of the stroke, but shaped (Shape extension, bounding
// and input) down to a small pinhole around the pen point, so everything else of it stays invisible
// and the covering window keeps showing and taking input everywhere but at that point. When the
// stroke is over the frame goes back where it was in the stack and gets its own shape back. What
// was changed is written to a file while it is changed, so a crash cannot leave a window raised or
// holed: the next service start puts it back.
//
// A minimized window is first shown without focus (its user time is 0, and it is put straight back
// behind the person's window), drawn in the same way, and minimized again.
use super::{X, activate, front, shows_at, wm_frame, x};
use std::{
    fs,
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    connection::{Connection as _, RequestConnection as _},
    protocol::{
        shape::{ConnectionExt as _, SK, SO},
        xproto::{self, AtomEnum, ClipOrdering, ConfigureWindowAux, ConnectionExt as _, PropMode, Rectangle, StackMode},
    },
};

/// The side of the hole the pen sees through, in pixels.
const PINHOLE: i32 = 9;
/// The hole moves when the pen is this many pixels from its middle.
const FOLLOW_AFTER: i32 = 2;
const POLL: Duration = Duration::from_millis(15);
const STACK_WAIT: Duration = Duration::from_millis(150);
const MAP_WAIT: Duration = Duration::from_millis(1500);

type Rect = (i16, i16, u16, u16);

/// What the ghost pen changes, so it can be put back, here or after a crash.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Saved {
    frame: u32,
    client: u32,
    /// The managed window directly above, and the one directly below, the frame in the stack.
    above: Option<u32>,
    below: Option<u32>,
    /// The frame's own shapes; None where it had none.
    bounding: Option<Vec<Rect>>,
    input: Option<Vec<Rect>>,
    iconic: bool,
    /// A minimized window's `_NET_WM_USER_TIME` before it was set to 0, if it had one.
    user_time: Option<u32>,
    /// Whether the window was made unfocusable (so the window manager does not focus it on the pen's
    /// press), and its `WM_HINTS` and `WM_PROTOCOLS` before that (None where it had none).
    locked: bool,
    hints: Option<Vec<u32>>,
    protocols: Option<Vec<u32>>,
}

fn id_text(id: Option<u32>) -> String {
    id.map_or("-".to_string(), |id| id.to_string())
}

fn id_of(text: &str) -> Option<Option<u32>> {
    if text == "-" { Some(None) } else { text.parse().ok().map(Some) }
}

fn list_text(list: &Option<Vec<u32>>) -> String {
    match list {
        None => "-".into(),
        Some(v) if v.is_empty() => "empty".into(),
        Some(v) => v.iter().map(u32::to_string).collect::<Vec<_>>().join(";"),
    }
}

fn list_of(text: &str) -> Option<Option<Vec<u32>>> {
    match text {
        "-" => Some(None),
        "empty" => Some(Some(Vec::new())),
        list => list.split(';').map(|n| n.parse().ok()).collect::<Option<Vec<u32>>>().map(Some),
    }
}

fn shape_text(shape: &Option<Vec<Rect>>) -> String {
    match shape {
        None => "-".into(),
        Some(rects) if rects.is_empty() => "empty".into(),
        Some(rects) => rects.iter().map(|r| format!("{},{},{},{}", r.0, r.1, r.2, r.3)).collect::<Vec<_>>().join(";"),
    }
}

fn shape_of(text: &str) -> Option<Option<Vec<Rect>>> {
    match text {
        "-" => Some(None),
        "empty" => Some(Some(Vec::new())),
        list => {
            let mut rects = Vec::new();
            for part in list.split(';') {
                let n: Vec<&str> = part.split(',').collect();
                let [a, b, c, d] = n[..] else { return None };
                rects.push((a.parse().ok()?, b.parse().ok()?, c.parse().ok()?, d.parse().ok()?));
            }
            Some(Some(rects))
        }
    }
}

impl Saved {
    fn to_line(&self) -> String {
        format!(
            "frame={} client={} above={} below={} iconic={} user_time={} bounding={} input={} locked={} hints={} protocols={}",
            self.frame,
            self.client,
            id_text(self.above),
            id_text(self.below),
            u8::from(self.iconic),
            id_text(self.user_time),
            shape_text(&self.bounding),
            shape_text(&self.input),
            u8::from(self.locked),
            list_text(&self.hints),
            list_text(&self.protocols)
        )
    }

    fn from_line(line: &str) -> Option<Saved> {
        let get = |key: &str| line.split_whitespace().find_map(|w| w.strip_prefix(key)?.strip_prefix('='));
        Some(Saved {
            frame: get("frame")?.parse().ok()?,
            client: get("client")?.parse().ok()?,
            above: id_of(get("above")?)?,
            below: id_of(get("below")?)?,
            iconic: get("iconic")? == "1",
            user_time: id_of(get("user_time")?)?,
            bounding: shape_of(get("bounding")?)?,
            input: shape_of(get("input")?)?,
            locked: get("locked")? == "1",
            hints: list_of(get("hints")?)?,
            protocols: list_of(get("protocols")?)?,
        })
    }
}

/// The windows that were above and below `frame` in the stack (bottom to top), skipping any that
/// `keep` refuses (the pen's own cursor windows, which come and go).
fn neighbours(order: &[u32], frame: u32, keep: &dyn Fn(u32) -> bool) -> (Option<u32>, Option<u32>) {
    let Some(at) = order.iter().position(|w| *w == frame) else { return (None, None) };
    let above = order[at + 1..].iter().copied().find(|w| keep(*w));
    let below = order[..at].iter().rev().copied().find(|w| keep(*w));
    (above, below)
}

/// Whether `lower` is under `upper` in the stack.
fn is_below(order: &[u32], lower: u32, upper: u32) -> bool {
    match (order.iter().position(|w| *w == lower), order.iter().position(|w| *w == upper)) {
        (Some(a), Some(b)) => a < b,
        _ => false,
    }
}

/// The hole for a pen at `centre`, in the frame's own coordinates; `origin` is the frame's inner
/// top left on the screen and `border` its border width (the bounding shape counts from outside it).
fn pinhole(centre: (i32, i32), origin: (i32, i32), border: i32) -> (Rectangle, Rectangle) {
    let half = PINHOLE / 2;
    let make = |extra: i32| Rectangle {
        x: (centre.0 - half - origin.0 + extra).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        y: (centre.1 - half - origin.1 + extra).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        width: PINHOLE as u16,
        height: PINHOLE as u16,
    };
    (make(border), make(0))
}

/// Whether the pen has left the middle of the hole and the hole should follow it.
fn should_follow(hole: (i32, i32), pen: (i32, i32)) -> bool {
    (pen.0 - hole.0).abs() > FOLLOW_AFTER || (pen.1 - hole.1).abs() > FOLLOW_AFTER
}

/// A shape that is only the window's own rectangle is no shape at all.
fn is_whole(rects: &[Rectangle], width: u16, height: u16) -> bool {
    matches!(rects, [r] if r.x == 0 && r.y == 0 && r.width == width && r.height == height)
}

/// Where a window above the frame is, as screen rectangles: what shows of it, and where it takes
/// the pointer (a cursor drawn over the screen takes it nowhere).
#[derive(Debug, Default, Clone, PartialEq)]
struct Above {
    bounding: Vec<(i32, i32, i32, i32)>,
    input: Vec<(i32, i32, i32, i32)>,
}

fn holds(rects: &[(i32, i32, i32, i32)], (px, py): (i32, i32)) -> bool {
    rects.iter().any(|&(left, top, width, height)| px >= left && py >= top && px < left + width && py < top + height)
}

/// Whether a press at `point` would go to one of the windows above instead of the frame.
fn taken(above: &[Above], point: (i32, i32)) -> bool {
    above.iter().any(|w| holds(&w.bounding, point) && holds(&w.input, point))
}

/// Every shown window above `frame` in the stack that is not `client`'s own (a dialog or menu of
/// its: a press there is a press in the app). One whose shape cannot be read counts whole. `None`
/// when the stack could not be read, or the frame is not in it.
fn windows_above(x: &X, frame: u32, client: u32) -> Option<Vec<Above>> {
    let order = root_order(x);
    let at = order.iter().position(|w| *w == frame)?;
    let mut out = Vec::new();
    for &window in &order[at + 1..] {
        if !viewable(x, window) || super::counts_as(x, client, window) {
            continue;
        }
        let Some(g) = x.conn.get_geometry(window).ok().and_then(|c| c.reply().ok()) else { continue };
        let border = g.border_width as i32;
        let origin = (g.x as i32 + border, g.y as i32 + border);
        let whole = vec![(g.x as i32, g.y as i32, g.width as i32 + 2 * border, g.height as i32 + 2 * border)];
        let shape = |kind: SK| {
            x.conn
                .shape_get_rectangles(window, kind)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.rectangles.iter().map(|r| (origin.0 + r.x as i32, origin.1 + r.y as i32, r.width as i32, r.height as i32)).collect::<Vec<_>>())
                .unwrap_or_else(|| whole.clone())
        };
        out.push(Above { bounding: shape(SK::BOUNDING), input: shape(SK::INPUT) });
    }
    Some(out)
}

fn root_order(x: &X) -> Vec<u32> {
    x.conn.query_tree(x.root).ok().and_then(|c| c.reply().ok()).map(|t| t.children).unwrap_or_default()
}

fn managed(x: &X, window: u32) -> bool {
    x.conn.get_window_attributes(window).ok().and_then(|c| c.reply().ok()).is_some_and(|a| !a.override_redirect)
}

fn viewable(x: &X, window: u32) -> bool {
    x.conn.get_window_attributes(window).ok().and_then(|c| c.reply().ok()).is_some_and(|a| a.map_state == xproto::MapState::VIEWABLE)
}

fn wait_for(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    loop {
        if done() {
            return true;
        }
        if started.elapsed() >= limit {
            return false;
        }
        thread::sleep(POLL);
    }
}

/// The application window inside a window manager frame (the frame itself with no window manager).
fn client_of(x: &X, frame: u32) -> Option<u32> {
    if !x.numbers(frame, "WM_STATE", x.atom("WM_STATE")).is_empty() {
        return Some(frame);
    }
    x.numbers(x.root, "_NET_CLIENT_LIST", AtomEnum::WINDOW.into()).into_iter().find(|client| wm_frame(x, *client) == frame)
}

/// Move `frame` to the top (no sibling) or just under/over `sibling`, by the window manager's
/// restack request first (source 2, so it never takes focus), then by asking the X server directly,
/// and report whether `done` then holds.
fn restack(x: &X, frame: u32, sibling: Option<u32>, below: bool, done: &dyn Fn(&X) -> bool) -> bool {
    if x.has_wm() && x.supports("_NET_RESTACK_WINDOW") {
        let client = client_of(x, frame).unwrap_or(frame);
        let sibling_client = sibling.map(|s| client_of(x, s).unwrap_or(s)).unwrap_or(0);
        let _ = x.message(client, "_NET_RESTACK_WINDOW", [2, sibling_client, u32::from(below), 0, 0]);
        if wait_for(STACK_WAIT, || done(x)) {
            return true;
        }
    }
    // The plain restack request on the application window, as XRaiseWindow sends it.
    if let Some(client) = client_of(x, frame).filter(|client| *client != frame) {
        let mut aux = ConfigureWindowAux::new().stack_mode(if below { StackMode::BELOW } else { StackMode::ABOVE });
        if let Some(sibling) = sibling.and_then(|s| client_of(x, s)) {
            aux = aux.sibling(sibling);
        }
        let _ = x.conn.configure_window(client, &aux);
        let _ = x.conn.flush();
        if wait_for(STACK_WAIT, || done(x)) {
            return true;
        }
    }
    let mut aux = ConfigureWindowAux::new().stack_mode(if below { StackMode::BELOW } else { StackMode::ABOVE });
    if let Some(sibling) = sibling {
        aux = aux.sibling(sibling);
    }
    let _ = x.conn.configure_window(frame, &aux);
    let _ = x.conn.flush();
    wait_for(STACK_WAIT, || done(x))
}

fn read_shape(x: &X, frame: u32, kind: SK) -> Result<Option<Vec<Rect>>, String> {
    let geometry = x.conn.get_geometry(frame).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
    let rects = x.conn.shape_get_rectangles(frame, kind).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.rectangles;
    let shaped = if kind == SK::BOUNDING {
        x.conn.shape_query_extents(frame).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.bounding_shaped
    } else {
        !is_whole(&rects, geometry.width, geometry.height)
    };
    Ok(shaped.then(|| rects.iter().map(|r| (r.x, r.y, r.width, r.height)).collect()))
}

fn restore_shape(x: &X, frame: u32, kind: SK, shape: &Option<Vec<Rect>>) {
    match shape {
        None => {
            let _ = x.conn.shape_mask(SO::SET, kind, frame, 0, 0, x11rb::NONE);
        }
        Some(rects) => {
            let rects: Vec<Rectangle> = rects.iter().map(|r| Rectangle { x: r.0, y: r.1, width: r.2, height: r.3 }).collect();
            let _ = x.conn.shape_rectangles(SO::SET, kind, ClipOrdering::UNSORTED, frame, 0, 0, &rects);
        }
    }
}

fn set_pinhole(x: &X, frame: u32, origin: (i32, i32), border: i32, centre: (i32, i32)) {
    let (bounding, input) = pinhole(centre, origin, border);
    let _ = x.conn.shape_rectangles(SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, frame, 0, 0, &[bounding]);
    let _ = x.conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, frame, 0, 0, &[input]);
    let _ = x.conn.flush();
}

fn frame_origin(x: &X, frame: u32) -> Result<((i32, i32), i32), String> {
    let g = x.conn.get_geometry(frame).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
    let border = g.border_width as i32;
    Ok(((g.x as i32 + border, g.y as i32 + border), border))
}

fn set_user_time(x: &X, client: u32, time: Option<u32>) {
    let atom = x.atom("_NET_WM_USER_TIME");
    match time {
        Some(t) => {
            let _ = x.conn.change_property(PropMode::REPLACE, client, atom, AtomEnum::CARDINAL, 32, 1, &t.to_ne_bytes());
        }
        None => {
            let _ = x.conn.delete_property(client, atom);
        }
    }
    let _ = x.conn.flush();
}

fn property_words(x: &X, window: u32, name: &'static str) -> Option<Vec<u32>> {
    let atom = x.atom(name);
    let reply = x.conn.get_property(false, window, atom, AtomEnum::ANY, 0, 256).ok()?.reply().ok()?;
    if reply.type_ == 0 {
        return None;
    }
    reply.value32().map(|v| v.collect())
}

fn set_words(x: &X, window: u32, name: &'static str, kind: u32, words: Option<&[u32]>) {
    let atom = x.atom(name);
    match words {
        Some(words) => {
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
            let _ = x.conn.change_property(PropMode::REPLACE, window, atom, kind, 32, words.len() as u32, &bytes);
        }
        None => {
            let _ = x.conn.delete_property(window, atom);
        }
    }
}

/// Make the window refuse the keyboard (`WM_HINTS` input off, no `WM_TAKE_FOCUS`), so the window
/// manager does not focus it when the pen presses in it. Its real hints are in `saved`.
fn lock_focus(x: &X, saved: &Saved) {
    let hints_atom = x.atom("WM_HINTS");
    let mut hints = saved.hints.clone().unwrap_or_default();
    hints.resize(9, 0);
    hints[0] |= 1; // InputHint
    hints[1] = 0;
    set_words(x, saved.client, "WM_HINTS", hints_atom, Some(&hints));
    if let Some(protocols) = &saved.protocols {
        let take = x.atom("WM_TAKE_FOCUS");
        let kept: Vec<u32> = protocols.iter().copied().filter(|a| *a != take).collect();
        set_words(x, saved.client, "WM_PROTOCOLS", AtomEnum::ATOM.into(), Some(&kept));
    }
    let _ = x.conn.flush();
}

fn unlock_focus(x: &X, saved: &Saved) {
    set_words(x, saved.client, "WM_HINTS", x.atom("WM_HINTS"), saved.hints.as_deref());
    set_words(x, saved.client, "WM_PROTOCOLS", AtomEnum::ATOM.into(), saved.protocols.as_deref());
    let _ = x.conn.flush();
}

/// Wait until the window manager's own animation (openbox slides a window out of and into its
/// icon) has stopped moving the frame: its place is only meaningful then.
fn settle_frame(x: &X, frame: u32) {
    let geometry = || x.conn.get_geometry(frame).ok().and_then(|c| c.reply().ok()).map(|g| (g.x, g.y, g.width, g.height));
    let mut last = geometry();
    let started = Instant::now();
    let mut steady = 0;
    while started.elapsed() < Duration::from_millis(1200) && steady < 3 {
        thread::sleep(Duration::from_millis(50));
        let now = geometry();
        steady = if now == last { steady + 1 } else { 0 };
        last = now;
    }
}

/// Put back what `saved` says was changed: the place in the stack first (so the whole window never
/// shows on top), then the minimized state, then the shapes.
fn restore(saved: &Saved) {
    let Ok(x) = x() else { return };
    if x.conn.get_geometry(saved.frame).ok().and_then(|c| c.reply().ok()).is_none() {
        return;
    }
    let frame = saved.frame;
    let order = root_order(x);
    if let Some(above) = saved.above.filter(|a| order.contains(a)) {
        restack(x, frame, Some(above), true, &|x| is_below(&root_order(x), frame, above));
    } else if let Some(below) = saved.below.filter(|b| order.contains(b)) {
        restack(x, frame, Some(below), false, &|x| is_below(&root_order(x), below, frame));
    }
    if saved.iconic {
        let _ = x.message(saved.client, "WM_CHANGE_STATE", [3, 0, 0, 0, 0]);
        wait_for(MAP_WAIT, || !viewable(x, saved.client));
        settle_frame(x, frame);
        set_user_time(x, saved.client, saved.user_time);
    }
    restore_shape(x, frame, SK::BOUNDING, &saved.bounding);
    restore_shape(x, frame, SK::INPUT, &saved.input);
    if saved.locked {
        unlock_focus(x, saved);
    }
    let _ = x.conn.flush();
}

fn record_path() -> std::path::PathBuf {
    crate::shot::home().join("ghost-x11.txt")
}

fn remember(saved: &Saved) {
    let path = record_path();
    if let Some(folder) = path.parent() {
        let _ = fs::create_dir_all(folder);
    }
    let _ = fs::write(path, saved.to_line() + "\n");
}

fn forget() {
    let _ = fs::remove_file(record_path());
}

/// After a crash in the middle of a stroke: put the window back where the record says it was.
pub fn recover() {
    let Ok(text) = fs::read_to_string(record_path()) else { return };
    for line in text.lines().filter_map(Saved::from_line) {
        restore(&line);
    }
    forget();
}

/// Whether a window with this `_NET_WM_DESKTOP` is on a workspace other than the one shown
/// (`u32::MAX` is a window on all of them).
fn elsewhere(window_desktop: Option<u32>, current: Option<u32>) -> bool {
    matches!((window_desktop, current), (Some(w), Some(c)) if w != c && w != u32::MAX)
}

/// Whether a window is on another workspace and not shown: not minimized, and not something to
/// show here. One that is shown is not: with a workspace for each monitor (i3, xmonad, awesome)
/// the current one is only the one with the keyboard, and a window on another monitor's is as
/// much on the screen as any.
pub fn on_other_desktop(window: u32) -> bool {
    let Ok(x) = x() else { return false };
    if viewable(x, window) {
        return false;
    }
    let desktop = x.numbers(window, "_NET_WM_DESKTOP", AtomEnum::CARDINAL.into()).first().copied();
    let current = x.numbers(x.root, "_NET_CURRENT_DESKTOP", AtomEnum::CARDINAL.into()).first().copied();
    elsewhere(desktop, current)
}

/// Whether a window is minimized (or otherwise not shown by its window manager) on the workspace
/// shown. A window on another workspace is not: showing it and minimizing it "again" after would
/// leave it minimized there.
pub fn is_minimized(window: u32) -> bool {
    let Ok(x) = x() else { return false };
    if on_other_desktop(window) {
        return false;
    }
    if x.numbers(window, "_NET_WM_STATE", AtomEnum::ATOM.into()).contains(&x.atom("_NET_WM_STATE_HIDDEN")) {
        return true;
    }
    if x.numbers(window, "WM_STATE", x.atom("WM_STATE")).first() == Some(&3) {
        return true;
    }
    x.conn.get_window_attributes(window).ok().and_then(|c| c.reply().ok()).is_some_and(|a| a.map_state != xproto::MapState::VIEWABLE)
}

/// The ghost pen at work in one window. Dropping it puts the window back.
pub struct Ghost {
    saved: Saved,
    origin: (i32, i32),
    border: i32,
    hole: (i32, i32),
    minimized: bool,
}

impl Ghost {
    /// Show `window` to the pen at the pen point only: covered (raised, with a pinhole) or minimized
    /// (shown behind the person's window without focus, with a pinhole). `presses` are the points
    /// the pen will press at (the start of each stroke), the first of them first: the window has to
    /// be the one that takes a press at every one of them, or another window would get it. Errs,
    /// with everything put back, when the window manager would not do it.
    pub fn begin(window: u32, presses: &[(i32, i32)], minimized: bool) -> Result<Ghost, String> {
        let Some(&first) = presses.first() else { return Err("nowhere to point".into()) };
        let x = x()?;
        if x.conn.extension_information(x11rb::protocol::shape::X11_EXTENSION_NAME).ok().flatten().is_none() {
            return Err("this X server has no Shape extension".into());
        }
        let frame = wm_frame(x, window);
        let (above, below) = neighbours(&root_order(x), frame, &|w| managed(x, w));
        let saved = Saved {
            frame,
            client: window,
            above,
            below,
            bounding: read_shape(x, frame, SK::BOUNDING)?,
            input: read_shape(x, frame, SK::INPUT)?,
            iconic: minimized,
            user_time: minimized.then(|| x.numbers(window, "_NET_WM_USER_TIME", AtomEnum::CARDINAL.into()).first().copied()).flatten(),
            locked: true,
            hints: property_words(x, window, "WM_HINTS"),
            protocols: property_words(x, window, "WM_PROTOCOLS"),
        };
        let (origin, border) = frame_origin(x, frame)?;
        remember(&saved);
        lock_focus(x, &saved);
        thread::sleep(Duration::from_millis(40));
        // From here on dropping it puts everything back, whichever step fails.
        let mut ghost = Ghost { saved, origin, border, hole: first, minimized };
        set_pinhole(x, frame, origin, border, first);
        if minimized {
            ghost.show_minimized(x)?;
        }
        // The first point is asked of the X server with the hole there. The hole is not at the
        // others yet, so they are checked against what is above the frame in the stack: a stroke
        // that starts under a window still above it would press in that window. Where the stack
        // cannot be read, nothing is known about them, and that is not clear.
        let later = &presses[1..];
        let clear = |x: &X| {
            shows_at(window, first.0, first.1)
                && (later.is_empty() || windows_above(x, frame, window).is_some_and(|above| later.iter().all(|p| !taken(&above, *p))))
        };
        if !clear(x) {
            restack(x, frame, None, false, &clear);
        }
        if !clear(x) {
            return Err("the window manager would not put the window under the pen at every point it presses".into());
        }
        Ok(ghost)
    }

    /// Show a minimized window without taking focus and put it behind the person's window.
    fn show_minimized(&mut self, x: &X) -> Result<(), String> {
        let (client, frame) = (self.saved.client, self.saved.frame);
        let active = front();
        // A user time of 0 asks the window manager not to focus the window when it is mapped.
        set_user_time(x, client, Some(0));
        // Ask the window manager to un-iconify (ICCCM NormalState): mapping the window itself makes some
        // window managers place it again as a new window. Without one (or if it does not answer) map it.
        if x.has_wm() {
            let _ = x.message(client, "WM_CHANGE_STATE", [1, 0, 0, 0, 0]);
        }
        if !x.has_wm() || !wait_for(Duration::from_millis(500), || viewable(x, client)) {
            x.conn.map_window(client).map_err(|e| e.to_string())?;
            let _ = x.conn.flush();
        }
        settle_frame(x, frame);
        if !wait_for(MAP_WAIT, || viewable(x, client)) {
            return Err("the window manager would not show the minimized window".into());
        }
        if let Some(active) = active {
            let active_frame = wm_frame(x, active);
            if active_frame != frame {
                restack(x, frame, Some(active_frame), true, &|x| is_below(&root_order(x), frame, active_frame));
            }
            if front() != Some(active) {
                let _ = activate(active);
                wait_for(Duration::from_millis(200), || front() == Some(active));
            }
        }
        // The window manager may have placed the frame again.
        if let Ok((origin, border)) = frame_origin(x, frame) {
            (self.origin, self.border) = (origin, border);
            set_pinhole(x, frame, origin, border, self.hole);
        }
        Ok(())
    }

    /// Move the hole to follow the pen: call it before the pen moves to `(px, py)`.
    pub fn follow(&mut self, px: i32, py: i32) {
        if !should_follow(self.hole, (px, py)) {
            return;
        }
        self.hole = (px, py);
        if let Ok(x) = x() {
            set_pinhole(x, self.saved.frame, self.origin, self.border, self.hole);
        }
    }

    /// What a reply says about how the window was shown.
    pub fn label(&self) -> &'static str {
        if self.minimized {
            "own pointer (ghost pen: the minimized window was shown only at the pen point)"
        } else {
            "own pointer (ghost pen: the window was covered, shown only at the pen point)"
        }
    }
}

impl Drop for Ghost {
    fn drop(&mut self) {
        restore(&self.saved);
        forget();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_is_taken_only_where_a_window_above_both_shows_and_takes_the_pointer() {
        let cover = Above { bounding: vec![(100, 100, 200, 200)], input: vec![(100, 100, 200, 200)] };
        // The agents' cursor: drawn there, but it takes the pointer nowhere.
        let cursor = Above { bounding: vec![(40, 40, 20, 20)], input: Vec::new() };
        let above = [cover, cursor];
        assert!(taken(&above, (150, 150)));
        assert!(taken(&above, (100, 100)));
        assert!(!taken(&above, (300, 300)), "the far edge is outside");
        assert!(!taken(&above, (50, 50)), "under the cursor the press goes through");
        assert!(!taken(&above, (10, 10)));
        assert!(!taken(&[], (150, 150)));
        // Shaped smaller than where it would take input: only the part that exists counts.
        let shaped = Above { bounding: vec![(0, 0, 10, 10)], input: vec![(0, 0, 500, 500)] };
        assert!(taken(std::slice::from_ref(&shaped), (5, 5)));
        assert!(!taken(&[shaped], (50, 50)));
    }

    #[test]
    fn a_window_on_another_workspace_is_elsewhere_not_minimized() {
        assert!(elsewhere(Some(1), Some(0)));
        assert!(!elsewhere(Some(0), Some(0)));
        assert!(!elsewhere(Some(u32::MAX), Some(0)), "on every workspace");
        assert!(!elsewhere(None, Some(0)));
        assert!(!elsewhere(Some(1), None));
    }

    #[test]
    fn a_record_survives_the_file() {
        let saved = Saved {
            frame: 12,
            client: 13,
            above: Some(14),
            below: None,
            bounding: Some(vec![(0, 0, 10, 10), (-2, 3, 4, 5)]),
            input: Some(Vec::new()),
            iconic: true,
            user_time: Some(77),
            locked: true,
            hints: Some(vec![1, 0, 3]),
            protocols: Some(Vec::new()),
        };
        assert_eq!(Saved::from_line(&saved.to_line()), Some(saved));
        let plain = Saved { frame: 1, client: 2, ..Saved::default() };
        assert_eq!(Saved::from_line(&plain.to_line()), Some(plain));
        assert_eq!(Saved::from_line("frame=1 client=x"), None);
        assert_eq!(Saved::from_line(""), None);
    }

    #[test]
    fn neighbours_skip_windows_that_come_and_go() {
        let order = [1, 2, 3, 4, 5];
        assert_eq!(neighbours(&order, 3, &|_| true), (Some(4), Some(2)));
        assert_eq!(neighbours(&order, 3, &|w| w != 4 && w != 2), (Some(5), Some(1)));
        assert_eq!(neighbours(&order, 5, &|_| true), (None, Some(4)));
        assert_eq!(neighbours(&order, 1, &|_| true), (Some(2), None));
        assert_eq!(neighbours(&order, 9, &|_| true), (None, None));
    }

    #[test]
    fn below_means_earlier_in_the_stack() {
        let order = [1, 2, 3];
        assert!(is_below(&order, 1, 3));
        assert!(!is_below(&order, 3, 1));
        assert!(!is_below(&order, 1, 9));
    }

    #[test]
    fn the_hole_surrounds_the_pen_in_frame_coordinates() {
        let (bounding, input) = pinhole((100, 60), (90, 40), 0);
        assert_eq!((input.x, input.y, input.width, input.height), (6, 16, 9, 9));
        assert_eq!((bounding.x, bounding.y, bounding.width, bounding.height), (input.x, input.y, input.width, input.height));
        // A border moves only the bounding shape, which counts from outside it.
        let (bounding, input) = pinhole((100, 60), (92, 42), 2);
        assert_eq!((input.x, input.y), (4, 14));
        assert_eq!((bounding.x, bounding.y), (6, 16));
        // The pen is inside the hole it is given.
        assert!(input.x as i32 <= 100 - 92 && 100 - 92 < input.x as i32 + 9);
    }

    #[test]
    fn the_hole_follows_only_when_the_pen_leaves_its_middle() {
        assert!(!should_follow((50, 50), (52, 48)));
        assert!(should_follow((50, 50), (53, 50)));
        assert!(should_follow((50, 50), (50, 47)));
    }

    #[test]
    fn a_whole_rectangle_is_no_shape() {
        let whole = Rectangle { x: 0, y: 0, width: 30, height: 20 };
        assert!(is_whole(&[whole], 30, 20));
        assert!(!is_whole(&[whole], 31, 20));
        assert!(!is_whole(&[whole, whole], 30, 20));
        assert!(!is_whole(&[], 30, 20));
    }
}
