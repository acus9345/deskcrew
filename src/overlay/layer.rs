// A click-through window drawn from a picture. It never takes focus and is never hidden from
// capture: a window excluded from capture makes NVIDIA's recorder stop, so this one stays in.
use crate::win::{self, Hwnd};
use super::draw::Mask;
use std::{mem::zeroed, ptr::null_mut, sync::Once};
use tiny_skia::Pixmap;
use windows_sys::Win32::{
    Foundation::{HWND, POINT, SIZE},
    Graphics::Gdi::{
        BITMAPINFO, BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection, CreateFontW, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GdiFlush, GetTextExtentPoint32W, HBITMAP, HDC, HFONT, SelectObject, SetBkMode,
        SetTextColor, TextOutW,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
    },
};

const CLASS: &[u16] = &[100, 101, 115, 107, 99, 114, 101, 119, 0]; // "deskcrew"
const FONT: &str = "Arial";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn register() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let mut class: WNDCLASSW = zeroed();
        class.lpfnWndProc = Some(DefWindowProcW);
        class.hInstance = GetModuleHandleW(std::ptr::null());
        class.lpszClassName = CLASS.as_ptr();
        RegisterClassW(&class);
    });
}

/// A top-down 32-bit bitmap selected into its own memory context.
struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Surface {
    fn new(w: i32, h: i32) -> Surface {
        if w <= 0 || h <= 0 || (w as i64).saturating_mul(h as i64) > (i32::MAX as i64 / 4) {
            return Surface { dc: null_mut(), bitmap: null_mut(), bits: null_mut(), w: 0, h: 0 };
        }
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return Surface { dc: null_mut(), bitmap: null_mut(), bits: null_mut(), w: 0, h: 0 };
            }
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader.biSize = size_of_val(&info.bmiHeader) as u32;
            info.bmiHeader.biWidth = w;
            info.bmiHeader.biHeight = -h;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                DeleteDC(dc);
                return Surface { dc: null_mut(), bitmap: null_mut(), bits: null_mut(), w: 0, h: 0 };
            }
            SelectObject(dc, bitmap);
            Surface { dc, bitmap, bits: bits.cast(), w, h }
        }
    }

    fn is_valid(&self) -> bool {
        !self.dc.is_null() && !self.bitmap.is_null() && !self.bits.is_null() && self.w > 0 && self.h > 0
    }
}

fn copy_rgba_to_bgra_rows(dst: &mut [u8], dst_w: usize, dst_h: usize, src: &[u8], src_w: usize, src_h: usize) {
    let copy_w = dst_w.min(src_w);
    let copy_h = dst_h.min(src_h);
    let dst_stride = dst_w.saturating_mul(4);
    let src_stride = src_w.saturating_mul(4);
    let row_bytes = copy_w.saturating_mul(4);
    for y in 0..copy_h {
        let dst_off = y * dst_stride;
        let src_off = y * src_stride;
        if dst_off + row_bytes > dst.len() || src_off + row_bytes > src.len() {
            break;
        }
        let dst_row = &mut dst[dst_off..dst_off + row_bytes];
        let src_row = &src[src_off..src_off + row_bytes];
        for (to, from) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(src_row.as_chunks::<4>().0) {
            *to = [from[2], from[1], from[0], from[3]];
        }
    }
}

impl Surface {
    /// The picture is premultiplied RGBA and the window wants premultiplied BGRA.
    fn paint(&self, picture: &Pixmap) {
        if !self.is_valid() {
            return;
        }
        let Some(len) = (self.w as usize).checked_mul(self.h as usize).and_then(|n| n.checked_mul(4)) else {
            return;
        };
        let target = unsafe { std::slice::from_raw_parts_mut(self.bits, len) };
        copy_rgba_to_bgra_rows(target, self.w as usize, self.h as usize, picture.data(), picture.width() as usize, picture.height() as usize);
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
        }
    }
}

/// Measure and draw a line of text white on black, and keep the coverage.
pub fn text_mask(text: &str, px: i32) -> Mask {
    let font = unsafe { CreateFontW(-px.max(1), 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 4, 0, wide(FONT).as_ptr()) };
    if font.is_null() {
        return Mask { w: 1, h: 1, alpha: vec![0] };
    }
    coverage(text, font)
}

