// New windows of an app agents work in stay behind the person's window.
//
// An app opens its window above everything and only then, a moment later, does the keeper (a poll
// every few milliseconds) put it back. A WinEvent hook reacts to the window the instant Windows
// creates or shows it and slots it directly behind the person's window, before it can be painted
// in front. Only Z-order is touched here: taking focus back stays with the focus keeper, and the
// person's own window switches always win (nothing is moved while they hold a button or Alt/Win).
use crate::win::{self, Hwnd};
use std::{
    collections::{HashMap, HashSet},
    mem::{size_of, zeroed},
    ptr::null_mut,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::{
            DispatchMessageW, GA_PARENT, GA_ROOTOWNER, GW_HWNDNEXT, GWL_EXSTYLE, GetAncestor, GetDesktopWindow, GetMessageW, GetWindow, GetWindowLongPtrW,
            IsIconic, IsWindowVisible, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
            TranslateMessage, WM_APP, WS_EX_TOPMOST,
        },
    },
};

const EVENT_OBJECT_CREATE: u32 = 0x8000;
const EVENT_OBJECT_SHOW: u32 = 0x8002;
const EVENT_OBJECT_UNCLOAKED: u32 = 0x8018;
const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;
const OBJID_WINDOW: i32 = 0;
const WM_HOOK_ON: u32 = WM_APP + 1;
const WM_HOOK_OFF: u32 = WM_APP + 2;
/// A chain longer than this is not a real Z-order.
const Z_STEPS: usize = 4000;
const HOOK_SWITCH_WAIT: Duration = Duration::from_millis(300);

/// Which new windows belong to the app being worked in.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Rule {
    /// Any window of these processes (the keeper's view while an agent works in an app).
    Pids(Vec<u32>),
    /// Any window that was not there before a launch, whatever process opens it (single-instance
    /// apps hand the window to a running process; Store apps open it inside another one's frame).
    Fresh(HashSet<Hwnd>, Family),
}

/// One process as the system lists them: who started it and its program's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proc {
    pub parent: u32,
    /// Lower case, without `.exe`.
    pub name: String,
}

/// The processes a launch can open windows in: the program started (by name), what that program
/// started, and Store apps that appeared inside a frame while it ran. While a program of that name
/// runs, a window of any other process is not the launch's, however new it is: it may be one the
/// person opened themselves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Family {
    /// The program started, as its file name without `.exe`, when known.
    pub name: Option<String>,
    /// Every process running before the launch.
    pub before: HashSet<u32>,
}

const ANCESTOR_STEPS: usize = 16;

/// True if a window of `target` (the process that owns the window, or for a Store frame the app
/// inside it) belongs to the launch.
pub fn family_has(family: &Family, procs: &HashMap<u32, Proc>, target: u32, store_frame: bool) -> bool {
    if target == 0 {
        return false;
    }
    let is_new = !family.before.contains(&target);
    // A Store app opens inside a frame of Windows' own, with a name unrelated to the one asked for.
    if store_frame {
        return is_new;
    }
    let Some(name) = &family.name else { return is_new };
    // The program itself, started now or running already (a single-instance app forwards to it).
    if procs.get(&target).is_some_and(|p| &p.name == name) {
        return true;
    }
    if !is_new {
        return false;
    }
    // The name asked for may be a Start Menu name and not the program's ("paint" runs mspaint,
    // "word" winword): with no program of that name running, the launch's is not known, and any
    // new process counts, as when no name was given.
    if !procs.values().any(|p| &p.name == name) {
        return true;
    }
    let mut at = target;
    for _ in 0..ANCESTOR_STEPS {
        let Some(proc) = procs.get(&at) else { return false };
        if &proc.name == name {
            return true;
        }
        if proc.parent == at || proc.parent == 0 {
            return false;
        }
        at = proc.parent;
    }
    false
}

