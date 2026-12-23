// Drives real windows, so it only runs when asked:
//   cargo test --release --test desktop -- --ignored --nocapture --test-threads=1
// Every window it touches is a throwaway it opened itself.
#![cfg(windows)]

mod common;

use common::{Report, Runner, ThrowawayWindow, WorkDir, dc, picture, ref_of, shot_path, test_script};
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, POINT},
    UI::{
        Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, VK_CONTROL, VK_ESCAPE, VK_MENU, keybd_event},
        WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, EnumWindows, GWL_EXSTYLE, GetClassNameW, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowDisplayAffinity,
            GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, MSG, MSLLHOOKSTRUCT, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SetForegroundWindow, SetWindowPos, SetWindowsHookExW, WS_EX_LAYERED,
        },
    },
};

/// Every synthetic mouse event on the machine: the proof that nobody took the person's cursor.
static SYNTHETIC: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn watch_mouse(code: i32, wparam: usize, lparam: isize) -> isize {
    unsafe {
        if code >= 0 && (*(lparam as *const MSLLHOOKSTRUCT)).flags & 1 != 0 {
            SYNTHETIC.fetch_add(1, Ordering::SeqCst);
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }
}

fn watch_for_synthetic_mouse() {
    thread::spawn(|| unsafe {
        SetWindowsHookExW(14, Some(watch_mouse), std::ptr::null_mut(), 0);
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
    });
    thread::sleep(Duration::from_millis(200));
}

struct Form;

impl Form {
    fn open(work: &Path, title: &str, x: i32, y: i32) -> ThrowawayWindow {
        Form::open_script(work, "form.ps1", title, x, y)
    }

    fn open_script(work: &Path, name: &str, title: &str, x: i32, y: i32) -> ThrowawayWindow {
        Form::open_script_as(work, name, title, x, y, false)
    }

    /// A window that is shown without taking the keyboard, for checks that run while someone
    /// uses the PC (form.ps1 and layered.ps1 only).
    fn open_quiet(work: &Path, name: &str, title: &str, x: i32, y: i32) -> ThrowawayWindow {
        Form::open_script_as(work, name, title, x, y, true)
    }

    fn open_script_as(work: &Path, name: &str, title: &str, x: i32, y: i32, quiet: bool) -> ThrowawayWindow {
        Form::open_script_on("powershell.exe", Duration::from_secs(10), work, name, title, x, y, quiet)
    }

    /// Run by `host`, Windows PowerShell or PowerShell 7, given `patience` to show its window.
    #[allow(clippy::too_many_arguments)]
    fn open_script_on(host: &str, patience: Duration, work: &Path, name: &str, title: &str, x: i32, y: i32, quiet: bool) -> ThrowawayWindow {
        let log = work.join(format!("{title}.log"));
        let script = test_script(name);
        let mut cmd = Command::new(host);
        cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-STA", "-File"])
            .arg(&script)
            .args(["-Title", title])
            .arg("-Log")
            .arg(&log)
            .args(["-X", &x.to_string(), "-Y", &y.to_string()]);
        if quiet {
            cmd.arg("-Quiet");
        }
        cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        ThrowawayWindow::spawn(cmd, log, "ready", patience)
    }
}

fn pointer_and_focus() -> ((i32, i32), usize) {
    let mut point = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut point);
        ((point.x, point.y), GetForegroundWindow() as usize)
    }
}

unsafe extern "system" fn gather(hwnd: HWND, list: LPARAM) -> i32 {
    unsafe {
        let mut name = [0u16; 32];
        let got = GetClassNameW(hwnd, name.as_mut_ptr(), 32);
        if String::from_utf16_lossy(&name[..got as usize]) == "deskcrew" {
            (*(list as *mut Vec<usize>)).push(hwnd as usize);
        }
    }
    1
}

fn overlay_windows() -> Vec<usize> {
    let mut list: Vec<usize> = Vec::new();
    unsafe { EnumWindows(Some(gather), &mut list as *mut _ as LPARAM) };
    list
}

fn press_stop_hotkey() {
    unsafe {
        keybd_event(VK_CONTROL as u8, 0, 0, 0);
        keybd_event(VK_MENU as u8, 0, 0, 0);
        keybd_event(VK_ESCAPE as u8, 0, 0, 0);
        keybd_event(VK_ESCAPE as u8, 0, KEYEVENTF_KEYUP, 0);
        keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
        keybd_event(VK_CONTROL as u8, 0, KEYEVENTF_KEYUP, 0);
    }
}

