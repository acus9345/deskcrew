// Drives real Linux GTK 3 and Qt windows on X11/Xvfb and headless Wayland, so it only runs when asked:
//   cargo test --release --locked --test linux_desktop linux_x11_desktop -- --ignored --nocapture
//   cargo test --release --locked --test linux_desktop linux_wayland_headless -- --ignored --nocapture
// Every window it touches is a throwaway it opened itself.
#![cfg(target_os = "linux")]

mod common;

use common::{Report, Runner, ThrowawayWindow, WorkDir, picture, ref_of, shot_path, test_script, write_solid_png};
use std::{
    env,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, Window as XWindow},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

const YELLOW_PAD: (u8, u8, u8) = (250, 240, 0);
const INK_BLUE: (u8, u8, u8) = (16, 32, 144);
const MARK_RED: (u8, u8, u8) = (220, 0, 0);

struct X11Probe {
    conn: RustConnection,
    root: XWindow,
    screen: usize,
}

impl X11Probe {
    fn connect() -> Result<Self, String> {
        let (conn, screen) = x11rb::connect(None).map_err(|e| format!("could not connect to X11 display: {e}"))?;
        let root = conn.setup().roots[screen].root;
        Ok(Self { conn, root, screen })
    }

    fn atom(&self, name: &str) -> u32 {
        self.conn
            .intern_atom(false, name.as_bytes())
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |r| r.atom)
    }

    fn pointer(&self) -> (i32, i32) {
        self.conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or((0, 0), |r| (r.root_x as i32, r.root_y as i32))
    }

    fn move_pointer(&self, x: i32, y: i32) {
        let _ = self.conn.xtest_fake_input(
            x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            self.root,
            x as i16,
            y as i16,
            0,
        );
        let _ = self.conn.flush();
        thread::sleep(Duration::from_millis(40));
    }

    fn active_window(&self) -> Option<u32> {
        let prop = self
            .conn
            .get_property(false, self.root, self.atom("_NET_ACTIVE_WINDOW"), AtomEnum::WINDOW, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok());
        if let Some(reply) = prop
            && let Some(active) = reply.value32().and_then(|mut v| v.next())
            && active != 0
        {
            return Some(active);
        }
        let focus = self.conn.get_input_focus().ok()?.reply().ok()?.focus;
        (focus > 1).then_some(focus)
    }

    fn pointer_and_focus(&self) -> ((i32, i32), Option<u32>) {
        (self.pointer(), self.active_window())
    }

    fn same_client(&self, a: u32, b: u32) -> bool {
        let mask = self.conn.setup().resource_id_mask;
        a == b || (a > 0 && b > 0 && mask != 0 && (a & !mask) == (b & !mask))
    }

    fn has_compositor(&self) -> bool {
        let cm = self.atom(&format!("_NET_WM_CM_S{}", self.screen));
        self.conn
            .get_selection_owner(cm)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.owner != x11rb::NONE)
    }

    fn window_title(&self, win: u32) -> String {
        let utf8 = self.atom("UTF8_STRING");
        let net_name = self.atom("_NET_WM_NAME");
        for (prop, kind) in [(net_name, utf8), (AtomEnum::WM_NAME.into(), AtomEnum::STRING.into())] {
            if let Some(reply) = self.conn.get_property(false, win, prop, kind, 0, 1024).ok().and_then(|c| c.reply().ok())
                && reply.type_ != 0
            {
                let text = String::from_utf8_lossy(&reply.value).trim_end_matches('\0').to_string();
                if !text.is_empty() {
                    return text;
                }
            }
        }
        String::new()
    }

    fn find_window_by_title(&self, title: &str) -> Option<u32> {
        let list_atom = self.atom("_NET_CLIENT_LIST");
        if let Some(reply) = self.conn.get_property(false, self.root, list_atom, AtomEnum::WINDOW, 0, 256).ok().and_then(|c| c.reply().ok())
            && let Some(ids) = reply.value32()
        {
            for id in ids {
                if self.window_title(id) == title {
                    return Some(id);
                }
            }
        }
        if let Some(tree) = self.conn.query_tree(self.root).ok().and_then(|c| c.reply().ok()) {
            for id in tree.children {
                if self.window_title(id) == title {
                    return Some(id);
                }
            }
        }
        None
    }

    /// Simulate the person switching focus to `win` via EWMH `_NET_ACTIVE_WINDOW` (source=1,
    /// application/user switch), falling back to `set_input_focus` without a WM.
    fn switch_focus_as_person(&self, win: u32) {
        let active = self.atom("_NET_ACTIVE_WINDOW");
        let ev = ClientMessageEvent::new(32, win, active, [1, 0, 0, 0, 0]);
        let _ = self.conn.send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev);
        let _ = self.conn.set_input_focus(x11rb::protocol::xproto::InputFocus::PARENT, win, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
        thread::sleep(Duration::from_millis(120));
    }

    /// Minimize `win` the way its own title bar button does.
    fn minimize_as_person(&self, win: u32) {
        const ICONIC: u32 = 3;
        let ev = ClientMessageEvent::new(32, win, self.atom("WM_CHANGE_STATE"), [ICONIC, 0, 0, 0, 0]);
        let _ = self.conn.send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev);
        let _ = self.conn.flush();
    }

    /// The window manager's frame of `win` (the child of the root it sits in).
    fn frame_of(&self, win: u32) -> u32 {
        let mut at = win;
        for _ in 0..8 {
            let Some(tree) = self.conn.query_tree(at).ok().and_then(|c| c.reply().ok()) else { return at };
            if tree.parent == self.root || tree.parent == x11rb::NONE {
                return at;
            }
            at = tree.parent;
        }
        at
    }

    /// Whether `upper`'s frame is above `lower`'s in the stack.
    fn is_above(&self, upper: u32, lower: u32) -> bool {
        let Some(tree) = self.conn.query_tree(self.root).ok().and_then(|c| c.reply().ok()) else { return false };
        let (u, l) = (self.frame_of(upper), self.frame_of(lower));
        match (tree.children.iter().position(|w| *w == u), tree.children.iter().position(|w| *w == l)) {
            (Some(a), Some(b)) => a > b,
            _ => false,
        }
    }

    /// Whether the window's frame has a bounding shape of its own.
    fn is_shaped(&self, win: u32) -> bool {
        use x11rb::protocol::shape::ConnectionExt as _;
        let frame = self.frame_of(win);
        self.conn
            .shape_query_extents(frame)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.bounding_shaped)
    }

    fn is_iconic(&self, win: u32) -> bool {
        let state = self.atom("WM_STATE");
        let wm_state = self
            .conn
            .get_property(false, win, state, state, 0, 2)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()));
        let hidden = self.atom("_NET_WM_STATE_HIDDEN");
        let net = self
            .conn
            .get_property(false, win, self.atom("_NET_WM_STATE"), AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|mut v| v.any(|a| a == hidden)))
            .unwrap_or(false);
        wm_state == Some(3) || net
    }

    /// Press and release Ctrl+Alt+Esc through XTest so deskcrew's stop watcher sees it.
    fn press_stop_hotkey(&self) -> bool {
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let Some(map) = self.conn.get_keyboard_mapping(min, max - min + 1).ok().and_then(|c| c.reply().ok()) else {
            return false;
        };
        let per = (map.keysyms_per_keycode as usize).max(1);
        let find = |sym: u32| -> Option<u8> {
            map.keysyms
                .chunks(per)
                .enumerate()
                .find(|(_, row)| row.iter().take(2).any(|s| *s == sym))
                .map(|(i, _)| min + i as u8)
        };
        let (Some(ctrl), Some(alt), Some(esc)) = (find(0xffe3), find(0xffe9), find(0xff1b)) else {
            return false;
        };
        let key = |down: bool, code: u8| {
            let kind = if down {
                x11rb::protocol::xproto::KEY_PRESS_EVENT
            } else {
                x11rb::protocol::xproto::KEY_RELEASE_EVENT
            };
            let _ = self.conn.xtest_fake_input(kind, code, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0);
        };
        key(true, ctrl);
        key(true, alt);
        key(true, esc);
        let _ = self.conn.flush();
        // Hold briefly so the 50ms stop-watcher polling loop reliably observes all three keys down.
        thread::sleep(Duration::from_millis(140));
        key(false, esc);
        key(false, alt);
        key(false, ctrl);
        let _ = self.conn.flush();
        true
    }
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    done()
}

/// Where deskcrew writes what the ghost pen changed while it changes it.
fn ghost_record() -> std::path::PathBuf {
    env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".cache")))
        .unwrap_or_else(env::temp_dir)
        .join("deskcrew")
        .join("ghost-x11.txt")
}

fn uinput_writable() -> bool {
    ["/dev/uinput", "/dev/input/uinput"].iter().any(|p| std::fs::OpenOptions::new().write(true).open(p).is_ok())
}

fn open_gtk4_form(work: &Path, title: &str) -> Result<ThrowawayWindow, String> {
    let log = work.join(format!("{title}.log"));
    let mut cmd = Command::new("python3");
    cmd.arg(test_script("linux_gtk4_form.py"))
        .args(["--title", title])
        .arg("--log")
        .arg(&log)
        .env("GDK_BACKEND", "x11")
        .env("GTK_A11Y", "atspi")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ThrowawayWindow::try_spawn(cmd, log, "ready", Duration::from_secs(12))
}