/// Every running process, by id.
fn processes() -> HashMap<u32, Proc> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS},
    };
    let mut out = HashMap::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
            let file = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            let name = file.strip_suffix(".exe").unwrap_or(&file).to_string();
            out.insert(entry.th32ProcessID, Proc { parent: entry.th32ParentProcessID, name });
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    out
}

/// The ids of every running process: what a launch starts from.
pub fn process_ids() -> HashSet<u32> {
    processes().into_keys().collect()
}

impl Rule {
    fn hits(&self, root: Hwnd, pid: u32, content_pid: u32, store_frame: bool) -> bool {
        match self {
            Rule::Pids(pids) => pids.contains(&pid) || pids.contains(&content_pid),
            Rule::Fresh(before, family) => {
                !before.contains(&root) && {
                    let target = if store_frame { content_pid } else { pid };
                    // The program's own window is known by name without reading the process list.
                    let by_name = !store_frame && family.name.as_ref().is_some_and(|n| win::image_name(target).eq_ignore_ascii_case(n));
                    by_name || family_has(family, &processes(), target, store_frame)
                }
            }
        }
    }
}

#[derive(Clone)]
struct Watch {
    person: Hwnd,
    rule: Rule,
}

#[derive(Default)]
struct Watches {
    /// Published by the focus keeper while it guards the person's window.
    keeper: Option<Watch>,
    /// One per launch in flight.
    launches: Vec<(u64, Watch)>,
}

static WATCHES: Mutex<Watches> = Mutex::new(Watches { keeper: None, launches: Vec::new() });
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static HOOKED: AtomicBool = AtomicBool::new(false);
static THREAD: OnceLock<u32> = OnceLock::new();

/// What is known about a window that just appeared.
#[derive(Clone, Copy, Debug, Default)]
pub struct Facts {
    /// The watch's rule picks this window out as the app's.
    pub targeted: bool,
    /// The window is the person's own.
    pub is_person: bool,
    /// It belongs to the same app as the person's window: the person is working there.
    pub person_app: bool,
    /// The person's window owns it.
    pub owned_by_person: bool,
    /// It is an always-on-top window, which stays above by design.
    pub topmost: bool,
    /// It sits in front of the person's window now.
    pub above_person: bool,
    /// The person's window is there to put things behind: shown, not minimized, not the shell.
    pub person_usable: bool,
    /// The person is pressing a button or holding Alt/Win: a switch of theirs, not the app's.
    pub switching: bool,
}

pub fn push_behind(f: &Facts) -> bool {
    f.targeted && f.person_usable && !f.is_person && !f.person_app && !f.owned_by_person && !f.topmost && f.above_person && !f.switching
}

fn lock() -> std::sync::MutexGuard<'static, Watches> {
    WATCHES.lock().unwrap_or_else(|e| e.into_inner())
}

/// True if `hwnd` is above `person` in the Z-order.
fn above(hwnd: HWND, person: HWND) -> bool {
    let mut at = hwnd;
    for _ in 0..Z_STEPS {
        at = unsafe { GetWindow(at, GW_HWNDNEXT) };
        if at.is_null() {
            return false;
        }
        if at == person {
            return true;
        }
    }
    false
}

/// A window's process ids: its own, and the app's inside it when it is a Store app's frame.
#[derive(Clone, Copy, Debug)]
pub struct AppIds {
    pub own: u32,
    pub content: u32,
    pub store_frame: bool,
}

/// True if two windows belong to one app. Every Store app sits in a frame of one shared process,
/// so frames are told apart by the app inside, and a frame whose app is not known yet is nobody's.
pub fn same_app_ids(a: AppIds, b: AppIds) -> bool {
    let unknown = |x: AppIds| x.store_frame && x.content == x.own;
    if unknown(a) || unknown(b) {
        return false;
    }
    a.content == b.content
}

fn app_ids(hwnd: Hwnd) -> AppIds {
    AppIds { own: win::pid(hwnd), content: win::content_pid(hwnd), store_frame: win::class(hwnd) == "ApplicationFrameWindow" }
}