#[test]
#[ignore = "drives real windows"]
fn everything_on_a_real_desktop() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let work = WorkDir::new("deskcrew-e2e");
    let stamp = work.stamp().to_string();
    let mut r = Report::new();
    let _ = dc("t", &["quit"]);
    thread::sleep(Duration::from_millis(300));
    watch_for_synthetic_mouse();

    let title = format!("deskcrew-a-{stamp}");
    let form = Form::open(work.path(), &title, 200, 120);
    let cover = Form::open(work.path(), &format!("deskcrew-cover-{stamp}"), 200, 120);
    let a = "Claude Code";
    // Measured around one action at a time, so a person using the mouse meanwhile cannot fail it.
    let unmoved = |action: &[&str]| {
        let mut last = String::new();
        for _ in 0..6 {
            let before = pointer_and_focus();
            let injected = SYNTHETIC.load(Ordering::SeqCst);
            let reply = dc(a, action);
            thread::sleep(Duration::from_millis(60));
            let after = pointer_and_focus();
            let clean = SYNTHETIC.load(Ordering::SeqCst) == injected;
            if (after == before && clean) || !reply.0 {
                return (after == before && clean, reply.1);
            }
            last = format!("{before:?} became {after:?}, synthetic {}: {}", SYNTHETIC.load(Ordering::SeqCst) - injected, reply.1);
            thread::sleep(Duration::from_millis(700));
        }
        (false, last)
    };

    // Reading.
    let started = Instant::now();
    let (ok, listing) = dc(a, &["see", &title]);
    r.check("the first command starts the service and returns", ok && listing.contains("Alpha") && started.elapsed() < Duration::from_secs(5), format!("{} ms", started.elapsed().as_millis()));
    r.check("no title bar or scrollbar noise in a read", !listing.contains("Minimize") && !listing.contains("最小化") && !listing.contains("thumb"), "");
    let alpha = ref_of(&listing, "\"Alpha\"");
    let beta = ref_of(&listing, "\"Beta\"");
    let (_, again) = dc(a, &["see"]);
    r.check("reading again with nothing changed says so", again == "no change", &again);
    let (_, full) = dc(a, &["see", "-f"]);
    r.check("-f gives the whole list back", full.contains("Alpha"), format!("{} chars", full.len()));
    let (_, found) = dc(a, &["see", "--find", "wrap"]);
    r.check("--find narrows the list", found.lines().count() == 2 && found.contains("Wrap"), &found);

    // Background actions on a window that is covered by another.
    let (ok, reply) = dc(a, &["click", &alpha]);
    r.check("click reaches a covered window", ok && form.wait_for("click Alpha"), &reply);
    r.check("and the reply is only what changed", reply.lines().count() <= 3 && reply.contains("Pressed Alpha"), &reply);
    let (ok, reply) = dc(a, &["click", "Beta"]);
    r.check("a control can be clicked by name with no read at all", ok && form.wait_for("click Beta"), &reply);
    let (ok, reply) = dc(a, &["click", &alpha, &beta]);
    r.check("several refs run as one command", ok && reply.starts_with("ok 2 steps") && form.text().matches("click Alpha").count() == 2, &reply);
    let (ok, reply) = dc(a, &["do", "click Wrap; set Field 'hello there'; key tab"]);
    r.check("do runs mixed steps with one reply", ok && reply.starts_with("ok 3 steps") && form.wait_for("wrap True") && form.wait_for("field hello there"), &reply);
    let field = ref_of(&dc(a, &["see", "--find", "hello"]).1, "hello");
    let (_, text) = dc(a, &["get", &field]);
    r.check("get returns a control's text", text == "hello there", &text);
    let (ok, reply) = dc(a, &["clear", &field]);
    let (_, text) = dc(a, &["get", &field]);
    r.check("get on an emptied box returns nothing, not its name", ok && text.is_empty(), format!("{reply} | {text}"));
    let (ok, reply) = dc(a, &["set", &field, "abc"]);
    let (typed, more) = dc(a, &["type", &field, "XYZ"]);
    r.check("type after set adds to the end", ok && typed && form.wait_for("field abcXYZ"), format!("{reply} | {more}"));
    let (ok, reply) = dc(a, &["set", &field, "hello there"]);
    r.check("and it takes text again", ok && form.wait_for("field hello there"), &reply);
    for locked in ["#Locked", "#Notes"] {
        for words in [vec!["set", locked, "changed"], vec!["clear", locked], vec!["type", locked, "typed"]] {
            let (ok, reply) = dc(a, &words);
            r.check(&format!("{} on read-only {locked} is refused", words[0]), !ok && reply.contains("read-only"), &reply);
        }
    }
    let (ok, reply) = dc(a, &["type", "#Locked", "pasted", "--paste"]);
    r.check("type --paste on a read-only box is refused", !ok && reply.contains("read-only"), &reply);
    let (_, locked) = dc(a, &["get", "#Locked"]);
    let (_, notes) = dc(a, &["get", "#Notes"]);
    r.check("and the read-only boxes keep their text", locked == "fixed" && notes.trim() == "note", format!("{locked:?} {notes:?}"));
    let (_, marked) = dc(a, &["see", "--find", "fixed"]);
    r.check("see marks a read-only box", marked.contains("[read-only]"), &marked);
    let (ok, reply) = dc(a, &["wait", "no-such-text-here", "--gone"]);
    r.check("wait --gone says gone", ok && reply.starts_with("ok gone"), &reply);
    let (ok, reply) = dc(a, &["do", "click NoSuchControlHere; click Alpha"]);
    r.check("a do that fails on its first step says so", !ok && reply.starts_with("failed at step 1:"), &reply);
    let (ok, reply) = dc(a, &["shot", "Field", "-w", &title]);
    r.check("shot with -w takes a word as a control in that window", ok && reply.contains("a picture of one control"), &reply);
    let (_, long) = dc(a, &["get", "#Long"]);
    r.check("get reads a long text box whole", long.len() == 5000 && long.bytes().all(|b| b == b'x'), format!("{} chars", long.len()));
    let (_, huge) = dc(a, &["get", "#Huge"]);
    let tail = &huge[huge.len().saturating_sub(60)..];
    r.check("and a reply cut short says so", huge.starts_with(&"y".repeat(20_000)) && huge.ends_with("[cut: the first 20000 of 25000 characters]"), format!("{} chars, ends {tail:?}", huge.len()));
    let (ok, reply) = dc(a, &["select", "#Colour", "Green"]);
    r.check("select picks a dropdown entry", ok && form.wait_for("colour Green"), &reply);
    let row = ref_of(&dc(a, &["see", "--find", "Row 2"]).1, "Row 2");
    let (ok, reply) = dc(a, &["click", &row]);
    r.check("a list row can be selected", ok && form.wait_for("row Row 2"), &reply);
    let (ok, reply) = dc(a, &["scroll", "#Rows", "down", "2"]);
    r.check("a list scrolls", ok, &reply);
    let (ok, reply) = dc(a, &["do", "show 'Row 28'"]);
    let (_, row28) = dc(a, &["see", "--find", "Row 28"]);
    r.check("show by name finds a list row scrolled out of view", ok && row28.contains("\"Row 28\""), format!("{reply} | {row28}"));
    let (ok, reply) = dc(a, &["do", "show 'Plum 40'"]);
    let (_, top) = dc(a, &["see", "--find", "Plum 1"]);
    // A row read as one line, or a cell of its own (which may carry states such as [selected]).
    let first_shown = top.lines().any(|l| l.split(['=', '|', '[']).any(|part| part.trim() == "Plum 1"));
    r.check("show on a grid cell only the wheel would reach says it cannot, and moves nothing", !ok && reply.contains("cannot scroll into view") && first_shown, format!("{reply} | {top}"));
    let (_, whole) = dc(a, &["see", "-f"]);
    let note = whole.lines().find(|l| l.contains("more rows off screen")).unwrap_or("");
    r.check("a grid's rows in view are not counted as off screen", !note.is_empty() && !note.contains(" 60 more"), note);
    let (ok, reply) = dc(a, &["click", "File", "Save"]);
    r.check("a menu opens and its item works", ok && form.wait_for("menu Save"), &reply);
    let (ok, reply) = dc(a, &["key", "ctrl+s"]);
    r.check("a shortcut is posted in the back, and says --real is there if it did nothing", ok && reply.contains("--real"), &reply);
    let (ok, reply) = dc(a, &["key", "alt+f4", "--real"]);
    r.check("a risky shortcut is refused", !ok && reply.contains("refused"), &reply);
    let (same, reply) = unmoved(&["click", "Alpha"]);
    r.check("background work leaves the pointer and focus alone", same, &reply);
    let (same, reply) = unmoved(&["click", "Classic"]);
    r.check("a classic menu lists its entries without opening or a mouse", same && reply.contains("Pick"), &reply);
    let (same, reply) = unmoved(&["click", "Pick"]);
    r.check("and its entry runs with no mouse at all", same && form.wait_for("menu Pick"), &reply);
    let (ok, reply) = dc(a, &["click", "Unavailable"]);
    r.check("a greyed menu entry is refused", !ok && reply.contains("disabled"), &reply);

    // Stable refs.
    let (_, reply) = dc(a, &["click", "Rebuild"]);
    r.check("a rebuilt control keeps its ref", form.wait_for("rebuilt") && !reply.contains(&format!("- {beta}")), &reply);
    let (ok, reply) = dc(a, &["click", &beta]);
    r.check("and that ref still works", ok && form.text().matches("click Beta").count() >= 3, &reply);
    let (_, reply) = dc(a, &["click", "Vanish"]);
    r.check("a control that disappears is reported", reply.contains(&format!("- {beta}")), &reply);
    let (ok, reply) = dc(a, &["click", &beta]);
    r.check("and its ref says it is gone", !ok && reply.contains("gone"), &reply);

    // Dialogs.
    let (ok, reply) = dc(a, &["click", "Dialog"]);
    r.check("a click that opens a modal dialog still returns", ok && form.wait_for("dialog open"), &reply);
    r.check("and the dialog is announced with its controls", reply.contains("+ window") && reply.contains("Are you sure"), &reply);
    let ok_button = reply.lines().find(|l| l.contains("button")).and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
    let (ok, reply) = dc(a, &["click", &ok_button]);
    r.check("the dialog can be answered", ok && form.wait_for("dialog closed"), &reply);

    // Pictures of a covered window.
    let (ok, shot) = dc(a, &["shot"]);
    let path = shot_path(&shot).unwrap_or_default();
    r.check("a covered window can be pictured", ok && shot.contains("scale"), &shot);
    let (_, unchanged) = dc(a, &["shot"]);
    r.check("the same picture is not produced twice", unchanged == "unchanged", &unchanged);
    let pad_pixel = picture(&path).rgb(80, 300);
    r.check("the picture shows the window, not what covers it", pad_pixel == (250, 240, 0), format!("{pad_pixel:?}"));
    let (_, changed) = dc(a, &["do", "set Field 'tiny'"]);
    let (ok, part) = dc(a, &["shot", "--changed"]);
    r.check("--changed pictures only what changed", ok && part.contains("changed part"), format!("{changed} {part}"));
    // x,y are now pixels of that small picture: a point outside it is refused, and the next plain
    // shot pictures the whole window again.
    let downs = form.text().matches("down").count();
    let (ok, reply) = dc(a, &["click", "100,300"]);
    r.check("a point outside a picture of the changed part is refused", !ok && reply.contains("outside the last shot"), &reply);
    for strokes in ["300,290 310,300", "circle 5,5 30"] {
        let (ok, reply) = dc(a, &["draw", strokes]);
        r.check(&format!("and so is a drawing reaching outside it ({strokes})"), !ok && reply.contains("outside the last shot"), &reply);
    }
    r.check("and nothing was pressed", form.text().matches("down").count() == downs, form.text().lines().rev().take(2).collect::<Vec<_>>().join(" / "));
    let (ok, whole) = dc(a, &["shot"]);
    r.check("a plain shot after it pictures the whole window again", ok && whole.contains("scale") && !whole.contains("changed part"), &whole);

    // A canvas: nothing but mouse messages.
    let _ = dc(a, &["shot", "-f"]);
    let full_picture = picture(&path);
    let left_edge = (0..full_picture.width).find(|x| full_picture.rgb(*x, 300) == (250, 240, 0)).unwrap_or(0) as f32;
    let (ok, reply) = dc(a, &["click", "100,300"]);
    r.check("a canvas click goes by window message in the background", ok && reply.starts_with("ok message") && form.wait_for("down Left"), &reply);
    let down: Vec<f32> = form.text().lines().rev().find(|l| l.starts_with("down Left")).unwrap_or("").split(' ').nth(2).unwrap_or("0,0").split(',').map(|n| n.parse().unwrap_or(0.0)).collect();
    let expected = 100.0 - left_edge;
    r.check("and lands where the picture said", (down[0] - expected).abs() < 3.0 && down[1] > 0.0, format!("{down:?} expected x {expected}"));
    let (same, reply) = unmoved(&["click", "100,300"]);
    r.check("a message click moves nothing either", same, &reply);

    // Real input, which has to borrow the pointer and give it back.
    let (same, reply) = unmoved(&["click", "120,320", "--real"]);
    r.check("--real presses without the mouse", same && reply.starts_with("ok message"), &reply);
    let (ok, reply) = dc(a, &["click", "120,320", "--real", "--double"]);
    r.check("--real can double-click", ok && form.wait_for("double"), &reply);
    let (ok, reply) = dc(a, &["click", "4000,4000", "--real"]);
    r.check("a real click outside the window is refused", !ok && reply.contains("refused"), &reply);
    let before_outside = form.text().matches("down").count();
    let (ok, reply) = dc(a, &["draw", "60,250 4000,250"]);
    r.check("a stroke leaving the window is refused before it starts", !ok && reply.contains("refused") && form.text().matches("down").count() == before_outside, &reply);
    let lifted = form.text().matches("up Left").count();
    let (same, reply) = unmoved(&["drag", "60,250", "300,330"]);
    r.check("drag needs no mouse in a classic window", same && reply.starts_with("ok message") && form.text().matches("up Left").count() > lifted, &reply);
    let (ok, reply) = dc(a, &["draw", "60,250 200,300 300,250; 60,330 300,330", "--smooth"]);
    r.check("draw does several strokes", ok && form.text().matches("up Left").count() >= 4, &reply);
    // Other buttons and held keys, still by window message: the keys are only in the app's own
    // keyboard state, never pressed for real.
    let (same, reply) = unmoved(&["drag", "60,250", "300,330", "--button", "middle", "--with", "shift"]);
    let pressed = |button: &str, keys: &[&str]| form.text().lines().any(|l| l.starts_with(&format!("down {button}")) && keys.iter().all(|k| l.contains(k)));
    r.check("drag can use the middle button with Shift held", same && form.wait_for("up Middle") && pressed("Middle", &["mods=Shift"]), &reply);
    let (same, reply) = unmoved(&["draw", "60,250 300,250", "--with", "ctrl+alt"]);
    r.check("draw can hold Ctrl and Alt", same && pressed("Left", &["Control", "Alt"]), &reply);
    // The right button let go on the canvas opens its popup; WinForms reports the release only
    // once that popup closes, so the popup is the proof it arrived.
    let (ok, reply) = dc(a, &["drag", "60,250", "300,330", "--button", "right"]);
    r.check("drag can use the right button", ok && form.wait_for("down Right") && reply.contains("Popped"), &reply);
    let _ = dc(a, &["click", "Popped"]);
    // Shot pixels here are window pixels (scale 1), so the circle starts 90 + 20 right of the
    // rect and 30 lower: its first point is at angle 0.
    let downs = || form.text().lines().filter(|l| l.starts_with("down Left")).count();
    let before = downs();
    let (same, reply) = unmoved(&["draw", "rect 60,250 40,30; circle 150,280 20"]);
    let points: Vec<(i32, i32)> = form.text().lines().filter(|l| l.starts_with("down Left")).skip(before).filter_map(|l| {
        let (x, y) = l.split(' ').nth(2)?.split_once(',')?;
        Some((x.parse().ok()?, y.parse().ok()?))
    }).collect();
    let apart = match points[..] { [rect, circle, ..] => Some((circle.0 - rect.0, circle.1 - rect.1)), _ => None };
    r.check("draw takes shapes by name", same && apart == Some((110, 30)), format!("{apart:?} {reply}"));
    let (ok, reply) = dc(a, &["drag", "60,250", "300,330", "--button", "side"]);
    r.check("an unknown --button is refused", !ok && reply.contains("--button takes"), &reply);
    let (ok, reply) = dc(a, &["draw", "60,250 300,250", "--with", "super"]);
    r.check("an unknown --with key is refused", !ok && reply.contains("unknown key"), &reply);
    let (ok, reply) = dc(a, &["draw", "circle 100,100 0"]);
    r.check("a shape that cannot be drawn says why", !ok && reply.contains("radius"), &reply);
    let (ok, reply) = dc(a, &["type", "#Field", "typed", "--real"]);
    r.check("--real types with the real keyboard", ok && form.wait_for("typed"), &reply);
    let (ok, reply) = dc(a, &["key", "ctrl+a", "--real"]);
    r.check("--real can press a shortcut", ok, &reply);
    // The person's own setting may let this agent borrow the cursor, so it is turned off here and
    // put back after the next check.
    let settings = std::path::Path::new(&std::env::var("USERPROFILE").unwrap()).join(".deskcrew").join("cursor.txt");
    let saved = std::fs::read_to_string(&settings).ok();
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, "").unwrap();
    let before = pointer_and_focus();
    let (ok, reply) = dc(a, &["click", "120,320", "--mouse"]);
    r.check("the cursor cannot be borrowed until the person allows it", !ok && reply.contains("borrow") && pointer_and_focus() == before, &reply);
    std::fs::write(&settings, format!("always {a}")).unwrap();
    let (legacy_status_ok, legacy_status) = dc(a, &["cursor"]);
    let (legacy_ok, legacy_reply) = dc(a, &["click", "120,320", "--mouse"]);
    r.check("old name-only always grants are marked and need re-confirming", legacy_status_ok && legacy_status.contains("needs re-confirming") && !legacy_ok && legacy_reply.contains("borrow") && pointer_and_focus() == before, format!("{legacy_status} | {legacy_reply}"));
    std::fs::write(&settings, "always *").unwrap();
    let (ok, reply) = dc(a, &["click", "120,320", "--mouse"]);
    thread::sleep(Duration::from_millis(100));
    let after = pointer_and_focus();
    match saved {
        Some(text) => std::fs::write(&settings, text).unwrap(),
        None => std::fs::remove_file(&settings).unwrap(),
    }
    r.check("an allowed agent borrows the cursor and puts it back", ok && reply.starts_with("ok mouse") && after == before, format!("{before:?} became {after:?}: {reply}"));

    // The overlay.
    let windows = overlay_windows();
    r.check("each agent has a drawn cursor", !windows.is_empty(), format!("{} layers", windows.len()));
    let topmost = windows.iter().filter(|h| unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(**h as _, windows_sys::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE) as u32 & windows_sys::Win32::UI::WindowsAndMessaging::WS_EX_TOPMOST != 0 }).count();
    r.check("cursors are not always on top, so other windows can cover them", topmost == 0, format!("{topmost} on top"));
    let excluded = windows.iter().filter(|h| {
        let mut affinity = 0;
        unsafe { GetWindowDisplayAffinity(**h as HWND, &mut affinity) != 0 && affinity != 0 }
    });
    r.check("nothing is hidden from capture, which stops NVIDIA recordings", excluded.count() == 0, "");
    let (ok, _) = dc(a, &["click", "Alpha"]);
    let mut rect = unsafe { std::mem::zeroed() };
    let visible = overlay_windows().iter().filter(|h| unsafe { IsWindowVisible(**h as HWND) != 0 }).any(|h| unsafe {
        GetWindowRect(*h as HWND, &mut rect);
        rect.left > 150 && rect.left < 700 && rect.top > 100 && rect.top < 500
    });
    r.check("the cursor is drawn on the control it pressed", ok && visible, format!("{} {}", rect.left, rect.top));

    // Agents side by side.
    let second = format!("deskcrew-b-{stamp}");
    let third = format!("deskcrew-c-{stamp}");
    let form_b = Form::open(work.path(), &second, 860, 120);
    let form_c = Form::open(work.path(), &third, 860, 560);
    let script = |n: usize| (0..n).map(|_| "click Alpha").collect::<Vec<_>>().join("; ");
    let started = Instant::now();
    let solo = script(6);
    let (ok, _) = dc("Cursor", &["do", &solo, "-w", &second]);
    let one_agent = started.elapsed();
    r.check("one agent alone, for comparison", ok, format!("{} ms", one_agent.as_millis()));
    let started = Instant::now();
    thread::scope(|scope| {
        for (agent, window) in [("Cursor", second.clone()), ("fx", third.clone()), ("Claude Code", title.clone())] {
            let solo = &solo;
            scope.spawn(move || dc(agent, &["do", solo, "-w", &window]));
        }
    });
    let together = started.elapsed();
    r.check("three agents in three windows run at once", together < one_agent * 2, format!("{} ms vs {} ms alone", together.as_millis(), one_agent.as_millis()));
    r.check("and nothing crossed between them", form_b.text().matches("click Alpha").count() == 12 && form_c.text().matches("click Alpha").count() == 6, "12 and 6 presses");
    let before = form_b.text().matches("click Beta").count();
    let started = Instant::now();
    thread::scope(|scope| {
        for agent in ["one", "two"] {
            let (solo, second) = (&solo, &second);
            scope.spawn(move || dc(agent, &["do", &solo.replace("Alpha", "Beta"), "-w", second]));
        }
    });
    r.check("two agents in one window take turns", form_b.text().matches("click Beta").count() == before + 12 && started.elapsed() > one_agent, format!("{} ms", started.elapsed().as_millis()));
    let (_, status) = dc(a, &["status"]);
    r.check("each agent is tracked by name", status.contains("Cursor") && status.contains("fx"), &status);

    // The emergency stop.
    press_stop_hotkey();
    thread::sleep(Duration::from_millis(200));
    let (ok, reply) = dc(a, &["click", "Alpha"]);
    r.check("Ctrl+Alt+Esc stops every agent", !ok && reply.contains("stopped by the person"), &reply);
    let (ok, reply) = dc(a, &["see", "-f"]);
    r.check("reading still works while stopped", ok && reply.contains("Alpha"), format!("{} chars", reply.len()));
    let _ = dc(a, &["resume"]);
    let (ok, reply) = dc(a, &["click", "Alpha"]);
    r.check("resume lets work go on", ok, &reply);

    // An entry of a classic popup runs with the app in the back, and without the mouse.
    let _ = dc("Cursor", &["see", "-w", &second]);
    let _ = dc("Cursor", &["shot", "-f"]);
    let (ok, reply) = dc("Cursor", &["click", "100,300", "--right"]);
    r.check("a right click opens a classic popup", ok && reply.contains("Popped"), &reply);
    let synthetic = SYNTHETIC.load(Ordering::SeqCst);
    let (ok, reply) = dc("Cursor", &["click", "Popped"]);
    r.check("an open popup's entry runs, with the app in the back", ok && reply.contains("menu command") && form_b.wait_for("popped"), &reply);
    r.check("and the cursor was not touched", SYNTHETIC.load(Ordering::SeqCst) == synthetic, format!("{}", SYNTHETIC.load(Ordering::SeqCst) - synthetic));

    // WPF takes posted strokes in the back while it is lent the mouse capture, so drawing there
    // touches neither the front nor the pointer.
    let ink_title = format!("deskcrew-ink-{stamp}");
    let ink = Form::open_script(work.path(), "wpf.ps1", &ink_title, 300, 300);
    // The window is only worked in once deskcrew lists it and the agent is on it: a hosted desktop
    // can take a while after the app's own "ready" before the window is visible and uncloaked, and
    // a draw sent before that lands in the agent's previous window.
    let started = Instant::now();
    let (mut found, mut seen) = (false, String::new());
    while !found && started.elapsed() < Duration::from_secs(20) {
        let (ok, reply) = dc(a, &["see", "-w", &ink_title]);
        found = ok && reply.contains(&ink_title);
        if !found {
            seen = reply;
            thread::sleep(Duration::from_millis(250));
        }
    }
    let listed = if found { String::new() } else { format!("{seen} | windows: {}", dc(a, &["windows"]).1) };
    r.check("the WPF window is found and worked in", found, format!("after {} ms{}{listed}", started.elapsed().as_millis(), if found { "" } else { ": " }));
    let _ = dc(a, &["shot", "-f"]);
    let before = pointer_and_focus();
    let (ok, reply) = dc(a, &["draw", "60,150 300,180"]);
    thread::sleep(Duration::from_millis(200));
    let after = pointer_and_focus();
    r.check("a WPF app in the back is drawn in by message", ok && reply.starts_with("ok message") && ink.wait_for("stroke"), &reply);
    r.check("and the front and the pointer stay as they were", after == before, format!("{before:?} became {after:?}"));
    // With --real the pen draws, which needs the window in front for the stroke, then gives the
    // front and the pointer back.
    let before = pointer_and_focus();
    let (ok, reply) = dc(a, &["draw", "60,220 300,250", "--real"]);
    thread::sleep(Duration::from_millis(200));
    let after = pointer_and_focus();
    r.check("the pen draws with --real", ok && reply.starts_with("ok pen"), &reply);
    if after != before && after.1 == before.1 && std::env::var_os("DESKCREW_TEST_FOREGROUND").is_some() {
        // Seen only on the hosted CI desktop (an unattended session with a virtual mouse): the front
        // is given back there but the pointer is left where the stroke ended.
        r.skip("and gives the pointer back (hosted runner)", format!("{before:?} became {after:?}"));
    } else {
        r.check("and gives the front and the pointer back", after == before, format!("{before:?} became {after:?}"));
    }
    let before = pointer_and_focus();
    let (ok, reply) = dc(a, &["draw", "60,150 4000,180"]);
    r.check("a pen stroke off the window is refused without taking focus", !ok && reply.contains("refused") && pointer_and_focus() == before, &reply);
    ink.close();

    // Windows closing, and the service.
    form_c.close();
    thread::sleep(Duration::from_millis(400));
    let (ok, reply) = dc("fx", &["click", "Alpha"]);
    r.check("a closed window is reported plainly", !ok && reply.contains("closed"), &reply);
    let (ok, reply) = dc(a, &["see", "no-such-window"]);
    r.check("an unknown window is named", !ok && reply.contains("no-such-window"), &reply);
    let (ok, reply) = dc(a, &["launch", "no-such-app-xyz"]);
    r.check("launching an unknown app is refused", !ok && reply.contains("no app named"), &reply);
    let (ok, _) = dc(a, &["clip", "set", "deskcrew clipboard"]);
    let saved = (ok, dc(a, &["clip"]).1);
    r.check("the clipboard can be set and read", saved.1 == "deskcrew clipboard", &saved.1);
    let mut stdout = Runner::new().command(a, &["status"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut piped = String::new();
    stdout.stdout.take().unwrap().read_to_string(&mut piped).unwrap();
    let _ = stdout.wait();
    r.check("output arrives on a pipe and the pipe closes", piped.contains("running"), &piped);

    form.close();
    cover.close();
    form_b.close();
    let (ok, bye) = dc(a, &["quit"]);
    r.check("quit shuts down the service", ok && bye == "ok", &bye);
    let (ok, again) = dc(a, &["quit"]);
    r.check("quit returns once the service has gone, and a second quit starts nothing", ok && again == "no deskcrew service was running", &again);
    r.finish();
}

// ---------------------------------------------------------------------------------------------
// The behaviours added after the first suite: a Qt box that commits in the back, new windows that
// stay behind the person's window, and the pen for Store frames and self-transparent windows.
// Run with the other test (`--test-threads=1`); both start and quit the same service.
// ---------------------------------------------------------------------------------------------

static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn title_of(hwnd: usize) -> String {
    let mut text = [0u16; 256];
    let got = unsafe { GetWindowTextW(hwnd as HWND, text.as_mut_ptr(), 256) };
    String::from_utf16_lossy(&text[..got.max(0) as usize])
}

fn class_of(hwnd: usize) -> String {
    let mut name = [0u16; 128];
    let got = unsafe { GetClassNameW(hwnd as HWND, name.as_mut_ptr(), 128) };
    String::from_utf16_lossy(&name[..got.max(0) as usize])
}

fn process_of(hwnd: usize) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd as HWND, &mut pid) };
    pid
}

