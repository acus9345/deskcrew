// Pen pressure on X11: a virtual tablet (uinput) with a pressure axis, attached to the agents' own
// master pointer, so a stroke can carry the pressure `draw --pressure/--taper` asked for. It needs
// write access to /dev/uinput and an X server that picks up new input devices (evdev or libinput,
// as on a real desktop); on a bare Xvfb or in a container without them there is no tablet, and a
// stroke goes with the usual pointer and no pressure.
use super::{MOVE_SETTLE, agent, x};
use std::{
    ffi::{c_int, c_ulong},
    fs::{File, OpenOptions},
    io::Write as _,
    os::fd::AsRawFd as _,
    sync::OnceLock,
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

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

pub struct Tablet {
    file: File,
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

/// True if an input device of the X server is this process's pen, by its whole name.
fn is_this_pen(device_name: &[u8], name: &str) -> bool {
    device_name == name.as_bytes()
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
    (&file).write_all(&user_dev(&name, width, height)).map_err(|e| format!("uinput refused the device: {e}"))?;
    // SAFETY: as above; this request takes no argument.
    if unsafe { ioctl(fd, UI_DEV_CREATE) } < 0 {
        return Err("uinput would not create the pen".into());
    }
    let tablet = Tablet { file };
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
    let Some(slave) = slave else {
        return Err("the X server did not pick up the virtual pen (it has no input hotplug here, as on a bare Xvfb)".into());
    };
    let attach = xinput::HierarchyChange {
        len: 0,
        data: xinput::HierarchyChangeData::AttachSlave(xinput::HierarchyChangeDataAttachSlave { deviceid: slave, master: agent.master }),
    };
    x.conn.xinput_xi_change_hierarchy(&[attach]).map_err(|e| e.to_string())?.check().map_err(|e| format!("could not attach the pen to the agents' pointer: {e}"))?;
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
    ) -> Result<bool, String> {
        let Some(&first) = path.first() else { return Ok(true) };
        let level = |at: usize| pressure.get(at).copied().unwrap_or(crate::motion::MAX_PRESSURE / 2).clamp(1, crate::motion::MAX_PRESSURE) as i32;
        before(first.0 as i32, first.1 as i32);
        self.send(&[(EV_KEY, BTN_TOOL_PEN, 1)])?;
        self.at(first, 0, None)?;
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
        Ok(finished)
    }
}

/// Whether a stroke can carry pressure here: the pen exists and the agents' pointer takes it.
pub fn available() -> Result<(), String> {
    tablet().map(|_| ())
}

/// A stroke by the agents' own pointer that carries pressure: by the pen where there is one.
pub fn pen_stroke(
    path: &[(f32, f32)],
    pressure: &[u32],
    stop: &dyn Fn() -> bool,
    before: &mut dyn FnMut(i32, i32),
    moved: &mut dyn FnMut(usize, i32, i32),
) -> Result<bool, String> {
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
    fn a_service_finds_only_its_own_pen() {
        assert_eq!(pen_name(4242), "deskcrew pen 4242");
        assert!(is_this_pen(b"deskcrew pen 4242", &pen_name(4242)));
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