fn same_app(a: Hwnd, b: Hwnd) -> bool {
    same_app_ids(app_ids(a), app_ids(b))
}

fn handle(hwnd: HWND) {
    unsafe {
        if hwnd.is_null() || GetAncestor(hwnd, GA_PARENT) != GetDesktopWindow() {
            return;
        }
    }
    let watches: Vec<Watch> = {
        let held = lock();
        held.keeper.iter().cloned().chain(held.launches.iter().map(|(_, w)| w.clone())).collect()
    };
    for watch in watches {
        let person = watch.person as HWND;
        let usable = watch.person != 0 && win::exists(watch.person) && unsafe { IsWindowVisible(person) != 0 && IsIconic(person) == 0 } && !win::is_shell_switch_window(watch.person);
        if !usable {
            continue;
        }
        // An owned window (a dialog) travels with its owner, so the owner is the one to move when
        // it is in front too; otherwise the dialog goes right behind the person's window, still
        // above its owner.
        let owner = unsafe { GetAncestor(hwnd, GA_ROOTOWNER) };
        let facts_for = |window: HWND| {
            let above_person = above(window, person);
            Facts {
            // Behind the person's window already: nothing more to look at.
            targeted: above_person
                && watch.rule.hits(window as Hwnd, win::pid(window as Hwnd), win::content_pid(window as Hwnd), win::class(window as Hwnd) == "ApplicationFrameWindow"),
            is_person: window == person,
            person_app: above_person && same_app(window as Hwnd, watch.person),
            owned_by_person: owner == person && window != person,
            topmost: unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST != 0,
            above_person,
            person_usable: usable,
            switching: false,
            }
        };
        let mut moving = hwnd;
        let mut facts = facts_for(hwnd);
        if !owner.is_null() && owner != hwnd {
            let owner_facts = facts_for(owner);
            if owner_facts.above_person && owner_facts.targeted {
                moving = owner;
                facts = owner_facts;
            }
        }
        // Looked at last: it reads the keyboard and mouse.
        facts.switching = facts.targeted && facts.above_person && win::person_switching();
        if push_behind(&facts) {
            unsafe { SetWindowPos(moving, person, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
            return;
        }
    }
}

unsafe extern "system" fn on_event(_hook: HWINEVENTHOOK, _event: u32, hwnd: HWND, id_object: i32, _id_child: i32, _thread: u32, _time: u32) {
    if id_object == OBJID_WINDOW {
        handle(hwnd);
    }
}

/// The hook thread: hooks must be set and removed on the thread that pumps their messages.
fn hook_thread() -> u32 {
    *THREAD.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || unsafe {
            let mut message: MSG = zeroed();
            // Make the message queue exist before anyone posts to it.
            PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE);
            let _ = sender.send(GetCurrentThreadId());
            let mut hooks: Vec<HWINEVENTHOOK> = Vec::new();
            while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                match message.message {
                    WM_HOOK_ON if hooks.is_empty() => {
                        for (low, high) in [(EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW), (EVENT_OBJECT_UNCLOAKED, EVENT_OBJECT_UNCLOAKED)] {
                            let hook = SetWinEventHook(low, high, null_mut(), Some(on_event), 0, 0, WINEVENT_SKIPOWNPROCESS);
                            if !hook.is_null() {
                                hooks.push(hook);
                            }
                        }
                        HOOKED.store(!hooks.is_empty(), Ordering::Release);
                    }
                    WM_HOOK_OFF => {
                        for hook in hooks.drain(..) {
                            UnhookWinEvent(hook);
                        }
                        HOOKED.store(false, Ordering::Release);
                    }
                    _ => {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
        });
        receiver.recv_timeout(Duration::from_secs(2)).unwrap_or(0)
    })
}

/// The state last asked of the hook thread. Held across a whole sync, so a request cannot be
/// judged against a hook switch still in flight, and requests reach the thread in order.
static REQUESTED: Mutex<bool> = Mutex::new(false);