unsafe extern "system" fn collect_all(hwnd: HWND, list: LPARAM) -> i32 {
    unsafe { (*(list as *mut Vec<usize>)).push(hwnd as usize) };
    1
}

/// Every top-level window, topmost first.
fn z_order() -> Vec<usize> {
    let mut list: Vec<usize> = Vec::new();
    unsafe { EnumWindows(Some(collect_all), &mut list as *mut _ as LPARAM) };
    list
}

fn visible(hwnd: usize) -> bool {
    unsafe { IsWindowVisible(hwnd as HWND) != 0 }
}

fn minimized(hwnd: usize) -> bool {
    unsafe { IsIconic(hwnd as HWND) != 0 }
}

fn foreground() -> usize {
    unsafe { GetForegroundWindow() as usize }
}

fn rect_of(hwnd: usize) -> (i32, i32, i32, i32) {
    let mut rect = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(hwnd as HWND, &mut rect) };
    (rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top)
}

fn is_layered(hwnd: usize) -> bool {
    unsafe { GetWindowLongPtrW(hwnd as HWND, GWL_EXSTYLE) as u32 & WS_EX_LAYERED != 0 }
}

/// Windows that exist now and did not in `before`.
fn fresh_windows(before: &[usize]) -> Vec<usize> {
    z_order().into_iter().filter(|h| !before.contains(h)).collect()
}