fn command_exists(program: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {program} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

struct GtkOpts<'a> {
    x: i32,
    y: i32,
    cover_color: Option<&'a str>,
    ocr_banner: Option<&'a str>,
    notify_server: bool,
    wayland_only: bool,
}

fn open_gtk_form(work: &Path, title: &str, opts: GtkOpts<'_>) -> Result<ThrowawayWindow, String> {
    let log = work.join(format!("{title}.log"));
    let script = test_script("linux_gtk_form.py");
    let mut cmd = Command::new("python3");
    cmd.arg(&script)
        .args(["--title", title, "--x", &opts.x.to_string(), "--y", &opts.y.to_string()])
        .arg("--log")
        .arg(&log)
        .env("NO_AT_BRIDGE", "0")
        .env("GTK_A11Y", "atspi")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(color) = opts.cover_color {
        cmd.args(["--cover-color", color]);
    }
    if let Some(banner) = opts.ocr_banner {
        cmd.args(["--ocr-banner", banner]);
    }
    if opts.notify_server {
        cmd.arg("--notify-server");
    }
    if opts.wayland_only {
        cmd.env_remove("DISPLAY").env("GDK_BACKEND", "wayland");
    } else {
        cmd.env("GDK_BACKEND", "x11");
    }
    ThrowawayWindow::try_spawn(cmd, log, "ready", Duration::from_secs(12))
}

