// Drives real macOS AppKit windows, so it only runs when asked:
//   cargo test --release --locked --test macos_desktop macos_desktop_suite -- --ignored --nocapture
// Every window it touches is a throwaway native Cocoa window compiled from tests/mac_form.swift.
#![cfg(target_os = "macos")]

mod common;

use common::{Picture, Report, Runner, ThrowawayWindow, WorkDir, ref_of, shot_path, test_script, write_solid_png};
use objc2::{class, msg_send, rc::autoreleasepool, runtime::AnyObject};
use std::{
    env,
    ffi::{CString, c_void},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateSystemWide() -> *const c_void;
    fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
    fn AXUIElementCopyAttributeValue(element: *const c_void, attribute: *const c_void, value: *mut *const c_void) -> i32;
    fn AXUIElementSetAttributeValue(element: *const c_void, attribute: *const c_void, value: *const c_void) -> i32;
    fn AXUIElementPerformAction(element: *const c_void, action: *const c_void) -> i32;
    fn AXUIElementGetPid(element: *const c_void, pid: *mut i32) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: *const c_void;
    static kCFBooleanFalse: *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithBytes(alloc: *const c_void, bytes: *const u8, num_bytes: isize, encoding: u32, is_external: u8) -> *const c_void;
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
    fn CFBooleanGetValue(value: *const c_void) -> u8;
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

fn ax_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

fn screen_recording_allowed() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

fn env_truthy(name: &str) -> bool {
    env::var(name)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

fn pointer_pos() -> (i32, i32) {
    unsafe {
        let ev = CGEventCreate(std::ptr::null());
        if ev.is_null() {
            return (0, 0);
        }
        let pt = CGEventGetLocation(ev);
        CFRelease(ev as *const c_void);
        (pt.x.round() as i32, pt.y.round() as i32)
    }
}

fn frontmost_pid() -> Option<i32> {
    // Query AXFocusedApplication directly so this CLI test process sees live focus changes
    // without running an NSRunLoop (NSWorkspace.frontmostApplication caches without a runloop).
    unsafe {
        let sys = AXUIElementCreateSystemWide();
        if sys.is_null() {
            return None;
        }
        let attr_bytes = b"AXFocusedApplication";
        let attr = CFStringCreateWithBytes(std::ptr::null(), attr_bytes.as_ptr(), attr_bytes.len() as isize, 0x0800_0100, 0);
        let mut app: *const c_void = std::ptr::null();
        let err = if attr.is_null() { -1 } else { AXUIElementCopyAttributeValue(sys, attr, &mut app) };
        if !attr.is_null() {
            CFRelease(attr);
        }
        CFRelease(sys);
        if err == 0 && !app.is_null() {
            let mut pid: i32 = 0;
            let got = AXUIElementGetPid(app, &mut pid);
            CFRelease(app);
            if got == 0 && pid > 0 {
                return Some(pid);
            }
        }
    }
    autoreleasepool(|_| unsafe {
        let ws: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let app: *mut AnyObject = msg_send![ws, frontmostApplication];
        if app.is_null() {
            return None;
        }
        let pid: i32 = msg_send![app, processIdentifier];
        Some(pid)
    })
}

fn pointer_and_focus() -> ((i32, i32), Option<i32>) {
    (pointer_pos(), frontmost_pid())
}

fn cf_str(s: &[u8]) -> *const c_void {
    unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, 0x0800_0100, 0) }
}

/// Whether the app's first window is minimized, read through accessibility; `set` changes it first.
fn ax_minimized(pid: i32, set: Option<bool>) -> Option<bool> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let key = cf_str(b"AXWindows");
        let mut list: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(app, key, &mut list);
        CFRelease(key);
        CFRelease(app);
        if err != 0 || list.is_null() {
            return None;
        }
        let mut out = None;
        if CFArrayGetCount(list) > 0 {
            let window = CFArrayGetValueAtIndex(list, 0);
            let name = cf_str(b"AXMinimized");
            let mut value: *const c_void = std::ptr::null();
            if AXUIElementCopyAttributeValue(window, name, &mut value) == 0 && !value.is_null() {
                out = Some(CFBooleanGetValue(value) != 0);
                CFRelease(value);
            }
            if let Some(on) = set {
                let _ = AXUIElementSetAttributeValue(window, name, if on { kCFBooleanTrue } else { kCFBooleanFalse });
            }
            CFRelease(name);
        }
        CFRelease(list);
        out
    }
}

/// `min=0.20 max=0.90 tablet=1` from the form's last `pressure` line.
fn last_pressure(log: &str) -> Option<(f64, f64, bool)> {
    let line = log.lines().rev().find(|l| l.starts_with("pressure "))?;
    let field = |key: &str| line.split_whitespace().find_map(|w| w.strip_prefix(key));
    Some((field("min=")?.parse().ok()?, field("max=")?.parse().ok()?, field("tablet=")? == "1"))
}