fn find_window(title: &str) -> Option<usize> {
    for _ in 0..40 {
        if let Some(found) = z_order().into_iter().find(|h| title_of(*h) == title) {
            return Some(found);
        }
        thread::sleep(Duration::from_millis(100));
    }
    None
}

/// A window the person could be working in: an ordinary titled app window, in front, not ours.
fn plausible_person_window(hwnd: usize) -> bool {
    const SHELL: [&str; 6] = ["Shell_TrayWnd", "Progman", "WorkerW", "Shell_SecondaryTrayWnd", "XamlExplorerHostIslandWindow", "Windows.UI.Core.CoreWindow"];
    hwnd != 0 && visible(hwnd) && !minimized(hwnd) && !title_of(hwnd).is_empty() && !SHELL.contains(&class_of(hwnd).as_str()) && process_of(hwnd) != std::process::id()
}

/// Puts a window of the test's own directly behind `below` (or at the very bottom), without
/// activating it: a window it opened must never end up over what someone is working in.
fn put_below(hwnd: usize, below: Option<usize>) {
    let after = below.map_or(1 as HWND, |h| h as HWND);
    unsafe { SetWindowPos(hwnd as HWND, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
}

/// Brings one of the test's own windows to the front. Only used on a machine nobody is working on.
fn make_foreground(hwnd: usize) -> bool {
    for _ in 0..5 {
        unsafe {
            // A tap on Alt lets this process take the foreground, as the person's own input would.
            keybd_event(VK_MENU as u8, 0, 0, 0);
            keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
            SetForegroundWindow(hwnd as HWND);
        }
        thread::sleep(Duration::from_millis(250));
        if foreground() == hwnd {
            return true;
        }
    }
    false
}

/// The window standing in for the person's: their real one in front when nobody has asked for a
/// dedicated desktop (it is only read, never touched), or, with DESKCREW_TEST_FOREGROUND set (CI,
/// a machine nobody is using), a window of the test's own that is brought to the front.
struct Person {
    hwnd: usize,
    _own: Option<OwnWindow>,
}

/// A plain window of this very process, with its own message loop. The services deskcrew starts
/// are children of the test process, so while this window is in front they can do what an agent
/// running under the person's front app can: hold the foreground lock against other apps.
struct OwnWindow {
    hwnd: usize,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl OwnWindow {
    fn open(title: &str) -> Option<OwnWindow> {
        OwnWindow::open_as(title, "STATIC")
    }

    /// A window of the system class `kind`. Those of "#32770", a dialog's, answer real clicks on
    /// their title bar buttons, which "STATIC" ones let through.
    fn open_as(title: &str, kind: &'static str) -> Option<OwnWindow> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, DispatchMessageW, PM_REMOVE, PeekMessageW, TranslateMessage, WS_OVERLAPPEDWINDOW, WS_VISIBLE};
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let (flag, name) = (stop.clone(), title.encode_utf16().chain([0]).collect::<Vec<u16>>());
        let thread = thread::spawn(move || unsafe {
            let class: Vec<u16> = kind.encode_utf16().chain([0]).collect();
            let hwnd = CreateWindowExW(0, class.as_ptr(), name.as_ptr(), WS_OVERLAPPEDWINDOW | WS_VISIBLE, 40, 40, 360, 240, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            let _ = sender.send(hwnd as usize);
            let mut message: MSG = std::mem::zeroed();
            while !flag.load(Ordering::SeqCst) {
                while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                thread::sleep(Duration::from_millis(10));
            }
            if !hwnd.is_null() {
                DestroyWindow(hwnd);
            }
        });
        let hwnd = receiver.recv_timeout(Duration::from_secs(5)).unwrap_or(0);
        if hwnd == 0 {
            stop.store(true, Ordering::SeqCst);
            let _ = thread.join();
            return None;
        }
        Some(OwnWindow { hwnd, stop, thread: Some(thread) })
    }
}

impl Drop for OwnWindow {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn person_window(stamp: &str) -> Result<Person, String> {
    if std::env::var_os("DESKCREW_TEST_FOREGROUND").is_some() {
        let title = format!("deskcrew-person-{stamp}");
        let own = OwnWindow::open(&title).ok_or("the stand-in window did not appear")?;
        if !make_foreground(own.hwnd) {
            return Err("this session would not give a test window the foreground".into());
        }
        return Ok(Person { hwnd: own.hwnd, _own: Some(own) });
    }
    let hwnd = foreground();
    if plausible_person_window(hwnd) {
        Ok(Person { hwnd, _own: None })
    } else {
        Err(format!("no ordinary window is in front to stand in for yours (front is '{}' {}); set DESKCREW_TEST_FOREGROUND=1 on a machine nobody is using", title_of(hwnd), class_of(hwnd)))
    }
}

/// A real click on the window's minimize button, as the person's own.
fn click_minimize_button(hwnd: usize) {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, mouse_event},
        WindowsAndMessaging::{SendMessageW, SetCursorPos, TITLEBARINFOEX, WM_GETTITLEBARINFOEX},
    };
    const MINIMIZE: usize = 2;
    unsafe {
        let mut bar: TITLEBARINFOEX = std::mem::zeroed();
        bar.cbSize = std::mem::size_of::<TITLEBARINFOEX>() as u32;
        SendMessageW(hwnd as HWND, WM_GETTITLEBARINFOEX, 0, &mut bar as *mut _ as LPARAM);
        let button = bar.rgrect[MINIMIZE];
        SetCursorPos((button.left + button.right) / 2, (button.top + button.bottom) / 2);
        thread::sleep(Duration::from_millis(120));
        mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
        thread::sleep(Duration::from_millis(40));
        mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
    }
}

/// The person puts their window away while an agent works in the next one. Windows then brings
/// that one forward, which must not be taken for the agent's app stealing the front: the person's
/// window would come back each time they minimize it.
fn a_window_put_away_stays_away(r: &mut Report, work: &WorkDir, a: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_RESTORE, ShowWindowAsync};
    let names = ["a window minimized while an agent works stays minimized", "a window hidden while an agent works stays hidden", "a window minimized during a launch stays minimized"];
    if std::env::var_os("DESKCREW_TEST_FOREGROUND").is_none() {
        for name in names {
            r.skip(name, "it needs the front: run with DESKCREW_TEST_FOREGROUND=1 on a spare machine");
        }
        return;
    }
    let stamp = work.stamp();
    let title = format!("deskcrew-next-{stamp}");
    let form = Form::open_quiet(work.path(), "form.ps1", &title, 460, 330);
    let person = OwnWindow::open_as(&format!("deskcrew-mine-{stamp}"), "#32770").expect("the stand-in window appears");
    let agent = find_window(&title).expect("the form appears");
    let away = || !visible(person.hwnd) || minimized(person.hwnd);
    let bring_back = || {
        unsafe { ShowWindowAsync(person.hwnd as HWND, SW_RESTORE) };
        let front = make_foreground(person.hwnd);
        put_below(agent, Some(person.hwnd));
        // Past the time in which the tap on Alt still counts as the person switching windows.
        thread::sleep(Duration::from_millis(1700));
        front
    };
    // Whether the window goes away and is not seen again for a while.
    let stays_away = |for_ms: u64| {
        let started = Instant::now();
        while !away() && started.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(1));
        }
        let gone = away();
        let since = Instant::now();
        let mut seen_again = 0;
        while since.elapsed() < Duration::from_millis(for_ms) {
            seen_again += usize::from(!away());
            thread::sleep(Duration::from_millis(5));
        }
        (gone && seen_again == 0, format!("went away: {gone}, seen again {seen_again} times, front is now '{}'", title_of(foreground())))
    };
    for (name, minimize) in [(names[0], true), (names[1], false)] {
        let front = bring_back();
        let (ok, reply) = dc(a, &["click", "Alpha", "-w", &title]);
        if !front || !ok || foreground() != person.hwnd {
            r.check(name, false, format!("not set up: front {front}, '{}' is in front: {reply}", title_of(foreground())));
            continue;
        }
        if minimize {
            click_minimize_button(person.hwnd);
        } else {
            unsafe { ShowWindowAsync(person.hwnd as HWND, SW_HIDE) };
        }
        let (stayed, seen) = stays_away(900);
        r.check(name, stayed, &seen);
        r.check("and the next window, the agent's, has the front", foreground() == agent, &seen);
        let (ok, reply) = dc(a, &["click", "Beta", "-w", &title]);
        let (stayed, seen) = stays_away(900);
        r.check("also when the agent works on", ok && stayed, format!("{seen}: {reply}"));
    }

    let charmap = r"C:\Windows\System32\charmap.exe";
    if !Path::new(charmap).is_file() {
        r.skip(names[2], "no charmap.exe on this machine");
    } else {
        let front = bring_back();
        let before = z_order();
        let agent_name = a.to_string();
        let launch = thread::spawn(move || dc(&agent_name, &["launch", charmap]));
        let started = Instant::now();
        let opened = || fresh_windows(&before).into_iter().any(|h| visible(h) && !title_of(h).is_empty() && class_of(h) != "deskcrew");
        while !opened() && started.elapsed() < Duration::from_secs(8) {
            thread::sleep(Duration::from_millis(20));
        }
        // The launch goes on watching for the new window reaching for the front.
        thread::sleep(Duration::from_millis(300));
        let (watching, was_front) = (!launch.is_finished(), foreground() == person.hwnd);
        click_minimize_button(person.hwnd);
        let (stayed, seen) = stays_away(1200);
        let (ok, reply) = launch.join().unwrap_or_default();
        r.check(names[2], front && ok && watching && was_front && stayed, format!("still launching {watching}, was in front {was_front}, {seen}: {reply}"));
        if let Some(id) = reply.split_whitespace().nth(1).filter(|w| w.starts_with('w')) {
            let _ = dc(a, &["close", "-w", id]);
        }
    }
    form.close();
}

