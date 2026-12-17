// A second pointer of our own, for apps that take no posted mouse messages (WPF, WinUI, Store
// apps). Windows moves the person's pointer along with a synthetic pen, so the pen puts it back
// where it was when it is done, unless the person has moved it since.
use crate::{motion, real::Button};
use std::{cell::{Cell, RefCell}, mem::zeroed, sync::atomic::AtomicBool, thread, time::{Duration, Instant}};
use windows_sys::Win32::{
    Foundation::POINT,
    UI::{
        Controls::{CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE, POINTER_FEEDBACK_NONE, POINTER_TYPE_INFO},
        Input::Pointer::{
            InjectSyntheticPointerInput, POINTER_FLAG_DOWN, POINTER_FLAG_FIRSTBUTTON, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
            POINTER_FLAG_SECONDBUTTON, POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_FLAGS,
        },
        WindowsAndMessaging::{GetCursorPos, PEN_MASK_PRESSURE, PT_PEN, SetCursorPos},
    },
};

const PRESSURE: u32 = 512;
/// The pen moves four times as fast as a drawn cursor glides: the window is in front for as long
/// as the stroke lasts, and Paint and WPF drew clean curves at up to 6000 pixels a second.
const SPEED: f32 = 4000.0;
const SETTLE: Duration = Duration::from_millis(30);
const PRESS: Duration = Duration::from_millis(40);
/// How long Ghost-Target keeps the target raised after POINTER_DOWN before lowering it. Windows
/// takes the down through its input queue and picks the window under the spot when it gets to it,
/// not when it is injected: measured 16 to 25 ms later, also with the CPU busy. Lowering sooner
/// (the old 6 to 8 ms plus the lowering itself) let the down land on the covering window about one
/// stroke in 15 under load, which clicked and activated it. The pen never moves the cursor, so the
/// cursor cannot show the down has arrived; the wait is a fixed 2x margin over the slowest delivery
/// measured, behind the 9x9 SetWindowRgn pinhole so almost nothing of the window is covered meanwhile.
const GHOST_HOVER_SETTLE: Duration = Duration::from_millis(2);
const GHOST_DOWN_SETTLE: Duration = Duration::from_millis(50);
const GHOST_DOWN_MAX_SETTLE: Duration = GHOST_DOWN_SETTLE;
const GHOST_POST_LOWER_PRESS: Duration = Duration::from_millis(20);
/// Recheck delay after `SetCursorPos` in `Pen::drop` to catch a late-arriving synthetic `POINTER_UP`
/// cursor update from win32k without fighting real cursor motion by the person.
const CURSOR_RECHECK: Duration = Duration::from_millis(15);
/// Minimum interval between consecutive `InjectSyntheticPointerInput` calls: win32k rejects
/// sub-millisecond bursts with `ERROR_INVALID_PARAMETER` (87).
const MIN_PACKET_GAP: Duration = Duration::from_millis(1);
const PEN_FLAG_BARREL: u32 = 1;

pub struct Pen {
    device: HSYNTHETICPOINTERDEVICE,
    /// Where the person's pointer was before the pen moved it.
    pointer: Cell<Option<POINT>>,
    /// Where the pen last aimed, where it aimed just before that, and what GetCursorPos last saw.
    sent: Cell<Option<POINT>>,
    prev_sent: Cell<Option<POINT>>,
    observed: Cell<Option<POINT>>,
    last_sent: Cell<Option<Instant>>,
    /// Pressure per point for each stroke of a `draw` that asked for it (`--pressure`, `--taper`).
    plan: RefCell<motion::PressurePlan>,
    next_stroke: Cell<usize>,
    stroke_pressure: RefCell<Option<Vec<u32>>>,
}

/// How far a pointer may be from the pen's last spot and still count as left there by the pen.
const LEFT_BY_PEN: i32 = 4;

fn near(a: POINT, b: POINT) -> bool {
    (a.x as i64 - b.x as i64).abs() <= LEFT_BY_PEN as i64 && (a.y as i64 - b.y as i64).abs() <= LEFT_BY_PEN as i64
}

