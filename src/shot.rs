// Pictures of one window, taken from the window itself: it can sit behind others, and no overlay
// can ever land in the frame.
#[cfg(windows)]
use crate::win::{self, Hwnd};
use std::{fs, io::BufWriter, path::PathBuf};
#[cfg(windows)]
use std::{mem::zeroed, ptr::null_mut};
#[cfg(windows)]
use windows_sys::Win32::{
    Graphics::Gdi::{
        BITMAPINFO, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits,
        ReleaseDC, SRCCOPY, SelectObject,
    },
    Storage::Xps::PrintWindow,
};

#[cfg(windows)]
const PW_RENDERFULLCONTENT: u32 = 2;
pub const DEFAULT_EDGE: u32 = 1356;
// Blue, green, red, as the pixels are stored.
const MARK: [u8; 3] = [0, 0, 220];
const RULER: [u8; 3] = [200, 90, 0];
const DIGIT_W: i32 = 3;
const DIGIT_H: i32 = 5;
const DIGIT_SIZE: i32 = 2;
const DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 1, 1, 1],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
];

/// Blue-green-red-alpha pixels, top row first.
pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u8>,
}

/// How an image coordinate maps back to the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frames {
    pub x: i32,
    pub y: i32,
    pub scale: f32,
}

impl Frames {
    pub fn to_screen(self, x: i32, y: i32) -> (i32, i32) {
        (self.x + (x as f32 * self.scale).round() as i32, self.y + (y as f32 * self.scale).round() as i32)
    }
}

#[cfg(windows)]
fn read_bitmap(dc: *mut core::ffi::c_void, bitmap: *mut core::ffi::c_void, w: i32, h: i32) -> Option<Vec<u8>> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    unsafe {
        let mut info: BITMAPINFO = zeroed();
        info.bmiHeader.biSize = size_of_val(&info.bmiHeader) as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        let mut pixels = vec![0u8; len];
        let lines = GetDIBits(dc, bitmap, 0, h as u32, pixels.as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS);
        (lines == h).then_some(pixels)
    }
}

/// The window's own picture, cropped to the frame a person sees, and the screen pixels per pixel
/// of it: an older app draws itself in its own smaller units, even on a high-DPI screen.
#[cfg(windows)]
pub fn window(hwnd: Hwnd) -> Result<(Frame, f32), String> {
    if win::minimized(hwnd) {
        return Err("that window is minimized, and Windows would not let deskcrew draw it off screen without it coming forward just now: ask the person to restore it, or use place restore".into());
    }
    let (ox, oy, ow, oh) = win::outer_rect(hwnd);
    let (x, y, w, h) = win::rect(hwnd);
    if ow <= 0 || oh <= 0 || w <= 0 || h <= 0 {
        return Err("that window has no size".into());
    }
    let full = unsafe {
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, ow, oh);
        let old = SelectObject(dc, bitmap);
        let mut drew = PrintWindow(hwnd as _, dc, PW_RENDERFULLCONTENT) != 0;
        if !drew {
            drew = PrintWindow(hwnd as _, dc, 0) != 0;
        }
        SelectObject(dc, old);
        let pixels = if drew { read_bitmap(dc, bitmap, ow, oh) } else { None };
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
        pixels
    };
    let full = full.ok_or("Windows would not draw that window")?;
    let raw_scale = win::app_scale(hwnd);
    let scale = if raw_scale.is_finite() && raw_scale > 0.0 { raw_scale } else { 1.0 };
    let units = |value: i32| (value as f32 / scale).round().max(0.0) as usize;
    let (left, top) = (units((x - ox).clamp(0, ow)), units((y - oy).clamp(0, oh)));
    let (w, h) = (units(w).min((ow as usize).saturating_sub(left)), units(h).min((oh as usize).saturating_sub(top)));
    if w == 0 || h == 0 {
        return Err("that window has no size".into());
    }
    let mut pixels = Vec::with_capacity(w.saturating_mul(h).saturating_mul(4));
    for row in top..top + h {
        let start = (row * ow as usize + left) * 4;
        pixels.extend_from_slice(&full[start..start + w * 4]);
    }
    Ok((Frame { w: w as u32, h: h as u32, pixels }, scale))
}