/// Real keys as games need them: with their scan codes, and held in the window until `up`.
#[test]
#[ignore = "drives real windows"]
fn real_keys_on_a_real_desktop() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let work = WorkDir::new("deskcrew-e2e-keys");
    let mut r = Report::new();
    let _ = dc("t", &["quit"]);
    thread::sleep(Duration::from_millis(300));
    keys_for_games(&mut r, &work, "keys");
    let _ = dc("keys", &["quit"]);
    r.finish();
}

fn keys_for_games(r: &mut Report, work: &WorkDir, a: &str) {
    use windows_sys::Win32::UI::{Input::KeyboardAndMouse::GetAsyncKeyState, WindowsAndMessaging::{SendMessageW, WM_CANCELMODE}};
    if std::env::var_os("DESKCREW_TEST_FOREGROUND").is_none() {
        r.skip("real keys carry scan codes, and a held one stays in its window", "it needs the front: run with DESKCREW_TEST_FOREGROUND=1 on a spare machine");
        return;
    }
    let stamp = work.stamp();
    let title = format!("deskcrew-keys-{stamp}");
    let game = Form::open_script_on("pwsh.exe", Duration::from_secs(40), work.path(), "keys.ps1", &title, 460, 330, false);
    let person = OwnWindow::open_as(&format!("deskcrew-mine-{stamp}"), "#32770").expect("the stand-in window appears");
    let window = find_window(&title).expect("the key window appears");
    let within = |ms: u64, done: &dyn Fn() -> bool| {
        let started = Instant::now();
        while !done() && started.elapsed() < Duration::from_millis(ms) {
            thread::sleep(Duration::from_millis(10));
        }
        done()
    };
    let bring_back = || {
        let front = foreground() == person.hwnd || make_foreground(person.hwnd);
        // A tap on Alt opens the menu of a window in front, and Windows lets no other window come
        // forward while a menu is open.
        unsafe { SendMessageW(person.hwnd as HWND, WM_CANCELMODE, 0, 0) };
        // Past the time in which the tap still counts as the person switching windows.
        thread::sleep(Duration::from_millis(1700));
        front
    };
    let w_is_down = || unsafe { GetAsyncKeyState(i32::from(b'W')) } < 0;

    let front = bring_back();
    let (ok, reply) = dc(a, &["key", "w", "--hold", "150", "--real", "-w", &title]);
    r.check("a real key carries its scan code", front && ok && game.wait_for("down 57 scan 11"), format!("{reply} / {}", game.text()));
    let (ok, reply) = dc(a, &["key", "up", "--real", "-w", &title]);
    r.check("so does an arrow key", ok && game.wait_for("down 26 scan 48 extended"), format!("{reply} / {}", game.text()));
    r.check("and the front is the person's again", within(1000, &|| foreground() == person.hwnd), title_of(foreground()));

    let ups = game.line_count("up 57");
    let (ok, reply) = dc(a, &["down", "w", "--real", "-w", &title]);
    // Longer than focus is watched after an agent's last command.
    let left = within(3600, &|| foreground() != window);
    r.check("a held key keeps its window in front", ok && !left && w_is_down() && game.line_count("up 57") == ups, format!("{reply} / '{}' is in front", title_of(foreground())));
    let (ok, reply) = dc(a, &["key", "space", "--real", "-w", &title]);
    r.check("another key can be pressed meanwhile", ok && game.wait_for("down 20 scan 39") && w_is_down() && foreground() == window, &reply);
    let (ok, reply) = dc("other", &["down", "x", "--real", "-w", &format!("deskcrew-mine-{stamp}")]);
    thread::sleep(Duration::from_millis(100));
    r.check("another agent cannot hold a key meanwhile, and does not end this hold", !ok && reply.contains("is holding a key") && w_is_down() && foreground() == window, &reply);
    let (ok, reply) = dc(a, &["up"]);
    r.check("up lets go of it in that window", ok && reply.contains("let go of 1") && game.wait_for_line_count("up 57", ups + 1, Duration::from_secs(1)) && !w_is_down(), format!("{reply} / {}", game.text()));
    r.check("and gives the front back", within(1000, &|| foreground() == person.hwnd), title_of(foreground()));

    let (ok, reply) = dc(a, &["down", "alt", "--real", "-w", &title]);
    let held = foreground() == window;
    let _ = dc(a, &["up"]);
    r.check("also after a held Alt, which is not the person switching windows", ok && held && within(1000, &|| foreground() == person.hwnd), format!("{reply} / was in front {held}, now '{}'", title_of(foreground())));

    let (ok, reply) = dc(a, &["down", "w", "--real", "-w", &title]);
    let held = w_is_down() && foreground() == window;
    let front = make_foreground(person.hwnd);
    let freed = within(500, &|| !w_is_down());
    r.check("a held key is let go when the person goes to another window", ok && held && front && freed, format!("{reply} / held {held}, person in front {front}, let go {freed}"));
    let (ok, reply) = dc(a, &["up"]);
    thread::sleep(Duration::from_millis(300));
    r.check("which keeps the front", ok && reply.contains("let go of 0") && foreground() == person.hwnd, format!("{reply} / '{}' is in front", title_of(foreground())));

    // The person's own Ctrl+Alt+Esc, with Alt down for longer than a release takes to arrive.
    let _ = bring_back();
    let (ok, reply) = dc(a, &["down", "w", "--real", "-w", &title]);
    let held = w_is_down() && foreground() == window;
    let tap = |vk: u16, flags: u32| unsafe { keybd_event(vk as u8, 0, flags, 0) };
    for vk in [VK_CONTROL, VK_MENU, VK_ESCAPE] {
        tap(vk, 0);
    }
    thread::sleep(Duration::from_millis(400));
    let freed = !w_is_down();
    for vk in [VK_ESCAPE, VK_MENU, VK_CONTROL] {
        tap(vk, KEYEVENTF_KEYUP);
    }
    let back = within(1500, &|| foreground() == person.hwnd);
    r.check("the stop keys end a hold and give the front back", ok && held && freed && back, format!("{reply} / held {held}, let go {freed}, '{}' is in front", title_of(foreground())));
    let _ = dc(a, &["resume"]);

    let _ = bring_back();
    let (ok, reply) = dc(a, &["down", "w", "--real", "-w", &title]);
    let held = w_is_down() && foreground() == window;
    let _ = dc(a, &["quit"]);
    let back = within(1500, &|| foreground() == person.hwnd);
    r.check("so does quit", ok && held && !w_is_down() && back, format!("{reply} / held {held}, '{}' is in front", title_of(foreground())));
    game.close();
}

