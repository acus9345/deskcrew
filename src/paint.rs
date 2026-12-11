// Background drawing for Windows 11 Paint (MSPaintApp) when the window is covered:
// rasterize the planned strokes into a viewport-sized transparent RGBA PNG using tiny-skia,
// lend only the "PNG" clipboard format (preserving 8-bit alpha and always restoring the person's
// clipboard), invoke Edit -> Paste through UIA (including hidden PopupWindowSiteBridge), and
// commit the floating selection through UIA without taking focus or the pointer.
use crate::{
    act, apps, real,
    uia::{Node, Uia},
    win::{self, Hwnd},
};
use std::{
    thread,
    time::{Duration, Instant},
};
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

const POPUP_CLASS: &str = "Microsoft.UI.Content.PopupWindowSiteBridge";
const POPUP_WAIT: Duration = Duration::from_millis(600);
const POPUP_POLL: Duration = Duration::from_millis(25);
const PASTE_READ_SETTLE: Duration = Duration::from_millis(300);
const MAX_PNG_EDGE: u32 = 8192;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaintCanvas {
    /// Visible canvas element (`#image`) bounds in physical screen pixels: `(left, top, width, height)`.
    pub img_rect: (i32, i32, i32, i32),
    /// Full document canvas dimensions in canvas pixels (parsed from status bar `"W × Hpx"`).
    pub canvas_size: Option<(u32, u32)>,
    /// Current zoom percentage (e.g. `100.0` for 100%, `200.0` for 200%).
    pub zoom: f32,
}

impl PaintCanvas {
    /// Scale factor converting physical screen pixels inside `#image` to canvas pixels.
    pub fn screen_to_canvas_scale(&self) -> f32 {
        100.0 / self.zoom.max(1.0)
    }

    /// Map a physical screen coordinate `(sx, sy)` to PNG pixel coordinates relative to the visible
    /// canvas viewport top-left (where Paint places pasted images).
    pub fn screen_to_png(&self, sx: f32, sy: f32) -> (f32, f32) {
        let scale = self.screen_to_canvas_scale();
        ((sx - self.img_rect.0 as f32) * scale, (sy - self.img_rect.1 as f32) * scale)
    }

    /// Target transparent PNG size in canvas pixels, clamped to the document canvas bounds so
    /// pasting never expands the canvas.
    pub fn png_dimensions(&self) -> Result<(u32, u32), String> {
        if self.img_rect.2 <= 0 || self.img_rect.3 <= 0 {
            return Err("Paint's canvas is not visible".into());
        }
        let scale = self.screen_to_canvas_scale();
        let mut w = ((self.img_rect.2 as f32) * scale).ceil().max(1.0) as u32;
        let mut h = ((self.img_rect.3 as f32) * scale).ceil().max(1.0) as u32;
        if let Some((cw, ch)) = self.canvas_size {
            w = w.min(cw.max(1));
            h = h.min(ch.max(1));
        }
        Ok((w.clamp(1, MAX_PNG_EDGE), h.clamp(1, MAX_PNG_EDGE)))
    }

    /// True when every point in `strokes` maps inside the renderable PNG canvas bounds `[0, w] x [0, h]`.
    pub fn strokes_fit(&self, strokes: &[Vec<(f32, f32)>]) -> bool {
        let Ok((w, h)) = self.png_dimensions() else {
            return false;
        };
        let (max_x, max_y) = (w as f32, h as f32);
        let mut any = false;
        for path in strokes {
            for &(sx, sy) in path {
                any = true;
                let (px, py) = self.screen_to_png(sx, sy);
                if !px.is_finite() || !py.is_finite() || px < 0.0 || py < 0.0 || px > max_x || py > max_y {
                    return false;
                }
            }
        }
        any
    }
}