fn should_restore_cursor(now: POINT, sent: Option<POINT>, prev_sent: Option<POINT>, observed: Option<POINT>) -> bool {
    sent.is_some_and(|p| near(now, p)) || prev_sent.is_some_and(|p| near(now, p)) || observed.is_some_and(|p| near(now, p))
}

/// Wait at least `min_wait` after `POINTER_DOWN`, then if win32k has not yet applied the synthetic
/// pointer coordinates to the cursor (e.g. while another window's click/activation is draining),
/// wait briefly up to `max_wait` so `lower_back` does not expose the person's window underneath an
/// in-flight `POINTER_DOWN`.
fn wait_for_pen_down_arrival(x: i32, y: i32, min_wait: Duration, max_wait: Duration) {
    let start = Instant::now();
    precise_wait(min_wait);
    let target = POINT { x, y };
    while start.elapsed() < max_wait {
        if pointer().is_some_and(|p| near(p, target)) {
            break;
        }
        std::hint::spin_loop();
    }
}

fn pointer() -> Option<POINT> {
    let mut at = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut at) != 0 }.then_some(at)
}

fn precise_wait(duration: Duration) {
    let start = Instant::now();
    while start.elapsed() < duration {
        std::hint::spin_loop();
    }
}

// One thread uses a pen at a time, and real input is already one agent at a time.
unsafe impl Send for Pen {}