/// A Python that has Qt, looked for without starting the Microsoft Store's python.exe stub.
fn python_with_qt() -> Option<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(chosen) = std::env::var_os("DESKCREW_PYTHON") {
        candidates.push(chosen.into());
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.to_string_lossy().to_lowercase().contains("windowsapps") {
                continue;
            }
            candidates.push(dir.join("python.exe"));
        }
    }
    for python in candidates.into_iter().filter(|p| p.is_file()) {
        let mut probe = Command::new(&python)
            .args(["-I", "-c", "import PyQt6.QtWidgets"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let started = Instant::now();
        loop {
            match probe.try_wait() {
                Ok(Some(status)) if status.success() => return Some(python),
                Ok(Some(_)) => break,
                Ok(None) if started.elapsed() < Duration::from_secs(20) => thread::sleep(Duration::from_millis(100)),
                _ => {
                    let _ = probe.kill();
                    let _ = probe.wait();
                    break;
                }
            }
        }
    }
    None
}

/// Lists longer than their box, as the .NET Framework and as modern .NET show them.
#[test]
#[ignore = "drives real windows"]
fn lists_on_a_real_desktop() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let work = WorkDir::new("deskcrew-e2e-lists");
    let mut r = Report::new();
    let _ = dc("t", &["quit"]);
    thread::sleep(Duration::from_millis(300));
    for (host, dotnet) in [("powershell.exe", ".NET Framework"), ("pwsh.exe", "modern .NET")] {
        if Command::new(host).args(["-NoProfile", "-Command", "exit"]).stdin(Stdio::null()).status().is_err() {
            r.skip(&format!("lists of {dotnet}"), format!("no {host} on this machine"));
            continue;
        }
        long_lists(&mut r, &work, host, dotnet);
    }
    let _ = dc("lists", &["quit"]);
    r.finish();
}

fn long_lists(r: &mut Report, work: &WorkDir, host: &str, dotnet: &str) {
    let a = "lists";
    let title = format!("deskcrew-lists-{}-{}", host.trim_end_matches(".exe"), work.stamp());
    let form = Form::open_script_on(host, Duration::from_secs(40), work.path(), "lists.ps1", &title, 200, 120, false);
    // A whole line, so that "Berry 50" is not taken for "Berry 5".
    let told = |line: &str| form.wait_for_count(&format!("{line}\n"), 1, Duration::from_secs(3));
    let mut check = |name: &str, ok: bool, detail: &str| r.check(&format!("{dotnet}: {name}"), ok, detail);
    let item = |list: &str, name: &str| list.lines().any(|l| l.contains(&format!("item \"{name}\"")));

    let (_, seen) = dc(a, &["see", &title, "-f"]);
    check("a list view's rows in view are listed", item(&seen, "Berry 1") && item(&seen, "Berry 2"), &seen);
    check("and its rows below the box are not", !item(&seen, "Berry 30") && !item(&seen, "Berry 60"), seen.lines().next().unwrap_or(""));
    // The first line of a read: how many controls are listed, and how many are off screen.
    let counts = |seen: &str| {
        let numbers: Vec<usize> = seen.lines().next().unwrap_or("").rsplit('"').next().unwrap_or("").split_whitespace().filter_map(|word| word.parse().ok()).collect();
        (numbers.first().copied().unwrap_or(0), numbers.get(1).copied().unwrap_or(0))
    };
    let (_, every) = dc(a, &["see", &title, "-a"]);
    let ((listed, off), (all, none)) = (counts(&seen), counts(&every));
    check("they are counted as off screen, and see -a lists them", off >= 50 && listed + off == all && none == 0 && item(&dc(a, &["see", &title, "-a", "--find", "Berry 60"]).1, "Berry 60"), &format!("{listed} listed, {off} off, {all} in all"));
    let (ok, table) = dc(a, &["table", "Berries", "-w", &title]);
    let rows: Vec<&str> = table.lines().collect();
    check("table reads the cells of a list view", ok && rows.contains(&"Berry\tCount") && rows.contains(&"Berry 1\t101") && rows.contains(&"Berry 60\t160"), &table);
    let (ok, rest) = dc(a, &["table", "Berries", "-w", &title, "--from", "59"]);
    check("and from a later row on", ok && !rest.contains("Berry 58") && rest.contains("Berry 59\t159"), &rest);

    let (ok, reply) = dc(a, &["do", "show 'Berry 50'; click 'Berry 50'", "-w", &title]);
    check("a list view's row out of view is shown and clicked", ok && told("berry Berry 50") && item(&reply, "Berry 50"), &reply);
    let (_, seen) = dc(a, &["see", &title, "-f"]);
    check("rows scrolled above the box are not listed", !item(&seen, "Berry 1") && !item(&seen, "Berry 40") && item(&seen, "Berry 50"), &seen);
    // The row the list itself calls its first: the one before it lies under the column headers.
    let top = form.text().lines().rev().find_map(|l| l.strip_prefix("top ").map(str::to_string)).unwrap_or_default();
    let first = seen.lines().find(|l| l.contains("item \"Berry")).unwrap_or("").to_string();
    check("nor is the row under the headers", !top.is_empty() && first.contains(&format!("\"{top}\"")), &format!("top {top}, first {first}"));

    let (_, seen) = dc(a, &["see", &title, "-f"]);
    check("a last row with a third showing is listed", item(&seen, "Cherry 4") && !item(&seen, "Cherry 5"), &seen);
    let (ok, reply) = dc(a, &["do", "click 'Cherry 4'", "-w", &title]);
    check("and a click selects it", ok && told("cherry Cherry 4"), &reply);
    let (ok, reply) = dc(a, &["do", "show 'Cherry 20'; show 'Cherry 1'; click 'Cherry 4' --right; click 'Cherry 2'; click 'Cherry 4' --right", "-w", &title]);
    check("as does a right-click", ok && form.wait_for_count("cherry Cherry 4\n", 2, Duration::from_secs(3)), &reply);

    check("a right-to-left list lists its rows in view", item(&seen, "Date 1") && item(&seen, "Date 3") && !item(&seen, "Date 20"), &seen);
    let (ok, reply) = dc(a, &["do", "click 'Date 2'; click 'Date 3' --right", "-w", &title]);
    check("and both clicks reach them", ok && told("date Date 2") && told("date Date 3"), &reply);

    let (_, reply) = dc(a, &["click", "Pick", "-w", &title]);
    check("a dialog opens", told("dialog open"), &reply);
    let (ok, reply) = dc(a, &["do", "show 'Person 40'", "-w", &title]);
    let (_, found) = dc(a, &["see", &title, "--find", "Person 40"]);
    check("show finds a row of a list in a dialog, once", ok && found.lines().filter(|l| l.contains("item \"Person 40\"")).count() == 1, &format!("{reply} | {found}"));
    let (_, seen) = dc(a, &["see", &title, "-f"]);
    let (_, every) = dc(a, &["see", &title, "-a"]);
    let ((listed, off), (all, _)) = (counts(&seen), counts(&every));
    check("the dialog's rows are counted once", off >= 100 && listed + off == all, &format!("{listed} listed, {off} off, {all} in all"));
    let (ok, reply) = dc(a, &["do", "click 'Person 40'", "-w", &title]);
    check("and a click selects it", ok && told("name Person 40"), &reply);
    let (ok, reply) = dc(a, &["do", "show 'Person 2'", "-w", &title]);
    let (_, found) = dc(a, &["see", &title, "--find", "Person 2"]);
    check("show scrolls the dialog's list back up", ok && item(&found, "Person 2"), &format!("{reply} | {found}"));
    let (ok, reply) = dc(a, &["do", "show Accept; click Accept", "-w", &title]);
    check("show takes a control in view in a dialog", ok && told("accepted"), &reply);
    let (ok, reply) = dc(a, &["hover", "Accept", "-w", &title]);
    check("hover reaches a control in a dialog", ok && told("over"), &reply);
    let (ok, reply) = dc(a, &["scroll", "Accept", "down", "1", "-w", &title]);
    check("and so does the wheel", ok && told("wheel -120"), &reply);
    // Clicks that go as window messages: each has to reach the dialog, not the window it is read with.
    for (flags, wanted) in [
        (&["--hold", "700"][..], "long Left"),
        (&["--hold", "700", "--right"], "long Right"),
        (&["--with", "ctrl"], "press Left keys=Control"),
        (&["--with", "shift", "--right"], "press Right keys=Shift"),
        (&["--middle"], "press Middle keys=None"),
        (&["--back"], "press XButton1 keys=None"),
        (&["--right"], "press Right keys=None"),
    ] {
        let mut args = vec!["click", "Accept", "-w", title.as_str()];
        args.extend(flags);
        let (ok, reply) = dc(a, &args);
        check(&format!("click {} reaches a control in a dialog", flags.join(" ")), ok && told(wanted), &reply);
    }
    let (ok, reply) = dc(a, &["do", "show 'Person 1'; click 'Person 3' --with ctrl", "-w", &title]);
    check("and a row of a list in it", ok && told("name Person 3"), &reply);
    check("nothing was pressed beside the lists", !form.text().contains("missed"), &form.text());
    if dotnet == "modern .NET" {
        // Rows this list view calls on screen, though they are not, can still be named.
        let (ok, reply) = dc(a, &["do", "click 'Berry 5'", "-w", &title]);
        check("a click on a row out of view scrolls it into view first", ok && told("berry Berry 5") && item(&reply, "Berry 5"), &reply);
        let (_, seen) = dc(a, &["see", &title, "-f"]);
        let (five, six) = (ref_of(&seen, "\"Berry 5\""), ref_of(&seen, "\"Berry 6\""));
        let (ok, reply) = dc(a, &["do", &format!("click 'Berry 55' --right; click {five} --right"), "-w", &title]);
        check("a ref that an earlier step scrolled away is scrolled back", ok && form.text().matches("berry Berry 5\n").count() >= 2, &reply);
        let (ok, reply) = dc(a, &["do", "drag 'Berry 5' 'Berry 55'", "-w", &title]);
        check("a drag whose ends cannot both show is refused", !ok && reply.contains("must both show at once"), &reply);
        let _ = dc(a, &["do", "show 'Berry 5'", "-w", &title]);
        let _ = dc(a, &["shot", "-f", "-w", &title]);
        let (ok, reply) = dc(a, &["do", "drag 100,130 'Berry 55'", "-w", &title]);
        check("so is one from a point that scrolling moved the list under", !ok && reply.contains("must both show at once"), &reply);
        let (ok, reply) = dc(a, &["do", &format!("show 'Berry 5'; scroll Berries down 20; click {six} --right"), "-w", &title]);
        check("a ref scrolled away by a scroll step is scrolled back", ok && told("berry Berry 6"), &reply);
        let (ok, reply) = dc(a, &["do", "click 130 --right", "-w", &title]);
        check("a cell's text in a row out of view brings its row into view", ok && told("berry Berry 30"), &reply);
        check("and none of these pressed beside the list", !form.text().contains("missed"), &form.text());
    }
    // A service that first meets the window with its dialog already open.
    let _ = dc(a, &["quit"]);
    let (_, seen) = dc(a, &["see", &title, "-f"]);
    check("a dialog already open is read with its window", item(&seen, "Person 2") && seen.contains("Accept"), &seen);
    let (ok, reply) = dc(a, &["do", "show 'Person 45'; click 'Person 45'", "-w", &title]);
    check("show and click work in it", ok && told("name Person 45"), &reply);
    let (ok, reply) = dc(a, &["do", "show Accept", "-w", &title]);
    check("and show takes a control in view there", ok, &reply);
    check("nothing was pressed beside the lists in the end", !form.text().contains("missed"), &form.text());
    form.close();
}

