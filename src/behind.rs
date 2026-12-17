// New windows of an app agents work in stay behind the person's window.
//
// An app opens its window above everything and only then, a moment later, does the keeper (a poll
// every few milliseconds) put it back. A WinEvent hook reacts to the window the instant Windows
// creates or shows it and slots it directly behind the person's window, before it can be painted
// in front. Only Z-order is touched here: taking focus back stays with the focus keeper, and the
// person's own window switches always win (nothing is moved while they hold a button or Alt/Win).
use crate::win::{self, Hwnd};
use std::{
    collections::HashSet,
    mem::zeroed,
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
    Fresh(HashSet<Hwnd>),
}

impl Rule {
    fn hits(&self, root: Hwnd, pid: u32, content_pid: u32) -> bool {
        match self {
            Rule::Pids(pids) => pids.contains(&pid) || pids.contains(&content_pid),
            Rule::Fresh(before) => !before.contains(&root),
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

fn same_app(a: Hwnd, b: Hwnd) -> bool {
    let (pa, pb) = (win::pid(a), win::pid(b));
    pa == pb || win::content_pid(a) == win::content_pid(b)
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
        let facts_for = |window: HWND| Facts {
            targeted: watch.rule.hits(window as Hwnd, win::pid(window as Hwnd), win::content_pid(window as Hwnd)),
            is_person: window == person,
            person_app: same_app(window as Hwnd, watch.person),
            owned_by_person: owner == person && window != person,
            topmost: unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST != 0,
            above_person: above(window, person),
            person_usable: usable,
            switching: false,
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

/// Hooks are on while something is watched, and only then: every window event in the system
/// would otherwise wake the service.
fn sync_hooks() {
    let wanted = {
        let held = lock();
        held.keeper.is_some() || !held.launches.is_empty()
    };
    if wanted == HOOKED.load(Ordering::Acquire) {
        return;
    }
    let id = hook_thread();
    if id == 0 {
        return;
    }
    unsafe { PostThreadMessageW(id, if wanted { WM_HOOK_ON } else { WM_HOOK_OFF }, 0 as WPARAM, 0 as LPARAM) };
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

pub fn launch_watch(person: Hwnd, before: &HashSet<Hwnd>) -> LaunchWatch {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    lock().launches.push((id, Watch { person, rule: Rule::Fresh(before.clone()) }));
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
        assert!(rule.hits(1, 10, 10));
        assert!(rule.hits(1, 99, 20));
        assert!(!rule.hits(1, 99, 98));
    }

    #[test]
    fn fresh_rule_matches_only_windows_not_there_before() {
        let rule = Rule::Fresh([1, 2].into_iter().collect());
        assert!(!rule.hits(1, 5, 5));
        assert!(rule.hits(3, 5, 5));
    }

    #[test]
    fn follow_ignores_an_empty_guard() {
        follow(Some((5, &[])));
        assert!(lock().keeper.is_none());
        follow(None);
    }
}