/// What is on screen in this rectangle. The caller clears the overlay first.
#[cfg(windows)]
pub fn screen(x: i32, y: i32, w: i32, h: i32) -> Result<Frame, String> {
    if w <= 0 || h <= 0 {
        return Err("screen region needs a positive width and height".into());
    }
    let pixels = unsafe {
        let source = GetDC(null_mut());
        let dc = CreateCompatibleDC(source);
        let bitmap = CreateCompatibleBitmap(source, w, h);
        let old = SelectObject(dc, bitmap);
        let copied = BitBlt(dc, 0, 0, w, h, source, x, y, SRCCOPY) != 0;
        SelectObject(dc, old);
        let pixels = if copied { read_bitmap(dc, bitmap, w, h) } else { None };
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(null_mut(), source);
        pixels
    };
    Ok(Frame { w: w as u32, h: h as u32, pixels: pixels.ok_or("Windows would not copy the screen")? })
}

impl Frame {
    /// This picture drawn `factor` times as big, by nearest pixel: a popup drawn in another unit.
    #[cfg(windows)]
    pub fn rescaled(&self, factor: f32) -> Frame {
        let expected = (self.w as usize).checked_mul(self.h as usize).and_then(|n| n.checked_mul(4));
        if self.w == 0 || self.h == 0 || !factor.is_finite() || factor <= 0.0 || expected.is_none_or(|len| self.pixels.len() < len) {
            return Frame { w: self.w, h: self.h, pixels: self.pixels.clone() };
        }
        let (w, h) = (((self.w as f32 * factor).round() as u32).clamp(1, 8192), ((self.h as f32 * factor).round() as u32).clamp(1, 8192));
        let mut pixels = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h {
            let sy = ((y as u64 * self.h as u64) / h as u64) as usize;
            for x in 0..w {
                let sx = ((x as u64 * self.w as u64) / w as u64) as usize;
                let at = (sy * self.w as usize + sx) * 4;
                pixels.extend_from_slice(&self.pixels[at..at + 4]);
            }
        }
        Frame { w, h, pixels }
    }
    /// One colour edge to edge: the app paints itself some way a window copy cannot see.
    pub fn is_blank(&self) -> bool {
        let Some(first) = self.pixels.get(..3) else { return true };
        self.pixels.as_chunks::<4>().0.iter().all(|p| &p[..3] == first)
    }

    pub fn crop(&self, x: u32, y: u32, w: u32, h: u32) -> Frame {
        let expected = (self.w as usize).checked_mul(self.h as usize).and_then(|n| n.checked_mul(4));
        if self.w == 0 || self.h == 0 || expected.is_none_or(|len| self.pixels.len() < len) || x >= self.w || y >= self.h || w == 0 || h == 0 {
            return Frame { w: 0, h: 0, pixels: Vec::new() };
        }
        let (w, h) = (w.min(self.w - x), h.min(self.h - y));
        let Some(cap) = (w as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(4)) else {
            return Frame { w: 0, h: 0, pixels: Vec::new() };
        };
        let mut pixels = Vec::with_capacity(cap);
        for row in y..y + h {
            let start = (row as usize * self.w as usize + x as usize) * 4;
            pixels.extend_from_slice(&self.pixels[start..start + w as usize * 4]);
        }
        Frame { w, h, pixels }
    }