/// What to ask of the hook thread, if anything.
fn switch_needed(requested: bool, wanted: bool) -> Option<bool> {
    (requested != wanted).then_some(wanted)
}

/// Hooks are on while something is watched, and only then: every window event in the system
/// would otherwise wake the service.
fn sync_hooks() {
    let mut requested = REQUESTED.lock().unwrap_or_else(|e| e.into_inner());
    let wanted = {
        let held = lock();
        held.keeper.is_some() || !held.launches.is_empty()
    };
    if let Some(next) = switch_needed(*requested, wanted) {
        let id = hook_thread();
        if id == 0 {
            return;
        }
        if unsafe { PostThreadMessageW(id, if next { WM_HOOK_ON } else { WM_HOOK_OFF }, 0 as WPARAM, 0 as LPARAM) } != 0 {
            *requested = next;
        }
    }
    if wanted {
        // A launch is about to start a window: the hook must be in before it does.
        let started = Instant::now();
        while !HOOKED.load(Ordering::Acquire) && started.elapsed() < HOOK_SWITCH_WAIT {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// The focus keeper's view, published as often as it looks: the person's window and the app's
/// processes while agents work, nothing while focus is on loan or the keeper is idle.
pub fn follow(guarded: Option<(Hwnd, &[u32])>) {
    let next = guarded.filter(|(person, pids)| *person != 0 && !pids.is_empty()).map(|(person, pids)| Watch { person, rule: Rule::Pids(pids.to_vec()) });
    {
        let mut held = lock();
        let same = match (&held.keeper, &next) {
            (None, None) => true,
            (Some(a), Some(b)) => a.person == b.person && a.rule == b.rule,
            _ => false,
        };
        if same {
            return;
        }
        held.keeper = next;
    }
    sync_hooks();
}

/// While alive, every window that was not in `before` is slotted behind `person`.
pub struct LaunchWatch(u64);

/// `name` is the program being started (file name without `.exe`), `processes_before` every
/// process running before it starts.
pub fn launch_watch(person: Hwnd, before: &HashSet<Hwnd>, name: Option<String>, processes_before: HashSet<u32>) -> LaunchWatch {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let family = Family { name: name.filter(|n| !n.is_empty()), before: processes_before };
    lock().launches.push((id, Watch { person, rule: Rule::Fresh(before.clone(), family) }));
    sync_hooks();
    LaunchWatch(id)
}

impl Drop for LaunchWatch {
    fn drop(&mut self) {
        lock().launches.retain(|(id, _)| *id != self.0);
        sync_hooks();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn behind_case() -> Facts {
        Facts { targeted: true, above_person: true, person_usable: true, ..Facts::default() }
    }

    #[test]
    fn a_new_window_of_the_app_in_front_of_the_person_goes_behind() {
        assert!(push_behind(&behind_case()));
    }

    #[test]
    fn nothing_moves_unless_every_condition_holds() {
        let cases = [
            Facts { targeted: false, ..behind_case() },
            Facts { is_person: true, ..behind_case() },
            Facts { person_app: true, ..behind_case() },
            Facts { owned_by_person: true, ..behind_case() },
            Facts { topmost: true, ..behind_case() },
            Facts { above_person: false, ..behind_case() },
            Facts { person_usable: false, ..behind_case() },
            Facts { switching: true, ..behind_case() },
        ];
        for case in cases {
            assert!(!push_behind(&case), "{case:?} must stay");
        }
    }

    #[test]
    fn pid_rule_matches_the_app_and_its_store_content() {
        let rule = Rule::Pids(vec![10, 20]);
        assert!(rule.hits(1, 10, 10, false));
        assert!(rule.hits(1, 99, 20, true));
        assert!(!rule.hits(1, 99, 98, false));
    }

    fn procs(list: &[(u32, u32, &str)]) -> HashMap<u32, Proc> {
        list.iter().map(|(pid, parent, name)| (*pid, Proc { parent: *parent, name: name.to_string() })).collect()
    }

    fn family(name: Option<&str>, before: &[u32]) -> Family {
        Family { name: name.map(String::from), before: before.iter().copied().collect() }
    }

    #[test]
    fn launch_family_is_the_program_its_children_and_new_store_apps() {
        let all = procs(&[(1, 0, "explorer"), (5, 1, "krita"), (6, 5, "krita"), (7, 5, "helper"), (8, 1, "chrome"), (9, 8, "chrome"), (10, 1, "calculatorapp")]);
        let f = family(Some("krita"), &[1, 5, 8]);
        // A running copy that the launch forwards to, a new copy, and a child of it.
        assert!(family_has(&f, &all, 5, false));
        assert!(family_has(&f, &all, 6, false));
        assert!(family_has(&f, &all, 7, false));
        // A window the person opened themselves, new or old, is not the launch's.
        assert!(!family_has(&f, &all, 9, false));
        assert!(!family_has(&f, &all, 8, false));
        // A Store app inside a frame counts if it is new, not if it was running before.
        assert!(family_has(&f, &all, 10, true));
        assert!(!family_has(&family(Some("krita"), &[10]), &all, 10, true));
        assert!(!family_has(&f, &all, 0, false));
    }

    #[test]
    fn a_start_menu_name_that_no_program_has_counts_any_new_process() {
        // `launch paint` starts mspaint: nothing is called "paint".
        let all = procs(&[(1, 0, "explorer"), (8, 1, "chrome"), (20, 1, "mspaint"), (21, 1, "other")]);
        let f = family(Some("paint"), &[1, 8]);
        assert!(family_has(&f, &all, 20, false));
        assert!(family_has(&f, &all, 21, false), "as with no name: any new process");
        // A window of a program that was running before is still not the launch's.
        assert!(!family_has(&f, &all, 8, false));
        // Once a program of that name runs, only it and what it started count.
        let named = procs(&[(1, 0, "explorer"), (20, 1, "paint"), (21, 1, "other"), (22, 20, "helper")]);
        assert!(family_has(&f, &named, 20, false));
        assert!(family_has(&f, &named, 22, false));
        assert!(!family_has(&f, &named, 21, false));
    }

    #[test]
    fn launch_family_without_a_name_is_any_new_process() {
        let all = procs(&[(8, 1, "chrome"), (9, 1, "other")]);
        let f = family(None, &[8]);
        assert!(family_has(&f, &all, 9, false));
        assert!(!family_has(&f, &all, 8, false));
    }

    #[test]
    fn ancestor_loops_end() {
        // A program of the name runs, so the ancestors of the new one are walked: round and round.
        let all = procs(&[(2, 3, "a"), (3, 2, "b"), (9, 0, "zzz")]);
        assert!(!family_has(&family(Some("zzz"), &[9]), &all, 2, false));
    }

    #[test]
    fn two_store_frames_are_two_apps() {
        let frame = |own, content| AppIds { own, content, store_frame: true };
        let plain = |pid| AppIds { own: pid, content: pid, store_frame: false };
        assert!(!same_app_ids(frame(4, 20), frame(4, 30)));
        assert!(same_app_ids(frame(4, 20), frame(4, 20)));
        assert!(same_app_ids(frame(4, 20), plain(20)));
        assert!(same_app_ids(plain(7), plain(7)));
        assert!(!same_app_ids(plain(7), plain(8)));
        // An app not seen inside its frame yet is not mistaken for another one.
        assert!(!same_app_ids(frame(4, 4), frame(4, 4)));
    }

    #[test]
    fn hooks_switch_only_when_the_wanted_state_differs_from_the_last_request() {
        assert_eq!(switch_needed(false, true), Some(true));
        assert_eq!(switch_needed(true, false), Some(false));
        assert_eq!(switch_needed(true, true), None);
        assert_eq!(switch_needed(false, false), None);
    }

    #[test]
    fn follow_ignores_an_empty_guard() {
        follow(Some((5, &[])));
        assert!(lock().keeper.is_none());
        follow(None);
    }
}
