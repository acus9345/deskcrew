// Reading text off a picture with Apple's Vision framework, on the computer itself.
use super::ffi::*;
use crate::look::Text;
use crate::shot::Frame;
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use std::ffi::{CStr, c_char};
use std::ptr::null_mut;

const MAX_TEXT_LINES: usize = 30;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, length: CFIndex) -> CFTypeRef;
}

fn frame_byte_len(w: u32, h: u32, actual_len: usize) -> Option<usize> {
    if w == 0 || h == 0 {
        return None;
    }
    let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    (actual_len >= expected).then_some(expected)
}

fn vision_box_to_rect(origin_x: f64, origin_y: f64, width: f64, height: f64, frame_w: u32, frame_h: u32) -> (i32, i32, i32, i32) {
    let (w, h) = (frame_w as f64, frame_h as f64);
    (
        (origin_x * w).round() as i32,
        ((1.0 - origin_y - height) * h).round() as i32,
        (width * w).round() as i32,
        (height * h).round() as i32,
    )
}

/// A CGImage of the frame, which Vision reads.
pub fn image_of(frame: &Frame) -> Option<Owned> {
    let expected = frame_byte_len(frame.w, frame.h, frame.pixels.len())?;
    let row_bytes = (frame.w as usize).checked_mul(4)?;
    unsafe {
        let data = Owned::new(CFDataCreate(std::ptr::null(), frame.pixels.as_ptr(), expected as CFIndex))?;
        let provider = CGDataProviderCreateWithCFData(data.0);
        let space = CGColorSpaceCreateDeviceRGB();
        let image = CGImageCreate(
            frame.w as usize,
            frame.h as usize,
            8,
            32,
            row_bytes,
            space,
            kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little,
            provider,
            std::ptr::null(),
            false,
            0,
        );
        CGColorSpaceRelease(space);
        CGDataProviderRelease(provider);
        Owned::new(image)
    }
}

/// Execution order for Vision OCR: hardware-accelerated first, then CPU-only fallback for
/// virtualized/headless Macs where Metal or the Neural Engine is unavailable.
const VISION_CPU_MODES: [bool; 2] = [false, true];

fn should_retry_cpu(cpu_only: bool, succeeded: bool) -> bool {
    !succeeded && !cpu_only
}

pub fn read_text(frame: &Frame) -> Result<Vec<Text>, String> {
    let Some(expected) = frame_byte_len(frame.w, frame.h, frame.pixels.len()) else {
        return Ok(Vec::new());
    };
    let mut opaque = Frame { w: frame.w, h: frame.h, pixels: frame.pixels[..expected].to_vec() };
    for pixel in opaque.pixels.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    let image = image_of(&opaque).ok_or("could not hand the picture to Vision")?;
    autoreleasepool(|_| unsafe {
        for cpu_only in VISION_CPU_MODES {
            let request: *mut AnyObject = msg_send![class!(VNRecognizeTextRequest), new];
            if request.is_null() {
                return Err("Vision is not available".to_string());
            }
            let _: () = msg_send![request, setRecognitionLevel: 0isize];
            let _: () = msg_send![request, setUsesLanguageCorrection: true];
            if cpu_only {
                let _: () = msg_send![request, setUsesCPUOnly: true];
            }
            let options: *mut AnyObject = msg_send![class!(NSDictionary), dictionary];
            let handler: *mut AnyObject = msg_send![class!(VNImageRequestHandler), alloc];
            let handler: *mut AnyObject = msg_send![handler, initWithCGImage: image.0 as *mut AnyObject, options: options];
            let requests: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: request];
            let mut error: *mut AnyObject = null_mut();
            let done: bool = msg_send![handler, performRequests: requests, error: &mut error];
            let _: () = msg_send![handler, release];
            if !done {
                let _: () = msg_send![request, release];
                if should_retry_cpu(cpu_only, done) {
                    continue;
                }
                return Err("Vision could not read the picture".to_string());
            }
            let results: *mut AnyObject = msg_send![request, results];
            let count: usize = if results.is_null() { 0 } else { msg_send![results, count] };
            let mut out = Vec::new();
            for at in 0..count.min(MAX_TEXT_LINES) {
                let observation: *mut AnyObject = msg_send![results, objectAtIndex: at];
                let candidates: *mut AnyObject = msg_send![observation, topCandidates: 1usize];
                let best: *mut AnyObject = msg_send![candidates, firstObject];
                if best.is_null() {
                    continue;
                }
                let string: *mut AnyObject = msg_send![best, string];
                let utf8: *const c_char = msg_send![string, UTF8String];
                if utf8.is_null() {
                    continue;
                }
                let text = CStr::from_ptr(utf8).to_string_lossy().into_owned();
                // Vision measures from the bottom left, as a share of the picture.
                let bounds: CGRect = msg_send![observation, boundingBox];
                let rect = vision_box_to_rect(bounds.origin.x, bounds.origin.y, bounds.size.width, bounds.size.height, frame.w, frame.h);
                if !text.trim().is_empty() {
                    out.push(Text { text, rect });
                }
            }
            let _: () = msg_send![request, release];
            return Ok(out);
        }
        Err("Vision could not read the picture".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_byte_len_rejects_empty_truncated_and_overflow() {
        assert_eq!(frame_byte_len(0, 10, 40), None);
        assert_eq!(frame_byte_len(10, 0, 40), None);
        assert_eq!(frame_byte_len(10, 10, 4), None);
        assert_eq!(frame_byte_len(u32::MAX, u32::MAX, 16), None);
        assert_eq!(frame_byte_len(4, 3, 48), Some(48));
        assert_eq!(frame_byte_len(4, 3, 64), Some(48));
    }

    #[test]
    fn read_text_handles_empty_or_truncated_frames_without_failing() {
        let empty = Frame { w: 0, h: 0, pixels: Vec::new() };
        assert!(read_text(&empty).unwrap().is_empty());
        let truncated = Frame { w: 10, h: 10, pixels: vec![0; 4] };
        assert!(read_text(&truncated).unwrap().is_empty());
        assert!(image_of(&empty).is_none());
        assert!(image_of(&truncated).is_none());
    }

    #[test]
    fn vision_box_flips_bottom_left_origin_to_top_left_pixels() {
        // Vision bottom-left (0.25, 0.60) size (0.50, 0.20) in a 400x200 frame -> top-left y = (1 - 0.60 - 0.20)*200 = 40.
        assert_eq!(vision_box_to_rect(0.25, 0.60, 0.50, 0.20, 400, 200), (100, 40, 200, 40));
    }

    #[test]
    fn vision_cpu_fallback_retries_only_after_gpu_failure() {
        assert_eq!(VISION_CPU_MODES, [false, true]);
        assert!(should_retry_cpu(false, false));
        assert!(!should_retry_cpu(false, true));
        assert!(!should_retry_cpu(true, false));
        assert!(!should_retry_cpu(true, true));
    }
}