    /// Shrink by averaging, which keeps small text readable where skipping pixels would not.
    pub fn shrink(self, edge: u32) -> (Frame, f32) {
        let expected = (self.w as usize).checked_mul(self.h as usize).and_then(|n| n.checked_mul(4));
        let longest = self.w.max(self.h);
        if self.w == 0 || self.h == 0 || edge == 0 || longest <= edge || expected.is_none_or(|len| self.pixels.len() < len) {
            return (self, 1.0);
        }
        let scale = longest as f32 / edge as f32;
        let (w, h) = (((self.w as f32 / scale) as u32).max(1), ((self.h as f32 / scale) as u32).max(1));
        let Some(len) = (w as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(4)) else {
            return (self, 1.0);
        };
        let mut pixels = vec![0u8; len];
        for y in 0..h {
            let top = (y as u64 * self.h as u64 / h as u64) as u32;
            let bottom = ((y as u64 + 1) * self.h as u64 / h as u64).max(top as u64 + 1).min(self.h as u64) as u32;
            for x in 0..w {
                let left = (x as u64 * self.w as u64 / w as u64) as u32;
                let right = ((x as u64 + 1) * self.w as u64 / w as u64).max(left as u64 + 1).min(self.w as u64) as u32;
                let mut sum = [0u64; 3];
                for sy in top..bottom {
                    let row = sy as usize * self.w as usize * 4;
                    for sx in left..right {
                        let at = row + sx as usize * 4;
                        for (channel, total) in sum.iter_mut().enumerate() {
                            *total += self.pixels[at + channel] as u64;
                        }
                    }
                }
                let count = (bottom - top) as u64 * (right - left) as u64;
                let at = (y as usize * w as usize + x as usize) * 4;
                for channel in 0..3 {
                    pixels[at + channel] = (sum[channel] / count) as u8;
                }
                pixels[at + 3] = 255;
            }
        }
        (Frame { w, h, pixels }, scale)
    }

    fn dot(&mut self, x: i32, y: i32, colour: [u8; 3]) {
        if x >= 0 && y >= 0 && (x as u32) < self.w && (y as u32) < self.h {
            let at = (y as usize * self.w as usize + x as usize) * 4;
            if let Some(slot) = self.pixels.get_mut(at..at + 3) {
                slot.copy_from_slice(&colour);
            }
        }
    }

    fn block(&mut self, x: i32, y: i32, w: i32, h: i32, colour: [u8; 3]) {
        if w <= 0 || h <= 0 || self.w == 0 || self.h == 0 {
            return;
        }
        let x0 = (x as i64).max(0);
        let y0 = (y as i64).max(0);
        let x1 = (x as i64 + w as i64).min(self.w as i64);
        let y1 = (y as i64 + h as i64).min(self.h as i64);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for py in y0..y1 {
            for px in x0..x1 {
                self.dot(px as i32, py as i32, colour);
            }
        }
    }

    /// A box around a control, numbered with its ref.
    pub fn mark(&mut self, x: i32, y: i32, w: i32, h: i32, number: u32) {
        for line in 0..2 {
            self.block(x, y + line, w, 1, MARK);
            self.block(x, y + h - 1 - line, w, 1, MARK);
            self.block(x + line, y, 1, h, MARK);
            self.block(x + w - 1 - line, y, 1, h, MARK);
        }
        self.number(x + 2, y + 2, number, MARK);
    }

    /// Digits on a white tag, big enough to survive being looked at by a model.
    fn number(&mut self, x: i32, y: i32, value: u32, colour: [u8; 3]) {
        let text = value.to_string();
        self.block(x, y, text.len() as i32 * (DIGIT_W + 1) * DIGIT_SIZE + 3, DIGIT_H * DIGIT_SIZE + 4, [255, 255, 255]);
        for (at, digit) in text.bytes().enumerate() {
            let rows = DIGITS[(digit - b'0') as usize];
            for (row, bits) in rows.iter().enumerate() {
                for column in 0..DIGIT_W {
                    if bits & (1 << (DIGIT_W - 1 - column)) != 0 {
                        let left = x + 2 + at as i32 * (DIGIT_W + 1) * DIGIT_SIZE + column * DIGIT_SIZE;
                        self.block(left, y + 2 + row as i32 * DIGIT_SIZE, DIGIT_SIZE, DIGIT_SIZE, colour);
                    }
                }
            }
        }
    }

    /// Lines every 100 image pixels, labelled in the x,y a click on this picture takes.
    pub fn rulers(&mut self) {
        for x in (100..self.w as i32).step_by(100) {
            for y in (0..self.h as i32).step_by(2) {
                self.dot(x, y, RULER);
            }
            self.number(x + 2, 1, x as u32, RULER);
        }
        for y in (100..self.h as i32).step_by(100) {
            for x in (0..self.w as i32).step_by(2) {
                self.dot(x, y, RULER);
            }
            self.number(1, y + 2, y as u32, RULER);
        }
    }