/// The coverage of text drawn in this font, which it then deletes.
fn coverage(text: &str, font: HFONT) -> Mask {
    let clipped: String = text.chars().take(64).collect();
    let line: Vec<u16> = clipped.encode_utf16().collect();
    unsafe {
        if line.is_empty() {
            DeleteObject(font);
            return Mask { w: 1, h: 1, alpha: vec![0] };
        }
        let probe = CreateCompatibleDC(null_mut());
        if probe.is_null() {
            DeleteObject(font);
            return Mask { w: 1, h: 1, alpha: vec![0] };
        }
        let old = SelectObject(probe, font);
        let mut size: SIZE = zeroed();
        GetTextExtentPoint32W(probe, line.as_ptr(), line.len() as i32, &mut size);
        SelectObject(probe, old);
        DeleteDC(probe);

        let (w, h) = (size.cx.clamp(1, 8192), size.cy.clamp(1, 8192));
        let surface = Surface::new(w, h);
        if !surface.is_valid() {
            DeleteObject(font);
            return Mask { w: 1, h: 1, alpha: vec![0] };
        }
        let old = SelectObject(surface.dc, font);
        SetBkMode(surface.dc, 1);
        SetTextColor(surface.dc, 0x00FF_FFFF);
        TextOutW(surface.dc, 0, 0, line.as_ptr(), line.len() as i32);
        GdiFlush();
        SelectObject(surface.dc, old);
        DeleteObject(font);
        let pixels = std::slice::from_raw_parts(surface.bits, (w * h * 4) as usize);
        Mask { w, h, alpha: pixels.as_chunks::<4>().0.iter().map(|p| p[1]).collect() }
    }
}

pub struct Layer {
    hwnd: HWND,
    surface: Surface,
}

impl Layer {
    pub fn new(picture: &Pixmap) -> Layer {
        register();
        let (w, h) = (picture.width().min(8192) as i32, picture.height().min(8192) as i32);
        let surface = Surface::new(w, h);
        surface.paint(picture);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLASS.as_ptr(),
                CLASS.as_ptr(),
                WS_POPUP,
                0,
                0,
                w.max(1),
                h.max(1),
                null_mut(),
                null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            )
        };
        Layer { hwnd, surface }
    }

    /// Swap in a new picture of the same size, for an animation drawn frame by frame.
    pub fn repaint(&self, picture: &Pixmap) {
        self.surface.paint(picture);
    }

    /// Swap in a picture of any size.
    pub fn reshape(&mut self, picture: &Pixmap) {
        let (w, h) = (picture.width().min(8192) as i32, picture.height().min(8192) as i32);
        if (w, h) != (self.surface.w, self.surface.h) {
            self.surface = Surface::new(w, h);
        }
        self.surface.paint(picture);
    }

    /// Put the window at `x,y` at this opacity. Cheap enough to call every frame.
    pub fn present(&self, x: i32, y: i32, alpha: u8) {
        if self.hwnd.is_null() || !self.surface.is_valid() {
            return;
        }
        let at = POINT { x, y };
        let origin = POINT { x: 0, y: 0 };
        let size = SIZE { cx: self.surface.w, cy: self.surface.h };
        let blend = BLENDFUNCTION { BlendOp: 0, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: 1 };
        unsafe {
            UpdateLayeredWindow(self.hwnd, null_mut(), &at, &size, self.surface.dc, &origin, 0, &blend, ULW_ALPHA);
        }
    }

    pub fn show(&self) {
        if !self.hwnd.is_null() {
            unsafe { ShowWindow(self.hwnd, SW_SHOWNOACTIVATE) };
        }
    }

    /// Show the window already in its place in the stack: shown first and stacked after, one frame
    /// can be composed in front of a window that covers the target.
    pub fn show_above_or_raise(&self, window: Option<Hwnd>) {
        if self.hwnd.is_null() {
            return;
        }
        let placed = match window {
            Some(window) => win::stack_above_with(self.hwnd as Hwnd, window, true, SWP_SHOWWINDOW),
            None => {
                unsafe { SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW) };
                true
            }
        };
        if !placed {
            self.show();
        }
    }

    pub fn hide(&self) {
        if !self.hwnd.is_null() {
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        }
    }

    /// Back above everything, so cursors stay over the outlines they leave.
    pub fn above(&self, window: Hwnd, force: bool) {
        if !self.hwnd.is_null() {
            win::stack_above(self.hwnd as Hwnd, window, force);
        }
    }

    /// Just above this window, or above everything when no window is given.
    pub fn above_or_raise(&self, window: Option<Hwnd>, force: bool) {
        match window {
            Some(window) => self.above(window, force),
            None => self.raise(),
        }
    }

    pub fn raise(&self) {
        if !self.hwnd.is_null() {
            unsafe { SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
        }
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            unsafe { DestroyWindow(self.hwnd) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_rgba_to_bgra_rows_preserves_row_alignment_when_clamped() {
        // Source is 4x2 (wider than dst's 2x2): pixel at (0, 1) must land at dst (0, 1), not skewed.
        let src = [
            10, 20, 30, 40, 11, 21, 31, 41, 99, 99, 99, 99, 98, 98, 98, 98,
            50, 60, 70, 80, 51, 61, 71, 81, 97, 97, 97, 97, 96, 96, 96, 96,
        ];
        let mut dst = vec![0u8; 2 * 2 * 4];
        copy_rgba_to_bgra_rows(&mut dst, 2, 2, &src, 4, 2);
        assert_eq!(dst, [
            30, 20, 10, 40, 31, 21, 11, 41,
            70, 60, 50, 80, 71, 61, 51, 81,
        ]);
    }
}