impl Pen {
    pub fn new() -> Option<Pen> {
        let device = unsafe { CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_NONE) };
        (!device.is_null()).then(|| Pen {
            device,
            pointer: Cell::new(pointer()),
            sent: Cell::new(None),
            prev_sent: Cell::new(None),
            observed: Cell::new(None),
            last_sent: Cell::new(None),
            plan: RefCell::new(motion::take_pressure_plan()),
            next_stroke: Cell::new(0),
            stroke_pressure: RefCell::new(None),
        })
    }

    /// Pick the pressure curve for the stroke that is about to touch down. A curve planned for another
    /// path is ignored, so a stale plan can never bend another stroke.
    fn begin_stroke(&self, path: &[(f32, f32)]) {
        let index = self.next_stroke.get();
        self.next_stroke.set(index + 1);
        let curve = self.plan.borrow().get(index).cloned().flatten().filter(|(planned, _)| motion::same_path_shifted(planned, path)).map(|(_, levels)| levels);
        *self.stroke_pressure.borrow_mut() = curve;
    }

    fn pressure_at(&self, at: usize) -> u32 {
        self.stroke_pressure.borrow().as_ref().and_then(|c| c.get(at).copied()).unwrap_or(PRESSURE)
    }

    fn wait_packet_gap(&self) {
        if let Some(last) = self.last_sent.get() {
            while last.elapsed() < MIN_PACKET_GAP {
                std::hint::spin_loop();
            }
        }
    }

    fn send(&self, x: i32, y: i32, flags: POINTER_FLAGS, pressure: u32) -> bool {
        self.wait_packet_gap();
        let ok = unsafe {
            let mut input: POINTER_TYPE_INFO = zeroed();
            input.r#type = PT_PEN;
            let pen = &mut input.Anonymous.penInfo;
            pen.pointerInfo.pointerType = PT_PEN;
            pen.pointerInfo.pointerId = 1;
            pen.pointerInfo.pointerFlags = flags;
            pen.pointerInfo.ptPixelLocation = POINT { x, y };
            pen.pointerInfo.ptPixelLocationRaw = POINT { x, y };
            pen.penMask = PEN_MASK_PRESSURE;
            if flags & POINTER_FLAG_SECONDBUTTON != 0 {
                pen.penFlags = PEN_FLAG_BARREL;
            }
            pen.pressure = pressure;
            let first = InjectSyntheticPointerInput(self.device, &input, 1) != 0;
            if first {
                true
            } else {
                // Retry once after a 1 ms gap in case win32k rate-limited a closely-spaced packet.
                let retry_at = Instant::now();
                while retry_at.elapsed() < MIN_PACKET_GAP {
                    std::hint::spin_loop();
                }
                InjectSyntheticPointerInput(self.device, &input, 1) != 0
            }
        };
        self.last_sent.set(Some(Instant::now()));
        if ok {
            self.prev_sent.set(self.sent.get());
            self.sent.set(Some(POINT { x, y }));
            if let Some(obs) = pointer()
                && !self.pointer.get().is_some_and(|orig| near(obs, orig))
            {
                self.observed.set(Some(obs));
            }
        }
        ok
    }

    fn hover(&self, x: i32, y: i32) -> bool {
        self.send(x, y, POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE, 0)
    }

    fn press(&self, x: i32, y: i32, button: POINTER_FLAGS) -> bool {
        self.send(x, y, POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | button | POINTER_FLAG_DOWN, self.pressure_at(0))
    }

    fn slide(&self, x: i32, y: i32, button: POINTER_FLAGS, pressure: u32) -> bool {
        self.send(x, y, POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | button | POINTER_FLAG_UPDATE, pressure)
    }

    fn lift(&self, x: i32, y: i32) -> bool {
        let up = self.send(x, y, POINTER_FLAG_INRANGE | POINTER_FLAG_UP, 0);
        thread::sleep(SETTLE);
        self.send(x, y, POINTER_FLAG_UPDATE, 0) && up
    }

    /// One press, or two for a double click. A right click is the pen's barrel button.
    pub fn tap(&self, x: i32, y: i32, right: bool, double: bool) -> bool {
        crate::real::wait_for_quiet();
        if self.sent.get().is_none() {
            self.pointer.set(pointer());
        }
        if !self.hover(x, y) {
            return false;
        }
        thread::sleep(SETTLE);
        let button = if right { POINTER_FLAG_SECONDBUTTON } else { POINTER_FLAG_FIRSTBUTTON };
        for _ in 0..if double { 2 } else { 1 } {
            self.press(x, y, button);
            thread::sleep(PRESS);
            self.send(x, y, POINTER_FLAG_INRANGE | POINTER_FLAG_UP, 0);
            thread::sleep(PRESS);
        }
        self.send(x, y, POINTER_FLAG_UPDATE, 0);
        true
    }

    /// Press, follow the path at a steady speed, and always lift. False if stopped on the way.
    pub fn stroke(&self, path: &[(f32, f32)], button: Button, stop: &AtomicBool, moved: impl FnMut(i32, i32)) -> Result<bool, String> {
        self.put_down(path, button)?;
        Ok(self.draw_on(path, button, stop, moved))
    }

    /// Touch down at the start of the path. Only this needs the window on top: Windows keeps
    /// sending this pen to the window it pressed until it lifts.
    pub fn put_down(&self, path: &[(f32, f32)], button: Button) -> Result<(), String> {
        let Some(first) = path.first() else { return Ok(()) };
        self.begin_stroke(path);
        crate::real::wait_for_quiet();
        if self.sent.get().is_none() {
            self.pointer.set(pointer());
        }
        let (x, y) = (first.0.round() as i32, first.1.round() as i32);
        if !self.hover(x, y) {
            return Err("Windows would not take pen input".into());
        }
        thread::sleep(SETTLE);
        self.press(x, y, pen_button(button));
        thread::sleep(PRESS);
        Ok(())
    }

    /// Follow the rest of a path already pressed down, and always lift. False if stopped on the way.
    pub fn draw_on(&self, path: &[(f32, f32)], button: Button, stop: &AtomicBool, mut moved: impl FnMut(i32, i32)) -> bool {
        let Some(first) = path.first() else { return true };
        let mut last = (first.0.round() as i32, first.1.round() as i32);
        let finished = motion::pace_at(path, SPEED, stop, |at, x, y| {
            last = (x, y);
            self.slide(x, y, pen_button(button), self.pressure_at(at));
            if at % 3 == 0 {
                moved(x, y);
            }
        });
        thread::sleep(SETTLE);
        self.lift(last.0, last.1);
        finished
    }

    /// True if `(x, y)` matches where this pen itself last moved the OS cursor (rather than the
    /// person moving the mouse).
    pub fn owns_cursor_pos(&self, x: i32, y: i32) -> bool {
        self.sent.get().is_some()
            && should_restore_cursor(POINT { x, y }, self.sent.get(), self.prev_sent.get(), self.observed.get())
    }

    /// Touch down for Ghost-Target: caller gates raise timing via `GhostTarget::wait_for_safe_raise`,
    /// then `put_down_ghost` invokes `before_down` to raise the window `HWND_TOPMOST` only across
    /// hover + `POINTER_DOWN` (~5 ms) and always invokes `after_down` to lower it back immediately
    /// once win32k captures the stroke.
    pub fn put_down_ghost(
        &self,
        path: &[(f32, f32)],
        button: Button,
        before_down: impl FnOnce() -> Result<(), String>,
        after_down: impl FnOnce(),
    ) -> Result<(), String> {
        let Some(first) = path.first() else { return Ok(()) };
        self.begin_stroke(path);
        if self.sent.get().is_none() {
            self.pointer.set(pointer());
        }
        let (x, y) = (first.0.round() as i32, first.1.round() as i32);
        before_down()?;
        struct LowerGuard<F: FnOnce()>(Option<F>);
        impl<F: FnOnce()> Drop for LowerGuard<F> {
            fn drop(&mut self) {
                if let Some(f) = self.0.take() {
                    f();
                }
            }
        }
        let guard = LowerGuard(Some(after_down));
        if !self.hover(x, y) {
            return Err("Windows would not take pen input".into());
        }
        precise_wait(GHOST_HOVER_SETTLE);
        let pressed = self.press(x, y, pen_button(button));
        if pressed {
            wait_for_pen_down_arrival(x, y, GHOST_DOWN_SETTLE, GHOST_DOWN_MAX_SETTLE);
        }
        drop(guard);
        if !pressed {
            let _ = self.send(x, y, POINTER_FLAG_UPDATE, 0);
            return Err("Windows would not take pen input".into());
        }
        thread::sleep(GHOST_POST_LOWER_PRESS);
        Ok(())
    }

    /// Press (or double-press) for Ghost-Target: caller gates raise timing via
    /// `GhostTarget::wait_for_safe_raise`, then `tap_ghost` raises the window only across each
    /// `POINTER_DOWN` (~5 ms) and lowers it immediately before `POINTER_UP`.
    pub fn tap_ghost(
        &self,
        x: i32,
        y: i32,
        right: bool,
        double: bool,
        mut before_down: impl FnMut() -> Result<(), String>,
        mut after_down: impl FnMut(),
    ) -> Result<bool, String> {
        if self.sent.get().is_none() {
            self.pointer.set(pointer());
        }
        let button = if right { POINTER_FLAG_SECONDBUTTON } else { POINTER_FLAG_FIRSTBUTTON };
        for click in 0..if double { 2 } else { 1 } {
            before_down()?;
            struct LowerGuard<'a, F: FnMut()>(&'a mut F);
            impl<F: FnMut()> Drop for LowerGuard<'_, F> {
                fn drop(&mut self) {
                    (self.0)();
                }
            }
            let pressed = {
                let _guard = LowerGuard(&mut after_down);
                if click == 0 {
                    if !self.hover(x, y) {
                        return Ok(false);
                    }
                    precise_wait(GHOST_HOVER_SETTLE);
                }
                let ok = self.press(x, y, button);
                if ok {
                    wait_for_pen_down_arrival(x, y, GHOST_DOWN_SETTLE, GHOST_DOWN_MAX_SETTLE);
                }
                ok
            };
            if !pressed {
                let _ = self.send(x, y, POINTER_FLAG_UPDATE, 0);
                return Ok(false);
            }
            thread::sleep(GHOST_POST_LOWER_PRESS);
            let _ = self.send(x, y, POINTER_FLAG_INRANGE | POINTER_FLAG_UP, 0);
            thread::sleep(PRESS);
        }
        let _ = self.send(x, y, POINTER_FLAG_UPDATE, 0);
        Ok(true)
    }
}