fn activate_pid(pid: i32) -> bool {
    autoreleasepool(|_| unsafe {
        let app: *mut AnyObject = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        if !app.is_null() {
            let _: bool = msg_send![app, activateWithOptions: 2usize];
        }
        let ax_app = AXUIElementCreateApplication(pid);
        if !ax_app.is_null() {
            let main_attr = cf_str(b"AXMainWindow");
            let mut win: *const c_void = std::ptr::null();
            if !main_attr.is_null() {
                if AXUIElementCopyAttributeValue(ax_app, main_attr, &mut win) == 0 && !win.is_null() {
                    let raise = cf_str(b"AXRaise");
                    if !raise.is_null() {
                        let _ = AXUIElementPerformAction(win, raise);
                        CFRelease(raise);
                    }
                    CFRelease(win);
                }
                CFRelease(main_attr);
            }
            let attr = cf_str(b"AXFrontmost");
            if !attr.is_null() {
                let _ = AXUIElementSetAttributeValue(ax_app, attr, kCFBooleanTrue);
                CFRelease(attr);
            }
            CFRelease(ax_app);
        }
    });
    for _ in 0..25 {
        if frontmost_pid() == Some(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

fn ns_string(s: &str) -> *mut AnyObject {
    let owned = CString::new(s.replace('\0', "")).unwrap_or_default();
    unsafe { msg_send![class!(NSString), stringWithUTF8String: owned.as_ptr()] }
}

fn pasteboard_set_png(path: &Path) -> usize {
    autoreleasepool(|_| unsafe {
        let board: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
        let _: isize = msg_send![board, clearContents];
        let data: *mut AnyObject = msg_send![class!(NSData), dataWithContentsOfFile: ns_string(&path.to_string_lossy())];
        if data.is_null() {
            return 0;
        }
        let _: bool = msg_send![board, setData: data, forType: ns_string("public.png")];
        pasteboard_png_len()
    })
}

fn pasteboard_png_len() -> usize {
    autoreleasepool(|_| unsafe {
        let board: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
        let data: *mut AnyObject = msg_send![board, dataForType: ns_string("public.png")];
        if data.is_null() {
            return 0;
        }
        let len: usize = msg_send![data, length];
        len
    })
}

fn compile_mac_form(work: &WorkDir) -> PathBuf {
    let src = test_script("mac_form.swift");
    let bin = work.join("deskcrew-mac-form");
    let out = Command::new("swiftc")
        .args(["-framework", "AppKit"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("swiftc must be available on macOS to build tests/mac_form.swift");
    assert!(
        out.status.success(),
        "failed to compile tests/mac_form.swift:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    bin
}

fn open_mac_form(bin: &Path, work: &WorkDir, title: &str, x: i32, y: i32, extra: &[&str]) -> ThrowawayWindow {
    let log = work.join(format!("{title}.log"));
    let mut cmd = Command::new(bin);
    cmd.arg(title)
        .arg(&log)
        .arg(x.to_string())
        .arg(y.to_string())
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ThrowawayWindow::try_spawn(cmd, log, "ready ", Duration::from_secs(12)).expect("throwaway AppKit window opens")
}

fn parse_ocr_point(listing: &str, needle: &str) -> Option<String> {
    let lower = needle.to_lowercase();
    for line in listing.lines() {
        if line.to_lowercase().contains(&lower)
            && let Some(last) = line.split_whitespace().last()
            && last.contains(',')
        {
            let (x, y) = last.split_once(',')?;
            if x.parse::<i32>().is_ok() && y.parse::<i32>().is_ok() {
                return Some(last.to_string());
            }
        }
    }
    None
}

#[test]
#[ignore = "drives real macOS windows"]
fn macos_desktop_suite() {
    let runner = Runner::new();
    let work = WorkDir::new("deskcrew-mac-e2e");
    let stamp = work.stamp().to_string();
    let mut r = Report::new();

    let has_ax = ax_trusted();
    let has_screen = screen_recording_allowed();
    let require_screen = env_truthy("DESKCREW_MAC_REQUIRE_SCREEN_RECORDING");
    let hosted_mode = env_truthy("DESKCREW_MAC_CI_HOSTED");

    println!("[preflight] deskcrew binary: {}", runner.bin().display());
    println!("[preflight] Accessibility (AXIsProcessTrusted): {}", if has_ax { "granted" } else { "MISSING" });
    println!(
        "[preflight] Screen Recording (CGPreflightScreenCaptureAccess): {}{}",
        if has_screen { "granted" } else { "unavailable" },
        if hosted_mode { " (DESKCREW_MAC_CI_HOSTED=1)" } else { "" }
    );

    r.check(
        "Accessibility permission is granted for live tests",
        has_ax,
        if has_ax {
            "AXIsProcessTrusted() == true"
        } else {
            "grant System Settings > Privacy & Security > Accessibility to the runner terminal/app"
        },
    );
    if !has_ax {
        r.finish();
        return;
    }
    if require_screen && !has_screen {
        r.check(
            "Screen Recording permission is granted (DESKCREW_MAC_REQUIRE_SCREEN_RECORDING=1)",
            false,
            "grant System Settings > Privacy & Security > Screen Recording to the runner app and restart it",
        );
        r.finish();
        return;
    }

    let dc = |agent: &str, args: &[&str]| runner.run(agent, args);
    let _ = dc("t", &["quit"]);
    thread::sleep(Duration::from_millis(300));

    let form_bin = compile_mac_form(&work);

    // Open target window first, then cover window on top of the exact same rectangle so target is covered.
    let title = format!("deskcrew-a-{stamp}");
    let cover_title = format!("deskcrew-cover-{stamp}");
    let form = open_mac_form(&form_bin, &work, &title, 140, 100, &[]);
    let cover = open_mac_form(&form_bin, &work, &cover_title, 140, 100, &["--cover"]);
    let cover_pid = cover.pid() as i32;
    let _ = activate_pid(cover_pid);
    thread::sleep(Duration::from_millis(150));

    let a = "Claude Code";

    // Measure pointer & frontmost app around a single background action.
    let unmoved = |action: &[&str]| {
        let mut last = String::new();
        for _ in 0..4 {
            let before = pointer_and_focus();
            let reply = dc(a, action);
            thread::sleep(Duration::from_millis(60));
            let after = pointer_and_focus();
            if after == before || !reply.0 {
                return (after == before, reply.1);
            }
            last = format!("{before:?} became {after:?}: {}", reply.1);
            let _ = activate_pid(cover_pid);
            thread::sleep(Duration::from_millis(300));
        }
        (false, last)
    };

    // -------------------------------------------------------------------------
    // 1. Service startup, discovery, and reading (`see`, `windows`, `apps`, `screens`)
    // -------------------------------------------------------------------------
    let started = Instant::now();
    let (ok, listing) = dc(a, &["see", &title]);
    r.check(
        "first command starts service and reads covered window",
        ok && listing.contains("Alpha") && started.elapsed() < Duration::from_secs(8),
        format!("{} ms | {listing}", started.elapsed().as_millis()),
    );
    r.check(
        "no window chrome or scrollbar noise in a read",
        !listing.contains("AXCloseButton") && !listing.contains("AXMinimizeButton") && !listing.contains("AXScrollBar"),
        "",
    );
    let (ok, wins) = dc(a, &["windows", &title]);
    r.check("windows lists the throwaway window", ok && wins.contains(&title), &wins);
    let (ok, app_list) = dc(a, &["apps"]);
    r.check("apps lists running applications", ok && !app_list.is_empty(), &app_list);
    let (ok, screen_list) = dc(a, &["screens"]);
    r.check("screens lists the primary display", ok && screen_list.contains("primary"), &screen_list);

    let alpha = ref_of(&listing, "\"Alpha\"");
    let beta = ref_of(&listing, "\"Beta\"");
    let (_, again) = dc(a, &["see"]);
    r.check("reading again with nothing changed says so", again == "no change", &again);
    let (_, full) = dc(a, &["see", "-f"]);
    r.check("-f gives the whole list back", full.contains("Alpha") && full.contains("Wrap"), format!("{} chars", full.len()));
    let (_, found) = dc(a, &["see", "--find", "wrap"]);
    r.check("--find narrows the list", found.lines().count() == 2 && found.contains("Wrap"), &found);
    let (ok, all_list) = dc(a, &["see", "-a"]);
    r.check("-a reads including off-screen controls", ok && all_list.contains("Alpha"), format!("{} chars", all_list.len()));

    // -------------------------------------------------------------------------
    // 2. Covered-window background controls (`click`, `do`, `set`, `get`, `is`, `table`, `select`, `scroll`, `wait`)
    // -------------------------------------------------------------------------
    let (ok, reply) = dc(a, &["click", &alpha]);
    r.check("click reaches a covered window", ok && form.wait_for("click Alpha"), &reply);
    r.check("and the reply is only what changed", reply.lines().count() <= 4 && reply.contains("Pressed Alpha"), &reply);

    let (ok, reply) = dc(a, &["click", "Beta"]);
    r.check("a control can be clicked by name with no read", ok && form.wait_for("click Beta"), &reply);

    let (ok, reply) = dc(a, &["click", &alpha, &beta]);
    r.check(
        "several refs run as one command",
        ok && reply.starts_with("ok 2 steps") && form.wait_for_count("click Alpha", 2, Duration::from_secs(3)),
        &reply,
    );

    let (ok, reply) = dc(a, &["do", "click Wrap; set Field 'hello there'; key tab"]);
    r.check(
        "do runs mixed steps with one reply",
        ok && reply.starts_with("ok 3 steps") && form.wait_for("wrap True") && form.wait_for("field hello there"),
        &reply,
    );

    let (ok, yes_wrap) = dc(a, &["is", "Wrap", "on"]);
    r.check("is reports checkbox state on", ok && yes_wrap == "yes", &yes_wrap);
    let (ok, yes_en) = dc(a, &["is", "Alpha", "enabled"]);
    r.check("is reports enabled control", ok && yes_en == "yes", &yes_en);
    let (ok, _) = dc(a, &["uncheck", "Wrap"]);
    let (ok2, off_wrap) = dc(a, &["is", "Wrap", "off"]);
    r.check("uncheck clears checkbox and is reports off", ok && ok2 && off_wrap == "yes" && form.wait_for("wrap False"), &off_wrap);
    let (ok, already) = dc(a, &["uncheck", "Wrap"]);
    r.check("uncheck on an already-off box is a no-op", ok && already.contains("already off"), &already);
    let (ok, _) = dc(a, &["check", "Wrap"]);
    r.check("check turns checkbox back on", ok && dc(a, &["is", "Wrap", "on"]).1 == "yes", "");

    let field = ref_of(&dc(a, &["see", "--find", "hello"]).1, "hello");
    let (ok, text) = dc(a, &["get", &field]);
    r.check("get returns a control's text", ok && text == "hello there", &text);

    let (ok, secret_reply) = dc(a, &["get", "Secret"]);
    r.check("get refuses a password field", !ok && secret_reply.contains("password"), &secret_reply);

    let (ok, tbl) = dc(a, &["table", "Rows"]);
    r.check(
        "table reads headers and rows",
        ok && tbl.contains("30 rows, 2 columns") && tbl.contains("Item\tNote") && tbl.contains("Row 1\tInfo 1"),
        &tbl,
    );
    let (ok, tbl_page) = dc(a, &["table", "Rows", "--from", "5"]);
    r.check("table --from paginates rows", ok && tbl_page.contains("Row 5\tInfo 5") && !tbl_page.contains("Row 1\tInfo 1"), &tbl_page);

    let (ok, reply) = dc(a, &["select", "Colour", "Green"]);
    r.check("select picks a pop-up menu entry", ok && form.wait_for("colour Green"), &reply);

    let row2 = ref_of(&dc(a, &["see", "--find", "Row 2"]).1, "Row 2");
    let (ok, reply) = dc(a, &["click", &row2]);
    r.check("a table row can be selected in the background", ok && form.wait_for("row Row 2"), &reply);

    let (ok, reply) = dc(a, &["scroll", "Rows", "down", "2"]);
    r.check("a scrollable list scrolls", ok, &reply);

    let (ok, reply) = dc(a, &["wait", "Pressed Beta", "--ms", "2000"]);
    r.check("wait succeeds when text is present", ok && (reply.contains("found") || reply.contains("waited")), &reply);
    let (ok, reply) = dc(a, &["wait", "never-appears-xyz", "--ms", "300"]);
    r.check("wait times out cleanly for missing text", !ok && reply.contains("timed out"), &reply);

    let alpha_before_dry = form.count("click Alpha");
    let (ok, dry) = dc(a, &["do", "--dry", "click Alpha; set Field dryrun"]);
    r.check(
        "do --dry previews steps without executing",
        ok && dry.contains("nothing done") && form.count("click Alpha") == alpha_before_dry,
        &dry,
    );

    // -------------------------------------------------------------------------
    // 3. Menu bar (`AXMenuBar`), shortcuts, risky keys, and zero pointer/focus disruption
    // -------------------------------------------------------------------------
    let (same, reply) = unmoved(&["click", "Alpha"]);
    r.check("background work leaves the pointer and focus alone", same, &reply);

    let (same, reply) = unmoved(&["click", "File", "Save"]);
    r.check("a menu bar item runs in the background without mouse or focus", same && form.wait_for("menu Save"), &reply);

    let (same, reply) = unmoved(&["click", "Classic"]);
    r.check("clicking a menu bar title lists its entries without opening", same && reply.contains("Pick"), &reply);

    let (same, reply) = unmoved(&["click", "Pick"]);
    r.check("and its entry runs in the background with no mouse", same && form.wait_for("menu Pick"), &reply);

    let (ok, reply) = dc(a, &["click", "Unavailable"]);
    r.check("a disabled menu bar entry is refused", !ok && reply.contains("disabled"), &reply);

    let save_before = form.count("menu Save");
    let (same, reply) = unmoved(&["key", "cmd+s"]);
    r.check(
        "a menu shortcut fires in the background via AXMenuBar",
        same && form.wait_for_count("menu Save", save_before + 1, Duration::from_secs(3)),
        &reply,
    );

    let (ok, reply) = dc(a, &["key", "cmd+q"]);
    r.check("a risky shortcut (cmd+q) is refused without --force", !ok && (reply.contains("--force") || reply.contains("quit")), &reply);

    // -------------------------------------------------------------------------
    // 4. Stable refs across rebuild & disappearance
    // -------------------------------------------------------------------------
    let (_, reply) = dc(a, &["click", "Rebuild"]);
    r.check("a rebuilt control keeps its ref", form.wait_for("rebuilt") && !reply.contains(&format!("- {beta}")), &reply);
    let beta_before = form.count("click Beta");
    let (ok, reply) = dc(a, &["click", &beta]);
    r.check("and that ref still works", ok && form.wait_for_count("click Beta", beta_before + 1, Duration::from_secs(3)), &reply);

    let (_, reply) = dc(a, &["click", "Vanish"]);
    r.check("a control that disappears is reported", form.wait_for("vanished") && reply.contains(&format!("- {beta}")), &reply);
    let (ok, reply) = dc(a, &["click", &beta]);
    r.check("and its ref says it is gone", !ok && reply.contains("gone"), &reply);

    // -------------------------------------------------------------------------
    // 5. Modal dialog / sheet
    // -------------------------------------------------------------------------
    let (ok, reply) = dc(a, &["click", "Dialog"]);
    r.check("a click that opens a sheet dialog returns cleanly", ok && form.wait_for("dialog open"), &reply);
    r.check("and the dialog is announced with its controls", reply.contains("Are you sure") && reply.contains("OK"), &reply);
    let ok_button = ref_of(&reply, "\"OK\"");
    let ok_target = if ok_button.is_empty() { "OK" } else { ok_button.as_str() };
    let (ok, reply) = dc(a, &["click", ok_target]);
    r.check("the dialog can be answered", ok && form.wait_for("dialog closed"), &reply);

    // -------------------------------------------------------------------------
    // 6. Canvas drawing, shapes, mouse buttons, and modifiers (works with AX alone!)
    // -------------------------------------------------------------------------
    let ups_before = form.count("up Left");
    let (same, reply) = unmoved(&["draw", "Pad", "40,40 160,90 220,50; 40,130 220,130", "--smooth"]);
    r.check(
        "draw executes multiple smooth strokes on the canvas in the background",
        same && form.wait_for_count("up Left", ups_before + 2, Duration::from_secs(3)),
        &reply,
    );

    let downs_before = form.line_count("down Left");
    let (same, reply) = unmoved(&["draw", "Pad", "rect 60,50 40,30; circle 150,80 20"]);
    let _ = form.wait_for_line_count("down Left", downs_before + 2, Duration::from_secs(3));
    let points: Vec<(i32, i32)> = form
        .text()
        .lines()
        .filter(|l| l.starts_with("down Left"))
        .skip(downs_before)
        .filter_map(|l| {
            let (x, y) = l.split(' ').nth(2)?.split_once(',')?;
            Some((x.parse().ok()?, y.parse().ok()?))
        })
        .collect();
    let apart = match points[..] {
        [rect_pt, circle_pt, ..] => Some((circle_pt.0 - rect_pt.0, circle_pt.1 - rect_pt.1)),
        _ => None,
    };
    r.check(
        "draw takes shapes by name with accurate relative geometry",
        same && apart.is_some_and(|(dx, dy)| (dx - 110).abs() <= 2 && (dy - 30).abs() <= 2),
        format!("{apart:?} | {reply}"),
    );

    let has_pressed = |button: &str, keys: &[&str]| {
        form.text()
            .lines()
            .any(|l| l.starts_with(&format!("down {button}")) && keys.iter().all(|k| l.contains(k)))
    };

    let (same, reply) = unmoved(&["draw", "Pad", "40,70 220,70", "--button", "middle", "--with", "shift"]);
    r.check(
        "draw can use the middle button with Shift held",
        same && form.wait_for("up Middle") && has_pressed("Middle", &["Shift"]),
        &reply,
    );

    let ctrl_alt_ups = form.count("up Left");
    let (same, reply) = unmoved(&["draw", "Pad", "40,90 220,90", "--with", "ctrl+alt"]);
    r.check(
        "draw can hold Ctrl and Option/Alt",
        same && form.wait_for_count("up Left", ctrl_alt_ups + 1, Duration::from_secs(3)) && has_pressed("Left", &["Control", "Option"]),
        &reply,
    );

    let (same, reply) = unmoved(&["draw", "Pad", "40,110 220,110", "--button", "right"]);
    r.check(
        "draw can use the right button",
        same && form.wait_for("down Right") && form.wait_for("up Right"),
        &reply,
    );

    // A covered window takes a stroke while the front app stays the front app.
    let ups_before = form.count("up Left");
    let (same, reply) = unmoved(&["draw", "Pad", "40,150 200,150 220,170"]);
    r.check(
        "a covered window receives a stroke and the front app stays in front",
        same && form.wait_for_count("up Left", ups_before + 1, Duration::from_secs(3)) && frontmost_pid() == Some(cover_pid),
        &reply,
    );

    // Pen pressure: the form reads back the pressure it was sent.
    let before_pen = form.line_count("pressure ");
    let (same, reply) = unmoved(&["draw", "Pad", "40,170 220,170 --pressure 0.2-0.9"]);
    let got_pressure = form.wait_for_line_count("pressure ", before_pen + 1, Duration::from_secs(3));
    let pen = last_pressure(&form.text());
    r.check(
        "draw --pressure reaches the app as tablet pressure",
        same && got_pressure && pen.is_some_and(|(lo, hi, tablet)| tablet && lo < 0.4 && hi > 0.7),
        format!("{pen:?} | {reply}"),
    );
    let before_plain = form.line_count("pressure ");
    let (same, reply) = unmoved(&["draw", "Pad", "40,190 220,190"]);
    let _ = form.wait_for_line_count("pressure ", before_plain + 1, Duration::from_secs(3));
    r.check(
        "a draw without --pressure sends no tablet events",
        same && last_pressure(&form.text()).is_some_and(|(_, _, tablet)| !tablet),
        &reply,
    );

    // Minimized window: it is drawn in while covered and minimized again, or refused honestly.
    let _ = dc(a, &["see", &title]);
    let (ok, reply) = dc(a, &["place", "min", "-w", &title]);
    thread::sleep(Duration::from_millis(500));
    let was_minimized = ax_minimized(form.pid() as i32, None);
    let _ = activate_pid(cover_pid);
    thread::sleep(Duration::from_millis(200));
    if ok && was_minimized == Some(true) {
        let (front_before, ups_before) = (frontmost_pid(), form.count("up Left"));
        let (ok, reply) = dc(a, &["draw", "Pad", "40,60 200,60 220,90"]);
        let got = form.wait_for_count("up Left", ups_before + 1, Duration::from_secs(3));
        let started = Instant::now();
        while ax_minimized(form.pid() as i32, None) != Some(true) && started.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(100));
        }
        let (still_min, front_after) = (ax_minimized(form.pid() as i32, None), frontmost_pid());
        r.check(
            "a minimized window takes the stroke and ends minimized, or is refused honestly",
            front_after == front_before
                && still_min == Some(true)
                && if ok { got && reply.contains("event") } else { !got && reply.contains("window is minimized") },
            format!("ok={ok} stroke={got} minimized={still_min:?} front={front_before:?}->{front_after:?} | {reply}"),
        );
        let _ = dc(a, &["place", "restore"]);
        // Whatever deskcrew did, the rest of the suite needs the form back on screen.
        let _ = ax_minimized(form.pid() as i32, Some(false));
        thread::sleep(Duration::from_millis(400));
        let _ = activate_pid(cover_pid);
        thread::sleep(Duration::from_millis(300));
    } else {
        r.skip("a minimized window takes the stroke and ends minimized, or is refused honestly", format!("could not minimize the form: {ok} {was_minimized:?} {reply}"));
    }

    let before_outside = form.count("down ");
    let (ok, reply) = dc(a, &["draw", "Pad", "40,40 4000,40"]);
    r.check(
        "a stroke leaving the window is refused before starting",
        !ok && reply.contains("refused") && form.count("down ") == before_outside,
        &reply,
    );

    let (ok, reply) = dc(a, &["draw", "Pad", "40,40 200,40", "--button", "side"]);
    r.check("an unknown --button is refused", !ok && reply.contains("--button takes"), &reply);
    let (ok, reply) = dc(a, &["draw", "Pad", "40,40 200,40", "--with", "hyper"]);
    r.check("an unknown --with modifier is refused", !ok && reply.contains("unknown modifier"), &reply);
    let (ok, reply) = dc(a, &["draw", "Pad", "circle 100,100 0"]);
    r.check("a shape that cannot be drawn says why", !ok && reply.contains("radius"), &reply);

    let (ok, reply) = dc(a, &["click", "Pad", "--double"]);
    r.check("click --double delivers a double-click", ok && form.wait_for("double "), &reply);

    let right_before = form.count("down Right");
    let (ok, reply) = dc(a, &["click", "Pad", "--right"]);
    r.check(
        "click --right delivers a right-click",
        ok && form.wait_for_count("down Right", right_before + 1, Duration::from_secs(3)),
        &reply,
    );

    let (ok, reply) = dc(a, &["click", "Pad", "--mouse"]);
    r.check("--mouse is cleanly refused on macOS", !ok && reply.contains("refused") && reply.contains("cursor"), &reply);

    // -------------------------------------------------------------------------
    // 7. Pictures (`shot`), coordinate mapping, and Vision OCR (Screen Recording gated)
    // -------------------------------------------------------------------------
    if has_screen {
        let (ok, shot) = dc(a, &["shot"]);
        let path = shot_path(&shot).unwrap_or_default();
        r.check("a covered window can be pictured", ok && shot.contains("scale") && !path.is_empty(), &shot);

        let (_, unchanged) = dc(a, &["shot"]);
        r.check("the same picture is not produced twice", unchanged == "unchanged", &unchanged);

        let pic = Picture::try_open(&path);
        let pad_yellow = pic.as_ref().ok().and_then(|p| p.find_color_bbox((250, 240, 0), 45));
        r.check(
            "the picture shows the covered window (yellow Pad), not the blue cover",
            pad_yellow.is_some(),
            format!("{pad_yellow:?}"),
        );

        let (ok, marks_reply) = dc(a, &["shot", "--marks"]);
        let marks_path = shot_path(&marks_reply).unwrap_or_default();
        let marks_ok = ok && !marks_path.is_empty() && Picture::try_open(&marks_path).is_ok_and(|p| p.find_color((220, 0, 0), 25).is_some());
        r.check("shot --marks draws control boxes on the screenshot", marks_ok, &marks_reply);

        let _ = dc(a, &["set", "Field", "tiny"]);
        let (ok, part) = dc(a, &["shot", "--changed"]);
        r.check("shot --changed pictures only what changed", ok && part.contains("changed part"), &part);

        let (ok, full_shot) = dc(a, &["shot", "-f"]);
        let full_path = shot_path(&full_shot).unwrap_or_default();
        if ok && !full_path.is_empty() {
            let full_pic = Picture::open(&full_path);
            if let Some((x0, y0, x1, y1)) = full_pic.find_color_bbox((250, 240, 0), 45) {
                let bw = x1.saturating_sub(x0);
                let bh = y1.saturating_sub(y0);
                let click_x = x0 + bw / 3;
                let click_y = y0 + bh / 2;
                let coord = format!("{click_x},{click_y}");
                let left_before = form.count("down Left");
                let (same, reply) = unmoved(&["click", &coord]);
                r.check(
                    "a shot x,y click lands inside the covered Pad without moving pointer or focus",
                    same && form.wait_for_count("down Left", left_before + 1, Duration::from_secs(3)),
                    format!("at {coord} | {reply}"),
                );
                let drag_to = format!("{},{}", x0 + (bw * 2) / 3, y0 + bh / 2);
                let up_before = form.count("up Left");
                let (same, reply) = unmoved(&["drag", &coord, &drag_to]);
                r.check(
                    "drag using shot x,y coordinates works in the background",
                    same && form.wait_for_count("up Left", up_before + 1, Duration::from_secs(3)),
                    format!("{coord}->{drag_to} | {reply}"),
                );
            } else {
                r.check("a shot x,y click lands inside the covered Pad without moving pointer or focus", false, "yellow Pad not found in full shot");
                r.check("drag using shot x,y coordinates works in the background", false, "yellow Pad not found in full shot");
            }
        } else {
            r.check("a shot x,y click lands inside the covered Pad without moving pointer or focus", false, &full_shot);
            r.check("drag using shot x,y coordinates works in the background", false, &full_shot);
        }

        let (ok, reply) = dc(a, &["click", "4000,4000", "--real"]);
        r.check("a click outside the window is refused", !ok && reply.contains("refused"), &reply);

        let (ok, reg) = dc(a, &["shot", "--region", "140,100,200,150"]);
        r.check("shot --region captures a screen region", ok && reg.contains("scale"), &reg);

        // Vision OCR on the AX-invisible OcrCanvasView via see's blind_spot.
        let (ok, ocr_see) = dc(a, &["see", "-f"]);
        let ocr_found = ok && (ocr_see.contains("VISION") || ocr_see.contains("TARGET") || ocr_see.contains("CANVAS"));
        let ocr_tail = ocr_see.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ");
        r.check("Vision OCR reads text drawn on an AX-invisible canvas", ocr_found, &ocr_tail);
        if let Some(pt) = parse_ocr_point(&ocr_see, "TARGET")
            .or_else(|| parse_ocr_point(&ocr_see, "VISION"))
            .or_else(|| parse_ocr_point(&ocr_see, "CANVAS"))
        {
            let (ok, reply) = dc(a, &["click", &pt]);
            r.check("clicking OCR-reported x,y hits the OCR canvas", ok && form.wait_for("ocr_click "), format!("{pt} | {reply}"));
        } else {
            r.check("clicking OCR-reported x,y hits the OCR canvas", false, "no OCR x,y reported in see -f");
        }
    } else {
        let started_shot = Instant::now();
        let (ok, shot_err) = dc(a, &["shot"]);
        r.check(
            "without Screen Recording, shot fails cleanly without hanging",
            !ok && shot_err.to_lowercase().contains("screen recording") && started_shot.elapsed() < Duration::from_secs(5),
            format!("{} ms | {shot_err}", started_shot.elapsed().as_millis()),
        );
        let reason = "Screen Recording permission unavailable (hosted runner)";
        r.skip("a covered window can be pictured", reason);
        r.skip("the same picture is not produced twice", reason);
        r.skip("the picture shows the covered window (yellow Pad), not the blue cover", reason);
        r.skip("shot --marks draws control boxes on the screenshot", reason);
        r.skip("shot --changed pictures only what changed", reason);
        r.skip("a shot x,y click lands inside the covered Pad without moving pointer or focus", reason);
        r.skip("drag using shot x,y coordinates works in the background", reason);
        r.skip("a click outside the window is refused", reason);
        r.skip("shot --region captures a screen region", reason);
        r.skip("Vision OCR reads text drawn on an AX-invisible canvas", reason);
        r.skip("clicking OCR-reported x,y hits the OCR canvas", reason);
    }

    // -------------------------------------------------------------------------
    // 8. Focus give-back after --real AND person's own window switches
    // -------------------------------------------------------------------------
    let _ = activate_pid(cover_pid);
    thread::sleep(Duration::from_millis(120));
    let front_before = frontmost_pid();
    let (ok, reply) = dc(a, &["type", "Field", " real", "--real"]);
    thread::sleep(Duration::from_millis(150));
    let front_after = frontmost_pid();
    r.check(
        "--real types with the real keyboard and gives focus back",
        ok && form.wait_for("real") && front_before == Some(cover_pid) && front_after == Some(cover_pid),
        format!("before={front_before:?} after={front_after:?} | {reply}"),
    );

    let (ok, reply) = dc(a, &["key", "cmd+a", "--real"]);
    thread::sleep(Duration::from_millis(150));
    let front_after_key = frontmost_pid();
    r.check(
        "--real shortcut runs and gives focus back",
        ok && front_after_key == Some(cover_pid),
        format!("after={front_after_key:?} | {reply}"),
    );

    // Person minimizes their window while the agent works: it stays in the Dock.
    let minimize = "a window minimized while an agent works stays minimized";
    let _ = ax_minimized(cover_pid, Some(true));
    let started = Instant::now();
    while ax_minimized(cover_pid, None) != Some(true) && started.elapsed() < Duration::from_secs(3) {
        thread::sleep(Duration::from_millis(50));
    }
    if ax_minimized(cover_pid, None) != Some(true) {
        r.skip(minimize, "the cover did not minimize");
    } else {
        let (ok, reply) = dc(a, &["do", "click Alpha; type Field ' dock'; click Alpha"]);
        thread::sleep(Duration::from_millis(400));
        let after = ax_minimized(cover_pid, None);
        r.check(minimize, ok && after == Some(true), format!("minimized={after:?} front={:?} | {reply}", frontmost_pid()));
    }
    let _ = ax_minimized(cover_pid, Some(false));
    thread::sleep(Duration::from_millis(600));
    let _ = activate_pid(cover_pid);
    thread::sleep(Duration::from_millis(120));

    // Person switches focus to a new foreground window themselves: subsequent background commands
    // on `form` must NOT yank focus back to `cover` or `form`.
    let switched_title = format!("deskcrew-switch-{stamp}");
    let switched_win = open_mac_form(&form_bin, &work, &switched_title, 220, 140, &["--cover"]);
    let switched_pid = switched_win.pid() as i32;
    let act_ok = activate_pid(switched_pid);
    let mut switched = act_ok && frontmost_pid() == Some(switched_pid);
    let mut focus_probe = String::new();
    if !switched {
        // Use a separate agent name so agent `a` keeps `form` as its current window.
        let (f_ok, f_rep) = dc("probe", &["focus", "-w", &switched_title]);
        thread::sleep(Duration::from_millis(120));
        switched = frontmost_pid() == Some(switched_pid);
        focus_probe = format!("focus=({f_ok},'{f_rep}')");
    }
    if !switched {
        r.skip(
            "person's own window switch is respected and never yanked back",
            format!(
                "runner limit: {focus_probe} activate={act_ok} pid={switched_pid} front={:?}",
                frontmost_pid()
            ),
        );
    } else {
        let (ok, reply) = dc(a, &["click", "Alpha"]);
        thread::sleep(Duration::from_millis(120));
        let kept_front = frontmost_pid();
        r.check(
            "person's own window switch is respected and never yanked back",
            ok && kept_front == Some(switched_pid),
            format!("switched={switched} expected={switched_pid} got={kept_front:?} | {reply}"),
        );
    }
    switched_win.close();
    thread::sleep(Duration::from_millis(120));

    // -------------------------------------------------------------------------
    // 9. Quiet mode (`on`, `off`, `status`, refusals, background AX allowed)
    // -------------------------------------------------------------------------
    let (ok, q_init) = dc(a, &["quiet", "status"]);
    r.check("quiet mode starts off", ok && q_init.contains("quiet: off"), &q_init);
    let (ok, q_on) = dc(a, &["quiet", "on"]);
    r.check("quiet on activates quiet mode", ok && q_on.contains("quiet: on"), &q_on);

    let (ok, rep) = dc(a, &["focus"]);
    r.check("quiet mode refuses focus", !ok && rep.contains("quiet mode is on"), &rep);
    let (ok, rep) = dc(a, &["click", "Alpha", "--real"]);
    r.check("quiet mode refuses --real", !ok && rep.contains("quiet mode is on"), &rep);
    let (ok, rep) = dc(a, &["click", "Alpha", "--mouse"]);
    r.check("quiet mode refuses --mouse", !ok && rep.contains("quiet mode is on"), &rep);
    let (ok, rep) = dc(a, &["launch", "TextEdit", "--front"]);
    r.check("quiet mode refuses launch --front", !ok && rep.contains("quiet mode is on"), &rep);
    let (ok, rep) = dc(a, &["down", "shift"]);
    r.check("quiet mode refuses down", !ok && rep.contains("quiet mode is on"), &rep);

    let alpha_before_quiet_do = form.count("click Alpha");
    let (ok, rep) = dc(a, &["do", "click Alpha; click Alpha --real"]);
    r.check(
        "quiet mode refuses a do containing --real before any step runs",
        !ok && rep.contains("quiet mode is on") && form.count("click Alpha") == alpha_before_quiet_do,
        &rep,
    );

    let alpha_before_quiet_ax = form.count("click Alpha");
    let (ok, rep) = dc(a, &["click", "Alpha"]);
    r.check(
        "quiet mode still allows background AX clicks",
        ok && form.wait_for_count("click Alpha", alpha_before_quiet_ax + 1, Duration::from_secs(3)),
        &rep,
    );

    let (ok, q_off) = dc(a, &["quiet", "off"]);
    r.check("quiet off disables quiet mode", ok && q_off.contains("quiet: off"), &q_off);

    // -------------------------------------------------------------------------
    // 10. Clipboard (`clip`, `clip set`, `clip clear`, `type --paste` restoring text & PNG)
    // -------------------------------------------------------------------------
    let (ok_set, _) = dc(a, &["clip", "set", "deskcrew clipboard"]);
    let (ok_get, clip_val) = dc(a, &["clip"]);
    r.check("clip set and clip round-trip text", ok_set && ok_get && clip_val == "deskcrew clipboard", &clip_val);

    let (ok_clr, _) = dc(a, &["clip", "clear"]);
    let (ok_empty, clip_empty) = dc(a, &["clip"]);
    r.check("clip clear empties the clipboard", ok_clr && ok_empty && clip_empty.contains("no text"), &clip_empty);

    let _ = dc(a, &["clip", "set", "keep person text"]);
    let _ = dc(a, &["set", "Field", "base"]);
    let (ok_paste, paste_rep) = dc(a, &["type", "Field", " pasted", "--paste"]);
    let (_, after_field) = dc(a, &["get", "Field"]);
    let (_, after_clip) = dc(a, &["clip"]);
    r.check(
        "type --paste inserts text and restores the person's text clipboard",
        ok_paste && after_field.contains("pasted") && after_clip == "keep person text",
        format!("field='{after_field}' clip='{after_clip}' | {paste_rep}"),
    );

    let png_file = work.join("clip-test.png");
    write_solid_png(&png_file, 8, 8, (208, 111, 89)).expect("write test png");
    let png_before = pasteboard_set_png(&png_file);
    let (ok_img_paste, img_rep) = dc(a, &["type", "Field", " img", "--paste"]);
    let png_after = pasteboard_png_len();
    r.check(
        "type --paste restores a binary PNG on the clipboard",
        ok_img_paste && png_before > 0 && png_after == png_before,
        format!("before={png_before} after={png_after} | {img_rep}"),
    );

    // -------------------------------------------------------------------------
    // 11. Multi-agent concurrency (3 agents in 3 windows + 2 agents in 1 window)
    // -------------------------------------------------------------------------
    let second = format!("deskcrew-b-{stamp}");
    let third = format!("deskcrew-c-{stamp}");
    let form_b = open_mac_form(&form_bin, &work, &second, 840, 100, &["--no-activate"]);
    let form_c = open_mac_form(&form_bin, &work, &third, 840, 580, &["--no-activate"]);
    let script = |n: usize| (0..n).map(|_| "click Alpha").collect::<Vec<_>>().join("; ");
    let solo = script(4);

    let started = Instant::now();
    let (ok, _) = dc("Cursor", &["do", &solo, "-w", &second]);
    let one_agent = started.elapsed();
    r.check("one agent alone, for comparison", ok && form_b.wait_for_count("click Alpha", 4, Duration::from_secs(3)), format!("{} ms", one_agent.as_millis()));

    let started = Instant::now();
    thread::scope(|scope| {
        for (agent, window) in [("Cursor", second.clone()), ("fx", third.clone()), ("Claude Code", title.clone())] {
            let solo = &solo;
            let runner = &runner;
            scope.spawn(move || runner.run(agent, &["do", solo, "-w", &window]));
        }
    });
    let together = started.elapsed();
    r.check(
        "three agents in three windows run in parallel",
        together < one_agent * 3 + Duration::from_millis(500),
        format!("{} ms vs {} ms alone", together.as_millis(), one_agent.as_millis()),
    );
    r.check(
        "and nothing crossed between them",
        form_b.wait_for_count("click Alpha", 8, Duration::from_secs(3)) && form_c.wait_for_count("click Alpha", 4, Duration::from_secs(3)),
        format!("b={} c={}", form_b.count("click Alpha"), form_c.count("click Alpha")),
    );

    let before_beta = form_b.count("click Beta");
    let beta_script = solo.replace("Alpha", "Beta");
    thread::scope(|scope| {
        for agent in ["one", "two"] {
            let beta_script = &beta_script;
            let second = &second;
            let runner = &runner;
            scope.spawn(move || runner.run(agent, &["do", beta_script, "-w", second]));
        }
    });
    r.check(
        "two agents in one window take turns cleanly",
        form_b.wait_for_count("click Beta", before_beta + 8, Duration::from_secs(5)),
        format!("beta={}", form_b.count("click Beta") - before_beta),
    );

    let (_, status) = dc(a, &["status"]);
    r.check("each agent is tracked by name", status.contains("Cursor") && status.contains("fx"), &status);

    // -------------------------------------------------------------------------
    // 12. Window closing, error messages, and clean stdout pipe
    // -------------------------------------------------------------------------
    form_c.close();
    thread::sleep(Duration::from_millis(400));
    let (ok, reply) = dc("fx", &["click", "Alpha"]);
    r.check("a closed window is reported plainly", !ok && reply.contains("closed"), &reply);

    let (ok, reply) = dc(a, &["see", "no-such-window"]);
    r.check("an unknown window is named", !ok && reply.contains("no-such-window"), &reply);

    let (ok, reply) = dc(a, &["launch", "no-such-app-xyz"]);
    r.check("launching an unknown app is refused", !ok && reply.contains("no app named"), &reply);

    let mut child = runner.command(a, &["status"]).stdout(Stdio::piped()).spawn().expect("status spawns");
    let mut piped = String::new();
    child.stdout.take().unwrap().read_to_string(&mut piped).expect("read piped stdout");
    let _ = child.wait();
    r.check("output arrives on a pipe and the pipe closes", piped.contains("running"), &piped);

    form.close();
    cover.close();
    form_b.close();
    let (ok, bye) = dc(a, &["quit"]);
    r.check("quit shuts down the service cleanly", ok && bye.contains("bye"), &bye);
    let (ok, again) = dc(a, &["quit"]);
    r.check("quit returns once the service has gone, and a second quit starts nothing", ok && again == "no deskcrew service was running", &again);

    r.finish();
}