#[test]
#[ignore = "drives real windows"]
fn new_behaviours_on_a_real_desktop() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let work = WorkDir::new("deskcrew-e2e-new");
    let stamp = work.stamp().to_string();
    let mut r = Report::new();
    let _ = dc("t", &["quit"]);
    thread::sleep(Duration::from_millis(300));
    let a = "gaps";

    // The window standing in for the person's, for the checks that need something in front.
    let stand_in = person_window(&stamp);

    // A Qt line edit is committed while its app stays in the back.
    match python_with_qt() {
        None => r.skip("a Qt line edit commits in the back", "no Python with PyQt6 on this machine (pip install PyQt6, or set DESKCREW_PYTHON)"),
        Some(_) if stand_in.is_err() => r.skip("a Qt line edit commits in the back", stand_in.as_ref().err().cloned().unwrap_or_default()),
        Some(python) => {
            let title = format!("deskcrew-qt-{stamp}");
            let log = work.path().join("qt.log");
            let mut cmd = Command::new(&python);
            cmd.arg("-I").arg(test_script("linux_qt_form.py")).args(["--title", &title, "--log"]).arg(&log).stdin(Stdio::null());
            match ThrowawayWindow::try_spawn_capturing_output(cmd, log, "ready", Duration::from_secs(40)) {
                Err(why) => r.skip("a Qt line edit commits in the back", why),
                Ok(qt) => {
                    let person = stand_in.as_ref().map_or(0, |p| p.hwnd);
                    let qt_window = find_window(&title).unwrap_or(0);
                    // A new window of an app takes the front; the person's goes back in front of it.
                    if std::env::var_os("DESKCREW_TEST_FOREGROUND").is_some() {
                        // A freshly started Qt app can activate itself a moment after it says it is
                        // ready (the first start on a cold machine is slow): the stand-in goes back in
                        // front until it has stayed there for a second, so the check below measures
                        // deskcrew and not the app's own start-up.
                        let mut steady = 0;
                        for _ in 0..30 {
                            if foreground() == person {
                                steady += 1;
                                if steady >= 5 {
                                    break;
                                }
                            } else {
                                steady = 0;
                                make_foreground(person);
                            }
                            thread::sleep(Duration::from_millis(200));
                        }
                    } else if foreground() == qt_window {
                        r.skip("a Qt line edit commits in the back", "the Qt window took the front from the person's window; run with DESKCREW_TEST_FOREGROUND=1 on a spare machine");
                        qt.close();
                        return finish_new(r);
                    }
                    let _ = dc(a, &["see", "-w", &title]);
                    let front = foreground();
                    // Three rounds, to show it is stable. A reply that says the text was applied must
                    // be true, and the person's window stays in front in every case: where Windows
                    // withholds the foreground lock, `set` only sets the text and says so ("value").
                    let mut all_applied = true;
                    let mut any_applied = false;
                    for round in 1..=3 {
                        let text = if round == 1 { "qt committed".to_string() } else { format!("qt committed {round}") };
                        let (ok, reply) = dc(a, &["set", "Field", &text, "-w", &title]);
                        let after_set = foreground();
                        let applied = reply.contains("message");
                        let committed = !applied || qt.wait_for(&format!("finished {text}"));
                        r.check(
                            &format!("set on a Qt line edit commits it, as Enter would (round {round})"),
                            !ok || (committed && qt.wait_for(&format!("field {text}"))),
                            format!("{reply} | front {front:#x} then {after_set:#x} (Qt is {qt_window:#x}) | {}", qt.text().lines().rev().take(2).collect::<Vec<_>>().join(" / ")),
                        );
                        let (_, value) = dc(a, &["get", "Field", "-w", &title]);
                        r.check(&format!("and the box reads back what was set (round {round})"), !ok || value == text, &value);
                        if qt_window == 0 || front == qt_window {
                            r.skip("a Qt commit leaves the person's window in front", "the Qt window was in front");
                        } else {
                            r.check(&format!("a Qt commit leaves the person's window in front (round {round})"), foreground() == front, format!("{front:#x} then {:#x}", foreground()));
                        }
                        if applied {
                            any_applied = true;
                        } else {
                            all_applied = false;
                            r.skip(&format!("the Qt box was committed in the background (round {round})"), format!("only the text was set, or the app came forward and the reply said so: {reply}"));
                        }
                    }
                    r.check("at least one round commits the Qt box in the background", any_applied, "every round was only set or refused");
                    let finished_before = qt.line_count("finished");
                    let (ok, reply) = dc(a, &["do", "set Field 'second'; key enter", "-w", &title]);
                    if all_applied {
                        r.check("a following key enter still reaches the same box", ok && qt.wait_for("finished second") && qt.line_count("finished") > finished_before, &reply);
                    } else {
                        r.skip("a following key enter still reaches the same box", "the box was only set, not focused, where Windows withheld the foreground lock");
                    }
                    qt.close();
                }
            }
        }
    }

    // New windows open behind the person's window.
    match &stand_in {
        Err(why) => {
            for name in ["launch keeps the person's window in front", "a launched window opens behind the person's", "a dialog opened by a background click stays behind"] {
                r.skip(name, why);
            }
        }
        Ok(person) => {
            let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
            let apps = [
                ("mspaint", vec![r"C:\Windows\System32\mspaint.exe".to_string(), format!(r"{local}\Microsoft\WindowsApps\mspaint.exe")]),
                ("notepad", vec![r"C:\Windows\System32\notepad.exe".to_string()]),
            ];
            for (name, paths) in apps {
                let Some(exe) = paths.iter().find(|p| Path::new(p).is_file()) else {
                    r.skip(&format!("launch {name} behind the person's window"), format!("no {name}.exe in {paths:?}"));
                    continue;
                };
                // The new Notepad reopens the tabs of the person's own session, and closing it can ask about them.
                if name == "notepad" && std::env::var_os("DESKCREW_TEST_FOREGROUND").is_none() {
                    r.skip("launch notepad behind the person's window", "the new Notepad restores the person's own tabs: run with DESKCREW_TEST_FOREGROUND=1 on a spare machine");
                    continue;
                }
                if foreground() != person.hwnd {
                    r.skip(&format!("launch {name} behind the person's window"), "the front window changed before the launch");
                    continue;
                }
                let before = z_order();
                let (ok, reply) = dc(a, &["launch", exe.as_str()]);
                thread::sleep(Duration::from_millis(500));
                let front_after = foreground();
                let order = z_order();
                let person_at = order.iter().position(|h| *h == person.hwnd);
                let fresh: Vec<usize> = fresh_windows(&before).into_iter().filter(|h| visible(*h) && !title_of(*h).is_empty()).collect();
                let above: Vec<String> = fresh.iter().filter(|h| order.iter().position(|o| o == *h) < person_at).map(|h| format!("{:#x} {} '{}'", h, class_of(*h), title_of(*h))).collect();
                r.check(&format!("launch {name} opens a window"), ok && reply.starts_with("opened") && !fresh.is_empty(), &reply);
                r.check(&format!("launch {name} keeps the person's window in front"), front_after == person.hwnd, format!("front {:#x} then {front_after:#x} ({} '{}')", person.hwnd, class_of(front_after), title_of(front_after)));
                r.check(&format!("and the new {name} window is below it in the stack"), !fresh.is_empty() && above.is_empty(), format!("{} new windows, above the person's: {above:?}", fresh.len()));
                if let Some(id) = reply.split_whitespace().nth(1).filter(|w| w.starts_with('w')) {
                    let _ = dc(a, &["close", "-w", id]);
                }
                thread::sleep(Duration::from_millis(600));
            }

            // A dialog a background click opens.
            let title = format!("deskcrew-dlg-{stamp}");
            let form = Form::open_quiet(work.path(), "form.ps1", &title, 300, 200);
            if let Some(window) = find_window(&title) {
                put_below(window, Some(person.hwnd));
            }
            let _ = dc(a, &["see", &title]);
            if foreground() != person.hwnd {
                r.skip("a dialog opened by a background click stays behind", "the front window changed when the test window opened");
            } else {
                let (ok, reply) = dc(a, &["click", "Dialog", "-w", &title]);
                // An app can reach for the front as its dialog appears; deskcrew hands it back. The
                // state is looked at on its own for up to 3 s, and how long it took is reported.
                let started = Instant::now();
                let (mut dialogs, mut above, mut front);
                let mut first = String::new();
                loop {
                    let order = z_order();
                    let person_at = order.iter().position(|h| *h == person.hwnd);
                    dialogs = order.iter().copied().filter(|h| visible(*h) && process_of(*h) == form.pid() && class_of(*h) == "#32770").collect::<Vec<_>>();
                    above = dialogs.iter().copied().filter(|d| order.iter().position(|o| o == d) < person_at).count();
                    front = foreground();
                    if first.is_empty() && !dialogs.is_empty() {
                        first = format!("first seen after {} ms: {above} above, front '{}'", started.elapsed().as_millis(), title_of(front));
                    }
                    if (!dialogs.is_empty() && above == 0 && front == person.hwnd) || started.elapsed() > Duration::from_secs(3) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(40));
                }
                r.check("a click that opens a dialog opens it", ok && form.wait_for("dialog open") && !dialogs.is_empty(), &reply);
                r.check("the dialog is below the person's window", !dialogs.is_empty() && above == 0, format!("{} dialogs, {above} above; {first}", dialogs.len()));
                r.check("and the person's window keeps the front", front == person.hwnd, format!("front is {front:#x} '{}'; {first}", title_of(front)));
                let button = reply.lines().find(|l| l.contains("button")).and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
                let (ok, reply) = dc(a, &["click", &button, "-w", &title]);
                r.check("the dialog still answers from the back", ok && form.wait_for("dialog closed"), &reply);
            }
            form.close();
        }
    }


    a_window_put_away_stays_away(&mut r, &work, a);

    // The pen in a Store frame app (Calculator), covered and minimized.
    store_frame_pen(&mut r, work.path(), &stamp, a);

    // A self-transparent classic window gets posted messages, never the pen.
    let title = format!("deskcrew-layered-{stamp}");
    let pad = Form::open_quiet(work.path(), "layered.ps1", &title, 420, 260);
    let pad_window = find_window(&title);
    if let Some(window) = pad_window {
        put_below(window, Some(foreground()).filter(|h| plausible_person_window(*h)));
    }
    if !pad.logged("layered") || pad.logged("layered failed") {
        r.skip("a per-pixel-alpha window gets posted messages", format!("the test window could not draw itself layered: {}", pad.text().trim()));
    } else {
        r.check("the test window is layered", pad_window.is_some_and(is_layered), format!("{pad_window:?}"));
        let _ = dc(a, &["see", "-w", &title]);
        let _ = dc(a, &["shot", "-f", "-w", &title]);
        let before = pointer_and_focus();
        let (ok, reply) = dc(a, &["draw", "60,150 300,180", "-w", &title]);
        thread::sleep(Duration::from_millis(150));
        r.check("a drag in a per-pixel-alpha window goes by posted message", ok && reply.starts_with("ok message") && pad.wait_for("down Left") && pad.wait_for("up Left"), &reply);
        r.check("and neither the pen nor the person's window or pointer is involved", !reply.contains("pen") && pointer_and_focus() == before, format!("{before:?} became {:?}", pointer_and_focus()));
        let (ok, reply) = dc(a, &["click", "100,100", "-w", &title]);
        r.check("so is a click", ok && reply.starts_with("ok message") && pad.line_count("down Left") >= 2, &reply);
    }
    pad.close();

    drop(stand_in);
    finish_new(r)
}