/// Parse Paint's status bar canvas size text, such as `"1536 × 960px"` or `"800 x 600px"`.
pub fn parse_canvas_dimensions(text: &str) -> Option<(u32, u32)> {
    let trimmed = text.trim();
    let body = trimmed.strip_suffix("px")?.trim();
    let (w_str, h_str) = body.split_once('×').or_else(|| body.split_once('x')).or_else(|| body.split_once('X'))?;
    let w: u32 = w_str.trim().replace(',', "").parse().ok()?;
    let h: u32 = h_str.trim().replace(',', "").parse().ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// Parse Paint's `"Color 1: <Name>"` radio label into `[r, g, b]` (standard Windows 11 Paint palette).
pub fn parse_paint_color(label: &str) -> [u8; 3] {
    let raw = label
        .split_once(':')
        .map_or(label, |(_, rest)| rest)
        .trim()
        .to_ascii_lowercase();
    match raw.as_str() {
        "black" => [0, 0, 0],
        "gray" | "grey" => [127, 127, 127],
        "dark red" => [136, 0, 21],
        "red" => [237, 28, 36],
        "orange" => [255, 127, 39],
        "yellow" => [255, 242, 0],
        "green" => [34, 177, 76],
        "turquoise" => [0, 162, 232],
        "indigo" => [63, 72, 204],
        "purple" => [163, 73, 164],
        "white" => [255, 255, 255],
        "light gray" | "light grey" => [195, 195, 195],
        "brown" => [185, 122, 87],
        "rose" => [255, 174, 201],
        "gold" => [255, 201, 14],
        "light yellow" => [239, 228, 176],
        "lime" => [181, 230, 29],
        "light turquoise" => [153, 217, 234],
        "blue-gray" | "blue-grey" => [112, 146, 190],
        "lavender" => [200, 191, 231],
        _ => [0, 0, 0],
    }
}

/// Convert premultiplied RGBA bytes from `tiny-skia` into straight RGBA for PNG encoding.
fn unpremultiply_rgba(premul: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(premul.len());
    for px in premul.as_chunks::<4>().0 {
        let a = px[3];
        if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            out.extend_from_slice(px);
        } else {
            let a16 = a as u16;
            let half = a16 / 2;
            let r = (((px[0] as u16) * 255 + half) / a16).min(255) as u8;
            let g = (((px[1] as u16) * 255 + half) / a16).min(255) as u8;
            let b = (((px[2] as u16) * 255 + half) / a16).min(255) as u8;
            out.extend_from_slice(&[r, g, b, a]);
        }
    }
    out
}

/// Rasterize screen-coordinate strokes onto a transparent RGBA PNG aligned to `canvas`.
/// When `filled` is true (from `draw --fill`), ensures stroke width covers `motion`'s 4px fill
/// hatch pitch in canvas coordinates so filled shapes have no transparent scanline gaps.
pub fn render_strokes_png(
    canvas: &PaintCanvas,
    strokes: &[Vec<(f32, f32)>],
    color: [u8; 4],
    stroke_width: f32,
    filled: bool,
) -> Result<Vec<u8>, String> {
    let (w, h) = canvas.png_dimensions()?;
    let min_width = if filled { 5.0 * canvas.screen_to_canvas_scale() } else { 1.0 };
    let width = stroke_width.max(min_width).clamp(1.0, 500.0);
    let margin = width;
    let mapped: Vec<Vec<(f32, f32)>> = strokes
        .iter()
        .map(|s| s.iter().map(|&(sx, sy)| canvas.screen_to_png(sx, sy)).collect())
        .collect();
    let any_visible = mapped.iter().any(|path_pts| {
        if path_pts.is_empty() {
            return false;
        }
        let (mut min_x, mut max_x) = (f32::INFINITY, f32::NEG_INFINITY);
        let (mut min_y, mut max_y) = (f32::INFINITY, f32::NEG_INFINITY);
        for &(px, py) in path_pts {
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
        }
        max_x >= -margin && min_x <= w as f32 + margin && max_y >= -margin && min_y <= h as f32 + margin
    });
    if !any_visible {
        return Err("stroke is outside Paint's visible canvas".into());
    }

    let mut pixmap = Pixmap::new(w, h).ok_or("could not allocate image for Paint paste")?;
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(color[0], color[1], color[2], color[3]));
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    for path_pts in &mapped {
        let Some(&first) = path_pts.first() else { continue };
        let single_point = path_pts.len() == 1 || path_pts.iter().all(|&(x, y)| (x - first.0).abs() < 0.01 && (y - first.1).abs() < 0.01);
        if single_point {
            if let Some(dot) = PathBuilder::from_circle(first.0, first.1, (width / 2.0).max(0.5)) {
                pixmap.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
            }
            continue;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(first.0, first.1);
        for &(x, y) in &path_pts[1..] {
            pb.line_to(x, y);
        }
        if let Some(path) = pb.finish() {
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    let rgba = unpremultiply_rgba(pixmap.data());
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| format!("PNG header failed: {e}"))?;
        writer.write_image_data(&rgba).map_err(|e| format!("PNG encode failed: {e}"))?;
    }
    Ok(png_bytes)
}