/// The barrel button is the pen's right click.
fn pen_button(button: Button) -> POINTER_FLAGS {
    if button == Button::Right { POINTER_FLAG_SECONDBUTTON } else { POINTER_FLAG_FIRSTBUTTON }
}

impl Drop for Pen {
    fn drop(&mut self) {
        unsafe { DestroySyntheticPointerDevice(self.device) };
        // Give the pointer back, unless the person has taken it somewhere else meanwhile.
        if self.sent.get().is_some()
            && let Some(orig) = self.pointer.get()
        {
            // Let any in-flight synthetic pointer event drain so it cannot move the cursor after SetCursorPos.
            thread::sleep(SETTLE);
            if let Some(now) = pointer() {
                if should_restore_cursor(now, self.sent.get(), self.prev_sent.get(), self.observed.get()) {
                    unsafe { SetCursorPos(orig.x, orig.y) };
                } else if !near(now, orig) {
                    return;
                }
                thread::sleep(CURSOR_RECHECK);
                if let Some(later) = pointer()
                    && !near(later, orig)
                    && should_restore_cursor(later, self.sent.get(), self.prev_sent.get(), self.observed.get())
                {
                    unsafe { SetCursorPos(orig.x, orig.y) };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ghost_down_settle_covers_measured_pointer_delivery_latency_twice_over() {
        // Synthetic pen down reached the target 16 to 25 ms after injection (3 busy loops running);
        // the target must stay raised for at least twice the slowest, or the down lands on the cover.
        assert!(GHOST_DOWN_SETTLE >= Duration::from_millis(50));
        assert!(GHOST_DOWN_MAX_SETTLE >= GHOST_DOWN_SETTLE);
    }

    fn pt(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    #[test]
    fn restores_cursor_when_async_win32k_lagged_observed_point() {
        // Simulates InjectSyntheticPointerInput queued (300, 400), GetCursorPos immediately after
        // still saw previous point (120, 120), then by Pen::drop the OS cursor arrived at (300, 400).
        assert!(should_restore_cursor(
            pt(300, 400),
            Some(pt(300, 400)),
            Some(pt(120, 120)),
            Some(pt(120, 120)),
        ));
    }

    #[test]
    fn restores_cursor_for_prev_sent_observed_and_boundary_tolerance() {
        assert!(should_restore_cursor(pt(120, 120), Some(pt(300, 400)), Some(pt(120, 120)), None));
        assert!(should_restore_cursor(pt(500, 500), Some(pt(520, 520)), None, Some(pt(500, 500))));
        assert!(should_restore_cursor(
            pt(100 + LEFT_BY_PEN, 200 - LEFT_BY_PEN),
            Some(pt(100, 200)),
            None,
            None,
        ));
        assert!(!should_restore_cursor(
            pt(100 + LEFT_BY_PEN + 1, 200),
            Some(pt(100, 200)),
            None,
            None,
        ));
    }

    #[test]
    fn skips_restore_when_user_moved_cursor_or_pen_was_unused() {
        assert!(!should_restore_cursor(
            pt(900, 900),
            Some(pt(300, 400)),
            Some(pt(280, 390)),
            Some(pt(280, 390)),
        ));
        // Y-axis outside tolerance on negative coordinates must not restore.
        assert!(!should_restore_cursor(
            pt(-100, -200 - LEFT_BY_PEN - 1),
            Some(pt(-100, -200)),
            None,
            None,
        ));
        assert!(!should_restore_cursor(pt(300, 400), None, None, None));
        // Extreme coordinate difference does not overflow i32 subtraction.
        assert!(!should_restore_cursor(pt(i32::MAX, i32::MIN), Some(pt(i32::MIN, i32::MAX)), None, None));
    }
}