    /// A cheap fingerprint, to tell an unchanged picture without sending it again.
    pub fn hash(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ ((self.w as u64) << 32 | self.h as u64);
        for pixel in self.pixels.as_chunks::<4>().0 {
            hash ^= u32::from_le_bytes([pixel[0], pixel[1], pixel[2], 0]) as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        hash
    }

    /// The smallest box around what differs from another frame of the same size.
    pub fn changed_from(&self, other: &Frame) -> Option<(u32, u32, u32, u32)> {
        if (self.w, self.h) != (other.w, other.h) {
            return None;
        }
        let (mut left, mut top, mut right, mut bottom) = (self.w, self.h, 0, 0);
        for y in 0..self.h {
            let row = (y * self.w * 4) as usize;
            for x in 0..self.w {
                let at = row + (x * 4) as usize;
                if self.pixels[at..at + 3] != other.pixels[at..at + 3] {
                    left = left.min(x);
                    right = right.max(x + 1);
                    top = top.min(y);
                    bottom = bottom.max(y + 1);
                }
            }
        }
        (right > left).then(|| (left, top, right - left, bottom - top))
    }

    pub fn save(&self, path: &PathBuf) -> Result<(), String> {
        let expected = (self.w as usize).checked_mul(self.h as usize).and_then(|n| n.checked_mul(4));
        if self.w == 0 || self.h == 0 || expected.is_none_or(|len| self.pixels.len() < len) {
            return Err("cannot save an empty image".into());
        }
        let Some(rgb_cap) = (self.w as usize).checked_mul(self.h as usize).and_then(|n| n.checked_mul(3)) else {
            return Err("image is too large to save".into());
        };
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        }
        let file = fs::File::create(path).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(BufWriter::new(file), self.w, self.h);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        let mut rgb = Vec::with_capacity(rgb_cap);
        for pixel in self.pixels.as_chunks::<4>().0.iter().take((self.w as usize) * (self.h as usize)) {
            rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
        writer.write_image_data(&rgb).map_err(|e| e.to_string())
    }
}

/// Where this agent's picture of this window goes. Each new one replaces the last.
pub fn path_for(agent: &str, window: u32) -> PathBuf {
    home().join("shots").join(format!("{}-w{window}.png", slug(agent)))
}

/// Where a picture of one control goes, named by the control so it never replaces the
/// window's own picture (whose pixels x,y clicks use).
#[cfg(windows)]
pub fn control_path(agent: &str, window: u32, control: u32) -> PathBuf {
    home().join("shots").join(format!("{}-w{window}-e{control}.png", slug(agent)))
}

/// Where a picture of one region goes, named by the region so another region, or the whole
/// window, never replaces it.
#[cfg(windows)]
pub fn region_path(agent: &str, window: u32, (x, y, w, h): (i32, i32, i32, i32)) -> PathBuf {
    home().join("shots").join(format!("{}-w{window}-r{x}_{y}_{w}x{h}.png", slug(agent)))
}

/// How long a picture is kept: one named for a window of an earlier service is never replaced.
const SHOTS_KEPT: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Remove pictures older than a week from the shots folder, and only those: no other file, and
/// nothing in folders inside it.
pub fn prune_old() {
    prune_old_in(&home().join("shots"));
}

fn prune_old_in(folder: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let modified = meta.modified().ok().and_then(|at| now.duration_since(at).ok());
        if is_old_picture(&entry.file_name().to_string_lossy(), meta.is_file(), modified) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn is_old_picture(name: &str, is_file: bool, age: Option<std::time::Duration>) -> bool {
    is_file && name.to_ascii_lowercase().ends_with(".png") && age.is_some_and(|age| age > SHOTS_KEPT)
}

fn slug(agent: &str) -> String {
    agent.chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect()
}

/// How far a window's picture may grow past the window to take in its popups, in pixels.
#[cfg(windows)]
const MAX_GROW: i32 = 600;

/// The window's picture with its popups drawn in. Each part is a picture and where its top left
/// sits against the window's picture, which may be left of or above it. The picture grows to hold
/// parts that stick out, up to `MAX_GROW`, and the rest is cut. Returns it with how far the window's
/// top left moved right and down in it.
#[cfg(windows)]
pub fn composite(base: Frame, parts: Vec<(Frame, i32, i32)>) -> (Frame, i32, i32) {
    let (bw, bh) = (base.w as i64, base.h as i64);
    let grow = MAX_GROW as i64;
    let (mut left, mut top, mut right, mut bottom) = (0i64, 0i64, bw, bh);
    for (part, x, y) in &parts {
        let (x, y) = (*x as i64, *y as i64);
        left = left.min(x.max(-grow));
        top = top.min(y.max(-grow));
        right = right.max((x + part.w as i64).min(bw + grow));
        bottom = bottom.max((y + part.h as i64).min(bh + grow));
    }
    if (left, top, right, bottom) == (0, 0, bw, bh) && parts.iter().all(|(part, ..)| part.w == 0 || part.h == 0) {
        return (base, 0, 0);
    }
    let (w, h) = ((right - left) as usize, (bottom - top) as usize);
    let mut pixels = vec![0u8; w * h * 4];
    let mut put = |frame: &Frame, x: i64, y: i64| {
        if frame.pixels.len() < frame.w as usize * frame.h as usize * 4 {
            return;
        }
        for row in 0..frame.h as i64 {
            let to_y = y + row - top;
            if to_y < 0 || to_y >= h as i64 {
                continue;
            }
            let from = row as usize * frame.w as usize * 4;
            let (skip, to_x) = if x - left < 0 { ((left - x) as usize, 0usize) } else { (0, (x - left) as usize) };
            let count = (frame.w as usize).saturating_sub(skip).min(w.saturating_sub(to_x));
            if count == 0 {
                continue;
            }
            let at = (to_y as usize * w + to_x) * 4;
            pixels[at..at + count * 4].copy_from_slice(&frame.pixels[from + skip * 4..from + (skip + count) * 4]);
        }
    };
    put(&base, 0, 0);
    for (part, x, y) in &parts {
        put(part, *x as i64, *y as i64);
    }
    (Frame { w: w as u32, h: h as u32, pixels }, (-left) as i32, (-top) as i32)
}

/// How much `Frame::shrink` shrinks a picture of this size: 1 when it already fits.
pub fn shrink_scale(w: u32, h: u32, edge: u32) -> f32 {
    let longest = w.max(h);
    if edge == 0 || longest <= edge { 1.0 } else { longest as f32 / edge as f32 }
}

/// A part of a window's picture, given in its own pixels, as pixels of a plain shot of that
/// window: where x,y and --region point.
pub fn in_shot((x, y, w, h): (u32, u32, u32, u32), frame_w: u32, frame_h: u32) -> (i32, i32, i32, i32) {
    let scale = shrink_scale(frame_w, frame_h, DEFAULT_EDGE);
    let at = |value: u32| (value as f32 / scale).round() as i32;
    (at(x), at(y), at(w).max(1), at(h).max(1))
}

/// A part of a window's picture, given in its own pixels, as x,y point at it now: through the
/// agent's last shot of the window (`frames`: its top left on screen and screen pixels per
/// picture pixel, or window pixels after `see` read text), or else in a plain shot of it.
/// `units` are screen pixels per pixel of the window's picture, `origin` its top left on screen.
pub fn change_at(change: (u32, u32, u32, u32), frame: (u32, u32), units: f32, origin: (i32, i32), frames: Option<Frames>) -> (i32, i32, i32, i32) {
    let Some(frames) = frames.filter(|f| f.scale.is_finite() && f.scale > 0.0) else {
        return in_shot(change, frame.0, frame.1);
    };
    let units = if units.is_finite() && units > 0.0 { units } else { 1.0 };
    let at = |start: i32, value: u32, from: i32| ((start as f32 + value as f32 * units - from as f32) / frames.scale).round() as i32;
    let size = |value: u32| ((value as f32 * units / frames.scale).round() as i32).max(1);
    (at(origin.0, change.0, frames.x), at(origin.1, change.1, frames.y), size(change.2), size(change.3))
}

/// A region given in the pixels of a shot, as the box of the full picture it covers, cut to the
/// picture. None when no part of it is in the picture.
#[cfg(windows)]
pub fn region_in_frame((x, y, w, h): (i32, i32, i32, i32), scale: f32, frame_w: u32, frame_h: u32) -> Option<(u32, u32, u32, u32)> {
    if w <= 0 || h <= 0 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let to_frame = |value: i32| (value as f64 * scale as f64).round();
    let (x0, y0) = (to_frame(x).max(0.0), to_frame(y).max(0.0));
    let (x1, y1) = (to_frame(x.saturating_add(w)).min(frame_w as f64), to_frame(y.saturating_add(h)).min(frame_h as f64));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// deskcrew's own folder for pictures and its log.
pub fn home() -> PathBuf {
    // Not in AppData: Windows gives each packaged app, such as Claude or another Store app, and
    // every program it starts, its own private copy of AppData, so a picture or session saved
    // there by one would be missing or stale for the others.
    #[cfg(windows)]
    let folder = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join(".deskcrew");
    #[cfg(target_os = "macos")]
    let folder = std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library").join("Caches")).unwrap_or_else(std::env::temp_dir).join("deskcrew");
    #[cfg(target_os = "linux")]
    let folder = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("deskcrew");
    folder
}

/// Where deskcrew kept its folder before 0.1.24 on Windows, for settings saved there.
#[cfg(windows)]
pub fn old_home() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join("deskcrew"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, value: u8) -> Frame {
        Frame { w, h, pixels: vec![value; (w * h * 4) as usize] }
    }

    #[test]
    fn pruning_removes_only_old_pictures_from_the_folder() {
        let folder = std::env::temp_dir().join(format!("deskcrew-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("inside")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 60 * 60);
        for (name, aged) in [("old.png", true), ("new.png", false), ("old.txt", true), ("inside/old.png", true)] {
            let file = std::fs::File::create(folder.join(name)).unwrap();
            if aged {
                file.set_modified(old).unwrap();
            }
        }
        prune_old_in(&folder);
        let left = |name: &str| folder.join(name).exists();
        let kept = (left("old.png"), left("new.png"), left("old.txt"), left("inside/old.png"));
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(kept, (false, true, true, true), "(old picture, new picture, old text, old picture in a folder inside)");
    }

    #[test]
    fn only_pictures_older_than_a_week_are_removed() {
        let days = |n: u64| Some(std::time::Duration::from_secs(n * 24 * 60 * 60));
        assert!(is_old_picture("Claude-Code-w3.png", true, days(8)));
        assert!(is_old_picture("Claude-Code-w3-e12.PNG", true, days(30)));
        assert!(!is_old_picture("Claude-Code-w3.png", true, days(6)), "this week's");
        assert!(!is_old_picture("Claude-Code-w3.png", true, None), "a time that cannot be read");
        assert!(!is_old_picture("notes.txt", true, days(30)), "not a picture");
        assert!(!is_old_picture("kept.png", false, days(30)), "a folder");
    }

    #[test]
    fn shrinking_keeps_the_shape_and_reports_the_scale() {
        let (small, scale) = solid(2560, 1600, 200).shrink(1356);
        assert_eq!((small.w, small.h), (1356, 847));
        assert!((scale - 1.888).abs() < 0.01);
        assert_eq!(small.pixels[0], 200);
        assert_eq!(small.pixels[3], 255);
    }

    #[test]
    fn a_small_picture_is_left_alone() {
        let (same, scale) = solid(800, 600, 9).shrink(1356);
        assert_eq!((same.w, same.h, scale), (800, 600, 1.0));
    }

    #[test]
    fn image_points_map_back_to_the_screen() {
        let frames = Frames { x: 100, y: 50, scale: 2.0 };
        assert_eq!(frames.to_screen(10, 20), (120, 90));
    }

    #[test]
    fn a_changed_box_is_found_and_an_unchanged_frame_has_none() {
        let before = solid(10, 10, 0);
        let mut after = solid(10, 10, 0);
        assert_eq!(after.changed_from(&before), None);
        let at = ((3 * 10 + 4) * 4) as usize;
        after.pixels[at] = 255;
        assert_eq!(after.changed_from(&before), Some((4, 3, 1, 1)));
        assert_ne!(after.hash(), before.hash());
    }

    #[test]
    #[cfg(windows)]
    fn popups_are_drawn_in_and_the_picture_grows_to_hold_them() {
        let window = solid(100, 80, 10);
        let inside = solid(20, 10, 200);
        let (same, x, y) = composite(solid(100, 80, 10), vec![(inside, 5, 6)]);
        assert_eq!((same.w, same.h, x, y), (100, 80, 0, 0));
        assert_eq!(same.pixels[((6 * 100 + 5) * 4) as usize], 200);
        assert_eq!(same.pixels[((6 * 100 + 4) * 4) as usize], 10);
        // A popup below and to the left of the window grows the picture and moves the window.
        let (grown, gx, gy) = composite(window, vec![(solid(30, 40, 99), -10, 70)]);
        assert_eq!((grown.w, grown.h, gx, gy), (110, 110, 10, 0));
        assert_eq!(grown.pixels[(10 * 4) as usize], 10);
        assert_eq!(grown.pixels[((100 * 110) * 4) as usize], 99);
        // No popup, or an empty one, leaves the picture alone.
        let (none, ..) = composite(solid(4, 4, 1), Vec::new());
        assert_eq!((none.w, none.h), (4, 4));
        // A popup far off is cut at the limit, not allowed to make a huge picture.
        let (cut, ..) = composite(solid(10, 10, 1), vec![(solid(10, 10, 2), 100_000, 100_000)]);
        assert_eq!((cut.w, cut.h), (10 + MAX_GROW as u32, 10 + MAX_GROW as u32));
    }

    #[test]
    fn a_change_is_told_in_the_pixels_of_a_plain_shot() {
        // A window that fits the shot keeps its own pixels, whatever the display scale.
        assert_eq!(in_shot((94, 255, 94, 10), 640, 520), (94, 255, 94, 10));
        // A wide window is shrunk to fit, and so is the place.
        assert_eq!(in_shot((200, 100, 40, 2), 2712, 1000), (100, 50, 20, 1));
        // With no shot yet, that is where a first plain shot will put it.
        assert_eq!(change_at((94, 255, 94, 10), (640, 520), 1.5, (100, 50), None), (94, 255, 94, 10));
        // A plain shot of a window drawn at half the screen's pixels (150%): its own pixels.
        let plain = Frames { x: 100, y: 50, scale: 1.5 };
        assert_eq!(change_at((94, 255, 94, 10), (640, 520), 1.5, (100, 50), Some(plain)), (94, 255, 94, 10));
        // A shrunk shot of a wide window.
        let shrunk = Frames { x: 0, y: 0, scale: 2.0 };
        assert_eq!(change_at((200, 100, 40, 2), (2712, 1000), 1.0, (0, 0), Some(shrunk)), (100, 50, 20, 1));
        // Window pixels, after `see` read text where no control is: screen pixels from the window.
        let window = Frames { x: 100, y: 50, scale: 1.0 };
        assert_eq!(change_at((94, 255, 94, 10), (640, 520), 1.5, (100, 50), Some(window)), (141, 383, 141, 15));
        // A changed part shot from 300,200 of the window, in its own pixels.
        let part = Frames { x: 400, y: 250, scale: 1.0 };
        assert_eq!(change_at((310, 210, 5, 5), (640, 520), 1.0, (100, 50), Some(part)), (10, 10, 5, 5));
    }

    #[test]
    #[cfg(windows)]
    fn a_region_is_in_shot_pixels_and_cut_to_the_window() {
        assert_eq!(shrink_scale(800, 600, 1356), 1.0);
        assert!((shrink_scale(2712, 600, 1356) - 2.0).abs() < 1e-6);
        assert_eq!(region_in_frame((10, 20, 100, 50), 1.0, 800, 600), Some((10, 20, 100, 50)));
        assert_eq!(region_in_frame((10, 20, 100, 50), 2.0, 800, 600), Some((20, 40, 200, 100)));
        assert_eq!(region_in_frame((-5, -5, 20, 20), 1.0, 800, 600), Some((0, 0, 15, 15)));
        assert_eq!(region_in_frame((790, 590, 100, 100), 1.0, 800, 600), Some((790, 590, 10, 10)));
        assert_eq!(region_in_frame((900, 0, 10, 10), 1.0, 800, 600), None);
        assert_eq!(region_in_frame((0, 0, 0, 10), 1.0, 800, 600), None);
        assert_eq!(region_in_frame((i32::MAX, 0, i32::MAX, 5), 1.0, 800, 600), None);
    }

    #[test]
    #[cfg(windows)]
    fn a_popup_in_other_units_is_resized_to_the_windows() {
        let mut small = solid(2, 2, 0);
        small.pixels[..4].copy_from_slice(&[9, 9, 9, 255]);
        let big = small.rescaled(2.0);
        assert_eq!((big.w, big.h), (4, 4));
        assert_eq!(big.pixels[(4 + 1) * 4], 9);
        assert_eq!(big.pixels[(2 * 4 + 2) * 4], 0);
        assert_eq!(small.rescaled(0.0).w, 2);
    }

    #[test]
    #[cfg(windows)]
    fn region_pictures_have_their_own_files() {
        let whole = path_for("Claude", 3);
        let a = region_path("Claude", 3, (0, 0, 100, 50));
        let b = region_path("Claude", 3, (10, 0, 100, 50));
        assert_ne!(a, b);
        assert_ne!(a, whole);
        assert_ne!(region_path("Claude", 4, (0, 0, 100, 50)), a);
        assert!(a.file_name().unwrap().to_string_lossy().ends_with("-w3-r0_0_100x50.png"));
    }

    #[test]
    fn marks_and_rulers_draw_inside_the_picture() {
        let mut picture = solid(250, 150, 0);
        picture.mark(10, 10, 60, 40, 12);
        picture.mark(240, 140, 60, 40, 3);
        picture.rulers();
        assert!(!picture.is_blank());
        assert_eq!(picture.pixels.len(), 250 * 150 * 4);
    }

    #[test]
    fn a_blank_window_is_noticed() {
        assert!(solid(4, 4, 0).is_blank());
        let mut drawn = solid(4, 4, 0);
        drawn.pixels[20] = 9;
        assert!(!drawn.is_blank());
    }

    #[test]
    fn edge_cases_crop_block_shrink_and_save_are_safe() {
        let mut picture = solid(20, 20, 0);
        // Huge/overflowing rects clip fast without hanging or panicking.
        picture.block(i32::MIN, -100, 2_000_000, 2_000_000, [99, 99, 99]);
        assert_eq!(&picture.pixels[..3], &[0, 0, 0]);
        picture.block(-100, -100, 2_000_000, 2_000_000, [10, 20, 30]);
        picture.block(5, 5, -10, 10, [40, 50, 60]);
        assert_eq!(&picture.pixels[..3], &[10, 20, 30]);

        let empty_crop = picture.crop(100, 0, 10, 10);
        assert_eq!((empty_crop.w, empty_crop.h), (0, 0));
        let max_crop = picture.crop(5, 5, u32::MAX, u32::MAX);
        assert_eq!((max_crop.w, max_crop.h), (15, 15));
        let truncated = Frame { w: 100, h: 100, pixels: vec![0; 4] };
        assert_eq!(truncated.crop(0, 0, 10, 10).w, 0);

        let (zero_edge, scale) = solid(10, 10, 5).shrink(0);
        assert_eq!((zero_edge.w, zero_edge.h, scale), (10, 10, 1.0));
        let (empty_shrink, empty_scale) = Frame { w: 0, h: 0, pixels: Vec::new() }.shrink(100);
        assert_eq!((empty_shrink.w, empty_shrink.h, empty_scale), (0, 0, 1.0));
        let (shrunk_one, _) = solid(4096, 4096, 128).shrink(1);
        assert_eq!((shrunk_one.w, shrunk_one.h, shrunk_one.pixels[0], shrunk_one.pixels[3]), (1, 1, 128, 255));

        let path = std::env::temp_dir().join("deskcrew_empty_save_test.png");
        assert!(Frame { w: 0, h: 0, pixels: Vec::new() }.save(&path).is_err());
        assert!(Frame { w: 4, h: 4, pixels: vec![0; 8] }.save(&path).is_err());
    }
}
