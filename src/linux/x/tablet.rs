// Pen pressure on X11: a virtual tablet (uinput) with a pressure axis, attached to the agents' own
// master pointer, so a stroke can carry the pressure `draw --pressure/--taper` asked for. It needs
// write access to /dev/uinput and an X server that picks up new input devices (evdev or libinput,
// as on a real desktop); on a bare Xvfb or in a container without them there is no tablet, and a
// stroke goes with the usual pointer and no pressure.
//
// The pen never presses on trust. A driver may hand its events to a device of its own making (the
// libinput driver makes one per tool, named after the pen), and X attaches a new device to the
// person's pointer. So every device named after the pen is attached to the agents' pointer, and
// before the pen touches down it is moved, lifted, and the agents' pointer is asked where it is:
// only if that pointer followed the pen does the stroke go by the pen. Otherwise the stroke is
// drawn by the usual pointer without pressure, and the reply says so.
use super::{MOVE_SETTLE, X, agent, x};
use std::{
    ffi::{c_int, c_ulong},
    fs::{File, OpenOptions},
    io::Write as _,
    os::fd::AsRawFd as _,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use x11rb::{connection::Connection as _, protocol::xinput::{self, ConnectionExt as _}};

const NAME_PREFIX: &str = "deskcrew pen";
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const BTN_TOOL_PEN: u16 = 0x140;
const BTN_TOUCH: u16 = 0x14a;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_PRESSURE: u16 = 0x18;
const ABS_COUNT: usize = 64;
const BUS_USB: u16 = 3;

const UI_DEV_CREATE: c_ulong = 0x5501;
const UI_DEV_DESTROY: c_ulong = 0x5502;
const UI_SET_EVBIT: c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: c_ulong = 0x4004_5565;
const UI_SET_ABSBIT: c_ulong = 0x4004_5567;
/// `_IOW('U', 3, struct uinput_setup)` and `_IOW('U', 4, struct uinput_abs_setup)`, Linux 4.5 on.
const UI_DEV_SETUP: c_ulong = 0x405c_5503;
const UI_ABS_SETUP: c_ulong = 0x401c_5504;
/// The pen's points per millimetre. libinput takes no tablet that does not say.
const RESOLUTION: i32 = 4;
/// How far the pen is moved, lifted, to see which pointer follows it: more than `PROBE_NEAR`, and
/// small enough to stay over the window where the ghost pen shows only a few pixels of it.
const PROBE_STEP: i32 = 4;
/// How close the agents' pointer has to be to the pen to count as following it.
const PROBE_NEAR: i32 = 2;
const PROBE_WAIT: Duration = Duration::from_millis(150);
/// How long a driver gets to make its tool device when the pen first comes near.
const ADOPT_WAIT: Duration = Duration::from_millis(700);
/// A check holds for strokes that follow each other this closely (one drawing).
const CHECK_HOLDS: Duration = Duration::from_millis(1500);

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

pub struct Tablet {
    file: File,
    name: String,
    /// The agents' master pointer, which the pen has to move.
    master: u16,
    /// When the agents' pointer was last seen following the pen.
    checked: Mutex<Option<Instant>>,
    /// Set once the agents' pointer did not follow the pen: it is not used again.
    broken: AtomicBool,
}

/// How a stroke by the pen went.
pub enum PenStroke {
    /// Drawn by the pen; false if it was stopped part way.
    Drawn(bool),
    /// Nothing was pressed: the pen cannot be used, and why.
    Unusable(String),
}

static TABLET: OnceLock<Result<Tablet, String>> = OnceLock::new();

/// The pen, made the first time pressure is asked for: why not, as a sentence, if it cannot be.
pub fn tablet() -> Result<&'static Tablet, String> {
    TABLET.get_or_init(make).as_ref().map_err(Clone::clone)
}

/// The pen's name: one per process, so two services on one display each find only their own.
fn pen_name(pid: u32) -> String {
    format!("{NAME_PREFIX} {pid}")
}

/// True if an input device of the X server is this process's pen: by its whole name, or a tool
/// device a driver made for it, which carries the pen's name and then its own ("... Pen (0)").
fn is_this_pen(device_name: &[u8], name: &str) -> bool {
    device_name.strip_prefix(name.as_bytes()).is_some_and(|rest| rest.is_empty() || rest.starts_with(b" "))
}