fn read_paint_state(root: Hwnd, uia: &Uia, nodes: &[Node]) -> Result<(PaintCanvas, [u8; 4], f32), String> {
    let img_rect = nodes
        .iter()
        .find(|n| n.control_id.eq_ignore_ascii_case("image") && n.rect.2 > 0 && n.rect.3 > 0)
        .map(|n| n.rect)
        .or_else(|| uia.find_rect_by_id(root, "image"))
        .ok_or("could not find Paint's canvas control")?;
    let canvas_size = nodes
        .iter()
        .find_map(|n| parse_canvas_dimensions(&n.parts.name));
    let zoom = nodes
        .iter()
        .find(|n| n.parts.role == "slider" && n.parts.name.eq_ignore_ascii_case("Zoom"))
        .and_then(|n| n.parts.value.as_deref()?.trim().parse::<f32>().ok())
        .filter(|z| z.is_finite() && *z > 0.0)
        .unwrap_or(100.0);
    let rgb = nodes
        .iter()
        .find(|n| n.parts.role == "radio" && n.parts.name.starts_with("Color 1:"))
        .map(|n| parse_paint_color(&n.parts.name))
        .unwrap_or([0, 0, 0]);
    let opacity = nodes
        .iter()
        .find(|n| n.parts.role == "slider" && n.parts.name.eq_ignore_ascii_case("Opacity"))
        .and_then(|n| n.parts.value.as_deref()?.trim().parse::<f32>().ok())
        .filter(|o| o.is_finite())
        .unwrap_or(100.0)
        .clamp(0.0, 100.0);
    let alpha = ((opacity / 100.0) * 255.0).round() as u8;
    let size = nodes
        .iter()
        .find(|n| n.parts.role == "slider" && n.parts.name.eq_ignore_ascii_case("Size"))
        .and_then(|n| n.parts.value.as_deref()?.trim().parse::<f32>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(2.0);
    Ok((
        PaintCanvas { img_rect, canvas_size, zoom },
        [rgb[0], rgb[1], rgb[2], alpha],
        size,
    ))
}

fn find_commit_tool(nodes: &[Node]) -> Option<&Node> {
    // Prefer restoring the user's currently active drawing tool so committing the pasted selection
    // leaves Paint on the same tool; fall back to Brushes.
    if let Some(active_toggle) = nodes.iter().find(|n| {
        n.parts.role == "button"
            && n.can.toggle
            && n.parts.states.contains(&"on")
            && matches!(n.parts.name.as_str(), "Pencil" | "Eraser" | "Fill" | "Text" | "Color picker" | "Magnifier")
    }) {
        return Some(active_toggle);
    }
    nodes
        .iter()
        .find(|n| n.parts.role == "radio" && n.parts.name.eq_ignore_ascii_case("Brushes"))
}

/// True when Paint's UIA canvas control (`#image`) is readable and every point of `strokes`
/// fits inside its renderable canvas area (so off-screen Paint `draw` can stay on `PaintPaste`
/// without moving or modifying the window).
pub fn strokes_fit_canvas(root: Hwnd, uia: &Uia, strokes: &[Vec<(f32, f32)>]) -> bool {
    let mut nodes = Vec::new();
    let mut hidden = 0;
    let mut quiet = Vec::new();
    if uia.read(root, true, &mut nodes, &mut hidden, &mut quiet).is_err() {
        return false;
    }
    read_paint_state(root, uia, &nodes).is_ok_and(|(canvas, _, _)| canvas.strokes_fit(strokes))
}

/// Draw `strokes` into a covered Windows 11 Paint window completely in the background via UIA +
/// transparent PNG clipboard paste. Always restores the person's clipboard even on error.
pub fn draw_via_paste(root: Hwnd, uia: &Uia, pids: &[u32], strokes: &[Vec<(f32, f32)>], filled: bool) -> Result<String, String> {
    let mut nodes = Vec::new();
    let mut hidden = 0;
    let mut quiet = Vec::new();
    uia.read(root, true, &mut nodes, &mut hidden, &mut quiet)?;

    let (canvas, color, stroke_width) = read_paint_state(root, uia, &nodes)?;
    let png_bytes = render_strokes_png(&canvas, strokes, color, stroke_width, filled)?;

    let commit_tool_name = find_commit_tool(&nodes).map(|n| (n.parts.role.clone(), n.parts.name.clone()));
    let edit = nodes
        .iter()
        .find(|n| n.parts.role == "menuitem" && n.parts.name.eq_ignore_ascii_case("Edit") && n.can.expand);
    let select_tool = nodes
        .iter()
        .find(|n| n.parts.role == "radio" && n.parts.name.eq_ignore_ascii_case("Select"));

    let png_format = apps::png_clipboard_format();
    if png_format == 0 {
        return Err("Windows could not register the PNG clipboard format".into());
    }
    let ctrl_v = real::chord("ctrl+v")?;

    let mut saved = apps::SavedClipboard::take()?;
    let paste_res: Result<(), String> = (|| {
        saved.lend_format(png_format, &png_bytes)?;
        // Primary background paste: posted Ctrl+V works directly even when Paint has stayed in
        // the background and its XAML `Edit -> Paste` menu item is still `[disabled]` (WinRT
        // Clipboard.ContentChanged only fires for the foreground app), is locale-independent,
        // and updates both the canvas and XAML toolbar/Undo state without taking focus.
        let key_ok = act::behind(root, || act::post_key(root, &ctrl_v, "ctrl+v")).is_ok();
        if !key_ok {
            let edit = edit.ok_or("could not find Paint's Edit menu")?;
            // Fallback: invoking `Select` via UIA forces Paint to re-evaluate `CanPaste` in the
            // background without stealing focus, enabling `Edit -> Paste`.
            if let Some(sel) = select_tool {
                let _ = act::press_behind(sel, root);
            }
            act::behind(root, || -> Result<(), String> {
                edit.element.expand(true)?;
                let deadline = Instant::now() + POPUP_WAIT;
                let mut paste_el = None;
                while Instant::now() < deadline {
                    for popup in win::popups_of_class(pids, POPUP_CLASS) {
                        if let Some(found) = uia.find_menuitem(popup, "Paste") {
                            paste_el = Some(found);
                            break;
                        }
                    }
                    if paste_el.is_some() {
                        break;
                    }
                    thread::sleep(POPUP_POLL);
                }
                let Some(paste_el) = paste_el else {
                    let _ = edit.element.expand(false);
                    return Err("Paint's Edit -> Paste menu item did not appear".into());
                };
                if let Err(err) = paste_el.invoke() {
                    let _ = edit.element.expand(false);
                    return Err(err);
                }
                Ok(())
            })?;
        }
        // Give Paint time to decode the PNG from the clipboard before restoring the user's clipboard.
        thread::sleep(PASTE_READ_SETTLE);
        Ok(())
    })();
    let restore_res = saved.put_back();
    paste_res?;
    restore_res?;

    // Commit the floating selection onto the canvas by re-selecting the active tool in the background.
    // Re-read the tool state first so we never accidentally toggle a tool OFF if it is already ON.
    let mut after_nodes = Vec::new();
    let mut h_after = 0;
    let mut q_after = Vec::new();
    if uia.read(root, true, &mut after_nodes, &mut h_after, &mut q_after).is_ok() {
        let target = commit_tool_name
            .as_ref()
            .and_then(|(role, name)| after_nodes.iter().find(|n| n.parts.role == *role && n.parts.name == *name))
            .or_else(|| after_nodes.iter().find(|n| n.parts.role == "radio" && n.parts.name.eq_ignore_ascii_case("Brushes")));
        if let Some(tool) = target
            && !(tool.can.toggle && tool.parts.states.contains(&"on"))
        {
            let _ = act::press_behind(tool, root);
        }
    }
    Ok("paint-paste".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paint_canvas_dimensions() {
        assert_eq!(parse_canvas_dimensions("1536 × 960px"), Some((1536, 960)));
        assert_eq!(parse_canvas_dimensions("1,920 × 1,080px"), Some((1920, 1080)));
        assert_eq!(parse_canvas_dimensions("800 x 600px"), Some((800, 600)));
        assert_eq!(parse_canvas_dimensions("100%"), None);
        assert_eq!(parse_canvas_dimensions("0 × 960px"), None);
    }

    #[test]
    fn parses_paint_palette_colors() {
        assert_eq!(parse_paint_color("Color 1: Black"), [0, 0, 0]);
        assert_eq!(parse_paint_color("Color 1: Red"), [237, 28, 36]);
        assert_eq!(parse_paint_color("Color 1: Turquoise"), [0, 162, 232]);
        assert_eq!(parse_paint_color("Color 1: Blue-gray"), [112, 146, 190]);
        assert_eq!(parse_paint_color("Color 1: Custom"), [0, 0, 0]);
    }

    #[test]
    fn maps_shot_dpi_scale_117_and_zoom_to_canvas_png() {
        // Simulates this PC's 150% DPI monitor where `shot` is 1356x849 (scale 1.17),
        // Paint window is at (350, 200), `#image` is at (523, 503, 1536, 627), canvas 1536x960.
        let shot_scale = 1.17_f32;
        let win_left = 350.0_f32;
        let win_top = 200.0_f32;
        let shot_pt = (400.0_f32, 450.0_f32);
        let screen_x = win_left + shot_pt.0 * shot_scale;
        let screen_y = win_top + shot_pt.1 * shot_scale;

        let canvas_100 = PaintCanvas {
            img_rect: (523, 503, 1536, 627),
            canvas_size: Some((1536, 960)),
            zoom: 100.0,
        };
        assert_eq!(canvas_100.png_dimensions().unwrap(), (1536, 627));
        let (px, py) = canvas_100.screen_to_png(screen_x, screen_y);
        assert!((px - (screen_x - 523.0)).abs() < 0.01);
        assert!((py - (screen_y - 503.0)).abs() < 0.01);

        // At 200% zoom, 1536 physical px of viewport corresponds to 768 canvas px.
        let canvas_200 = PaintCanvas {
            img_rect: (523, 503, 1536, 627),
            canvas_size: Some((1536, 960)),
            zoom: 200.0,
        };
        assert_eq!(canvas_200.png_dimensions().unwrap(), (768, 314));
        let (px2, py2) = canvas_200.screen_to_png(523.0 + 200.0, 503.0 + 100.0);
        assert!((px2 - 100.0).abs() < 0.01);
        assert!((py2 - 50.0).abs() < 0.01);

        // At 50% zoom, viewport * 2 would exceed canvas_size, so dimensions clamp to canvas_size.
        let canvas_50 = PaintCanvas {
            img_rect: (523, 503, 1000, 600),
            canvas_size: Some((1536, 960)),
            zoom: 50.0,
        };
        assert_eq!(canvas_50.png_dimensions().unwrap(), (1536, 960));
    }

    #[test]
    fn renders_transparent_rgba_png_with_expected_pixels() {
        let canvas = PaintCanvas {
            img_rect: (100, 200, 200, 100),
            canvas_size: Some((200, 100)),
            zoom: 100.0,
        };
        let strokes = vec![vec![(120.0, 250.0), (280.0, 250.0)]];
        let bytes = render_strokes_png(&canvas, &strokes, [237, 28, 36, 255], 10.0, false).unwrap();

        let decoder = png::Decoder::new(bytes.as_slice());
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (200, 100));
        assert_eq!(info.color_type, png::ColorType::Rgba);

        // Corner (0, 0) must remain fully transparent so pasting preserves existing Paint artwork.
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
        // Midpoint of stroke at PNG (100, 50) must be opaque red.
        let mid = (50 * 200 + 100) * 4;
        assert_eq!(&buf[mid..mid + 4], &[237, 28, 36, 255]);
    }

    #[test]
    fn rejects_strokes_completely_outside_canvas() {
        let canvas = PaintCanvas {
            img_rect: (100, 200, 200, 100),
            canvas_size: Some((200, 100)),
            zoom: 100.0,
        };
        let err = render_strokes_png(&canvas, &[vec![(900.0, 900.0), (950.0, 950.0)]], [0, 0, 0, 255], 4.0, false).unwrap_err();
        assert!(err.contains("outside"));
    }

    #[test]
    fn filled_mode_bridges_hatch_pitch_without_gaps_and_allows_crossing_segments() {
        let canvas = PaintCanvas {
            img_rect: (100, 100, 100, 100),
            canvas_size: Some((100, 100)),
            zoom: 100.0,
        };
        // Two horizontal hatch lines 4px apart (matching motion::fill pitch) with Size=2.0.
        let hatch = vec![vec![(110.0, 140.0), (190.0, 140.0), (190.0, 144.0), (110.0, 144.0)]];
        let bytes = render_strokes_png(&canvas, &hatch, [0, 162, 232, 255], 2.0, true).unwrap();
        let decoder = png::Decoder::new(bytes.as_slice());
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size()];
        reader.next_frame(&mut buf).unwrap();
        // Pixel halfway between y=40 and y=44 (y=42, x=50) must be filled, not transparent.
        let mid = (42 * 100 + 50) * 4;
        assert!(buf[mid + 3] > 200, "expected solid fill between hatch lines, got alpha {}", buf[mid + 3]);

        // A 2-point segment whose endpoints are both outside the canvas but crosses through it must succeed.
        let crossing = vec![vec![(50.0, 150.0), (250.0, 150.0)]];
        assert!(render_strokes_png(&canvas, &crossing, [0, 0, 0, 255], 4.0, false).is_ok());
    }

    #[test]
    fn paint_canvas_strokes_fit_checks_bounds_and_zoom() {
        let offscreen = PaintCanvas {
            img_rect: (2600, 300, 800, 500),
            canvas_size: Some((800, 500)),
            zoom: 100.0,
        };
        assert!(offscreen.strokes_fit(&[vec![(2650.0, 350.0), (3350.0, 750.0)]]));
        assert!(offscreen.strokes_fit(&[vec![(2600.0, 300.0), (3400.0, 800.0)]]));
        assert!(!offscreen.strokes_fit(&[vec![(2599.0, 350.0), (2900.0, 500.0)]]));
        assert!(!offscreen.strokes_fit(&[vec![(2650.0, 350.0), (3401.0, 500.0)]]));
        assert!(!offscreen.strokes_fit(&[vec![(2650.0, 350.0), (2900.0, 801.0)]]));
        assert!(!offscreen.strokes_fit(&[]));
        assert!(!offscreen.strokes_fit(&[vec![(f32::NAN, 350.0)]]));

        // At 200% zoom, 800px viewport maps to 400 canvas px; canvas_size clamps further if smaller.
        let zoomed = PaintCanvas {
            img_rect: (2600, 300, 800, 500),
            canvas_size: Some((300, 200)),
            zoom: 200.0,
        };
        assert!(zoomed.strokes_fit(&[vec![(2600.0, 300.0), (3200.0, 700.0)]])); // (0,0)..(300,200)
        assert!(!zoomed.strokes_fit(&[vec![(2600.0, 300.0), (3202.0, 700.0)]])); // x=301 > 300
    }

    #[test]
    fn unpremultiply_preserves_transparent_opaque_and_half_alpha() {
        let out = unpremultiply_rgba(&[0, 0, 0, 0, 200, 100, 50, 255, 100, 50, 0, 128]);
        assert_eq!(&out[0..4], &[0, 0, 0, 0]);
        assert_eq!(&out[4..8], &[200, 100, 50, 255]);
        assert!((out[8] as i32 - 199).abs() <= 2);
        assert!((out[9] as i32 - 100).abs() <= 2);
        assert_eq!(out[10], 0);
        assert_eq!(out[11], 128);
    }

    #[test]
    #[ignore = "launches a throwaway MS Paint window on the live desktop to verify background drawing"]
    fn live_background_paint_paste_and_noactivate_pen() {
        use crate::{pen::Pen, real::Button, uia::Uia};
        use std::sync::atomic::AtomicBool;
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

        struct PaintCleanup {
            hwnd: Hwnd,
        }
        impl Drop for PaintCleanup {
            fn drop(&mut self) {
                if self.hwnd != 0 && win::exists(self.hwnd) {
                    unsafe { PostMessageW(self.hwnd as _, WM_CLOSE, 0, 0) };
                    thread::sleep(Duration::from_millis(600));
                    if let Ok(uia) = Uia::new() {
                        let mut close_nodes = Vec::new();
                        let mut hc = 0;
                        let mut qc = Vec::new();
                        if uia.read(self.hwnd, true, &mut close_nodes, &mut hc, &mut qc).is_ok()
                            && let Some(dont_save) = close_nodes
                                .iter()
                                .find(|n| n.parts.role == "button" && (n.parts.name == "Don’t save" || n.parts.name == "Don't save"))
                        {
                            let _ = act::press_behind(dont_save, self.hwnd);
                        }
                    }
                }
            }
        }

        crate::uia::enter_com();
        let uia = Uia::new().expect("uia init");
        let clip_before = apps::clipboard_text().ok();

        // Launch Paint strictly in the background (matching `deskcrew launch mspaint`), never
        // activating it at any point during the test.
        let paint_hwnd = apps::launch("mspaint", "", false)
            .expect("launch mspaint")
            .expect("throwaway Paint window did not appear");
        let _cleanup = PaintCleanup { hwnd: paint_hwnd };
        assert_ne!(win::foreground(), paint_hwnd, "Paint must stay in the background after launch");

        let mut nodes = Vec::new();
        let mut hidden = 0;
        let mut quiet = Vec::new();
        uia.read(paint_hwnd, true, &mut nodes, &mut hidden, &mut quiet).expect("read Paint");
        let undo_before = nodes.iter().find(|n| n.parts.role == "button" && n.parts.name == "Undo");
        assert!(
            undo_before.is_some_and(|u| u.parts.states.contains(&"disabled")),
            "Paint Undo button should start disabled on fresh canvas"
        );

        // Verify Route (d) fix: Size slider must NOT advertise legacy_default = true.
        if let Some(size_slider) = nodes.iter().find(|n| n.parts.role == "slider" && n.parts.name == "Size") {
            assert!(!size_slider.can.legacy_default, "WinUI Size slider should not have legacy_default=true");
        }

        let (canvas, _, _) = read_paint_state(paint_hwnd, &uia, &nodes).expect("read paint state");
        let (l, t, w, h) = canvas.img_rect;
        let pids = win::app_pids(paint_hwnd);

        // 1. Test Route (c): background draw_via_paste while Paint has NEVER been activated since
        // the clipboard changed (Edit -> Paste is [disabled]).
        let fg_before_c1 = win::foreground();
        let stroke1 = vec![vec![
            (l as f32 + w as f32 * 0.2, t as f32 + h as f32 * 0.3),
            (l as f32 + w as f32 * 0.5, t as f32 + h as f32 * 0.3),
            (l as f32 + w as f32 * 0.5, t as f32 + h as f32 * 0.6),
        ]];
        let r1 = draw_via_paste(paint_hwnd, &uia, &pids, &stroke1, false).expect("draw_via_paste");
        let fg_after_c1 = win::foreground();
        assert_eq!(r1, "paint-paste");
        assert_eq!(fg_before_c1, fg_after_c1, "Route (c) paste #1 stole focus");
        assert_eq!(apps::clipboard_text().ok(), clip_before, "clipboard text changed after paste #1");

        // Verify Paint's Undo button became enabled immediately from Route (c) alone (before Route (b)).
        let mut nodes_after_c = Vec::new();
        let mut hc = 0;
        let mut qc = Vec::new();
        uia.read(paint_hwnd, true, &mut nodes_after_c, &mut hc, &mut qc).expect("read Paint after Route (c)");
        let undo_after_c = nodes_after_c.iter().find(|n| n.parts.role == "button" && n.parts.name == "Undo");
        assert!(
            undo_after_c.is_some_and(|u| !u.parts.states.contains(&"disabled")),
            "Paint Undo button should be enabled immediately after Route (c) draw_via_paste"
        );

        // 2. Test Route (b): if an uncovered point exists on Paint's canvas, test NoActivate + Pen
        // with a multi-segment roof polyline (matching 430,480 550,360 670,480 geometry).
        let test_pt = (l + w / 4, t + h / 2);
        if win::is_background(paint_hwnd) && win::owns_point(&[paint_hwnd], test_pt.0, test_pt.1) {
            let fg_before_b = win::foreground();
            let _no_act = win::NoActivate::apply(paint_hwnd).expect("apply NoActivate");
            let pen = Pen::new().expect("no pen");
            let stop = AtomicBool::new(false);
            let roof = crate::real::trace(
                &[
                    (test_pt.0, test_pt.1),
                    (test_pt.0 + 120, test_pt.1 - 120),
                    (test_pt.0 + 240, test_pt.1),
                ],
                false,
            );
            pen.stroke(&roof, Button::Left, &stop, |_, _| {}).expect("pen stroke");
            drop(pen);
            drop(_no_act);
            let fg_after_b = win::foreground();
            assert_eq!(fg_before_b, fg_after_b, "Route (b) NoActivate+Pen stole focus");
            println!("ROUTE_B_NOACTIVATE_PEN=OK");
        } else {
            println!("ROUTE_B_NOACTIVATE_PEN=SKIPPED_COVERED");
        }

        // Verify Paint's Undo button is now enabled (proving canvas was modified).
        let mut nodes_after = Vec::new();
        let mut h2 = 0;
        let mut q2 = Vec::new();
        uia.read(paint_hwnd, true, &mut nodes_after, &mut h2, &mut q2).expect("read Paint after");
        let undo = nodes_after.iter().find(|n| n.parts.role == "button" && n.parts.name == "Undo");
        assert!(
            undo.is_some_and(|u| !u.parts.states.contains(&"disabled")),
            "Paint Undo button should be enabled after background drawing"
        );
        println!("ROUTE_C_PAINT_PASTE=OK UNDO_ENABLED=TRUE CLIP_RESTORED=TRUE");
    }
}