fn finish_new(r: Report) {
    let _ = dc("gaps", &["quit"]);
    r.finish();
}

/// Calculator is a Store app in an `ApplicationFrameWindow`. Its buttons take pointer input only,
/// so a pen tap on one proves the ghost pen reached it: the display shows the digit.
fn store_frame_pen(r: &mut Report, work: &Path, stamp: &str, a: &str) {
    const NAME: &str = "the ghost pen reaches a Store frame app";
    let exe = r"C:\Windows\System32\calc.exe";
    if !Path::new(exe).is_file() {
        r.skip(NAME, "no calc.exe on this machine");
        return;
    }
    let before = z_order();
    let (ok, reply) = dc(a, &["launch", exe]);
    let Some(id) = reply.split_whitespace().nth(1).filter(|w| ok && w.starts_with('w')).map(str::to_string) else {
        r.skip(NAME, format!("Calculator did not open: {reply}"));
        return;
    };
    let frame = fresh_windows(&before).into_iter().find(|h| visible(*h) && class_of(*h) == "ApplicationFrameWindow");
    let (_, seen) = dc(a, &["see", "-w", &id]);
    let Some(frame) = frame.filter(|_| seen.contains("Standard Calculator mode") && seen.contains("\"Seven\"")) else {
        let fresh: Vec<String> = fresh_windows(&before).into_iter().filter(|h| visible(*h)).map(class_of).collect();
        r.skip(NAME, format!("not the Store app in standard mode: frame {:?}, classes {fresh:?}, mode seen {}, Seven seen {}", frame.is_some(), seen.contains("Standard Calculator mode"), seen.contains("\"Seven\"")));
        let _ = dc(a, &["close", "-w", &id]);
        return;
    };
    let (_, shot) = dc(a, &["shot", "-f", "-w", &id]);
    let size = shot.split_whitespace().find(|w| w.contains('x') && w.chars().next().is_some_and(|c| c.is_ascii_digit()));
    let Some((width, height)) = size.and_then(|s| s.split_once('x')).and_then(|(w, h)| Some((w.parse::<i32>().ok()?, h.parse::<i32>().ok()?))) else {
        r.skip(NAME, format!("no picture size in '{shot}'"));
        let _ = dc(a, &["close", "-w", &id]);
        return;
    };
    // The "Seven" key, in the pixels of the picture.
    let (kx, ky) = (width / 8, height * 637 / 1000);
    let stroke = format!("{kx},{ky} {},{}", kx + 4, ky + 2);
    let display = || dc(a, &["see", "--find", "Display is", "-w", &id]).1;
    let _ = dc(a, &["click", "Clear", "-w", &id]);

    // Covered: a window of ours stands directly above it, over all of it.
    let cover_title = format!("deskcrew-cover-calc-{stamp}");
    let cover = Form::open_quiet(work, "form.ps1", &cover_title, 100, 100);
    if let Some(cover_window) = find_window(&cover_title) {
        let (l, t, w, h) = rect_of(frame);
        // Over Calculator and its edges, and directly behind whatever the person has in front.
        let person = Some(foreground()).filter(|h| plausible_person_window(*h));
        let after = person.map_or(1 as HWND, |h| h as HWND);
        unsafe { SetWindowPos(cover_window as HWND, after, l - 30, t - 30, w + 60, h + 60, SWP_NOACTIVATE) };
        put_below(frame, Some(cover_window));
        thread::sleep(Duration::from_millis(300));
        let order = z_order();
        let covered = order.iter().position(|h| *h == cover_window) < order.iter().position(|h| *h == frame) && {
            let (cl, ct, cw, ch) = rect_of(cover_window);
            let (l, t, w, h) = rect_of(frame);
            cl <= l && ct <= t && cl + cw >= l + w && ct + ch >= t + h
        };
        if !covered {
            r.skip("the ghost pen reaches a covered Store frame app", "could not put a window over Calculator");
        } else {
            let before = pointer_and_focus();
            let (ok, reply) = dc(a, &["draw", &stroke, "-w", &id]);
            thread::sleep(Duration::from_millis(150));
            let shown = display();
            r.check("the ghost pen taps a button of a covered Store frame app (Calculator)", ok && reply.starts_with("ok ghost-pen") && shown.contains("Display is 7"), format!("{reply} | {shown}"));
            r.check("and the front and the pointer stay as they were", pointer_and_focus() == before, format!("{before:?} became {:?}", pointer_and_focus()));
            r.check("and nothing covering it moved", rect_of(frame) == (l, t, w, h) && !minimized(frame), format!("{:?}", rect_of(frame)));
        }
    } else {
        r.skip("the ghost pen reaches a covered Store frame app", "the cover window did not appear");
    }
    cover.close();

    // Minimized: pressed with the window still in the Taskbar.
    let _ = dc(a, &["click", "Clear", "-w", &id]);
    let (ok, reply) = dc(a, &["place", "min", "-w", &id]);
    thread::sleep(Duration::from_millis(500));
    if !ok || !minimized(frame) {
        r.skip("the ghost pen reaches a minimized Store frame app", format!("could not minimize Calculator: {reply}"));
    } else {
        let before = pointer_and_focus();
        let (ok, reply) = dc(a, &["draw", &stroke, "-w", &id]);
        thread::sleep(Duration::from_millis(300));
        let still = minimized(frame) && pointer_and_focus() == before;
        let detail = format!("{before:?} became {:?}, minimized {}", pointer_and_focus(), minimized(frame));
        // A minimized window has no controls to read: it is brought back, behind, to see the display.
        let (_, restored) = dc(a, &["place", "restore", "-w", &id]);
        thread::sleep(Duration::from_millis(500));
        let shown = display();
        r.check("the ghost pen taps a button of a minimized Store frame app (Calculator)", ok && reply.starts_with("ok ghost-pen") && shown.contains("Display is 7"), format!("{reply} | {restored} | {shown}"));
        r.check("and it was still minimized after, with the front and the pointer as they were", still, detail);
    }
    let _ = dc(a, &["close", "-w", &id]);
}