/// `uinput_setup`: the device's id and name.
fn setup_bytes(name: &str) -> Vec<u8> {
    let mut bytes = vec![0u8; 8 + 80 + 4];
    for (at, value) in [BUS_USB, 0x1209, 0xdc01, 1].into_iter().enumerate() {
        bytes[at * 2..at * 2 + 2].copy_from_slice(&value.to_ne_bytes());
    }
    let name = &name.as_bytes()[..name.len().min(79)];
    bytes[8..8 + name.len()].copy_from_slice(name);
    bytes
}

/// `uinput_abs_setup`: an axis from 0 to `max` with its resolution.
fn abs_bytes(axis: u16, max: i32, resolution: i32) -> Vec<u8> {
    // The axis code, two bytes to line up, then input_absinfo: value, minimum, maximum, fuzz, flat, resolution.
    let mut bytes = vec![0u8; 4 + 6 * 4];
    bytes[..2].copy_from_slice(&axis.to_ne_bytes());
    bytes[12..16].copy_from_slice(&max.max(1).to_ne_bytes());
    bytes[24..28].copy_from_slice(&resolution.to_ne_bytes());
    bytes
}

/// Attach every pointer device that is this pen to the agents' pointer.
fn adopt(x: &X, name: &str, master: u16) -> Result<(), String> {
    let devices = x.conn.xinput_xi_query_device(0u16).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.infos;
    let stray: Vec<xinput::HierarchyChange> = devices
        .iter()
        .filter(|d| (d.type_ == xinput::DeviceType::SLAVE_POINTER || d.type_ == xinput::DeviceType::FLOATING_SLAVE) && is_this_pen(&d.name, name) && d.attachment != master)
        .map(|d| xinput::HierarchyChange { len: 0, data: xinput::HierarchyChangeData::AttachSlave(xinput::HierarchyChangeDataAttachSlave { deviceid: d.deviceid, master }) })
        .collect();
    if stray.is_empty() {
        return Ok(());
    }
    x.conn.xinput_xi_change_hierarchy(&stray).map_err(|e| e.to_string())?.check().map_err(|e| format!("could not attach the pen to the agents' pointer: {e}"))
}

/// Where the agents' own pointer is on the screen.
fn agent_at(x: &X, master: u16) -> Option<(i32, i32)> {
    let reply = x.conn.xinput_xi_query_pointer(x.root, master).ok()?.reply().ok()?;
    // 16.16 fixed point, to the nearest pixel: a driver's scaling can leave it a hair under.
    Some(((reply.root_x + 0x8000) >> 16, (reply.root_y + 0x8000) >> 16))
}

fn is_near(a: (i32, i32), b: (i32, i32)) -> bool {
    (a.0 - b.0).abs() <= PROBE_NEAR && (a.1 - b.1).abs() <= PROBE_NEAR
}

/// A second point to move the lifted pen to, a step from `point` and on the screen.
fn probe_beside(point: (i32, i32), width: i32) -> (i32, i32) {
    if point.0 + PROBE_STEP < width { (point.0 + PROBE_STEP, point.1) } else { (point.0 - PROBE_STEP, point.1) }
}

/// The legacy `uinput_user_dev` the kernel reads before the device is created.
fn user_dev(name: &str, width: i32, height: i32) -> Vec<u8> {
    let mut bytes = vec![0u8; 80 + 8 + 4 + 4 * 4 * ABS_COUNT];
    // The kernel keeps 80 bytes, the last for the end of the name.
    let name = &name.as_bytes()[..name.len().min(79)];
    bytes[..name.len()].copy_from_slice(name);
    for (at, value) in [BUS_USB, 0x1209, 0xdc01, 1].into_iter().enumerate() {
        bytes[80 + at * 2..82 + at * 2].copy_from_slice(&value.to_ne_bytes());
    }
    // absmax comes first after the id and ff_effects_max.
    let max_at = |axis: u16| 88 + 4 + axis as usize * 4;
    for (axis, max) in [(ABS_X, width - 1), (ABS_Y, height - 1), (ABS_PRESSURE, crate::motion::MAX_PRESSURE as i32)] {
        bytes[max_at(axis)..max_at(axis) + 4].copy_from_slice(&max.max(1).to_ne_bytes());
    }
    bytes
}