fn open_qt_form(
    work: &Path,
    title: &str,
    x: i32,
    y: i32,
    ocr_banner: Option<&str>,
    wayland_only: bool,
) -> Result<ThrowawayWindow, String> {
    let log = work.join(format!("{title}.log"));
    let script = test_script("linux_qt_form.py");
    let mut cmd = Command::new("python3");
    cmd.arg(&script)
        .args(["--title", title, "--x", &x.to_string(), "--y", &y.to_string()])
        .arg("--log")
        .arg(&log)
        .env("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1")
        .env("QT_ACCESSIBILITY", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(banner) = ocr_banner {
        cmd.args(["--ocr-banner", banner]);
    }
    if wayland_only {
        cmd.env_remove("DISPLAY").env("QT_QPA_PLATFORM", "wayland");
    } else {
        cmd.env("QT_QPA_PLATFORM", "xcb");
    }
    ThrowawayWindow::try_spawn(cmd, log, "ready", Duration::from_secs(12))
}

fn parse_down_coords(log: &str, button: &str) -> Vec<(i32, i32)> {
    let prefix = format!("down {button} ");
    log.lines()
        .filter_map(|line| {
            let rest = line.strip_prefix(&prefix)?;
            let (xs, ys) = rest.split_whitespace().next()?.split_once(',')?;
            Some((xs.parse().ok()?, ys.parse().ok()?))
        })
        .collect()
}

fn wait_for_window(runner: &Runner, agent: &str, title: &str, timeout: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < timeout {
        let (ok, list) = runner.run(agent, &["windows"]);
        if ok && list.contains(title) {
            return true;
        }
        thread::sleep(Duration::from_millis(120));
    }
    false
}

fn wait_for_see_contains(runner: &Runner, agent: &str, title: &str, needle: &str, timeout: Duration) -> (bool, String) {
    let started = Instant::now();
    let mut last = String::new();
    while started.elapsed() < timeout {
        let (ok, out) = runner.run(agent, &["see", title, "-f"]);
        if ok && out.contains(needle) {
            return (true, out);
        }
        last = out;
        thread::sleep(Duration::from_millis(150));
    }
    (false, last)
}

#[test]
#[ignore = "drives real Linux X11 windows under Xvfb"]
fn linux_x11_desktop() {
    assert!(
        env::var("DISPLAY").is_ok_and(|d| !d.is_empty()),
        "DISPLAY is not set: run inside Xvfb + dbus-run-session (e.g. Xvfb :99 & export DISPLAY=:99)"
    );
    let x11 = X11Probe::connect().expect("X11 display reachable");
    let work = WorkDir::new("deskcrew-linux-x11");
    let stamp = work.stamp().to_string();
    let runner = Runner::new();
    let dc = |agent: &str, args: &[&str]| runner.run(agent, args);
    let mut r = Report::new();

    // Clean start.
    let _ = dc("init", &["quit"]);
    thread::sleep(Duration::from_millis(250));

    // Preflight: neither DISPLAY nor WAYLAND_DISPLAY refuses cleanly.
    let no_disp = Runner::new().env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    let (ok, reply) = no_disp.run("init", &["windows"]);
    r.check("neither DISPLAY nor WAYLAND_DISPLAY refuses clearly", !ok && reply.contains("no X display"), &reply);

    // First command starts the service and activates org.a11y.Bus before GTK/Qt windows spawn.
    let started = Instant::now();
    let (ok, status_out) = dc("init", &["status"]);
    r.check(
        "first command starts the service quickly",
        ok && status_out.contains("running") && started.elapsed() < Duration::from_secs(5),
        format!("{} ms: {status_out}", started.elapsed().as_millis()),
    );
    let (ok, screens_out) = dc("init", &["screens"]);
    r.check("screens reports the primary display", ok && screens_out.contains("primary"), &screens_out);

    // Open GTK3 main form + solid blue covering window stacked directly over it.
    let title = format!("deskcrew-gtk-{stamp}");
    let cover_title = format!("deskcrew-cover-{stamp}");
    let form = open_gtk_form(
        work.path(),
        &title,
        GtkOpts { x: 140, y: 100, cover_color: None, ocr_banner: Some("ORBIT SIGNAL"), notify_server: true, wayland_only: false },
    )
    .expect("GTK3 main form opens");
    let cover = open_gtk_form(
        work.path(),
        &cover_title,
        GtkOpts { x: 140, y: 100, cover_color: Some("#0040c8"), ocr_banner: None, notify_server: false, wayland_only: false },
    )
    .expect("GTK3 cover window opens");

    let a = "Claude Code";
    let appeared = wait_for_window(&runner, a, &title, Duration::from_secs(6))
        && wait_for_window(&runner, a, &cover_title, Duration::from_secs(6));
    r.check("windows lists throwaway GTK3 main and cover windows", appeared, format!("{title}, {cover_title}"));

    // Place both windows identically so cover sits directly over form, then focus cover and park pointer.
    let _ = dc(a, &["place", "140,100,640,520", "-w", &title]);
    let _ = dc(a, &["place", "140,100,640,520", "-w", &cover_title]);
    let _ = dc(a, &["focus", &cover_title]);
    thread::sleep(Duration::from_millis(250));
    x11.move_pointer(12, 12);

    let unmoved = |action: &[&str]| -> (bool, String) {
        let before = x11.pointer_and_focus();
        let reply = dc(a, action);
        thread::sleep(Duration::from_millis(80));
        let after = x11.pointer_and_focus();
        let same = reply.0 && after == before;
        let detail = if same {
            reply.1
        } else {
            format!("ok={} {before:?} -> {after:?}: {}", reply.0, reply.1)
        };
        (same, detail)
    };

    // Reading: see, get, table, is, wait.
    let (ok, listing) = wait_for_see_contains(&runner, a, &title, "Alpha", Duration::from_secs(6));
    r.check("see reads controls from a covered GTK3 window", ok && listing.contains("Beta") && listing.contains("Field"), format!("{} chars", listing.len()));
    r.check("no scrollbar noise in a read", !listing.contains("scroll bar"), "");
    let alpha = ref_of(&listing, "\"Alpha\"");
    let beta = ref_of(&listing, "\"Beta\"");
    let (_, again) = dc(a, &["see"]);
    r.check("reading again with nothing changed says so", again == "no change", &again);
    let (_, full) = dc(a, &["see", "-f"]);
    r.check("-f gives the whole list back", full.contains("Alpha") && full.contains("Wrap"), format!("{} chars", full.len()));
    let (_, found) = dc(a, &["see", "--find", "wrap"]);
    r.check("--find narrows the list", found.lines().count() == 2 && found.contains("Wrap"), &found);
    let (ok_off, is_off) = dc(a, &["is", "Wrap", "off"]);
    let (ok_on, is_on) = dc(a, &["is", "Wrap", "on"]);
    r.check("is reports checkbox off/on state", ok_off && is_off == "yes" && ok_on && is_on == "no", format!("off={is_off} on={is_on}"));
    let (ok_en, is_en) = dc(a, &["is", "Alpha", "enabled"]);
    let (ok_dis, is_dis) = dc(a, &["is", "Locked", "disabled"]);
    r.check("is reports enabled/disabled state", ok_en && is_en == "yes" && ok_dis && is_dis == "yes", format!("en={is_en} dis={is_dis}"));
    let (ok, text) = dc(a, &["get", "Field"]);
    r.check("get returns a control's initial text", ok && text == "start", &text);
    let (ok, tbl) = dc(a, &["table", "Stock"]);
    r.check("table reads GTK3 rows and columns", ok && tbl.contains("3 rows, 2 columns") && tbl.contains("Plums\t30"), &tbl);
    let (ok, w_ms) = dc(a, &["wait", "60"]);
    r.check("wait N sleeps for milliseconds", ok && w_ms.contains("waited"), &w_ms);
    let (ok, w_miss) = dc(a, &["wait", "Never Appears XYZ", "--ms", "250"]);
    r.check("wait times out cleanly on missing text", !ok && w_miss.contains("timed out"), &w_miss);

    // Background actions on covered GTK3 window (cover stays focused, pointer stays at 12,12).
    let (same, reply) = unmoved(&["click", &alpha]);
    r.check("click reaches a covered GTK3 window without taking focus or pointer", same && form.wait_for("click Alpha"), &reply);
    r.check("click reply is only what changed", reply.lines().count() <= 4 && reply.contains("Pressed Alpha"), &reply);
    let (ok, found_wait) = dc(a, &["wait", "Pressed Alpha", "--ms", "1000"]);
    r.check("wait finds text immediately once present", ok && (found_wait.contains("found") || found_wait.contains("waited")), &found_wait);
    let (same, reply) = unmoved(&["click", "Beta"]);
    r.check("a control can be clicked by name in the background", same && form.wait_for("click Beta"), &reply);
    let (ok, reply) = dc(a, &["click", &alpha, &beta]);
    r.check(
        "several refs run as one command",
        ok && reply.starts_with("ok 2 steps") && form.wait_for_count("click Alpha", 2, Duration::from_secs(2)),
        &reply,
    );
    let (same, reply) = unmoved(&["do", "check Wrap; set Field 'hello there'; click Alpha"]);
    r.check(
        "do runs mixed steps with one reply in the background",
        same && reply.starts_with("ok 3 steps") && form.wait_for("wrap True") && form.wait_for("field hello there"),
        &reply,
    );
    let (ok, after_check) = dc(a, &["is", "Wrap", "on"]);
    r.check("is reflects checked state after check", ok && after_check == "yes", &after_check);
    let (ok, _) = dc(a, &["uncheck", "Wrap"]);
    let (ok2, after_uncheck) = dc(a, &["is", "Wrap", "off"]);
    r.check("uncheck clears checkbox in the background", ok && ok2 && after_uncheck == "yes", &after_uncheck);
    let (ok, reply) = dc(a, &["type", "Field", " world"]);
    let (_, got_field) = dc(a, &["get", "Field"]);
    r.check("type into named field appends via AT-SPI in background", ok && got_field == "hello there world", format!("{reply} -> {got_field}"));
    let (same, reply) = unmoved(&["select", "Colour", "Green"]);
    r.check("select picks a GTK3 dropdown entry in the background", same && form.wait_for("colour Green"), &reply);
    let (same, reply) = unmoved(&["scroll", "Rows", "down", "2"]);
    r.check("scroll moves GTK3 scroll bar in the background", same && reply.contains("scroll bar"), &reply);
    let (ok, reply) = dc(a, &["click", "Locked"]);
    r.check("a disabled button is refused", !ok && reply.contains("disabled"), &reply);

    // Menus: menu bar item + disabled menu entry.
    let (ok, reply) = dc(a, &["click", "File", "Save"]);
    r.check("a GTK3 menu bar opens and its item works", ok && form.wait_for("menu Save"), &reply);
    let _ = dc(a, &["click", "File"]);
    let (ok, reply) = dc(a, &["click", "Unavailable"]);
    let _ = dc(a, &["key", "esc"]);
    r.check("a greyed GTK3 menu entry is refused", !ok && reply.contains("disabled"), &reply);

    // Risky shortcuts refused without --force.
    let (ok, reply) = dc(a, &["key", "alt+f4", "--real"]);
    r.check("a risky shortcut (alt+f4) is refused", !ok && reply.contains("--force"), &reply);
    let (ok, reply) = dc(a, &["key", "ctrl+q"]);
    r.check("a risky shortcut (ctrl+q) is refused", !ok && reply.contains("--force"), &reply);

    // Stable refs across rebuild and vanish.
    let (ok, reply) = dc(a, &["click", "Rebuild"]);
    r.check("a rebuilt control keeps its ref", ok && form.wait_for("rebuilt") && !reply.contains(&format!("- {beta}")), &reply);
    let beta_before = form.count("click Beta");
    let (ok, reply) = dc(a, &["click", &beta]);
    r.check("the preserved ref still works after rebuild", ok && form.wait_for_count("click Beta", beta_before + 1, Duration::from_secs(2)), &reply);
    let (ok, reply) = dc(a, &["click", "Vanish"]);
    r.check("a control that disappears is reported", ok && form.wait_for("vanished") && reply.contains(&format!("- {beta}")), &reply);
    let (ok, reply) = dc(a, &["click", &beta]);
    r.check("a vanished ref says it is gone", !ok && reply.contains("gone"), &reply);

    // Modal dialog.
    let (ok, reply) = dc(a, &["click", "Dialog"]);
    r.check("a click opening a modal dialog returns without hanging", ok && form.wait_for("dialog open"), &reply);
    r.check("the modal dialog controls are reported", reply.contains("Are you sure") && reply.contains("button"), &reply);
    let ok_btn = ref_of(&reply, "button \"OK\"");
    let ok_target = if ok_btn.is_empty() { "OK" } else { ok_btn.as_str() };
    let (ok, reply) = dc(a, &["click", ok_target]);
    r.check("the modal dialog can be answered", ok && form.wait_for("dialog closed"), &reply);

    // Re-assert cover is on top and pointer is parked before covered-window shot & canvas tests.
    let _ = dc(a, &["focus", &cover_title]);
    thread::sleep(Duration::from_millis(200));
    x11.move_pointer(12, 12);

    // Shots on a covered window, unchanged dedup, --marks, --changed, and coordinate mapping.
    let (ok, shot_reply) = dc(a, &["shot", &title]);
    let shot_file = shot_path(&shot_reply).unwrap_or_default();
    r.check("a covered window can be pictured", ok && shot_reply.contains("scale") && !shot_file.is_empty(), &shot_reply);
    let (ok, unchanged) = dc(a, &["shot"]);
    r.check("the same picture is not produced twice", ok && unchanged == "unchanged", &unchanged);

    let full_pic = picture(&shot_file);
    let yellow_box = full_pic.find_color_bbox(YELLOW_PAD, 12);
    if x11.has_compositor() {
        r.check(
            "composited shot shows the covered window's yellow pad, not the blue cover",
            yellow_box.is_some(),
            format!("compositor=true yellow_box={yellow_box:?}"),
        );
    } else {
        r.skip("composited shot shows covered window", "no X11 compositor (_NET_WM_CM_S0) running");
    }

    let (ok, marks_reply) = dc(a, &["shot", "--marks"]);
    let marks_ok = ok
        && shot_path(&marks_reply)
            .map(|p| picture(&p).count_color(MARK_RED, 25) > 20)
            .unwrap_or(false);
    r.check("shot --marks overlays red control boxes", marks_ok, &marks_reply);

    let _ = dc(a, &["set", "Field", "tiny"]);
    let (ok, part_reply) = dc(a, &["shot", "--changed"]);
    r.check("shot --changed pictures only the changed region", ok && part_reply.contains("changed part"), &part_reply);

    // Take a fresh full shot for accurate x,y coordinate mapping into Pad.
    let (ok, full_shot_reply) = dc(a, &["shot", "-f"]);
    let full_shot_file = shot_path(&full_shot_reply).unwrap_or_default();
    let pad_pic = picture(&full_shot_file);
    let (pad_x0, pad_y0, pad_x1, pad_y1) = pad_pic
        .find_color_bbox(YELLOW_PAD, 12)
        .unwrap_or((40, 260, 560, 480));
    let click_img_x = pad_x0 + 90;
    let click_img_y = (pad_y0 + 110).min(pad_y1.saturating_sub(20));
    let click_coord = format!("{click_img_x},{click_img_y}");

    let before_downs = form.count("down Left");
    let (same, reply) = unmoved(&["click", &click_coord]);
    let landed = form.wait_for_count("down Left", before_downs + 1, Duration::from_secs(2));
    r.check("a canvas coordinate click reaches a covered window in the background", ok && same && landed && (reply.contains("event") || reply.contains("ghost pen")), &reply);
    let last_down = parse_down_coords(&form.text(), "Left").last().copied().unwrap_or((0, 0));
    let expected_x = (click_img_x - pad_x0) as i32;
    let expected_y = (click_img_y - pad_y0) as i32;
    r.check(
        "the canvas click lands at the exact coordinates from shot",
        (last_down.0 - expected_x).abs() <= 6 && (last_down.1 - expected_y).abs() <= 6,
        format!("got {last_down:?}, expected ~({expected_x}, {expected_y})"),
    );

    // OCR via blind_spot (see) and named OCR click (ocr_resolve).
    if command_exists("tesseract") {
        let (ok, ocr_see) = dc(a, &["see", "-f"]);
        let ocr_seen = ok && (ocr_see.contains("ORBIT") || ocr_see.contains("SIGNAL"));
        r.check("OCR via see blind_spot reads drawn canvas text", ocr_seen, &ocr_see);
        let downs_before_ocr = form.count("down Left");
        let ocr_word = if ocr_see.contains("ORBIT") { "ORBIT" } else { "SIGNAL" };
        let (ok, ocr_click) = dc(a, &["click", ocr_word]);
        r.check(
            "clicking an OCR-read text label lands on the canvas",
            ok && form.wait_for_count("down Left", downs_before_ocr + 1, Duration::from_secs(2)),
            &ocr_click,
        );
    } else {
        r.skip("OCR via see blind_spot and named OCR click", "tesseract not installed");
    }

    // Canvas drawing, drag, modifiers, shapes, right-click popup, double-click, and refusals.
    let (ok, reply) = dc(a, &["click", "4000,4000", "--real"]);
    r.check("a click outside the window is refused", !ok && reply.contains("refused"), &reply);
    let before_outside = form.count("down ");
    let (ok, reply) = dc(a, &["draw", &format!("{click_coord} 4000,250")]);
    r.check(
        "a stroke leaving the window is refused before starting",
        !ok && reply.contains("refused") && form.count("down ") == before_outside,
        &reply,
    );
    let (ok, reply) = dc(a, &["drag", &click_coord, &format!("{},{}", click_img_x + 80, click_img_y + 20), "--button", "side"]);
    r.check("an unknown --button is refused", !ok && reply.contains("--button takes"), &reply);
    let (ok, reply) = dc(a, &["draw", &format!("{click_coord} {},{click_img_y}", click_img_x + 80), "--with", "bogus"]);
    r.check("an unknown --with key is refused", !ok && reply.contains("unknown key"), &reply);
    let (ok, reply) = dc(a, &["draw", "circle 100,100 0"]);
    r.check("an invalid draw shape says why", !ok && reply.contains("radius"), &reply);

    let sx0 = pad_x0 + 50;
    let sy0 = (pad_y0 + 100).min(pad_y1.saturating_sub(60));
    let sx1 = (sx0 + 180).min(pad_x1.saturating_sub(20));
    let sy1 = (sy0 + 40).min(pad_y1.saturating_sub(15));

    let ups_before = form.count("up Left");
    let (same, reply) = unmoved(&["drag", &format!("{sx0},{sy0}"), &format!("{sx1},{sy1}")]);
    r.check(
        "drag reaches a covered canvas without touching pointer or focus",
        same && form.wait_for_count("up Left", ups_before + 1, Duration::from_secs(2)),
        &reply,
    );

    let ups_before = form.count("up Left");
    let multi_script = format!("{sx0},{sy0} {},{sy1} {sx1},{sy0}; {sx0},{sy1} {sx1},{sy1}", (sx0 + sx1) / 2);
    let (ok, reply) = dc(a, &["draw", &multi_script, "--smooth"]);
    let strokes_ok = ok && form.wait_for_count("up Left", ups_before + 2, Duration::from_secs(3));
    let (_, after_draw_shot) = dc(a, &["shot", "-f"]);
    let ink_pixels = shot_path(&after_draw_shot)
        .map(|p| picture(&p).count_color(INK_BLUE, 28))
        .unwrap_or(0);
    r.check("draw renders multiple smooth strokes onto the canvas pixels", strokes_ok && ink_pixels > 40, format!("ink_pixels={ink_pixels} {reply}"));

    let (same, reply) = unmoved(&["drag", &format!("{sx0},{sy0}"), &format!("{sx1},{sy1}"), "--button", "middle", "--with", "shift"]);
    let mid_ok = same
        && form.wait_for("up Middle")
        && form.text().lines().any(|l| l.starts_with("down Middle") && l.contains("Shift"));
    r.check("drag supports middle button with Shift held in background", mid_ok, &reply);

    let (same, reply) = unmoved(&["draw", &format!("{sx0},{sy0} {sx1},{sy0}"), "--with", "ctrl+alt"]);
    let ctrl_alt_ok = same
        && form.text().lines().any(|l| l.starts_with("down Left") && l.contains("Control") && l.contains("Alt"));
    r.check("draw supports Ctrl+Alt modifiers in background", ctrl_alt_ok, &reply);

    let shape_before = parse_down_coords(&form.text(), "Left").len();
    let shape_cmd = format!("rect {sx0},{sy0} 40,30; circle {},{} 20", sx0 + 90, sy0 + 30);
    let (same, reply) = unmoved(&["draw", &shape_cmd]);
    let shape_pts = parse_down_coords(&form.text(), "Left");
    let shape_delta = if shape_pts.len() >= shape_before + 2 {
        let p0 = shape_pts[shape_before];
        let p1 = shape_pts[shape_before + 1];
        Some((p1.0 - p0.0, p1.1 - p0.1))
    } else {
        None
    };
    r.check(
        "draw takes named shapes (rect, circle) at accurate offsets",
        same && shape_delta.is_some_and(|(dx, dy)| (dx - 110).abs() <= 4 && (dy - 30).abs() <= 4),
        format!("delta={shape_delta:?} {reply}"),
    );

    // Double-click and right-click context popup on canvas.
    let (ok, reply) = dc(a, &["click", &click_coord, "--double"]);
    r.check("double-click reaches canvas", ok && form.wait_for("double "), &reply);

    // Uncover briefly or use covered canvas right-click to open GTK popup menu, then click its entry.
    let (ok, reply) = dc(a, &["click", &click_coord, "--right"]);
    r.check("right-click opens a GTK3 context popup menu", ok && form.wait_for("up Right"), &reply);
    let (ok, pop_reply) = dc(a, &["click", "Popped"]);
    r.check("context popup menu item can be clicked", ok && form.wait_for("popped"), &pop_reply);
    // Ghost pen: a stroke into a window another one covers, with the cover keeping focus and the
    // person's pointer where it was; the window goes back under the cover, whole and unshaped.
    let _ = dc(a, &["focus", &cover_title]);
    thread::sleep(Duration::from_millis(250));
    x11.move_pointer(12, 12);
    let ghost_cover = x11.find_window_by_title(&cover_title);
    let ghost_form = x11.find_window_by_title(&title);
    let ghost_y = pad_y1.saturating_sub(30).max(pad_y0 + 20);
    let ghost_path = format!("{},{ghost_y} {},{ghost_y}", pad_x0 + 30, pad_x0 + 230);
    let _ = dc(a, &["shot", "-f", "-w", &title]);
    let ink_before = shot_path(&dc(a, &["shot", "-f", "-w", &title]).1).map(|p| picture(&p).count_color(INK_BLUE, 28)).unwrap_or(0);
    let ups_before = form.count("up Left");
    let (same, reply) = unmoved(&["draw", &ghost_path, "-w", &title]);
    r.check(
        "covered window: the ghost pen draws while the cover keeps focus and the pointer stays",
        same && reply.contains("ghost pen") && form.wait_for_count("up Left", ups_before + 1, Duration::from_secs(2)),
        &reply,
    );
    let moves = form.text().lines().rev().find(|l| l.starts_with("up Left")).and_then(|l| l.split("moves=").nth(1)?.trim().parse::<u32>().ok()).unwrap_or(0);
    r.check("covered window: the stroke arrived as many moves, not one jump", moves >= 5, format!("moves={moves}"));
    if x11.has_compositor() {
        let ink_after = shot_path(&dc(a, &["shot", "-f", "-w", &title]).1).map(|p| picture(&p).count_color(INK_BLUE, 28)).unwrap_or(0);
        r.check("covered window: the stroke's pixels are on the canvas", ink_after > ink_before + 40, format!("ink {ink_before} -> {ink_after}"));
    } else {
        r.skip("covered window: stroke pixels", "no X11 compositor to read a covered window");
    }
    if let (Some(cxid), Some(fxid)) = (ghost_cover, ghost_form) {
        r.check("covered window: the cover is above it again afterwards", x11.is_above(cxid, fxid), format!("cover={cxid} form={fxid}"));
        r.check("covered window: its shape is back to the whole window", !x11.is_shaped(fxid), format!("form={fxid}"));
        r.check(
            "covered window: the cover keeps the keyboard and is not shaped",
            x11.active_window().is_some_and(|w| x11.same_client(w, cxid)) && !x11.is_shaped(cxid),
            format!("{:?}", x11.active_window()),
        );
    } else {
        r.skip("covered window: stacking and shape afterwards", "could not resolve XIDs for form/cover");
    }
    r.check("covered window: no ghost record is left behind", !ghost_record().exists(), ghost_record().display().to_string());
    let (same, reply) = unmoved(&["click", &click_coord, "-w", &title]);
    r.check("covered window: click x,y goes by the ghost pen too", same && reply.contains("ghost pen"), &reply);

    // Partly covered: the cover is moved to the right, off the window's left part (it keeps its
    // size, the form's own). The first stroke starts where the window shows and the second under
    // the cover. Both have to reach the window: a press that
    // starts under the cover must never land in the cover.
    let _ = dc(a, &["place", "460,100,320,520", "-w", &cover_title]);
    let _ = dc(a, &["focus", &cover_title]);
    thread::sleep(Duration::from_millis(300));
    x11.move_pointer(12, 12);
    let part_y = pad_y0 + 24;
    let shown = format!("{},{part_y} {},{part_y}", pad_x0 + 20, pad_x0 + 110);
    let hidden = format!("{},{} {},{}", pad_x1.saturating_sub(150), part_y + 16, pad_x1.saturating_sub(40), part_y + 16);
    let hidden_start_on_screen = 140 + pad_x1.saturating_sub(150);
    let ups_before = form.count("up Left");
    let cover_presses_before = cover.count("cover press");
    let (same, reply) = unmoved(&["draw", &format!("{shown}; {hidden}"), "-w", &title]);
    let both = form.wait_for_count("up Left", ups_before + 2, Duration::from_secs(3));
    r.check(
        "partly covered window: a stroke that starts under the cover reaches the window too",
        hidden_start_on_screen > 470 && same && both && reply.contains("ghost pen"),
        format!("ups {} -> {}, second stroke starts at screen x~{hidden_start_on_screen}: {reply}", ups_before, form.count("up Left")),
    );
    thread::sleep(Duration::from_millis(200));
    r.check(
        "partly covered window: nothing was pressed in the cover",
        cover.count("cover press") == cover_presses_before,
        format!("cover presses {} -> {}", cover_presses_before, cover.count("cover press")),
    );
    if let (Some(cxid), Some(fxid)) = (ghost_cover, ghost_form) {
        r.check("partly covered window: the cover is above it again and it is whole", x11.is_above(cxid, fxid) && !x11.is_shaped(fxid), format!("cover={cxid} form={fxid}"));
    }
    // Back to fully covered for the checks that follow.
    let _ = dc(a, &["place", "140,100,640,520", "-w", &cover_title]);
    let _ = dc(a, &["focus", &cover_title]);
    thread::sleep(Duration::from_millis(300));
    x11.move_pointer(12, 12);

    // Quiet mode keeps deskcrew from raising anything, so the covered point goes by XSendEvent, which
    // nothing confirms: the reply says so.
    let (ok, _) = dc(a, &["quiet", "on"]);
    let (same, reply) = unmoved(&["click", &click_coord, "-w", &title]);
    let _ = dc(a, &["quiet", "off"]);
    r.check(
        "the XSendEvent fallback says it is unverified",
        ok && same && reply.contains("event (unverified: some apps ignore synthetic events)"),
        &reply,
    );

    // Pen pressure: draw accepts --pressure/--taper on X11 and still draws; the pen itself needs
    // /dev/uinput and an X server that takes new input devices.
    let ups_before = form.count("up Left");
    let (ok, reply) = dc(a, &["draw", &format!("{ghost_path} --pressure 0.2-0.9 --taper"), "-w", &title]);
    r.check("draw with --pressure and --taper still draws on X11", ok && form.wait_for_count("up Left", ups_before + 1, Duration::from_secs(2)), &reply);
    if reply.contains("no pen pressure") {
        r.skip("pen pressure reaches the app", reply.lines().next().unwrap_or(""));
    } else if !uinput_writable() {
        r.skip("pen pressure reaches the app", "/dev/uinput is not writable here");
    } else {
        let levels: Vec<f32> = form.text().lines().filter_map(|l| l.strip_prefix("pressure ")?.trim().parse().ok()).collect();
        let (lo, hi) = levels.iter().fold((f32::MAX, f32::MIN), |(lo, hi), p| (lo.min(*p), hi.max(*p)));
        r.check("pen pressure reaches the app and varies along the stroke", levels.len() >= 5 && hi - lo > 0.2, format!("{} readings {lo:.2}..{hi:.2}: {reply}", levels.len()));
    }

    // Minimized: the window is shown without focus, drawn in, and minimized again.
    let _ = dc(a, &["focus", &cover_title]);
    thread::sleep(Duration::from_millis(250));
    x11.move_pointer(12, 12);
    let _ = dc(a, &["place", "min", "-w", &title]);
    let minimized = ghost_form.is_some_and(|f| wait_until(Duration::from_secs(2), || x11.is_iconic(f)));
    if !minimized {
        r.skip("minimized window: ghost pen", "the window manager did not minimize the form");
    } else {
        let ups_before = form.count("up Left");
        let before_min = x11.pointer_and_focus();
        let (ok_min, reply) = dc(a, &["draw", &ghost_path, "-w", &title]);
        thread::sleep(Duration::from_millis(80));
        let after_min = x11.pointer_and_focus();
        // A window's focus can be named by its client or a sub-window of it: the same client is the same focus.
        let same = ok_min && before_min.0 == after_min.0 && match (before_min.1, after_min.1) {
            (Some(b), Some(n)) => x11.same_client(b, n),
            (b, n) => b == n,
        };
        r.check(
            "minimized window: the ghost pen draws, focus and pointer stay",
            same && reply.contains("ghost pen") && form.wait_for_count("up Left", ups_before + 1, Duration::from_secs(3)),
            &reply,
        );
        r.check(
            "minimized window: it is minimized again afterwards",
            ghost_form.is_some_and(|f| wait_until(Duration::from_secs(2), || x11.is_iconic(f))) && ghost_form.is_some_and(|f| !x11.is_shaped(f)),
            &reply,
        );
        r.check("minimized window: no ghost record is left behind", !ghost_record().exists(), ghost_record().display().to_string());
        // Nothing may claim a synthetic event reached a minimized window.
        let _ = dc(a, &["quiet", "on"]);
        let (ok, reply) = dc(a, &["click", &click_coord, "-w", &title]);
        let _ = dc(a, &["quiet", "off"]);
        r.check("minimized window: the XSendEvent fallback refuses instead of claiming success", !ok && reply.contains("minimized"), &reply);
        let _ = dc(a, &["place", "restore", "-w", &title]);
        thread::sleep(Duration::from_millis(300));
        let _ = dc(a, &["focus", &cover_title]);
        thread::sleep(Duration::from_millis(250));
        x11.move_pointer(12, 12);
    }

    // GTK 4 reads input through XInput 2 only, so a stroke only counts if it really arrived.
    let gtk4_title = format!("deskcrew-gtk4-{stamp}");
    match open_gtk4_form(work.path(), &gtk4_title) {
        Ok(g4) => {
            let seen = wait_for_window(&runner, a, &gtk4_title, Duration::from_secs(6));
            r.check("windows lists the GTK 4 canvas", seen, &gtk4_title);
            let _ = dc(a, &["place", "140,100,640,520", "-w", &gtk4_title]);
            thread::sleep(Duration::from_millis(300));
            let _ = dc(a, &["focus", &cover_title]);
            thread::sleep(Duration::from_millis(250));
            x11.move_pointer(12, 12);
            let (shot_ok, shot_reply) = dc(a, &["shot", "-f", "-w", &gtk4_title]);
            if !shot_ok || shot_path(&shot_reply).is_none() {
                r.skip("GTK 4 canvas: covered stroke", format!("no shot of the GTK 4 window: {shot_reply}"));
            } else {
                let (same, reply) = unmoved(&["draw", "100,120 300,160", "-w", &gtk4_title]);
                r.check(
                    "GTK 4 canvas: a covered stroke arrives through the ghost pen",
                    same && reply.contains("ghost pen") && g4.wait_for("up Left"),
                    &reply,
                );
                let _ = dc(a, &["quiet", "on"]);
                let before_down = g4.count("down Left");
                let (ok, reply) = dc(a, &["click", "200,200", "-w", &gtk4_title]);
                let _ = dc(a, &["quiet", "off"]);
                thread::sleep(Duration::from_millis(300));
                // GTK 4 drops synthetic events: the reply must not claim more than it can know.
                r.check(
                    "GTK 4 canvas: a synthetic click is reported as unverified whether or not it arrived",
                    ok && reply.contains("unverified") && g4.count("down Left") <= before_down + 1,
                    &reply,
                );
            }
            g4.close();
        }
        Err(err) => r.skip("GTK 4 canvas checks", &err),
    }


    // Focus give-back after --real / --mouse AND person's own window switches.
    let _ = dc("init", &["focus", &cover_title]);
    thread::sleep(Duration::from_millis(200));
    x11.move_pointer(12, 12);
    let cover_xid = x11.find_window_by_title(&cover_title);
    let form_xid = x11.find_window_by_title(&title);

    let before_real = x11.pointer_and_focus();
    let (ok, reply) = dc(a, &["click", &click_coord, "--real", "-w", &title]);
    thread::sleep(Duration::from_millis(180));
    let after_real = x11.pointer_and_focus();
    r.check(
        "--real click succeeds and gives focus and pointer back",
        ok && after_real == before_real,
        format!("{before_real:?} -> {after_real:?}: {reply}"),
    );

    let before_mouse = x11.pointer_and_focus();
    let (ok, reply) = dc(a, &["click", &click_coord, "--mouse", "-w", &title]);
    thread::sleep(Duration::from_millis(180));
    let after_mouse = x11.pointer_and_focus();
    r.check(
        "--mouse click borrows pointer and gives focus and pointer back",
        ok && after_mouse == before_mouse,
        format!("{before_mouse:?} -> {after_mouse:?}: {reply}"),
    );

    let before_type = x11.pointer_and_focus();
    let (ok, reply) = dc(a, &["type", "Field", "real!", "--real", "-w", &title]);
    thread::sleep(Duration::from_millis(180));
    let after_type = x11.pointer_and_focus();
    r.check(
        "--real typing delivers keys and gives focus back",
        ok && form.wait_for("real!") && after_type.1 == before_type.1,
        format!("{before_type:?} -> {after_type:?}: {reply}"),
    );

    // Person switches focus to form themselves: background commands must NOT yank focus back to cover.
    if let (Some(fxid), Some(cxid)) = (form_xid, cover_xid) {
        x11.switch_focus_as_person(fxid);
        let (ok, reply) = dc(a, &["click", "Alpha", "-w", &title]);
        thread::sleep(Duration::from_millis(120));
        let now_active = x11.active_window();
        r.check(
            "person's switch to window B is preserved during background work",
            ok && now_active.is_some_and(|w| x11.same_client(w, fxid) && !x11.same_client(w, cxid)),
            format!("expected {title} ({fxid}), got {now_active:?} (cover={cxid}): {reply}"),
        );
    } else {
        r.skip("person's focus switch preservation", "could not resolve XIDs for form/cover");
    }

    // Person minimizes their window while an agent works in the next one: it must stay minimized,
    // though the window manager then hands the agent's window the focus.
    if let (Some(fxid), Some(cxid)) = (form_xid, cover_xid) {
        let mut came_back = Vec::new();
        let (mut rounds, mut agent_got_focus) = (0, 0);
        for delay in [0u64, 30, 60, 100, 160, 240, 350, 500] {
            x11.switch_focus_as_person(fxid);
            x11.switch_focus_as_person(cxid);
            if !wait_until(Duration::from_secs(2), || !x11.is_iconic(cxid) && x11.active_window().is_some_and(|w| x11.same_client(w, cxid))) {
                continue;
            }
            let (work_title, work_runner, work_click) = (title.clone(), runner.clone(), click_coord.clone());
            let agent = thread::spawn(move || {
                for step in [vec!["click", "Alpha"], vec!["click", &work_click], vec!["type", "Field", "m"]] {
                    let _ = work_runner.run("Claude Code", &[step, vec!["-w", &work_title]].concat());
                }
            });
            thread::sleep(Duration::from_millis(delay));
            x11.minimize_as_person(cxid);
            if !wait_until(Duration::from_secs(1), || x11.is_iconic(cxid)) {
                let _ = agent.join();
                continue;
            }
            rounds += 1;
            let mut back = false;
            while !agent.is_finished() {
                back |= !x11.is_iconic(cxid);
                agent_got_focus += usize::from(x11.active_window().is_some_and(|w| x11.same_client(w, fxid)));
                thread::sleep(Duration::from_millis(10));
            }
            let _ = agent.join();
            thread::sleep(Duration::from_millis(200));
            if back || !x11.is_iconic(cxid) {
                came_back.push(delay);
            }
        }
        let seen = format!("{rounds} rounds, came back when minimized after {came_back:?} ms, the agent's window had the focus {agent_got_focus} times");
        if rounds == 0 {
            r.skip("a window minimized while an agent works stays minimized", "the window manager did not minimize the cover");
        } else {
            r.check("a window minimized while an agent works stays minimized", came_back.is_empty(), &seen);
        }
        x11.switch_focus_as_person(cxid);
    } else {
        r.skip("a window minimized while an agent works stays minimized", "could not resolve XIDs for form/cover");
    }

    // Person switches to a third window C mid-stroke during --real draw: focus must NOT be yanked back to A.
    let second_title = format!("deskcrew-gtk-b-{stamp}");
    let form_b = open_gtk_form(
        work.path(),
        &second_title,
        GtkOpts { x: 720, y: 100, cover_color: None, ocr_banner: None, notify_server: false, wayland_only: false },
    )
    .expect("second GTK3 form opens");
    let _ = wait_for_window(&runner, a, &second_title, Duration::from_secs(5));
    let form_b_xid = x11.find_window_by_title(&second_title);
    if let (Some(cxid), Some(bxid)) = (cover_xid, form_b_xid) {
        x11.switch_focus_as_person(cxid);
        let long_draw = format!("{sx0},{sy0} {sx1},{sy0} {sx1},{sy1} {sx0},{sy1} {sx0},{sy0}");
        let draw_title = title.clone();
        let draw_runner = runner.clone();
        let handle = thread::spawn(move || {
            draw_runner.run("Claude Code", &["draw", &long_draw, "--mouse", "-w", &draw_title])
        });
        let started_wait = Instant::now();
        while started_wait.elapsed() < Duration::from_secs(2)
            && x11.active_window().is_some_and(|w| x11.same_client(w, cxid))
        {
            thread::sleep(Duration::from_millis(30));
        }
        // Let the mouse stroke begin before the person switches to window C.
        thread::sleep(Duration::from_millis(220));
        x11.switch_focus_as_person(bxid);
        let _ = handle.join();
        thread::sleep(Duration::from_millis(180));
        let after_switch = x11.active_window();
        r.check(
            "person's switch to window C mid-action is NOT yanked back to A",
            after_switch.is_some_and(|w| x11.same_client(w, bxid)),
            format!("expected {second_title} ({bxid}), got {after_switch:?} (cover={cxid})"),
        );
    } else {
        r.skip("mid-action person switch to window C", "could not resolve XIDs");
    }

    // Quiet mode: on / status / refusals / background still works / off.
    let (ok, q_init) = dc(a, &["quiet", "status"]);
    r.check("quiet starts off", ok && q_init.contains("quiet: off"), &q_init);
    let (ok, q_on) = dc(a, &["quiet", "on"]);
    let (_, q_stat) = dc(a, &["status"]);
    r.check("quiet on enables quiet mode and status reports it", ok && q_on.contains("quiet: on") && q_stat.contains("quiet: on"), &q_stat);
    let (ok_f, rep_f) = dc(a, &["focus", &title]);
    let (ok_r, rep_r) = dc(a, &["click", "Alpha", "--real", "-w", &title]);
    let (ok_m, rep_m) = dc(a, &["click", "Alpha", "--mouse", "-w", &title]);
    let (ok_l, rep_l) = dc(a, &["launch", "true", "--front"]);
    let (ok_d, rep_d) = dc(a, &["down", "shift", "-w", &title]);
    let (ok_do, rep_do) = dc(a, &["do", "click Alpha --real", "-w", &title]);
    r.check(
        "quiet mode refuses focus, --real, --mouse, launch --front, down, and do --real",
        !ok_f
            && rep_f.contains("quiet mode is on")
            && !ok_r
            && rep_r.contains("quiet mode is on")
            && !ok_m
            && rep_m.contains("quiet mode is on")
            && !ok_l
            && rep_l.contains("quiet mode is on")
            && !ok_d
            && rep_d.contains("quiet mode is on")
            && !ok_do
            && rep_do.contains("quiet mode is on"),
        format!("f={rep_f} | r={rep_r} | d={rep_d}"),
    );
    let alpha_before_quiet = form.count("click Alpha");
    let (ok, rep_bg) = dc(a, &["click", "Alpha", "-w", &title]);
    r.check(
        "background AT-SPI actions still work in quiet mode",
        ok && form.wait_for_count("click Alpha", alpha_before_quiet + 1, Duration::from_secs(2)),
        &rep_bg,
    );
    let (ok, q_off) = dc(a, &["quiet", "off"]);
    r.check("quiet off restores normal mode", ok && q_off.contains("quiet: off"), &q_off);

    // Clipboard: set, read, clear, and type --paste restoring both text and PNG image.
    if command_exists("xclip") || command_exists("xsel") {
        let (ok1, _) = dc(a, &["clip", "set", "deskcrew clipboard"]);
        let (ok2, got_clip) = dc(a, &["clip"]);
        r.check("clip set and clip read round-trip text", ok1 && ok2 && got_clip == "deskcrew clipboard", &got_clip);

        let (ok_clr, _) = dc(a, &["clip", "clear"]);
        let (ok_rd, cleared_clip) = dc(a, &["clip"]);
        r.check(
            "clip clear empties the X11 clipboard",
            ok_clr && ok_rd && cleared_clip.contains("no text on the clipboard"),
            &cleared_clip,
        );

        let _ = dc(a, &["clip", "set", "person secret clip"]);
        let _ = dc(a, &["set", "Field", "base", "-w", &title]);
        let (ok_paste, paste_rep) = dc(a, &["type", "Field", " pasted", "--paste", "-w", &title]);
        let (_, field_after) = dc(a, &["get", "Field", "-w", &title]);
        let (_, clip_after) = dc(a, &["clip"]);
        r.check(
            "type --paste inserts text and restores the person's text clipboard",
            ok_paste && paste_rep.contains("paste") && field_after.contains("pasted") && clip_after == "person secret clip",
            format!("rep={paste_rep} field={field_after} clip={clip_after}"),
        );

        if command_exists("xclip") {
            let sample_png = work.join("clip-sample.png");
            write_solid_png(&sample_png, 24, 24, (20, 210, 60)).expect("write sample png");
            let orig_bytes = std::fs::read(&sample_png).unwrap();
            let mut xclip_in = Command::new("xclip")
                .args(["-selection", "clipboard", "-t", "image/png", "-i"])
                .arg(&sample_png)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("xclip sets png");
            let _ = xclip_in.wait();
            thread::sleep(Duration::from_millis(200));

            let (ok_ip, ip_rep) = dc(a, &["type", "Field", " imgok", "--paste", "-w", &title]);
            thread::sleep(Duration::from_millis(250));
            let restored = Command::new("xclip")
                .args(["-selection", "clipboard", "-t", "image/png", "-o"])
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| o.stdout)
                .unwrap_or_default();
            r.check(
                "type --paste restores a PNG image on the person's clipboard",
                ok_ip && ip_rep.contains("paste") && restored == orig_bytes,
                format!("rep={ip_rep} restored={} orig={}", restored.len(), orig_bytes.len()),
            );
        }
    } else {
        r.skip("clipboard and type --paste restore checks", "neither xclip nor xsel installed");
    }

    // Qt window coverage (tests/linux_qt_form.py).
    let qt_title = format!("deskcrew-qt-{stamp}");
    match open_qt_form(work.path(), &qt_title, 180, 140, None, false) {
        Ok(qt) => {
            let qt_seen = wait_for_window(&runner, "QtAgent", &qt_title, Duration::from_secs(6));
            r.check("windows lists throwaway Qt window", qt_seen, &qt_title);
            let (ok, qt_list) = wait_for_see_contains(&runner, "QtAgent", &qt_title, "Alpha", Duration::from_secs(6));
            r.check("see reads Qt controls over AT-SPI", ok && qt_list.contains("Field") && qt_list.contains("combobox"), format!("{} chars", qt_list.len()));

            let (ok, rep) = dc("QtAgent", &["click", "Alpha", "-w", &qt_title]);
            r.check("click presses a Qt button via AT-SPI", ok && qt.wait_for("click Alpha"), &rep);

            let (ok, rep) = dc("QtAgent", &["do", "check Wrap; set Field 'qt hello'", "-w", &qt_title]);
            let (_, qt_val) = dc("QtAgent", &["get", "Field", "-w", &qt_title]);
            r.check("do check/set/get works on Qt widgets", ok && qt.wait_for("wrap True") && qt_val == "qt hello", format!("{rep} -> {qt_val}"));

            let qt_combo = ref_of(&qt_list, "combobox");
            let qt_combo_target = if qt_combo.is_empty() { "Colour" } else { qt_combo.as_str() };
            let (ok, rep) = dc("QtAgent", &["select", qt_combo_target, "Green", "-w", &qt_title]);
            r.check("select picks a Qt QComboBox entry", ok && (qt.wait_for("colour Green") || rep.contains("=Green")), &rep);

            let (ok, qt_tbl) = dc("QtAgent", &["table", "Stock", "-w", &qt_title]);
            r.check("table reads a Qt QTableWidget", ok && qt_tbl.contains("3 rows, 2 columns") && qt_tbl.contains("Plums\t30"), &qt_tbl);

            let (ok, rep) = dc("QtAgent", &["click", "Locked", "-w", &qt_title]);
            r.check("a disabled Qt button is refused", !ok && rep.contains("disabled"), &rep);

            let (ok, rep) = dc("QtAgent", &["click", "File", "Save", "-w", &qt_title]);
            r.check("a Qt menu bar opens and triggers its action", ok && qt.wait_for("menu Save"), &rep);
            // Dismiss any open Qt menu popup before drawing on the Qt canvas.
            let _ = dc("QtAgent", &["key", "esc", "-w", &qt_title]);

            // Qt canvas shot + draw.
            let (ok, qt_shot) = dc("QtAgent", &["shot", "-f", "-w", &qt_title]);
            let qt_pic_path = shot_path(&qt_shot).unwrap_or_default();
            let qt_yellow = if !qt_pic_path.is_empty() {
                picture(&qt_pic_path).find_color_bbox(YELLOW_PAD, 12)
            } else {
                None
            };
            r.check("shot captures Qt window yellow canvas", ok && qt_yellow.is_some(), format!("{qt_yellow:?} {qt_shot}"));
            if let Some((qx0, qy0, qx1, qy1)) = qt_yellow {
                let qsx0 = qx0 + 40;
                let qsy0 = (qy0 + 60).min(qy1.saturating_sub(30));
                let qsx1 = (qsx0 + 140).min(qx1.saturating_sub(20));
                let qsy1 = (qsy0 + 30).min(qy1.saturating_sub(15));
                let (ok, qdraw) = dc("QtAgent", &["draw", &format!("{qsx0},{qsy0} {qsx1},{qsy1}"), "-w", &qt_title]);
                let (_, qt_after) = dc("QtAgent", &["shot", "-f", "-w", &qt_title]);
                let qt_ink = shot_path(&qt_after)
                    .map(|p| picture(&p).count_color(INK_BLUE, 28))
                    .unwrap_or(0);
                r.check("draw lands visible strokes on Qt canvas", ok && qt.wait_for("up Left") && qt_ink > 20, format!("ink={qt_ink} {qdraw}"));
            }
            qt.close();
        }
        Err(err) => {
            r.skip("Qt window checks (PyQt5/PyQt6)", &err);
        }
    }

    // Multi-agent concurrency: two windows in parallel, then two agents taking turns on one window.
    let before_a = form.count("click Alpha");
    let before_b = form_b.count("click Alpha");
    let script = "click Alpha; click Alpha; click Alpha";
    thread::scope(|scope| {
        let r1 = &runner;
        let t1 = &title;
        let t2 = &second_title;
        scope.spawn(move || r1.run("Cursor", &["do", script, "-w", t1]));
        scope.spawn(move || r1.run("fx", &["do", script, "-w", t2]));
    });
    r.check(
        "two agents in two windows run concurrently without crossing",
        form.wait_for_count("click Alpha", before_a + 3, Duration::from_secs(3))
            && form_b.wait_for_count("click Alpha", before_b + 3, Duration::from_secs(3)),
        format!("a={} b={}", form.count("click Alpha") - before_a, form_b.count("click Alpha") - before_b),
    );
    let turn_before = form_b.count("click Beta");
    thread::scope(|scope| {
        let r1 = &runner;
        let t2 = &second_title;
        scope.spawn(move || r1.run("one", &["do", "click Beta; click Beta", "-w", t2]));
        scope.spawn(move || r1.run("two", &["do", "click Beta; click Beta", "-w", t2]));
    });
    r.check(
        "two agents in one window serialize without losing clicks",
        form_b.wait_for_count("click Beta", turn_before + 4, Duration::from_secs(3)),
        format!("got {}", form_b.count("click Beta") - turn_before),
    );
    let (_, status_agents) = dc(a, &["status"]);
    r.check("status tracks each agent by name", status_agents.contains("Cursor") && status_agents.contains("fx"), &status_agents);

    // Desktop notifications over session D-Bus (handled by form's --notify-server stub).
    let notify_sent = Command::new("python3")
        .args([
            "-c",
            "from gi.repository import Gio, GLib; \
             b = Gio.bus_get_sync(Gio.BusType.SESSION, None); \
             b.call_sync('org.freedesktop.Notifications', '/org/freedesktop/Notifications', \
             'org.freedesktop.Notifications', 'Notify', \
             GLib.Variant('(susssasa{sv}i)', ('deskcrew-test', 0, '', 'Build finished', 'all checks passed', [], {}, 5000)), \
             None, Gio.DBusCallFlags.NONE, 2000, None)",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if notify_sent {
        thread::sleep(Duration::from_millis(300));
        let (ok, notifs) = dc(a, &["notifications"]);
        r.check("notifications captures D-Bus desktop notifications", ok && notifs.contains("Build finished: all checks passed"), &notifs);
    } else {
        r.skip("notifications capture", "could not send test notification on session bus");
    }

    // Emergency stop hotkey (Ctrl+Alt+Esc).
    if x11.press_stop_hotkey() {
        thread::sleep(Duration::from_millis(150));
        let (ok_stopped, rep_stopped) = dc(a, &["click", "Alpha", "-w", &title]);
        r.check("Ctrl+Alt+Esc stops every agent", !ok_stopped && rep_stopped.contains("stopped by the person"), &rep_stopped);
        let (ok_see, rep_see) = dc(a, &["see", "-f", "-w", &title]);
        r.check("reading still works while stopped", ok_see && rep_see.contains("Alpha"), format!("{} chars", rep_see.len()));
        let (ok_res, _) = dc(a, &["resume"]);
        let (ok_after, rep_after) = dc(a, &["click", "Alpha", "-w", &title]);
        r.check("resume lets work continue", ok_res && ok_after, &rep_after);
    } else {
        r.skip("Ctrl+Alt+Esc emergency stop", "keymap lacked Ctrl/Alt/Esc keysyms");
    }

    // Closed windows, unknown window/app errors, piped stdout, and clean quit.
    form_b.close();
    thread::sleep(Duration::from_millis(400));
    let (ok, rep) = dc("fx", &["click", "Alpha"]);
    r.check("a closed window is reported plainly", !ok && rep.contains("closed"), &rep);
    let (ok, rep) = dc(a, &["see", "no-such-window-xyz"]);
    r.check("an unknown window is named", !ok && rep.contains("no-such-window-xyz"), &rep);
    let (ok, rep) = dc(a, &["launch", "no-such-app-deskcrew-xyz"]);
    r.check("launching an unknown app fails cleanly", !ok && rep.contains("could not start"), &rep);

    let mut piped_child = runner.command(a, &["status"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut piped = String::new();
    piped_child.stdout.take().unwrap().read_to_string(&mut piped).unwrap();
    let _ = piped_child.wait();
    r.check("output arrives on a pipe and the pipe closes", piped.contains("running"), &piped);

    form.close();
    cover.close();
    let (ok, bye) = dc(a, &["quit"]);
    r.check("quit shuts down the service cleanly", ok && bye == "bye", &bye);
    let (ok, again) = dc(a, &["quit"]);
    r.check("quit returns once the service has gone, and a second quit starts nothing", ok && again == "no deskcrew service was running", &again);
    r.finish();
}

#[test]
#[ignore = "drives real Linux headless Wayland windows (weston/sway/labwc)"]
fn linux_wayland_headless() {
    assert!(
        env::var("WAYLAND_DISPLAY").is_ok_and(|d| !d.is_empty()),
        "WAYLAND_DISPLAY is not set: start a headless compositor (e.g. weston --backend=headless --socket=wayland-deskcrew) inside dbus-run-session"
    );
    let work = WorkDir::new("deskcrew-linux-wayland");
    let stamp = work.stamp().to_string();
    // Force pure Wayland (no DISPLAY) even if the caller's environment had X11 set.
    let runner = Runner::new().env_remove("DISPLAY");
    let dc = |agent: &str, args: &[&str]| runner.run(agent, args);
    let mut r = Report::new();

    let _ = dc("init", &["quit"]);
    thread::sleep(Duration::from_millis(250));

    // Start service in pure Wayland mode (also activates org.a11y.Bus before GUI windows open).
    let (ok, status_out) = dc("init", &["status"]);
    r.check(
        "service starts in pure Wayland mode (no X11)",
        ok && status_out.contains("running") && status_out.contains("wayland") && status_out.contains("no X11"),
        &status_out,
    );

    // Throwaway GTK3 window on pure Wayland.
    let title = format!("deskcrew-wl-gtk-{stamp}");
    let form = open_gtk_form(
        work.path(),
        &title,
        GtkOpts { x: 60, y: 60, cover_color: None, ocr_banner: None, notify_server: false, wayland_only: true },
    )
    .expect("GTK3 Wayland window opens");
    let a = "WaylandAgent";

    r.check("windows discovers GTK3 window via AT-SPI on Wayland", wait_for_window(&runner, a, &title, Duration::from_secs(6)), &title);
    let (ok, listing) = wait_for_see_contains(&runner, a, &title, "Alpha", Duration::from_secs(6));
    r.check(
        "see reads GTK3 controls via AT-SPI on Wayland",
        ok && listing.contains("Field") && listing.contains("Wrap") && listing.contains("Colour"),
        format!("{} chars", listing.len()),
    );

    let (ok, rep) = dc(a, &["click", "Alpha", "-w", &title]);
    r.check("click activates GTK3 button via AT-SPI on Wayland", ok && form.wait_for("click Alpha") && rep.contains("Pressed Alpha"), &rep);

    let (ok, rep) = dc(a, &["do", "set Field 'wayland ada'; check Wrap; select Colour Green; click Beta", "-w", &title]);
    r.check(
        "do runs set, check, select, and click via AT-SPI on Wayland",
        ok && form.wait_for("field wayland ada") && form.wait_for("wrap True") && form.wait_for("colour Green") && form.wait_for("click Beta"),
        &rep,
    );
    let (ok, got) = dc(a, &["get", "Field", "-w", &title]);
    r.check("get reads edited field text on Wayland", ok && got == "wayland ada", &got);
    let (ok, rep) = dc(a, &["type", "Field", " lovelace", "-w", &title]);
    let (_, got2) = dc(a, &["get", "Field", "-w", &title]);
    r.check("type into named field appends via AT-SPI on Wayland", ok && got2 == "wayland ada lovelace", format!("{rep} -> {got2}"));
    let (ok, is_on) = dc(a, &["is", "Wrap", "on", "-w", &title]);
    r.check("is reports checkbox state on Wayland", ok && is_on == "yes", &is_on);
    let (ok, tbl) = dc(a, &["table", "Stock", "-w", &title]);
    r.check("table reads GTK3 rows via AT-SPI on Wayland", ok && tbl.contains("3 rows, 2 columns") && tbl.contains("Plums\t30"), &tbl);
    let (ok, rep) = dc(a, &["click", "Locked", "-w", &title]);
    r.check("disabled button is refused on Wayland", !ok && rep.contains("disabled"), &rep);
    let (ok, rep) = dc(a, &["click", "File", "Save", "-w", &title]);
    r.check("GTK3 menu bar works via AT-SPI on Wayland", ok && form.wait_for("menu Save"), &rep);

    // Quiet mode on pure Wayland: refuses --real/--mouse/focus while allowing AT-SPI controls.
    let (ok, _) = dc(a, &["quiet", "on"]);
    let (ok_real, rep_real) = dc(a, &["click", "Alpha", "--real", "-w", &title]);
    let (ok_focus, rep_focus) = dc(a, &["focus", &title]);
    let alpha_before = form.count("click Alpha");
    let (ok_bg, rep_bg) = dc(a, &["click", "Alpha", "-w", &title]);
    let _ = dc(a, &["quiet", "off"]);
    r.check(
        "quiet mode on Wayland refuses --real/focus while keeping AT-SPI controls working",
        ok
            && !ok_real
            && rep_real.contains("quiet mode is on")
            && !ok_focus
            && rep_focus.contains("quiet mode is on")
            && ok_bg
            && form.wait_for_count("click Alpha", alpha_before + 1, Duration::from_secs(2)),
        format!("real={rep_real} | bg={rep_bg}"),
    );

    // Throwaway Qt window on pure Wayland (when qtwayland5 / qt6-wayland is installed).
    let qt_title = format!("deskcrew-wl-qt-{stamp}");
    match open_qt_form(work.path(), &qt_title, 100, 100, None, true) {
        Ok(qt) => {
            r.check("windows discovers Qt Wayland window via AT-SPI", wait_for_window(&runner, "WaylandQt", &qt_title, Duration::from_secs(6)), &qt_title);
            let (ok, qt_list) = wait_for_see_contains(&runner, "WaylandQt", &qt_title, "Alpha", Duration::from_secs(6));
            r.check("see reads Qt controls via AT-SPI on Wayland", ok && qt_list.contains("Field"), format!("{} chars", qt_list.len()));
            let wl_combo = ref_of(&qt_list, "combobox");
            let wl_combo_target = if wl_combo.is_empty() { "Colour" } else { wl_combo.as_str() };
            let wl_do = format!("click Alpha; set Field 'qt wayland'; select {wl_combo_target} Blue");
            let (ok, rep) = dc("WaylandQt", &["do", &wl_do, "-w", &qt_title]);
            let (_, qt_val) = dc("WaylandQt", &["get", "Field", "-w", &qt_title]);
            r.check(
                "Qt click, set, select, and get work via AT-SPI on Wayland",
                ok && qt.wait_for("click Alpha") && (qt.wait_for("colour Blue") || rep.contains("=Blue")) && qt_val == "qt wayland",
                format!("{rep} -> {qt_val}"),
            );
            qt.close();
        }
        Err(err) => {
            r.skip("Qt Wayland AT-SPI checks", &err);
        }
    }

    // The portal has no pointer of its own: without --real a pointer action would move the person's
    // real pointer, so it is refused with a message that says so, and nothing is claimed as done.
    let (ok, rep) = dc(a, &["hover", "Alpha", "-w", &title]);
    r.check(
        "Wayland: a pointer action without --real is refused because it would move the real pointer",
        !ok && rep.contains("refused") && rep.contains("real pointer") && rep.contains("--real"),
        &rep,
    );

    // Portal-dependent & X11-only actions MUST fail cleanly with clear, actionable Wayland errors
    // when no interactive portal consent exists (and never hang or panic).
    let expect_clean_portal_fail = |r: &mut Report, label: &str, args: &[&str]| {
        let t0 = Instant::now();
        let (ok, rep) = dc(a, args);
        let elapsed = t0.elapsed();
        let clear = rep.contains("Wayland") || rep.contains("portal");
        r.check(
            label,
            !ok && clear && elapsed < Duration::from_secs(15),
            format!("{} ms: {rep}", elapsed.as_millis()),
        );
    };

    expect_clean_portal_fail(&mut r, "shot on headless Wayland fails cleanly without hanging", &["shot", &title]);
    expect_clean_portal_fail(&mut r, "shot --screen on headless Wayland fails cleanly", &["shot", "--screen"]);
    expect_clean_portal_fail(&mut r, "click --real on headless Wayland fails cleanly via portal", &["click", "Alpha", "--real", "-w", &title]);
    expect_clean_portal_fail(&mut r, "click --mouse on headless Wayland fails cleanly via portal", &["click", "Alpha", "--mouse", "-w", &title]);
    expect_clean_portal_fail(&mut r, "key on headless Wayland fails cleanly via portal", &["key", "enter", "-w", &title]);
    expect_clean_portal_fail(&mut r, "focus on headless Wayland fails clearly", &["focus", &title]);
    expect_clean_portal_fail(&mut r, "screens on headless Wayland fails clearly", &["screens"]);
    expect_clean_portal_fail(&mut r, "place on headless Wayland fails clearly", &["place", "0,0,400,400", "-w", &title]);

    form.close();
    let (ok, bye) = dc(a, &["quit"]);
    r.check("Wayland service quits cleanly", ok && bye == "bye", &bye);
    let (ok, again) = dc(a, &["quit"]);
    r.check("quit returns once the service has gone, and a second quit starts nothing", ok && again == "no deskcrew service was running", &again);
    r.finish();
}