/// One `input_event`: a zero time (the kernel stamps it), type, code and value.
fn event_bytes(kind: u16, code: u16, value: i32) -> Vec<u8> {
    let mut bytes = vec![0u8; 2 * std::mem::size_of::<usize>()];
    bytes.extend(kind.to_ne_bytes());
    bytes.extend(code.to_ne_bytes());
    bytes.extend(value.to_ne_bytes());
    bytes
}

fn make() -> Result<Tablet, String> {
    let x = x()?;
    let agent = agent().ok_or("no XInput 2 here, so no pointer of their own for the pen")?;
    let file = ["/dev/uinput", "/dev/input/uinput"]
        .iter()
        .find_map(|path| OpenOptions::new().write(true).open(path).ok())
        .ok_or("no write access to /dev/uinput (so no pen pressure): add the user to the input group or run with the device")?;
    let screen = &x.conn.setup().roots[x.screen];
    let (width, height) = (screen.width_in_pixels as i32, screen.height_in_pixels as i32);
    let fd = file.as_raw_fd();
    let set = |request: c_ulong, value: u16| -> Result<(), String> {
        // SAFETY: `fd` is the open uinput device and these requests take one int by value.
        if unsafe { ioctl(fd, request, c_int::from(value)) } < 0 { Err(format!("uinput refused setup request {request:#x}")) } else { Ok(()) }
    };
    for kind in [EV_SYN, EV_KEY, EV_ABS] {
        set(UI_SET_EVBIT, kind)?;
    }
    for key in [BTN_TOUCH, BTN_TOOL_PEN] {
        set(UI_SET_KEYBIT, key)?;
    }
    for axis in [ABS_X, ABS_Y, ABS_PRESSURE] {
        set(UI_SET_ABSBIT, axis)?;
    }
    let name = pen_name(std::process::id());
    // The description with a resolution (libinput takes no tablet without one). A kernel before
    // 4.5 knows only the old description, which has none.
    let described = {
        let setup = setup_bytes(&name);
        let axes = [(ABS_X, width - 1, RESOLUTION), (ABS_Y, height - 1, RESOLUTION), (ABS_PRESSURE, crate::motion::MAX_PRESSURE as i32, 0)];
        // SAFETY: `fd` is the open uinput device; each request reads the struct its bytes hold, which outlive the call.
        let named = unsafe { ioctl(fd, UI_DEV_SETUP, setup.as_ptr()) } >= 0;
        named
            && axes.iter().all(|&(axis, max, resolution)| {
                let one = abs_bytes(axis, max, resolution);
                // SAFETY: as above.
                (unsafe { ioctl(fd, UI_ABS_SETUP, one.as_ptr()) }) >= 0
            })
    };
    if !described {
        (&file).write_all(&user_dev(&name, width, height)).map_err(|e| format!("uinput refused the device: {e}"))?;
    }
    // SAFETY: as above; this request takes no argument.
    if unsafe { ioctl(fd, UI_DEV_CREATE) } < 0 {
        return Err("uinput would not create the pen".into());
    }
    // From here on dropping it destroys the device, whichever step fails.
    let tablet = Tablet { file, name: name.clone(), master: agent.master, checked: Mutex::new(None), broken: AtomicBool::new(false) };
    // The X server needs a moment to see the new device, if it watches for them at all.
    let started = Instant::now();
    let slave = loop {
        let found = x
            .conn
            .xinput_xi_query_device(0u16)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.infos.iter().find(|d| d.type_ == xinput::DeviceType::SLAVE_POINTER && is_this_pen(&d.name, &name)).map(|d| d.deviceid));
        if found.is_some() || started.elapsed() > Duration::from_millis(2000) {
            break found;
        }
        thread::sleep(Duration::from_millis(50));
    };
    if slave.is_none() {
        return Err("the X server did not pick up the virtual pen (no input hotplug here, as on a bare Xvfb, or its input driver refused it)".into());
    }
    adopt(x, &name, agent.master)?;
    tablet.first_approach(x, width)?;
    Ok(tablet)
}

impl Drop for Tablet {
    fn drop(&mut self) {
        // SAFETY: the open uinput device, and a request without an argument.
        unsafe { ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY) };
    }
}

/// A screen point as the pen's own coordinates.
fn axis(point: (f32, f32), width: i32, height: i32) -> (i32, i32) {
    ((point.0.round() as i32).clamp(0, width - 1), (point.1.round() as i32).clamp(0, height - 1))
}

impl Tablet {
    /// The pen comes near for the first time, lifted, where the person's pointer is: a driver that
    /// makes a tool device for it does so now, attached to the person's pointer until it is taken
    /// over, and there it moves that pointer nowhere. Errs unless the agents' pointer then follows
    /// the pen to two places in a row (a pointer that happens to rest at one cannot pass for it).
    fn first_approach(&self, x: &X, width: i32) -> Result<(), String> {
        let near = super::pointer().unwrap_or((0, 0));
        let beside = probe_beside(near, width);
        let spot = |p: (i32, i32)| (p.0 as f32, p.1 as f32);
        self.at(spot(near), 0, None)?;
        self.send(&[(EV_KEY, BTN_TOOL_PEN, 1)])?;
        // The pen rests while the driver makes its tool device, so that device moves nothing
        // before it is taken over.
        let rested = Instant::now();
        while rested.elapsed() < PROBE_WAIT {
            adopt(x, &self.name, self.master)?;
            thread::sleep(Duration::from_millis(10));
        }
        let started = Instant::now();
        let mut followed = 0;
        let mut to_beside = true;
        while followed < 2 && started.elapsed() < ADOPT_WAIT {
            adopt(x, &self.name, self.master)?;
            // A pen that does not move sends nothing, so it goes to and fro by a few pixels.
            let target = if to_beside { beside } else { near };
            to_beside = !to_beside;
            self.at(spot(target), 0, None)?;
            let asked = Instant::now();
            let mut there = false;
            while !there && asked.elapsed() < PROBE_WAIT / 3 {
                there = agent_at(x, self.master).is_some_and(|at| is_near(at, target));
                if !there {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            followed = if there { followed + 1 } else { 0 };
        }
        let _ = self.send(&[(EV_KEY, BTN_TOOL_PEN, 0)]);
        if followed < 2 {
            return Err("the virtual pen does not move the agents' own pointer here, so it is not used".into());
        }
        Ok(())
    }

    /// With the pen lifted at `first`: move it a step aside and back, and see that the agents'
    /// pointer goes to both places. Only then is a press by the pen a press by that pointer there.
    fn follows(&self, first: (f32, f32)) -> Result<bool, String> {
        let x = x()?;
        let screen = &x.conn.setup().roots[x.screen];
        let (width, height) = (screen.width_in_pixels as i32, screen.height_in_pixels as i32);
        let home = axis(first, width, height);
        adopt(x, &self.name, self.master)?;
        for target in [probe_beside(home, width), home] {
            self.at((target.0 as f32, target.1 as f32), 0, None)?;
            let asked = Instant::now();
            loop {
                if agent_at(x, self.master).is_some_and(|at| is_near(at, target)) {
                    break;
                }
                if asked.elapsed() >= PROBE_WAIT {
                    return Ok(false);
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(true)
    }

    fn send(&self, events: &[(u16, u16, i32)]) -> Result<(), String> {
        let mut bytes = Vec::new();
        for &(kind, code, value) in events {
            bytes.extend(event_bytes(kind, code, value));
        }
        bytes.extend(event_bytes(EV_SYN, SYN_REPORT, 0));
        (&self.file).write_all(&bytes).map_err(|e| format!("the pen would not take its input: {e}"))
    }

    fn at(&self, point: (f32, f32), pressure: i32, touching: Option<bool>) -> Result<(), String> {
        let x = x()?;
        let screen = &x.conn.setup().roots[x.screen];
        let (px, py) = axis(point, screen.width_in_pixels as i32, screen.height_in_pixels as i32);
        let mut events = vec![(EV_ABS, ABS_X, px), (EV_ABS, ABS_Y, py), (EV_ABS, ABS_PRESSURE, pressure)];
        if let Some(down) = touching {
            events.push((EV_KEY, BTN_TOUCH, i32::from(down)));
        }
        self.send(&events)
    }

    /// One stroke with the pressure at each of its points, by the pen. `before` runs ahead of each
    /// move (for a window that has to be shown there) and `moved` after it.
    pub fn stroke(
        &self,
        path: &[(f32, f32)],
        pressure: &[u32],
        stop: &dyn Fn() -> bool,
        before: &mut dyn FnMut(i32, i32),
        moved: &mut dyn FnMut(usize, i32, i32),
    ) -> Result<PenStroke, String> {
        let Some(&first) = path.first() else { return Ok(PenStroke::Drawn(true)) };
        if self.broken.load(Ordering::Relaxed) {
            return Ok(PenStroke::Unusable("the virtual pen does not move the agents' own pointer here".into()));
        }
        let level = |at: usize| pressure.get(at).copied().unwrap_or(crate::motion::MAX_PRESSURE / 2).clamp(1, crate::motion::MAX_PRESSURE) as i32;
        // Every device of the pen is the agents' before it moves at all: one that turned up since
        // would move the person's pointer.
        if let Err(why) = x().and_then(|x| adopt(x, &self.name, self.master)) {
            return Ok(PenStroke::Unusable(why));
        }
        before(first.0 as i32, first.1 as i32);
        if let Err(why) = self.at(first, 0, None).and_then(|()| self.send(&[(EV_KEY, BTN_TOOL_PEN, 1)])) {
            self.broken.store(true, Ordering::Relaxed);
            return Ok(PenStroke::Unusable(why));
        }
        // Not checked again between the strokes of one drawing, which follow each other at once.
        let fresh = self.checked.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|at| at.elapsed() < CHECK_HOLDS);
        // Nothing is pressed yet: whatever goes wrong here, the pen is lifted away and the stroke
        // is left to the usual pointer.
        let follows = if fresh { Ok(true) } else { self.follows(first) };
        if !matches!(follows, Ok(true)) {
            let _ = self.send(&[(EV_KEY, BTN_TOOL_PEN, 0)]);
            self.broken.store(true, Ordering::Relaxed);
            let why = follows.err().unwrap_or_else(|| "the virtual pen stopped moving the agents' own pointer".into());
            return Ok(PenStroke::Unusable(format!("{why}, so it is not used")));
        }
        thread::sleep(MOVE_SETTLE);
        self.at(first, level(0), Some(true))?;
        let mut finished = true;
        let due = crate::motion::schedule(path, crate::motion::PIXELS_PER_SECOND);
        let started = Instant::now();
        let mut step_err = None;
        for (at, point) in path.iter().enumerate().skip(1) {
            if stop() {
                finished = false;
                break;
            }
            if let Ok(wait_for) = Duration::try_from_secs_f32(due[at])
                && let Some(wait) = wait_for.checked_sub(started.elapsed())
            {
                thread::sleep(wait);
            }
            before(point.0 as i32, point.1 as i32);
            if let Err(err) = self.at(*point, level(at), None) {
                step_err = Some(err);
                break;
            }
            moved(at, point.0 as i32, point.1 as i32);
        }
        let last = path.last().copied().unwrap_or(first);
        let up = self.at(last, 0, Some(false)).and_then(|()| self.send(&[(EV_KEY, BTN_TOOL_PEN, 0)]));
        if let Some(err) = step_err {
            return Err(err);
        }
        up?;
        *self.checked.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        Ok(PenStroke::Drawn(finished))
    }
}

/// Whether a stroke can carry pressure here: the pen exists and the agents' pointer follows it.
pub fn available() -> Result<(), String> {
    let tablet = tablet()?;
    if tablet.broken.load(Ordering::Relaxed) {
        return Err("the virtual pen does not move the agents' own pointer here".into());
    }
    Ok(())
}

/// A stroke by the agents' own pointer that carries pressure: by the pen where there is one.
pub fn pen_stroke(
    path: &[(f32, f32)],
    pressure: &[u32],
    stop: &dyn Fn() -> bool,
    before: &mut dyn FnMut(i32, i32),
    moved: &mut dyn FnMut(usize, i32, i32),
) -> Result<PenStroke, String> {
    tablet()?.stroke(path, pressure, stop, before, moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_is_a_time_a_type_a_code_and_a_value() {
        let event = event_bytes(EV_ABS, ABS_PRESSURE, 700);
        assert_eq!(event.len(), 2 * std::mem::size_of::<usize>() + 8);
        let tail = &event[event.len() - 8..];
        assert_eq!(u16::from_ne_bytes([tail[0], tail[1]]), EV_ABS);
        assert_eq!(u16::from_ne_bytes([tail[2], tail[3]]), ABS_PRESSURE);
        assert_eq!(i32::from_ne_bytes([tail[4], tail[5], tail[6], tail[7]]), 700);
    }

    #[test]
    fn the_device_description_names_the_pen_and_sizes_its_axes() {
        let name = pen_name(4242);
        let bytes = user_dev(&name, 1280, 800);
        assert_eq!(bytes.len(), 1116);
        assert_eq!(&bytes[..name.len()], name.as_bytes());
        assert_eq!(bytes[name.len()], 0);
        let max = |axis: usize| i32::from_ne_bytes(bytes[92 + axis * 4..96 + axis * 4].try_into().unwrap());
        assert_eq!(max(ABS_X as usize), 1279);
        assert_eq!(max(ABS_Y as usize), 799);
        assert_eq!(max(ABS_PRESSURE as usize), 1024);
        assert_eq!(u16::from_ne_bytes([bytes[80], bytes[81]]), BUS_USB);
    }

    #[test]
    fn the_new_description_carries_a_resolution_for_the_position_only() {
        let name = pen_name(4242);
        let setup = setup_bytes(&name);
        assert_eq!(setup.len(), 92, "struct uinput_setup");
        assert_eq!(u16::from_ne_bytes([setup[0], setup[1]]), BUS_USB);
        assert_eq!(&setup[8..8 + name.len()], name.as_bytes());
        assert_eq!(setup[8 + name.len()], 0);
        assert_eq!(setup_bytes(&"x".repeat(200))[8 + 79], 0);
        let word = |bytes: &[u8], at: usize| i32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
        let x_axis = abs_bytes(ABS_X, 1279, RESOLUTION);
        assert_eq!(x_axis.len(), 28, "struct uinput_abs_setup");
        assert_eq!(u16::from_ne_bytes([x_axis[0], x_axis[1]]), ABS_X);
        // value, minimum, maximum, fuzz, flat, resolution
        assert_eq!([4, 8, 12, 16, 20, 24].map(|at| word(&x_axis, at)), [0, 0, 1279, 0, 0, RESOLUTION]);
        assert_eq!(word(&abs_bytes(ABS_PRESSURE, 1024, 0), 24), 0);
        // The request numbers carry the struct sizes: 92 and 28 bytes.
        assert_eq!((UI_DEV_SETUP >> 16) & 0x3fff, 92);
        assert_eq!((UI_ABS_SETUP >> 16) & 0x3fff, 28);
    }

    #[test]
    fn the_pen_is_only_trusted_where_the_agents_pointer_follows_it() {
        assert!(is_near((100, 100), (101, 98)));
        assert!(!is_near((100, 100), (103, 100)));
        // The second place is far enough that a pointer resting at the first cannot pass for it.
        assert!(!is_near((100, 100), probe_beside((100, 100), 1280)));
        assert_eq!(probe_beside((100, 50), 1280), (100 + PROBE_STEP, 50));
        assert_eq!(probe_beside((1278, 50), 1280), (1278 - PROBE_STEP, 50), "stays on the screen");
        const { assert!(PROBE_STEP > PROBE_NEAR) };
    }

    #[test]
    fn a_service_finds_only_its_own_pen() {
        assert_eq!(pen_name(4242), "deskcrew pen 4242");
        assert!(is_this_pen(b"deskcrew pen 4242", &pen_name(4242)));
        // The tool device the libinput driver makes for it.
        assert!(is_this_pen(b"deskcrew pen 4242 Pen (0)", &pen_name(4242)));
        assert!(!is_this_pen(b"deskcrew pen 42420", &pen_name(4242)));
        assert!(!is_this_pen(b"deskcrew pen 4243", &pen_name(4242)));
        assert!(!is_this_pen(b"deskcrew pen", &pen_name(4242)));
        // A name that cannot fit is cut with room for the end.
        let long = user_dev(&"x".repeat(200), 10, 10);
        assert_eq!(long[78], b'x');
        assert_eq!(long[79], 0);
    }

    #[test]
    fn pen_points_stay_on_the_screen() {
        assert_eq!(axis((10.4, 20.6), 100, 100), (10, 21));
        assert_eq!(axis((-5.0, 500.0), 100, 100), (0, 99));
    }
}
