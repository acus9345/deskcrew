// How a drawn cursor gets from one place to another, and what colour it is.
pub type Point = (f32, f32);

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

// How far apart stroke points are, and how fast a stroke is drawn on average, as on qlinter.org.
const STEP_PIXELS: f32 = 6.0;
pub const PIXELS_PER_SECOND: f32 = 504.0;
/// The handwriting rhythm: how much slower a stroke goes per degree of turn per pixel, how much
/// of each end eases in or out, and how much slower the very ends are.
const CURVE_SLOWS: f32 = 22.0;
const RAMP_SHARE: f32 = 0.1;
const RAMP_SLOWS: f32 = 1.4;

/// How fast every kind of typing goes: 600 words a minute, at five letters to a word.
pub const WORDS_PER_MINUTE: u64 = 600;
pub const KEY_EVERY: Duration = Duration::from_millis(60_000 / (WORDS_PER_MINUTE * 5));

/// How long a move takes, as on qlinter.org: twice deskcrew's old 160 ms + 0.4 ms a pixel, at most
/// 1120 ms.
const MIN_TRAVEL_MS: f32 = 320.0;
const MAX_TRAVEL_MS: f32 = 1120.0;
const MS_PER_PIXEL: f32 = 0.8;
/// How far the path's middle bends out, as a share of its length.
const BOW: f32 = 0.2;
/// The speed curve: a quick start, then a long gentle settle onto the target.
const EASE: [f32; 4] = [0.3, 0.0, 0.1, 1.0];
/// The arrow turns toward where it heads, as on qlinter.org: not at all below this speed, fully
/// from this speed, in pixels a second on a 100% screen, at most this far either way, and how
/// quickly it follows, in milliseconds.
const HEAD_FROM: f32 = 40.0;
const HEAD_FULL: f32 = 600.0;
pub const LEAN_MOST: f32 = 160.0;
const LEAN_MS: f32 = 110.0;
/// How quickly the arrow straightens up again: the same as it turns, as on qlinter.org.
const LEAN_BACK_MS: f32 = 110.0;
/// The lean is drawn in steps this fine, in degrees.
const LEAN_STEPS_PER_DEGREE: f32 = 4.0;
/// Where the resting arrow points, from the middle of its back to its tip: up and to the left.
const POINTING: (f32, f32) = (-6.7, -10.0);
/// Each key typed pulls the name tag in a little and lets it spring back: how far, how long the
/// pull takes, how long it holds, how long it takes back, how far apart pulses start, and the most
/// pulses one piece of typing shows.
const PULSE_DEPTH: f32 = 0.055;
const PULSE_IN_MS: f32 = 60.0;
const PULSE_HOLD_MS: f32 = 60.0;
const PULSE_OUT_MS: f32 = 160.0;
const PULSE_EVERY_MS: f32 = 200.0;
const PULSES_MOST: usize = 6;

pub fn travel_ms(from: Point, to: Point) -> u32 {
    let distance = (to.0 - from.0).hypot(to.1 - from.1);
    (MIN_TRAVEL_MS + distance * MS_PER_PIXEL).min(MAX_TRAVEL_MS) as u32
}

/// Starts and stops gently, with no speed jump at either end: gathers speed quickly, then takes
/// its time settling.
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let [x1, y1, x2, y2] = EASE;
    let curve = |a: f32, b: f32, u: f32| 3.0 * (1.0 - u) * (1.0 - u) * u * a + 3.0 * (1.0 - u) * u * u * b + u * u * u;
    // Find where along the curve the time is t, then read its progress there.
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..30 {
        let middle = (low + high) / 2.0;
        if curve(x1, x2, middle) < t { low = middle } else { high = middle }
    }
    curve(y1, y2, (low + high) / 2.0)
}

/// How the cursor holds itself: the arrow turns toward where it is heading, and the tag pulses as
/// keys are typed.
pub struct Pose {
    pub lean: f32,
    last: Option<(Instant, Point)>,
    typing: Option<(Instant, usize)>,
}

/// The lean, in degrees clockwise, that turns the arrow toward this velocity in pixels a second:
/// the turn from where it rests to the way it heads, at most LEAN_MOST, in full from HEAD_FULL
/// and in part below it, and none at all under HEAD_FROM.
fn lean_toward(velocity: (f32, f32)) -> f32 {
    let speed = velocity.0.hypot(velocity.1);
    if speed <= HEAD_FROM {
        return 0.0;
    }
    let cross = POINTING.0 * velocity.1 - POINTING.1 * velocity.0;
    let dot = POINTING.0 * velocity.0 + POINTING.1 * velocity.1;
    let turn = cross.atan2(dot).to_degrees();
    turn.clamp(-LEAN_MOST, LEAN_MOST) * (speed / HEAD_FULL).min(1.0)
}

impl Pose {
    pub fn new() -> Pose {
        Pose { lean: 0.0, last: None, typing: None }
    }

    /// Follow the cursor to where it is this frame. True while the pose is still changing.
    pub fn follow(&mut self, now: Instant, at: Point, scale: f32) -> bool {
        if let Some((then, was)) = self.last {
            let seconds = now.duration_since(then).as_secs_f32();
            if seconds > 0.0 {
                let per = seconds * scale.max(1.0);
                let wanted = lean_toward(((at.0 - was.0) / per, (at.1 - was.1) / per));
                let settling = wanted.abs() < self.lean.abs();
                let pace = if settling { LEAN_BACK_MS } else { LEAN_MS };
                self.lean += (wanted - self.lean) * (1.0 - (-seconds * 1000.0 / pace).exp());
                if wanted == 0.0 && self.lean.abs() < 0.05 {
                    self.lean = 0.0;
                }
            }
        }
        self.last = Some((now, at));
        self.lean != 0.0 || self.squeeze(now) < 1.0
    }

    /// Start the tag pulsing for this many keys.
    pub fn type_keys(&mut self, now: Instant, keys: usize) {
        self.typing = Some((now, keys.clamp(1, PULSES_MOST)));
    }

    /// One key typed: one pulse, starting now.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn key(&mut self, now: Instant) {
        // Keys faster than the pulse keep its rhythm instead of holding the tag squeezed.
        let pulsing = self.typing.is_some_and(|(started, _)| now.duration_since(started).as_secs_f32() * 1000.0 < PULSE_EVERY_MS);
        if !pulsing {
            self.typing = Some((now, 1));
        }
    }

    /// Stand straight and forget the last place, after the cursor jumped somewhere new.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn reset(&mut self) {
        self.lean = 0.0;
        self.last = None;
    }

    /// How big the tag is now, 1 at rest.
    pub fn squeeze(&self, now: Instant) -> f32 {
        let Some((started, keys)) = self.typing else { return 1.0 };
        let ms = now.duration_since(started).as_secs_f32() * 1000.0;
        let pull = (0..keys)
            .map(|key| ms - key as f32 * PULSE_EVERY_MS)
            .map(|at| {
                if at < 0.0 {
                    0.0
                } else if at < PULSE_IN_MS {
                    ease(at / PULSE_IN_MS)
                } else if at < PULSE_IN_MS + PULSE_HOLD_MS {
                    1.0
                } else {
                    1.0 - ease((at - PULSE_IN_MS - PULSE_HOLD_MS) / PULSE_OUT_MS)
                }
            })
            .fold(0.0, f32::max);
        1.0 - PULSE_DEPTH * pull
    }

    /// The pose rounded to what shows, so a frame that looks the same is not drawn again.
    pub fn look(&self, now: Instant) -> (i32, i32) {
        ((self.lean * LEAN_STEPS_PER_DEGREE).round() as i32, ((1.0 - self.squeeze(now)) * 400.0).round() as i32)
    }

    /// The pose as drawn: lean in degrees and the tag's size.
    pub fn shown(&self, now: Instant) -> (f32, f32) {
        let (lean, pull) = self.look(now);
        (lean as f32 / LEAN_STEPS_PER_DEGREE, 1.0 - pull as f32 / 400.0)
    }
}

/// The middle of a slightly curved path, so travel never looks ruled.
pub fn bow(from: Point, to: Point, side: f32) -> Point {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    // A mostly sideways move arcs up over what lies between, as on qlinter.org; a mostly upright
    // one bows to the side it is given.
    let side = if dx.abs() > dy.abs() { -dx.signum() } else { side };
    ((from.0 + to.0) / 2.0 - dy * BOW * side, (from.1 + to.1) / 2.0 + dx * BOW * side)
}

/// Where the cursor is at `t` along the curve from `from` to `to`.
pub fn along(from: Point, middle: Point, to: Point, t: f32) -> Point {
    let (p, q) = (1.0 - t, t);
    (
        p * p * from.0 + 2.0 * p * q * middle.0 + q * q * to.0,
        p * p * from.1 + 2.0 * p * q * middle.1 + q * q * to.1,
    )
}

pub type Rgb = (u8, u8, u8);

/// Every colour an agent can have, each unlike the rest. The first ones are the agents' own
/// brands; the rest are for agents without a colour of their own.
const PALETTE: [Rgb; 18] = [
    (217, 119, 87),  // Claude: its orange
    (24, 24, 27),    // Cursor: black
    (49, 134, 255),  // Gemini: its blue
    (16, 163, 127),  // Codex: ChatGPT's green
    (217, 70, 239),  // Copilot: its magenta
    (52, 232, 187),  // Windsurf: its teal
    (30, 48, 96),    // Antigravity: dark with a little blue
    (243, 78, 63),   // Amp: its coral
    (144, 70, 255),  // Kiro: its purple
    (82, 82, 91),    // Grok: charcoal
    (203, 213, 225), // OpenCode: light grey
    (132, 204, 22),
    (67, 56, 202),
    (56, 189, 248),
    (250, 204, 21),
    (161, 98, 60),
    (20, 184, 196),
    (236, 72, 153),
];

/// Each coding agent's own place in the palette, by the first word of its name, so
/// "Claude Code" and "Claude" match and a second "Claude 2" starts from the same colour.
const AGENT_COLOURS: [(&str, usize); 19] = [
    ("claude", 0),
    ("cursor", 1),
    ("gemini", 2),
    ("codex", 3),
    ("copilot", 4),
    ("github", 4),
    ("windsurf", 5),
    ("antigravity", 6),
    ("amp", 7),
    ("kiro", 8),
    ("grok", 9),
    ("opencode", 10),
    ("aider", 11),
    ("roo", 12),
    ("continue", 13),
    ("cline", 14),
    ("goose", 15),
    ("zed", 16),
    ("fx", 17),
];

/// A colour from the agent's name, so it keeps its colour between runs, skipping
/// colours already on screen so two agents never look alike.
pub fn colour_for(name: &str, taken: &[Rgb]) -> Rgb {
    let lower = name.to_lowercase();
    let first = lower.split_whitespace().next().unwrap_or("");
    let known = AGENT_COLOURS.iter().find(|(agent, _)| *agent == first).map(|(_, at)| *at);
    let start = known.unwrap_or_else(|| name.bytes().fold(0x811C_9DC5_u32, |hash, byte| (hash ^ byte as u32).wrapping_mul(0x0100_0193)) as usize);
    (0..PALETTE.len())
        .map(|step| PALETTE[(start + step) % PALETTE.len()])
        .find(|colour| !taken.contains(colour))
        .unwrap_or(PALETTE[start % PALETTE.len()])
}

/// Hard caps on shape extent and generated stroke sizes to prevent OOM or hangs from extreme inputs.
const MAX_SHAPE_EXTENT: f32 = 100_000.0;
const MAX_STROKE_POINTS: usize = 20_000;
const MAX_FILL_STROKES: usize = 5_000;

/// Points every few pixels along a stroke, through a smooth curve if asked for.
pub fn trace(points: &[(i32, i32)], smooth: bool) -> Vec<(f32, f32)> {
    if points.is_empty() {
        return Vec::new();
    }
    let at = |i: isize| {
        let p = points[i.clamp(0, points.len() as isize - 1) as usize];
        (p.0 as f32, p.1 as f32)
    };
    let mut out = vec![at(0)];
    for i in 0..points.len().saturating_sub(1) as isize {
        let (a, b, c, d) = (at(i - 1), at(i), at(i + 1), at(i + 2));
        let dist = (c.0 - b.0).hypot(c.1 - b.1);
        let raw_steps = if dist.is_finite() { (dist / STEP_PIXELS).ceil() } else { 1.0 };
        let steps = (raw_steps.clamp(1.0, MAX_STROKE_POINTS as f32) as usize).max(1);
        for step in 1..=steps {
            let t = step as f32 / steps as f32;
            out.push(if smooth {
                let curve = |p0: f32, p1: f32, p2: f32, p3: f32| {
                    0.5 * (2.0 * p1
                        + (p2 - p0) * t
                        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t * t
                        + (3.0 * p1 - p0 - 3.0 * p2 + p3) * t * t * t)
                };
                (curve(a.0, b.0, c.0, d.0), curve(a.1, b.1, c.1, d.1))
            } else {
                (b.0 + (c.0 - b.0) * t, b.1 + (c.1 - b.1) * t)
            });
            if out.len() >= MAX_STROKE_POINTS {
                return out;
            }
        }
    }
    out
}

/// When to reach each point of a stroke, in seconds from its start, with a handwriting rhythm as
/// on qlinter.org: on average `speed` pixels a second, slower where the stroke turns, and easing
/// in and out over its first and last tenth.
pub fn schedule(path: &[(f32, f32)], speed: f32) -> Vec<f32> {
    let count = path.len();
    if count < 2 {
        return vec![0.0; count];
    }
    let speed = if speed.is_finite() && speed > 0.0 { speed } else { PIXELS_PER_SECOND };
    let length = |a: (f32, f32), b: (f32, f32)| {
        let d = (b.0 - a.0).hypot(b.1 - a.1);
        if d.is_finite() { d } else { 0.0 }
    };
    let segments: Vec<f32> = (0..count).map(|i| if i == 0 { 0.0 } else { length(path[i - 1], path[i]) }).collect();
    let total: f32 = segments.iter().sum();
    if !total.is_finite() || total <= 0.0 {
        return vec![0.0; count];
    }
    // How sharply the stroke turns at each point, per pixel, then smoothed over its neighbours.
    let bend: Vec<f32> = (0..count)
        .map(|i| {
            if i == 0 || i + 1 == count || segments[i] <= 0.0 || segments[i + 1] <= 0.0 {
                return 0.0;
            }
            let (a, b, c) = (path[i - 1], path[i], path[i + 1]);
            let (before, after) = ((b.1 - a.1).atan2(b.0 - a.0), (c.1 - b.1).atan2(c.0 - b.0));
            let mut turn = (after - before).abs();
            if turn > std::f32::consts::PI {
                turn = 2.0 * std::f32::consts::PI - turn;
            }
            let ratio = turn / segments[i].max(1e-3);
            if ratio.is_finite() { ratio } else { 0.0 }
        })
        .collect();
    let smooth = |i: usize| {
        let (low, high) = (i.saturating_sub(4), (i + 4).min(count - 1));
        bend[low..=high].iter().sum::<f32>() / (high - low + 1) as f32
    };
    let ramp = |x: f32| {
        let k = (x / RAMP_SHARE).clamp(0.0, 1.0);
        1.0 + RAMP_SLOWS * (1.0 - k * k * (3.0 - 2.0 * k))
    };
    let mut times = vec![0.0f32; count];
    let mut along = 0.0;
    for i in 1..count {
        along += segments[i];
        let share = (along / total).clamp(0.0, 1.0);
        times[i] = times[i - 1] + segments[i] * (1.0 + CURVE_SLOWS * smooth(i)) * ramp(share) * ramp(1.0 - share);
    }
    let last_time = times[count - 1];
    if !last_time.is_finite() || last_time <= 0.0 {
        return vec![0.0; count];
    }
    let scale = total / speed / last_time.max(1e-6);
    if !scale.is_finite() {
        return vec![0.0; count];
    }
    times.iter().map(|t| {
        let v = t * scale;
        if v.is_finite() && v >= 0.0 { v } else { 0.0 }
    }).collect()
}

/// Visit each point of a stroke on its handwriting schedule. False if stopped on the way.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn pace(path: &[(f32, f32)], stop: &AtomicBool, visit: impl FnMut(usize, i32, i32)) -> bool {
    pace_at(path, PIXELS_PER_SECOND, stop, visit)
}

/// `pace` at another speed, in pixels a second.
pub fn pace_at(path: &[(f32, f32)], speed: f32, stop: &AtomicBool, mut visit: impl FnMut(usize, i32, i32)) -> bool {
    let mut started = Instant::now();
    let due_at = schedule(path, speed);
    for (at, point) in path.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let secs = due_at[at];
        let due = Duration::try_from_secs_f32(secs).unwrap_or(Duration::ZERO);
        while let Some(left) = due.checked_sub(started.elapsed()) {
            if left > Duration::from_millis(2) {
                thread::sleep(left - Duration::from_millis(2));
            } else {
                std::hint::spin_loop();
            }
        }
        // If OS sleep/preemption overshot `due`, shift `started` forward so subsequent points
        // preserve their scheduled spacing instead of firing in a 0 ms catch-up burst (which
        // win32k's InjectSyntheticPointerInput rejects with ERROR_INVALID_PARAMETER).
        if let Some(overshoot) = started.elapsed().checked_sub(due)
            && overshoot > Duration::from_millis(2)
        {
            started += overshoot;
        }
        visit(at, point.0.round() as i32, point.1.round() as i32);
    }
    true
}

#[derive(Debug, Clone, PartialEq)]
pub enum ShapeKind {
    Line { start: Point, end: Point },
    Rect { x: f32, y: f32, w: f32, h: f32, fill: bool },
    Circle { cx: f32, cy: f32, r: f32, fill: bool },
    Ellipse { cx: f32, cy: f32, rx: f32, ry: f32, fill: bool },
    Arc { cx: f32, cy: f32, r: f32, start_deg: f32, end_deg: f32 },
    Bezier { p0: Point, p1: Point, p2: Point, p3: Point },
    Poly { points: Vec<Point>, close: bool, fill: bool },
}

impl ShapeKind {
    /// Apply --fill to a rect, circle, ellipse or poly and --close to a poly given outside the shape.
    pub fn with_flags(mut self, fill: bool, close: bool) -> ShapeKind {
        match &mut self {
            ShapeKind::Rect { fill: f, .. } | ShapeKind::Circle { fill: f, .. } | ShapeKind::Ellipse { fill: f, .. } => *f |= fill,
            ShapeKind::Poly { close: c, fill: f, .. } => {
                *c |= close;
                *f |= fill;
            }
            _ => {}
        }
        self
    }

    pub fn transform(&self, offset: Point, scale: f32) -> ShapeKind {
        let map = |p: Point| (offset.0 + p.0 * scale, offset.1 + p.1 * scale);
        match self {
            ShapeKind::Line { start, end } => ShapeKind::Line {
                start: map(*start),
                end: map(*end),
            },
            ShapeKind::Rect { x, y, w, h, fill } => ShapeKind::Rect {
                x: offset.0 + x * scale,
                y: offset.1 + y * scale,
                w: w * scale,
                h: h * scale,
                fill: *fill,
            },
            ShapeKind::Circle { cx, cy, r, fill } => ShapeKind::Circle {
                cx: offset.0 + cx * scale,
                cy: offset.1 + cy * scale,
                r: r * scale,
                fill: *fill,
            },
            ShapeKind::Ellipse { cx, cy, rx, ry, fill } => ShapeKind::Ellipse {
                cx: offset.0 + cx * scale,
                cy: offset.1 + cy * scale,
                rx: rx * scale,
                ry: ry * scale,
                fill: *fill,
            },
            ShapeKind::Arc { cx, cy, r, start_deg, end_deg } => ShapeKind::Arc {
                cx: offset.0 + cx * scale,
                cy: offset.1 + cy * scale,
                r: r * scale,
                start_deg: *start_deg,
                end_deg: *end_deg,
            },
            ShapeKind::Bezier { p0, p1, p2, p3 } => ShapeKind::Bezier {
                p0: map(*p0),
                p1: map(*p1),
                p2: map(*p2),
                p3: map(*p3),
            },
            ShapeKind::Poly { points, close, fill } => ShapeKind::Poly {
                points: points.iter().copied().map(map).collect(),
                close: *close,
                fill: *fill,
            },
        }
    }
}

/// The shape names `draw` understands.
pub const SHAPES: [&str; 7] = ["line", "rect", "circle", "ellipse", "arc", "bezier", "poly"];

pub fn is_shape(word: &str) -> bool {
    SHAPES.contains(&word.to_lowercase().as_str())
}

fn finite_value(value: f32, label: &str) -> Result<f32, String> {
    if !value.is_finite() {
        return Err(format!("{label} must be finite"));
    }
    Ok(value)
}

fn bounded_extent(value: f32, label: &str) -> Result<f32, String> {
    let value = finite_value(value, label)?;
    if value.abs() > MAX_SHAPE_EXTENT {
        return Err(format!("{label} exceeds maximum extent of {MAX_SHAPE_EXTENT}"));
    }
    Ok(value)
}

pub fn parse_point(s: &str) -> Result<Point, String> {
    let s = s.trim().trim_matches('\'').trim_matches('"').trim();
    let (x, y) = s.split_once(',').ok_or_else(|| format!("'{s}' is not x,y"))?;
    let x = x.trim().parse::<f32>().map_err(|_| format!("'{s}' is not x,y"))?;
    let y = y.trim().parse::<f32>().map_err(|_| format!("'{s}' is not x,y"))?;
    if !x.is_finite() || !y.is_finite() {
        return Err(format!("'{s}' is not x,y"));
    }
    if x.abs() > MAX_SHAPE_EXTENT || y.abs() > MAX_SHAPE_EXTENT {
        return Err(format!("point '{s}' exceeds +/-{MAX_SHAPE_EXTENT}"));
    }
    Ok((x, y))
}

pub fn parse_shape(script: &str) -> Result<Option<ShapeKind>, String> {
    let script = script.trim().trim_matches('\'').trim_matches('"').trim();
    let raw_tokens = without_pressure_tokens(script.split_whitespace().collect());
    if raw_tokens.is_empty() {
        return Ok(None);
    }
    let command = raw_tokens[0].to_lowercase();
    match command.as_str() {
        "line" => {
            if raw_tokens.len() < 3 {
                return Err("line requires start and end points: line <x1,y1> <x2,y2>".into());
            }
            let start = parse_point(raw_tokens[1])?;
            let end = parse_point(raw_tokens[2])?;
            Ok(Some(ShapeKind::Line { start, end }))
        }
        "rect" => {
            let mut fill = false;
            let mut args = Vec::new();
            for &token in &raw_tokens[1..] {
                if token == "--fill" {
                    fill = true;
                } else {
                    args.push(token);
                }
            }
            if args.len() == 2 {
                let (x, y) = parse_point(args[0])?;
                let (w, h) = parse_point(args[1])?;
                if w < 0.0 || h < 0.0 {
                    return Err("width and height must be non-negative".into());
                }
                Ok(Some(ShapeKind::Rect { x, y, w, h, fill }))
            } else if args.len() == 3 {
                let (x, y) = parse_point(args[0])?;
                let w = args[1].parse::<f32>().map_err(|_| format!("invalid width '{}'", args[1]))?;
                let h = args[2].parse::<f32>().map_err(|_| format!("invalid height '{}'", args[2]))?;
                let w = bounded_extent(w, "width")?;
                let h = bounded_extent(h, "height")?;
                if w < 0.0 || h < 0.0 {
                    return Err("width and height must be non-negative".into());
                }
                Ok(Some(ShapeKind::Rect { x, y, w, h, fill }))
            } else {
                Err("rect requires origin and size: rect <x,y> <w,h> [--fill]".into())
            }
        }
        "circle" => {
            let mut fill = false;
            let mut args = Vec::new();
            for &token in &raw_tokens[1..] {
                if token == "--fill" {
                    fill = true;
                } else {
                    args.push(token);
                }
            }
            if args.len() < 2 {
                return Err("circle requires centre and radius: circle <cx,cy> <r> [--fill]".into());
            }
            let (cx, cy) = parse_point(args[0])?;
            let r = args[1].parse::<f32>().map_err(|_| format!("invalid radius '{}'", args[1]))?;
            let r = bounded_extent(r, "radius")?;
            if r <= 0.0 {
                return Err("radius must be positive".into());
            }
            Ok(Some(ShapeKind::Circle { cx, cy, r, fill }))
        }
        "ellipse" => {
            let fill = raw_tokens[1..].contains(&"--fill");
            let args: Vec<&str> = raw_tokens[1..].iter().copied().filter(|t| *t != "--fill").collect();
            if args.len() < 2 {
                return Err("ellipse requires centre and radii: ellipse <cx,cy> <rx,ry> [--fill]".into());
            }
            let (cx, cy) = parse_point(args[0])?;
            let (rx, ry) = parse_point(args[1])?;
            if rx <= 0.0 || ry <= 0.0 {
                return Err("radii must be positive".into());
            }
            Ok(Some(ShapeKind::Ellipse { cx, cy, rx, ry, fill }))
        }
        "arc" => {
            if raw_tokens.len() < 5 {
                return Err("arc requires centre, radius, start and end angles: arc <cx,cy> <r> <start_deg> <end_deg>".into());
            }
            let (cx, cy) = parse_point(raw_tokens[1])?;
            let r = raw_tokens[2].parse::<f32>().map_err(|_| format!("invalid radius '{}'", raw_tokens[2]))?;
            let r = bounded_extent(r, "radius")?;
            if r <= 0.0 {
                return Err("radius must be positive".into());
            }
            let start_deg = finite_value(raw_tokens[3].parse::<f32>().map_err(|_| format!("invalid start angle '{}'", raw_tokens[3]))?, "start angle")?;
            let end_deg = finite_value(raw_tokens[4].parse::<f32>().map_err(|_| format!("invalid end angle '{}'", raw_tokens[4]))?, "end angle")?;
            Ok(Some(ShapeKind::Arc { cx, cy, r, start_deg, end_deg }))
        }
        "bezier" => {
            let points: Result<Vec<Point>, String> = raw_tokens[1..].iter().map(|&s| parse_point(s)).collect();
            let points = points?;
            if points.len() != 4 {
                return Err("bezier requires 4 control points: bezier <p0> <p1> <p2> <p3>".into());
            }
            Ok(Some(ShapeKind::Bezier {
                p0: points[0],
                p1: points[1],
                p2: points[2],
                p3: points[3],
            }))
        }
        "poly" => {
            let mut close = false;
            let mut fill = false;
            let mut pt_tokens = Vec::new();
            for &token in &raw_tokens[1..] {
                if token == "--close" {
                    close = true;
                } else if token == "--fill" {
                    fill = true;
                } else {
                    pt_tokens.push(token);
                }
            }
            if pt_tokens.len() < 2 {
                return Err("poly requires at least 2 points: poly <p1> <p2> ... [--close] [--fill]".into());
            }
            let points: Result<Vec<Point>, String> = pt_tokens.iter().map(|&s| parse_point(s)).collect();
            let points = points?;
            Ok(Some(ShapeKind::Poly { points, close, fill }))
        }
        _ => Ok(None),
    }
}

fn generate_line(start: Point, end: Point) -> Vec<Point> {
    let d = (end.0 - start.0).hypot(end.1 - start.1);
    if !d.is_finite() || d == 0.0 {
        return vec![start];
    }
    let steps = ((d / STEP_PIXELS).ceil().clamp(1.0, MAX_STROKE_POINTS as f32) as usize).max(1);
    (0..=steps)
        .map(|i| {
            let t = i as f32 / steps as f32;
            (start.0 + (end.0 - start.0) * t, start.1 + (end.1 - start.1) * t)
        })
        .collect()
}

fn generate_rect(x: f32, y: f32, w: f32, h: f32, fill: bool) -> Vec<Vec<Point>> {
    let p0 = (x, y);
    let p1 = (x + w, y);
    let p2 = (x + w, y + h);
    let p3 = (x, y + h);

    let seg0 = generate_line(p0, p1);
    let seg1 = generate_line(p1, p2);
    let seg2 = generate_line(p2, p3);
    let seg3 = generate_line(p3, p0);

    let mut outline = seg0;
    if seg1.len() > 1 { outline.extend_from_slice(&seg1[1..]); }
    if seg2.len() > 1 { outline.extend_from_slice(&seg2[1..]); }
    if seg3.len() > 1 { outline.extend_from_slice(&seg3[1..]); }
    outline.truncate(MAX_STROKE_POINTS);

    if !fill {
        return vec![outline];
    }

    let mut fill_stroke = Vec::new();
    let pitch = 4.0_f32;
    let raw_rows = if h.is_finite() && h > 0.0 { (h / pitch).ceil() } else { 1.0 };
    let rows = (raw_rows.clamp(1.0, MAX_FILL_STROKES as f32) as usize).max(1);
    for row in 0..=rows {
        let y_curr = (y + row as f32 * pitch).min(y + h);
        let (row_start, row_end) = if row % 2 == 0 {
            ((x, y_curr), (x + w, y_curr))
        } else {
            ((x + w, y_curr), (x, y_curr))
        };
        let line = generate_line(row_start, row_end);
        if fill_stroke.is_empty() {
            fill_stroke.extend(line);
        } else {
            let conn = generate_line(*fill_stroke.last().unwrap(), row_start);
            if conn.len() > 1 {
                fill_stroke.extend_from_slice(&conn[1..]);
            }
            if line.len() > 1 {
                fill_stroke.extend_from_slice(&line[1..]);
            }
        }
        if fill_stroke.len() >= MAX_STROKE_POINTS {
            fill_stroke.truncate(MAX_STROKE_POINTS);
            break;
        }
    }
    vec![outline, fill_stroke]
}

fn generate_circle(cx: f32, cy: f32, r: f32, fill: bool) -> Vec<Vec<Point>> {
    if !r.is_finite() || r <= 0.0 {
        return Vec::new();
    }
    let c = 2.0 * std::f32::consts::PI * r;
    let steps = ((c / STEP_PIXELS).ceil().clamp(12.0, MAX_STROKE_POINTS as f32) as usize).max(12);
    let outline: Vec<Point> = (0..=steps)
        .map(|i| {
            let theta = 2.0 * std::f32::consts::PI * (i as f32 / steps as f32);
            (cx + r * theta.cos(), cy + r * theta.sin())
        })
        .collect();

    if !fill {
        return vec![outline];
    }

    let mut fill_stroke = Vec::new();
    let pitch = 4.0_f32;
    let rows = (((2.0 * r / pitch).ceil()).clamp(1.0, MAX_FILL_STROKES as f32) as usize).max(1);
    for row in 0..=rows {
        let y_curr = (cy - r + row as f32 * pitch).min(cy + r);
        let dy = y_curr - cy;
        let dx_sq = r * r - dy * dy;
        if dx_sq >= 0.0 {
            let dx = dx_sq.sqrt();
            let (row_start, row_end) = if row % 2 == 0 {
                ((cx - dx, y_curr), (cx + dx, y_curr))
            } else {
                ((cx + dx, y_curr), (cx - dx, y_curr))
            };
            let line = generate_line(row_start, row_end);
            if fill_stroke.is_empty() {
                fill_stroke.extend(line);
            } else {
                let conn = generate_line(*fill_stroke.last().unwrap(), row_start);
                if conn.len() > 1 {
                    fill_stroke.extend_from_slice(&conn[1..]);
                }
                if line.len() > 1 {
                    fill_stroke.extend_from_slice(&line[1..]);
                }
            }
            if fill_stroke.len() >= MAX_STROKE_POINTS {
                fill_stroke.truncate(MAX_STROKE_POINTS);
                break;
            }
        }
    }
    if fill_stroke.is_empty() {
        vec![outline]
    } else {
        vec![outline, fill_stroke]
    }
}

fn generate_ellipse(cx: f32, cy: f32, rx: f32, ry: f32, fill: bool) -> Vec<Vec<Point>> {
    if !rx.is_finite() || !ry.is_finite() || rx <= 0.0 || ry <= 0.0 {
        return Vec::new();
    }
    let h = ((rx - ry) / (rx + ry)).powi(2);
    let p = std::f32::consts::PI * (rx + ry) * (1.0 + 3.0 * h / (10.0 + (4.0 - 3.0 * h).max(0.0).sqrt()));
    let steps = ((p / STEP_PIXELS).ceil().clamp(12.0, MAX_STROKE_POINTS as f32) as usize).max(12);
    let points: Vec<Point> = (0..=steps)
        .map(|i| {
            let theta = 2.0 * std::f32::consts::PI * (i as f32 / steps as f32);
            (cx + rx * theta.cos(), cy + ry * theta.sin())
        })
        .collect();
    if !fill {
        return vec![points];
    }
    let mut strokes = vec![points];
    let pitch = 4.0_f32;
    let rows = (((2.0 * ry / pitch).ceil()).clamp(1.0, MAX_FILL_STROKES as f32) as usize).max(1);
    let mut spans = Vec::new();
    for row in 0..=rows {
        let y = (cy - ry + row as f32 * pitch).min(cy + ry);
        let k = 1.0 - ((y - cy) / ry).powi(2);
        if k >= 0.0 {
            let dx = rx * k.sqrt();
            spans.push(vec![(cx - dx, cx + dx, y)]);
        }
    }
    strokes.extend(join_spans(spans, |_, _| true));
    strokes
}

fn generate_arc(cx: f32, cy: f32, r: f32, start_deg: f32, end_deg: f32) -> Vec<Vec<Point>> {
    if !r.is_finite() || r <= 0.0 || !start_deg.is_finite() || !end_deg.is_finite() {
        return Vec::new();
    }
    let start_norm = start_deg.rem_euclid(360.0);
    let end_norm = end_deg.rem_euclid(360.0);
    let mut delta_deg = (end_norm - start_norm).rem_euclid(360.0);
    if delta_deg == 0.0 {
        delta_deg = 360.0;
    }
    let arc_len = r * delta_deg.to_radians();
    let steps = ((arc_len / STEP_PIXELS).ceil().clamp(2.0, MAX_STROKE_POINTS as f32) as usize).max(2);
    let points: Vec<Point> = (0..=steps)
        .map(|i| {
            let t = i as f32 / steps as f32;
            let deg = start_norm + delta_deg * t;
            let rad = deg.to_radians();
            (cx + r * rad.cos(), cy + r * rad.sin())
        })
        .collect();
    vec![points]
}

fn generate_bezier(p0: Point, p1: Point, p2: Point, p3: Point) -> Vec<Vec<Point>> {
    let d1 = (p1.0 - p0.0).hypot(p1.1 - p0.1);
    let d2 = (p2.0 - p1.0).hypot(p2.1 - p1.1);
    let d3 = (p3.0 - p2.0).hypot(p3.1 - p2.1);
    let chord = (p3.0 - p0.0).hypot(p3.1 - p0.1);
    let approx_len = (d1 + d2 + d3 + chord) * 0.5;
    let raw_steps = if approx_len.is_finite() { (approx_len / STEP_PIXELS).ceil() } else { 4.0 };
    let steps = (raw_steps.clamp(4.0, MAX_STROKE_POINTS as f32) as usize).max(4);
    let points: Vec<Point> = (0..=steps)
        .map(|i| {
            let t = i as f32 / steps as f32;
            let u = 1.0 - t;
            let x = u * u * u * p0.0 + 3.0 * u * u * t * p1.0 + 3.0 * u * t * t * p2.0 + t * t * t * p3.0;
            let y = u * u * u * p0.1 + 3.0 * u * u * t * p1.1 + 3.0 * u * t * t * p2.1 + t * t * t * p3.1;
            (x, y)
        })
        .collect();
    vec![points]
}

/// Is `(x, y)` inside the polygon by the even-odd rule (a point enclosed an even number of times,
/// as in a self-crossing star's centre, counts as outside)?
fn inside_even_odd(points: &[Point], x: f32, y: f32) -> bool {
    let mut inside = false;
    for i in 0..points.len() {
        let (a, b) = (points[i], points[(i + 1) % points.len()]);
        if (a.1 > y) != (b.1 > y) && x < a.0 + (y - a.1) / (b.1 - a.1) * (b.0 - a.0) {
            inside = !inside;
        }
    }
    inside
}

/// Inside by the even-odd rule, or within a pixel of an edge.
fn inside_or_on_edge(points: &[Point], x: f32, y: f32) -> bool {
    inside_even_odd(points, x, y)
        || (0..points.len()).any(|i| {
            let (a, b) = (points[i], points[(i + 1) % points.len()]);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len_sq = dx * dx + dy * dy;
            let t = if len_sq > 0.0 { (((x - a.0) * dx + (y - a.1) * dy) / len_sq).clamp(0.0, 1.0) } else { 0.0 };
            (a.0 + dx * t - x).hypot(a.1 + dy * t - y) <= 1.0
        })
}

/// Which side of the line `a`-`b` the point `p` is on, as a distance in pixels (0 within half a pixel).
fn side(a: Point, b: Point, p: Point) -> f32 {
    let len = (b.0 - a.0).hypot(b.1 - a.1);
    if len == 0.0 {
        return 0.0;
    }
    let d = ((b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0)) / len;
    if d.abs() <= 0.5 { 0.0 } else { d }
}

/// Does the segment `a`-`b` cross an edge of the polygon (not merely touch it or run along it)?
fn crosses_an_edge(points: &[Point], a: Point, b: Point) -> bool {
    (0..points.len()).any(|i| {
        let (c, d) = (points[i], points[(i + 1) % points.len()]);
        let (s1, s2) = (side(a, b, c), side(a, b, d));
        let (s3, s4) = (side(c, d, a), side(c, d, b));
        s1 * s2 < 0.0 && s3 * s4 < 0.0
    })
}

/// Horizontal spans `(x_from, x_to, y)` that lie inside the polygon on the scanline `y`, by the
/// even-odd rule.
fn poly_spans(points: &[Point], y: f32) -> Vec<(f32, f32, f32)> {
    let mut xs = Vec::new();
    for i in 0..points.len() {
        let (a, b) = (points[i], points[(i + 1) % points.len()]);
        if (a.1 > y) != (b.1 > y) {
            xs.push(a.0 + (y - a.1) / (b.1 - a.1) * (b.0 - a.0));
        }
    }
    xs.sort_by(f32::total_cmp);
    xs.iter().step_by(2).zip(xs.iter().skip(1).step_by(2)).map(|(a, b)| (*a, *b, y)).collect()
}

/// Join scanline spans (one list per row, top to bottom) into back-and-forth strokes. A jump from
/// the end of one span to the start of the next stays in the same stroke only when `connects`
/// says the straight line between them is inside the shape; otherwise a new stroke begins.
fn join_spans(rows: Vec<Vec<(f32, f32, f32)>>, connects: impl Fn(Point, Point) -> bool) -> Vec<Vec<Point>> {
    let mut strokes: Vec<Vec<Point>> = Vec::new();
    let mut current: Vec<Point> = Vec::new();
    let mut leftwards = false;
    let mut finished_points = 0usize;
    'rows: for row in rows {
        let ordered: Vec<(f32, f32, f32)> = if leftwards { row.into_iter().rev().collect() } else { row };
        for (x0, x1, y) in ordered {
            let (start, end) = if leftwards { ((x1, y), (x0, y)) } else { ((x0, y), (x1, y)) };
            let line = generate_line(start, end);
            match current.last().copied() {
                Some(last) if connects(last, start) => {
                    let conn = generate_line(last, start);
                    current.extend_from_slice(&conn[1..]);
                    current.extend_from_slice(&line[1..]);
                }
                Some(_) => {
                    finished_points += current.len();
                    strokes.push(std::mem::take(&mut current));
                    current = line;
                }
                None => current = line,
            }
            if finished_points + current.len() >= MAX_STROKE_POINTS || strokes.len() >= MAX_FILL_STROKES {
                break 'rows;
            }
        }
        leftwards = !leftwards;
    }
    if !current.is_empty() {
        strokes.push(current);
    }
    strokes.iter_mut().for_each(|s| s.truncate(MAX_STROKE_POINTS));
    strokes
}

fn generate_poly(points: &[Point], close: bool, fill: bool) -> Vec<Vec<Point>> {
    let close = close || (fill && points.len() >= 3);
    let mut strokes = generate_poly_outline(points, close);
    if fill && points.len() >= 3 && points.iter().all(|p| p.0.is_finite() && p.1.is_finite()) {
        let (top, bottom) = points.iter().fold((f32::MAX, f32::MIN), |(lo, hi), p| (lo.min(p.1), hi.max(p.1)));
        let pitch = 4.0_f32;
        let rows = (((bottom - top) / pitch).ceil().clamp(1.0, MAX_FILL_STROKES as f32) as usize).max(1);
        // A scanline through a vertex counts it on one side only, so shift off exact vertices.
        let spans: Vec<_> = (0..=rows)
            .map(|row| poly_spans(points, (top + row as f32 * pitch).min(bottom) + 0.01))
            .filter(|row| !row.is_empty())
            .collect();
        // A jump to the next span stays in the stroke only if it runs inside the shape (or along
        // its edge), or it would paint across a notch.
        let connects = |a: Point, b: Point| {
            inside_or_on_edge(points, (a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0) && !crosses_an_edge(points, a, b)
        };
        strokes.extend(join_spans(spans, connects));
    }
    strokes
}

fn generate_poly_outline(points: &[Point], close: bool) -> Vec<Vec<Point>> {
    if points.is_empty() {
        return vec![];
    }
    if points.len() == 1 {
        return vec![points.to_vec()];
    }
    let mut stroke = Vec::new();
    let num_segs = if close { points.len() } else { points.len() - 1 };
    for i in 0..num_segs {
        let p_start = points[i];
        let p_end = points[(i + 1) % points.len()];
        let seg = generate_line(p_start, p_end);
        if i == 0 {
            stroke.extend(seg);
        } else if seg.len() > 1 {
            stroke.extend_from_slice(&seg[1..]);
        }
        if stroke.len() >= MAX_STROKE_POINTS {
            stroke.truncate(MAX_STROKE_POINTS);
            break;
        }
    }
    vec![stroke]
}

pub fn generate_shape(shape: &ShapeKind) -> Vec<Vec<Point>> {
    match shape {
        ShapeKind::Line { start, end } => vec![generate_line(*start, *end)],
        ShapeKind::Rect { x, y, w, h, fill } => generate_rect(*x, *y, *w, *h, *fill),
        ShapeKind::Circle { cx, cy, r, fill } => generate_circle(*cx, *cy, *r, *fill),
        ShapeKind::Ellipse { cx, cy, rx, ry, fill } => generate_ellipse(*cx, *cy, *rx, *ry, *fill),
        ShapeKind::Arc { cx, cy, r, start_deg, end_deg } => generate_arc(*cx, *cy, *r, *start_deg, *end_deg),
        ShapeKind::Bezier { p0, p1, p2, p3 } => generate_bezier(*p0, *p1, *p2, *p3),
        ShapeKind::Poly { points, close, fill } => generate_poly(points, *close, *fill),
    }
}

/// Pen pressure goes from 1 to this; 512 is what every draw used before pressure was settable.
pub const MAX_PRESSURE: u32 = 1024;
const DEFAULT_PRESSURE: f32 = 512.0;
/// With `--taper`, the share of a stroke at each end that ramps up or down, and the pressure kept
/// at the very tip.
const TAPER_SHARE: f32 = 0.2;
const TAPER_FLOOR: f32 = 0.08;

/// What a stroke asked for with `--pressure a-b` and/or `--taper`. Values are 0..=1024.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pressure {
    pub from: Option<f32>,
    pub to: Option<f32>,
    pub taper: bool,
}

/// A pressure given as 0..1 (a share of full) or as 1..1024 (the raw pen value).
fn parse_pressure_value(text: &str) -> Result<f32, String> {
    let bad = || format!("'{text}' is not a pressure: use 0..1 or 0..1024, e.g. --pressure 0.2-0.9");
    let value: f32 = text.trim().parse().map_err(|_| bad())?;
    if !value.is_finite() || !(0.0..=MAX_PRESSURE as f32).contains(&value) {
        return Err(bad());
    }
    Ok(if value <= 1.0 { value * MAX_PRESSURE as f32 } else { value })
}

fn parse_pressure_range(text: &str) -> Result<(f32, Option<f32>), String> {
    match text.split_once('-') {
        Some((a, b)) => Ok((parse_pressure_value(a)?, Some(parse_pressure_value(b)?))),
        None => Ok((parse_pressure_value(text)?, None)),
    }
}

/// Drop `--pressure <a-b>` and `--taper` words, which shapes ignore.
fn without_pressure_tokens(tokens: Vec<&str>) -> Vec<&str> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut skip = false;
    for token in tokens {
        if skip {
            skip = false;
        } else if token == "--pressure" {
            skip = true;
        } else if token != "--taper" {
            out.push(token);
        }
    }
    out
}

/// Take `--pressure a-b` and `--taper` out of one stroke of a draw script. Returns the rest of the
/// stroke and what was asked, if anything.
pub fn split_pressure(stroke: &str) -> Result<(String, Option<Pressure>), String> {
    let mut rest = Vec::new();
    let mut asked = Pressure { from: None, to: None, taper: false };
    let mut any = false;
    let mut words = stroke.split_whitespace();
    while let Some(word) = words.next() {
        match word {
            "--taper" => {
                asked.taper = true;
                any = true;
            }
            "--pressure" => {
                let value = words.next().ok_or("--pressure takes a value like 0.2-0.9")?;
                let (from, to) = parse_pressure_range(value)?;
                (asked.from, asked.to) = (Some(from), Some(to.unwrap_or(from)));
                any = true;
            }
            _ => rest.push(word),
        }
    }
    Ok((rest.join(" "), any.then_some(asked)))
}

/// Pen pressure at every point of `path`, by how far along the stroke the point is.
/// `--pressure a-b` ramps from `a` to `b`; `--taper` fades in over the first fifth of the stroke
/// and out over the last fifth. Taper alone peaks at the usual 512.
pub fn pressure_profile(path: &[(f32, f32)], spec: &Pressure) -> Vec<u32> {
    let mut along = vec![0.0_f32; path.len()];
    for i in 1..path.len() {
        along[i] = along[i - 1] + (path[i].0 - path[i - 1].0).hypot(path[i].1 - path[i - 1].1);
    }
    let total = along.last().copied().unwrap_or(0.0);
    let from = spec.from.unwrap_or(DEFAULT_PRESSURE);
    let to = spec.to.unwrap_or(from);
    along
        .iter()
        .map(|&d| {
            let t = if total > 0.0 { (d / total).clamp(0.0, 1.0) } else { 0.0 };
            let base = from + (to - from) * t;
            let envelope = if spec.taper {
                let edge = (t / TAPER_SHARE).min((1.0 - t) / TAPER_SHARE).clamp(0.0, 1.0);
                TAPER_FLOOR + (1.0 - TAPER_FLOOR) * edge
            } else {
                1.0
            };
            (base * envelope).round().clamp(1.0, MAX_PRESSURE as f32) as u32
        })
        .collect()
}

/// The path of one stroke and the pressure at each of its points. The pen uses the curve only for
/// a stroke whose path is exactly this one, so it cannot bend any other stroke.
pub type PressureCurve = (Vec<(f32, f32)>, Vec<u32>);
/// One entry per non-empty stroke; `None` for a stroke that asked for no pressure.
pub type PressurePlan = Vec<Option<PressureCurve>>;

thread_local! {
    static PRESSURE_PLAN: std::cell::RefCell<PressurePlan> = const { std::cell::RefCell::new(Vec::new()) };
}

/// True if `b` is `a` moved by one fixed offset (the ghost pen shifts a stroke onto the screen).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn same_path_shifted(a: &[(f32, f32)], b: &[(f32, f32)]) -> bool {
    let (Some(a0), Some(b0)) = (a.first(), b.first()) else { return a.len() == b.len() };
    let (dx, dy) = (b0.0 - a0.0, b0.1 - a0.1);
    a.len() == b.len() && a.iter().zip(b).all(|(p, q)| (q.0 - p.0 - dx).abs() < 0.01 && (q.1 - p.1 - dy).abs() < 0.01)
}

/// Remember the pressure of this draw for the pen the same thread creates next. Empty strokes are
/// skipped, as the pen skips them. Nothing is kept when no stroke asked for pressure.
pub fn set_pressure_plan(strokes: &[Vec<(f32, f32)>], specs: &[Option<Pressure>]) {
    let plan: PressurePlan = strokes
        .iter()
        .zip(specs)
        .filter(|(path, _)| !path.is_empty())
        .map(|(path, spec)| spec.as_ref().map(|s| (path.clone(), pressure_profile(path, s))))
        .collect();
    let keep = if plan.iter().any(Option::is_some) { plan } else { Vec::new() };
    PRESSURE_PLAN.with(|p| *p.borrow_mut() = keep);
}

/// Take the plan `set_pressure_plan` left. Used by the pen routes only.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn take_pressure_plan() -> PressurePlan {
    PRESSURE_PLAN.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// Clears any plan left over when it goes out of scope, so a draw that never reached the pen
/// (mouse or posted-message routes, or an error) cannot hand its pressure to a later stroke.
pub struct PlanGuard;

impl Drop for PlanGuard {
    fn drop(&mut self) {
        PRESSURE_PLAN.with(|p| p.borrow_mut().clear());
    }
}

pub const MAX_SCROLL_NOTCHES: i32 = 200;

/// Parse an optional scroll count: missing uses `default`; non-numeric or `<= 0` is rejected;
/// huge counts are capped at `MAX_SCROLL_NOTCHES` so typos cannot stall input or overflow deltas.
pub fn parse_scroll_count(arg: Option<&str>, default: i32) -> Result<i32, String> {
    match arg {
        None => Ok(default),
        Some(raw) => {
            let n: i32 = raw.parse().map_err(|_| format!("'{raw}' is not a scroll count"))?;
            if n <= 0 {
                return Err(format!("scroll count must be at least 1 (got '{raw}')"));
            }
            Ok(n.min(MAX_SCROLL_NOTCHES))
        }
    }
}

/// Split a signed wheel notch count into lazy chunks of at most `max_per_msg` (capped at `200`, so
/// `chunk * 120` always fits in a signed 16-bit wheel delta) without allocating.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn wheel_chunks(notches: i32, max_per_msg: i32) -> impl Iterator<Item = i32> {
    let step = (max_per_msg as i64).clamp(1, MAX_SCROLL_NOTCHES as i64);
    let mut left = notches as i64;
    std::iter::from_fn(move || {
        if left == 0 {
            return None;
        }
        let take = if left > 0 { left.min(step) } else { left.max(-step) };
        left -= take;
        Some(take as i32)
    })
}

/// Normalize CRLF (`\r\n`) and standalone `\r` line endings into `\n` so multi-line typing never
/// double-triggers Return across platforms.
pub fn normalize_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypingStep {
    Enter,
    Units([u16; 2], usize),
}

/// Break text into atomic typing steps: `\r\n`, `\r`, and `\n` each emit one `Enter`, and every
/// non-BMP character keeps its UTF-16 surrogate pair together so stops or sleeps never split it.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn text_typing_steps(text: &str) -> Vec<TypingStep> {
    let mut steps = Vec::new();
    for c in normalize_newlines(text).chars() {
        if c == '\n' {
            steps.push(TypingStep::Enter);
        } else {
            let mut buf = [0u16; 2];
            let len = c.encode_utf16(&mut buf).len();
            steps.push(TypingStep::Units(buf, len));
        }
    }
    steps
}

/// True if `p` is finite and its rounded pixel coordinate falls within `rect` without signed 32-bit overflow.
#[cfg_attr(windows, allow(dead_code))]
pub fn point_in_rect(p: (f32, f32), rect: (i32, i32, i32, i32)) -> bool {
    if !p.0.is_finite() || !p.1.is_finite() || rect.2 <= 0 || rect.3 <= 0 {
        return false;
    }
    let px = p.0.round() as i64;
    let py = p.1.round() as i64;
    let x0 = rect.0 as i64;
    let y0 = rect.1 as i64;
    let x1 = x0 + rect.2 as i64;
    let y1 = y0 + rect.3 as i64;
    px >= x0 && py >= y0 && px < x1 && py < y1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_hops_are_quick_and_long_ones_are_capped() {
        assert_eq!(travel_ms((0.0, 0.0), (0.0, 0.0)), 320);
        assert_eq!(travel_ms((0.0, 0.0), (100.0, 0.0)), 400);
        assert_eq!(travel_ms((0.0, 0.0), (2560.0, 1600.0)), 1120);
    }

    #[test]
    fn easing_starts_and_ends_still() {
        assert!(ease(0.0).abs() < 1e-6);
        assert!((ease(1.0) - 1.0).abs() < 1e-6);
        assert!(ease(0.01) < 0.002);
        assert!(ease(0.99) > 0.999);
        // Most of the way is covered early, and the rest is a slow settle.
        assert!(ease(0.5) > 0.8);
        assert!((1..100).all(|i| ease(i as f32 / 100.0) >= ease((i - 1) as f32 / 100.0)));
    }

    #[test]
    fn the_arrow_turns_toward_where_it_heads_and_straightens_when_it_stops() {
        let mut pose = Pose::new();
        let start = Instant::now();
        let frame = |i: u64| start + Duration::from_millis(16 * i);
        // Rightward at 1500 pixels a second leans it clockwise; leftward leans it the other way.
        for i in 0..30 {
            pose.follow(frame(i), (i as f32 * 24.0, 0.0), 1.0);
        }
        assert!(pose.lean > 15.0 && pose.lean <= LEAN_MOST, "{}", pose.lean);
        for i in 30..60 {
            pose.follow(frame(i), ((60 - i) as f32 * 24.0, 0.0), 1.0);
        }
        assert!(pose.lean < -15.0, "{}", pose.lean);
        // Standing still, it settles back to upright and says so.
        let mut still = true;
        for i in 60..240 {
            still = pose.follow(frame(i), (0.0, 0.0), 1.0);
        }
        assert_eq!(pose.lean, 0.0);
        assert!(!still);
        // Down turns the tip toward down, counter-clockwise; up turns it clockwise until it points
        // straight up, about 34 degrees from where it rests.
        let mut down = Pose::new();
        for i in 0..30 {
            down.follow(frame(i), (0.0, i as f32 * 24.0), 1.0);
        }
        assert!(down.lean < -15.0, "{}", down.lean);
        let mut up = Pose::new();
        for i in 0..30 {
            up.follow(frame(i), (0.0, -(i as f32) * 24.0), 1.0);
        }
        assert!(up.lean > 25.0 && up.lean < 34.0, "{}", up.lean);
        // Along the way it already points it stays upright; slow moves do not turn it; the turn
        // grows with speed up to 600 pixels a second, and never passes LEAN_MOST.
        assert_eq!(lean_toward((-670.0, -1000.0)).round(), 0.0);
        assert_eq!(lean_toward((30.0, 0.0)), 0.0);
        assert!((lean_toward((300.0, 0.0)) - lean_toward((600.0, 0.0)) / 2.0).abs() < 0.01);
        assert!(lean_toward((670.0, 1000.0)).abs() <= LEAN_MOST);
    }

    #[test]
    fn each_key_pulls_the_tag_in_and_lets_it_back() {
        let mut pose = Pose::new();
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        assert_eq!(pose.squeeze(start), 1.0);
        pose.type_keys(start, 3);
        assert!((pose.squeeze(at(90)) - (1.0 - PULSE_DEPTH)).abs() < 1e-4);
        assert!(pose.squeeze(at(PULSE_EVERY_MS as u64 - 1)) > 0.99);
        assert!(pose.squeeze(at(PULSE_EVERY_MS as u64 + 90)) < 0.95);
        assert_eq!(pose.squeeze(at(5000)), 1.0);
        // Long typing shows a handful of pulses, not one per character.
        pose.type_keys(start, 500);
        assert_eq!(pose.squeeze(at(PULSES_MOST as u64 * PULSE_EVERY_MS as u64 + 400)), 1.0);
    }

    #[test]
    fn the_path_ends_exactly_on_target_and_bends_on_the_way() {
        let (from, to) = ((10.0, 20.0), (410.0, 20.0));
        let middle = bow(from, to, 1.0);
        assert_eq!(along(from, middle, to, 0.0), from);
        assert_eq!(along(from, middle, to, 1.0), to);
        // A sideways move arcs up whichever side it is given, going right or left.
        assert!(along(from, middle, to, 0.5).1 < 20.0);
        assert!(bow(from, to, -1.0).1 < 20.0);
        assert!(bow(to, from, 1.0).1 < 20.0);
        // An upright move bows to the side it is given.
        let (top, bottom) = ((50.0, 0.0), (50.0, 400.0));
        assert!(bow(top, bottom, 1.0).0 < 50.0 && bow(top, bottom, -1.0).0 > 50.0);
    }

    #[test]
    fn strokes_keep_a_handwriting_rhythm() {
        // A straight stroke takes its length over the average speed, and its ends go slower.
        let line: Vec<(f32, f32)> = (0..=100).map(|i| (i as f32 * 6.0, 0.0)).collect();
        let due = schedule(&line, PIXELS_PER_SECOND);
        assert_eq!(due[0], 0.0);
        assert!((due[100] - 600.0 / PIXELS_PER_SECOND).abs() < 1e-3, "{}", due[100]);
        let (start, middle) = (due[1] - due[0], due[51] - due[50]);
        assert!(start > middle * 2.0, "{start} vs {middle}");
        assert!(due.windows(2).all(|w| w[1] >= w[0]));
        // A sharp corner takes longer than the straight part before it.
        let mut corner: Vec<(f32, f32)> = (0..=50).map(|i| (i as f32 * 6.0, 0.0)).collect();
        corner.extend((1..=50).map(|i| (300.0, i as f32 * 6.0)));
        let due = schedule(&corner, PIXELS_PER_SECOND);
        assert!(due[51] - due[49] > (due[31] - due[29]) * 1.4);
    }

    #[test]
    fn a_name_keeps_its_colour() {
        assert_eq!(colour_for("Claude Code", &[]), colour_for("Claude Code", &[]));
    }

    #[test]
    fn well_known_agents_have_their_own_colours() {
        assert_eq!(colour_for("Claude Code", &[]), PALETTE[0]);
        assert_eq!(colour_for("cursor", &[]), PALETTE[1]);
        assert_eq!(colour_for("Gemini CLI", &[]), PALETTE[2]);
        assert_eq!(colour_for("Codex", &[]), (16, 163, 127));
        assert_eq!(colour_for("GitHub Copilot", &[]), colour_for("Copilot", &[]));
    }

    #[test]
    fn every_agent_differs_from_the_rest() {
        let names = ["Claude Code", "Cursor", "Gemini", "Codex", "Copilot", "Windsurf", "Antigravity", "Amp", "Kiro", "Grok", "OpenCode", "Aider", "Roo Code", "Continue", "Cline", "Goose", "Zed", "fx"];
        let colours: Vec<Rgb> = names.iter().map(|name| colour_for(name, &[])).collect();
        assert!(colours.iter().enumerate().all(|(at, colour)| !colours[..at].contains(colour)));
        assert!(PALETTE.iter().enumerate().all(|(at, colour)| !PALETTE[..at].contains(colour)));
    }

    #[test]
    fn a_second_copy_of_an_agent_gets_another_colour() {
        let first = colour_for("Claude 1", &[]);
        assert_eq!(first, PALETTE[0]);
        assert_ne!(colour_for("Claude 2", &[first]), first);
    }

    #[test]
    fn six_agents_on_screen_all_look_different() {
        let mut taken = Vec::new();
        for name in ["a", "b", "c", "d", "e", "f"] {
            let colour = colour_for(name, &taken);
            assert!(!taken.contains(&colour));
            taken.push(colour);
        }
    }

    #[test]
    fn test_parse_and_generate_line() {
        let parsed = parse_shape("line 10,20 100,140").unwrap().expect("shape expected");
        assert_eq!(parsed, ShapeKind::Line { start: (10.0, 20.0), end: (100.0, 140.0) });
        let strokes = generate_shape(&parsed);
        assert_eq!(strokes.len(), 1);
        let path = &strokes[0];
        assert_eq!(*path.first().unwrap(), (10.0, 20.0));
        assert_eq!(*path.last().unwrap(), (100.0, 140.0));
        // Collinearity check
        for pt in path {
            if (pt.0 - 10.0).abs() > 1e-4 {
                let slope = (pt.1 - 20.0) / (pt.0 - 10.0);
                assert!((slope - (120.0 / 90.0)).abs() < 1e-3);
            }
        }
        // Step size check
        for w in path.windows(2) {
            let step = (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
            assert!(step <= STEP_PIXELS + 0.1);
        }
    }

    #[test]
    fn test_parse_and_generate_rect_outline_and_fill() {
        let outline_parsed = parse_shape("rect 20,20 80,60").unwrap().expect("shape expected");
        assert_eq!(outline_parsed, ShapeKind::Rect { x: 20.0, y: 20.0, w: 80.0, h: 60.0, fill: false });
        let outline_strokes = generate_shape(&outline_parsed);
        assert_eq!(outline_strokes.len(), 1);
        assert_eq!(*outline_strokes[0].first().unwrap(), (20.0, 20.0));
        assert_eq!(*outline_strokes[0].last().unwrap(), (20.0, 20.0));

        let fill_parsed = parse_shape("rect 20,20 80,60 --fill").unwrap().expect("shape expected");
        assert_eq!(fill_parsed, ShapeKind::Rect { x: 20.0, y: 20.0, w: 80.0, h: 60.0, fill: true });
        let fill_strokes = generate_shape(&fill_parsed);
        assert_eq!(fill_strokes.len(), 2);
        // Both strokes are populated
        assert!(!fill_strokes[0].is_empty());
        assert!(!fill_strokes[1].is_empty());
    }

    #[test]
    fn test_parse_and_generate_circle_outline_and_fill() {
        let circle = parse_shape("circle 100,100 50").unwrap().expect("shape expected");
        assert_eq!(circle, ShapeKind::Circle { cx: 100.0, cy: 100.0, r: 50.0, fill: false });
        let strokes = generate_shape(&circle);
        assert_eq!(strokes.len(), 1);
        for pt in &strokes[0] {
            let dist = (pt.0 - 100.0).hypot(pt.1 - 100.0);
            assert!((dist - 50.0).abs() < 1.0, "Point {:?} distance {} from center", pt, dist);
        }

        let circle_fill = parse_shape("circle 100,100 50 --fill").unwrap().expect("shape expected");
        let fill_strokes = generate_shape(&circle_fill);
        assert_eq!(fill_strokes.len(), 2);
    }

    #[test]
    fn test_parse_and_generate_ellipse() {
        let ellipse = parse_shape("ellipse 200,150 80,40").unwrap().expect("shape expected");
        let strokes = generate_shape(&ellipse);
        assert_eq!(strokes.len(), 1);
        for pt in &strokes[0] {
            let eq = ((pt.0 - 200.0) / 80.0).powi(2) + ((pt.1 - 150.0) / 40.0).powi(2);
            assert!((eq - 1.0).abs() < 0.05, "Ellipse eq {}", eq);
        }
    }

    #[test]
    fn test_parse_and_generate_arc() {
        let arc = parse_shape("arc 100,100 50 270 90").unwrap().expect("shape expected");
        let strokes = generate_shape(&arc);
        assert_eq!(strokes.len(), 1);
        let path = &strokes[0];
        // Start is 270 deg (top): (100, 50)
        assert!((path[0].0 - 100.0).abs() < 1.0);
        assert!((path[0].1 - 50.0).abs() < 1.0);
        // End is 90 deg (bottom): (100, 150)
        let last = path.last().unwrap();
        assert!((last.0 - 100.0).abs() < 1.0);
        assert!((last.1 - 150.0).abs() < 1.0);
        // All points satisfy radius 50.0
        for pt in path {
            let dist = (pt.0 - 100.0).hypot(pt.1 - 100.0);
            assert!((dist - 50.0).abs() < 0.01, "Arc point radius error");
        }
        // Midpoint crosses 0 deg / right: x ≈ 150, y ≈ 100
        let mid = path[path.len() / 2];
        assert!((mid.0 - 150.0).abs() < 2.0);
        assert!((mid.1 - 100.0).abs() < 4.0);
    }

    #[test]
    fn test_parse_and_generate_bezier() {
        let bezier = parse_shape("bezier 0,0 20,80 80,80 100,0").unwrap().expect("shape expected");
        let strokes = generate_shape(&bezier);
        assert_eq!(strokes.len(), 1);
        let path = &strokes[0];
        assert_eq!(*path.first().unwrap(), (0.0, 0.0));
        assert_eq!(*path.last().unwrap(), (100.0, 0.0));
        // Convex hull property
        for pt in path {
            assert!(pt.0 >= -0.01 && pt.0 <= 100.01);
            assert!(pt.1 >= -0.01 && pt.1 <= 80.01);
        }
    }

    #[test]
    fn test_parse_and_generate_poly_open_and_closed() {
        let poly_open = parse_shape("poly 10,10 50,10 50,50").unwrap().expect("shape expected");
        let strokes_open = generate_shape(&poly_open);
        assert_eq!(strokes_open.len(), 1);
        assert_eq!(*strokes_open[0].first().unwrap(), (10.0, 10.0));
        assert_eq!(*strokes_open[0].last().unwrap(), (50.0, 50.0));

        let poly_closed = parse_shape("poly 10,10 50,10 50,50 --close").unwrap().expect("shape expected");
        let strokes_closed = generate_shape(&poly_closed);
        assert_eq!(strokes_closed.len(), 1);
        assert_eq!(*strokes_closed[0].first().unwrap(), (10.0, 10.0));
        assert_eq!(*strokes_closed[0].last().unwrap(), (10.0, 10.0));
    }

    #[test]
    fn pressure_is_parsed_and_removed_from_the_stroke() {
        let (rest, p) = split_pressure("line 0,0 10,10 --pressure 0.25-1 --taper").unwrap();
        assert_eq!(rest, "line 0,0 10,10");
        assert_eq!(p, Some(Pressure { from: Some(256.0), to: Some(1024.0), taper: true }));
        let (_, raw) = split_pressure("1,1 2,2 --pressure 300").unwrap();
        assert_eq!(raw, Some(Pressure { from: Some(300.0), to: Some(300.0), taper: false }));
        assert_eq!(split_pressure("rect 1,1 5,5 --fill").unwrap().1, None);
        assert!(split_pressure("line a b --pressure").is_err());
        assert!(split_pressure("line a b --pressure 2000").is_err());
        assert!(split_pressure("line a b --pressure x-1").is_err());
        // Shapes ignore the words if they reach parse_shape (the CDP route).
        assert!(parse_shape("rect 1,1 5,5 --pressure 0.2-0.9 --taper --fill").unwrap().is_some());
    }

    #[test]
    fn pressure_ramps_along_the_stroke() {
        let path: Vec<(f32, f32)> = (0..=10).map(|i| (i as f32 * 10.0, 0.0)).collect();
        let ramp = pressure_profile(&path, &Pressure { from: Some(100.0), to: Some(900.0), taper: false });
        assert_eq!((ramp[0], ramp[5], ramp[10]), (100, 500, 900));
        assert!(ramp.windows(2).all(|w| w[0] <= w[1]));
        let flat = pressure_profile(&path, &Pressure { from: None, to: None, taper: false });
        assert!(flat.iter().all(|&p| p == 512));
    }

    #[test]
    fn taper_fades_both_ends_and_peaks_in_the_middle() {
        let path: Vec<(f32, f32)> = (0..=100).map(|i| (i as f32, 0.0)).collect();
        let curve = pressure_profile(&path, &Pressure { from: None, to: None, taper: true });
        assert!(curve[0] < 60 && curve[100] < 60 && curve[0] >= 1);
        assert_eq!(curve[50], 512);
        assert!(curve[10] > curve[0] && curve[10] < curve[50]);
        assert!(curve[90] > curve[100] && curve[90] < curve[50]);
        assert_eq!(curve[20], curve[80]);
        // A one-point stroke has no length: it stays inside the valid range.
        let dot = pressure_profile(&[(5.0, 5.0)], &Pressure { from: None, to: Some(2000.0), taper: true });
        assert!(dot[0] >= 1 && dot[0] <= MAX_PRESSURE);
    }

    #[test]
    fn pressure_plan_is_taken_once_and_skips_empty_strokes() {
        let strokes = vec![vec![(0.0, 0.0), (10.0, 0.0)], vec![], vec![(0.0, 0.0), (5.0, 0.0)]];
        let want = Pressure { from: Some(100.0), to: Some(200.0), taper: false };
        set_pressure_plan(&strokes, &[None, Some(want), Some(want)]);
        let plan = take_pressure_plan();
        assert_eq!(plan.len(), 2);
        assert!(plan[0].is_none());
        assert_eq!(plan[1].as_ref().unwrap().1.len(), 2);
        assert_eq!(plan[1].as_ref().unwrap().0, strokes[2]);
        assert!(take_pressure_plan().is_empty());
        set_pressure_plan(&strokes, &[None, None, None]);
        assert!(take_pressure_plan().is_empty());
    }

    #[test]
    fn a_curve_follows_its_own_path_even_shifted_but_not_another() {
        let a = vec![(0.0, 0.0), (10.0, 5.0), (20.0, 5.0)];
        let shifted: Vec<_> = a.iter().map(|p| (p.0 + 7.0, p.1 - 3.0)).collect();
        assert!(same_path_shifted(&a, &a) && same_path_shifted(&a, &shifted));
        assert!(!same_path_shifted(&a, &[(0.0, 0.0), (10.0, 5.0), (20.0, 6.0)]));
        assert!(!same_path_shifted(&a, &a[..2]));
    }

    #[test]
    fn a_guard_clears_a_plan_no_pen_took() {
        let strokes = vec![vec![(0.0, 0.0), (10.0, 0.0)]];
        let want = Pressure { from: Some(100.0), to: Some(200.0), taper: false };
        {
            let _guard = PlanGuard;
            set_pressure_plan(&strokes, &[Some(want)]);
        }
        assert!(take_pressure_plan().is_empty(), "a later pen must start from the default");
    }

    fn area_covered(strokes: &[Vec<Point>], points: &[Point]) -> (usize, usize) {
        // Count sample cells inside the polygon that have a fill point within 3 px.
        let fill: Vec<Point> = strokes.iter().skip(1).flatten().copied().collect();
        let (mut inside, mut hit) = (0, 0);
        for gy in 0..60 {
            for gx in 0..60 {
                let (x, y) = (gx as f32 * 2.0 + 1.0, gy as f32 * 2.0 + 1.0);
                if inside_even_odd(points, x, y) {
                    inside += 1;
                    if fill.iter().any(|p| (p.0 - x).abs() <= 3.0 && (p.1 - y).abs() <= 3.0) {
                        hit += 1;
                    }
                }
            }
        }
        (inside, hit)
    }

    #[test]
    fn filled_ellipse_stays_inside_and_covers_it() {
        let shape = parse_shape("ellipse 60,40 50,30 --fill").unwrap().unwrap();
        assert_eq!(shape, ShapeKind::Ellipse { cx: 60.0, cy: 40.0, rx: 50.0, ry: 30.0, fill: true });
        let strokes = generate_shape(&shape);
        assert!(strokes.len() >= 2);
        for p in strokes.iter().skip(1).flatten() {
            let eq = ((p.0 - 60.0) / 50.0).powi(2) + ((p.1 - 40.0) / 30.0).powi(2);
            assert!(eq <= 1.01, "fill point outside ellipse: {p:?}");
        }
        // The rows reach both the top and the bottom of the ellipse.
        let ys: Vec<f32> = strokes.iter().skip(1).flatten().map(|p| p.1).collect();
        assert!(ys.iter().cloned().fold(f32::MAX, f32::min) <= 10.0 + 4.0);
        assert!(ys.iter().cloned().fold(f32::MIN, f32::max) >= 70.0 - 4.0);
        let outline = generate_shape(&parse_shape("ellipse 60,40 50,30").unwrap().unwrap());
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0], strokes[0]);
        // The --fill flag outside the script applies too.
        let flagged = parse_shape("ellipse 60,40 50,30").unwrap().unwrap().with_flags(true, false);
        assert_eq!(generate_shape(&flagged), strokes);
    }

    #[test]
    fn filled_convex_polygon_is_one_back_and_forth_stroke() {
        let tri = [(10.0, 10.0), (100.0, 20.0), (50.0, 100.0)];
        let shape = parse_shape("poly 10,10 100,20 50,100 --fill").unwrap().unwrap();
        let strokes = generate_shape(&shape);
        assert_eq!(strokes.len(), 2, "outline plus one fill stroke");
        assert_eq!(strokes[0].first(), strokes[0].last(), "fill closes the outline");
        let ys: Vec<f32> = strokes[1].iter().map(|p| p.1).collect();
        assert!(ys.iter().cloned().fold(f32::MIN, f32::max) >= 100.0 - 4.5, "fill reaches the bottom vertex");
        let (inside, hit) = area_covered(&strokes, &tri);
        assert!(inside > 500 && hit * 100 >= inside * 97, "{hit}/{inside}");
        for p in &strokes[1] {
            assert!(inside_or_on_edge(&tri, p.0, p.1), "{p:?}");
        }
    }

    #[test]
    fn filled_concave_polygon_never_paints_across_the_notch() {
        // A "U": the notch x 40..60, y 0..60 is outside.
        let u = [(0.0, 0.0), (40.0, 0.0), (40.0, 60.0), (60.0, 60.0), (60.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)];
        let strokes = generate_poly(&u, true, true);
        assert!(strokes.len() > 2, "the arms need their own strokes");
        for stroke in strokes.iter().skip(1) {
            for p in stroke {
                let in_notch = p.0 > 40.5 && p.0 < 59.5 && p.1 > 1.0 && p.1 < 59.0;
                assert!(!in_notch, "painted the notch at {p:?}");
            }
        }
        let (inside, hit) = area_covered(&strokes, &u);
        assert!(hit * 100 >= inside * 95, "{hit}/{inside}");
    }

    #[test]
    fn a_tall_fill_reaches_its_bottom_row() {
        let strokes = generate_shape(&parse_shape("ellipse 500,500 250,200 --fill").unwrap().unwrap());
        let fill_points: usize = strokes.iter().skip(1).map(Vec::len).sum();
        assert!(fill_points < MAX_STROKE_POINTS * 2);
        let bottom = strokes.iter().skip(1).flatten().map(|p| p.1).fold(f32::MIN, f32::max);
        assert!(bottom > 695.0, "reached y {bottom}");
    }

    #[test]
    fn a_narrow_notch_is_never_painted_across() {
        // A 6 px slot, 2 px of it wider than a quarter-sample would see on a 100 px jump.
        let slot = [(0.0, 0.0), (47.0, 0.0), (47.0, 80.0), (53.0, 80.0), (53.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)];
        assert!(crosses_an_edge(&slot, (20.0, 40.0), (80.0, 40.0)));
        assert!(!crosses_an_edge(&slot, (20.0, 90.0), (80.0, 90.0)));
        let strokes = generate_poly(&slot, true, true);
        for p in strokes.iter().skip(1).flatten() {
            assert!(!(p.0 > 47.5 && p.0 < 52.5 && p.1 > 1.0 && p.1 < 79.0), "painted the slot at {p:?}");
        }
        let (inside, hit) = area_covered(&strokes, &slot);
        assert!(hit * 100 >= inside * 95, "{hit}/{inside}");
    }

    #[test]
    fn open_shapes_and_unfilled_polys_are_unchanged() {
        let open = generate_shape(&parse_shape("poly 10,10 50,10 50,50").unwrap().unwrap().with_flags(false, false));
        assert_eq!(open.len(), 1);
        assert_eq!(*open[0].last().unwrap(), (50.0, 50.0));
        // Arcs have nothing to fill.
        let arc = parse_shape("arc 100,100 50 0 90").unwrap().unwrap();
        assert_eq!(generate_shape(&arc.clone().with_flags(true, false)), generate_shape(&arc));
        // Fewer than three points cannot enclose anything.
        assert_eq!(generate_shape(&parse_shape("poly 1,1 9,9 --fill").unwrap().unwrap()).len(), 1);
    }

    #[test]
    fn test_shape_transform() {
        let line = ShapeKind::Line { start: (10.0, 20.0), end: (30.0, 40.0) };
        let transformed = line.transform((100.0, 200.0), 2.0);
        assert_eq!(transformed, ShapeKind::Line { start: (120.0, 240.0), end: (160.0, 280.0) });
    }

    #[test]
    fn test_legacy_coordinate_fallback() {
        let res = parse_shape("10,10 20,20; 30,30 40,40").unwrap();
        assert_eq!(res, None);
    }

    #[test]
    fn test_syntax_and_boundary_rejections() {
        assert!(parse_shape("circle 100,100 0").is_err());
        assert!(parse_shape("circle 100,100 -5").is_err());
        assert!(parse_shape("rect 10,10 -50,20").is_err());
        assert!(parse_shape("bezier 10,10 20,20").is_err());
        assert!(parse_shape("poly 10,10").is_err());
        assert!(parse_shape("circle 100,100 NaN").is_err());
        assert!(parse_shape("circle 100,100 inf").is_err());
        assert!(parse_shape("circle 100,100 -inf").is_err());
        assert!(parse_shape("circle 100,100 100000000 --fill").is_err());
        assert!(parse_shape("rect 10,10 100001 20").is_err());
        assert!(parse_shape("rect 10,10 20 inf").is_err());
        assert!(parse_shape("ellipse 10,10 200000,20").is_err());
        assert!(parse_shape("bezier 0,0 10,10 20,20 200000,0").is_err());
        assert!(parse_shape("poly 0,0 200000,0").is_err());
        assert!(parse_point("NaN,10").is_err());
        assert!(parse_point("10,inf").is_err());
        assert!(parse_point("1000000,0").is_err());
    }

    #[test]
    fn trace_schedule_and_arc_handle_edge_cases_safely() {
        assert!(trace(&[], false).is_empty());
        assert!(trace(&[], true).is_empty());
        assert!(trace(&[(0, 0), (1_000_000, 0)], false).len() <= MAX_STROKE_POINTS);

        let seg = vec![(0.0, 0.0), (60.0, 0.0)];
        for bad_speed in [0.0, -5.0, f32::NAN, f32::INFINITY, 1e-35] {
            let due = schedule(&seg, bad_speed);
            assert_eq!(due.len(), 2);
            assert!(due.iter().all(|t| t.is_finite() && *t >= 0.0));
            // Must never panic when converted to Duration.
            let _ = Duration::try_from_secs_f32(due[1]);
        }

        let nan_path = vec![(0.0, 0.0), (f32::NAN, 10.0), (20.0, 10.0)];
        let due_nan = schedule(&nan_path, 100.0);
        assert!(due_nan.iter().all(|t| t.is_finite() && *t >= 0.0));

        // Extreme and negative arc sweeps stay finite and valid.
        for (start, end) in [(0.0, -450.0), (-3e38_f32, 3e38_f32)] {
            let arc = generate_arc(100.0, 100.0, 50.0, start, end);
            assert_eq!(arc.len(), 1);
            assert!(arc[0].len() >= 3 && arc[0].len() <= MAX_STROKE_POINTS + 1);
            for pt in &arc[0] {
                assert!(pt.0.is_finite() && pt.1.is_finite());
                assert!(((pt.0 - 100.0).hypot(pt.1 - 100.0) - 50.0).abs() < 0.05);
            }
        }

        // Fill generation caps cleanly and never emits empty fill strokes on tiny radius at large offset.
        let rect_fill = generate_rect(0.0, 0.0, 100.0, 50_000.0, true);
        assert!(rect_fill.iter().all(|s| !s.is_empty() && s.len() <= MAX_STROKE_POINTS));
        let tiny_circle = generate_circle(1000.0, 1000.0, 0.1, true);
        assert!(tiny_circle.iter().all(|s| !s.is_empty() && s.len() <= MAX_STROKE_POINTS));
    }

    #[test]
    fn scroll_count_wheel_chunks_typing_steps_and_point_in_rect_handle_edges() {
        assert_eq!(parse_scroll_count(None, 3).unwrap(), 3);
        assert_eq!(parse_scroll_count(Some("5"), 1).unwrap(), 5);
        assert_eq!(parse_scroll_count(Some("999"), 1).unwrap(), 200);
        assert!(parse_scroll_count(Some("0"), 1).is_err());
        assert!(parse_scroll_count(Some("-2"), 1).is_err());
        assert!(parse_scroll_count(Some("abc"), 1).is_err());

        assert!(wheel_chunks(0, 200).next().is_none());
        assert_eq!(wheel_chunks(450, 200).collect::<Vec<_>>(), vec![200, 200, 50]);
        assert_eq!(wheel_chunks(-450, 200).collect::<Vec<_>>(), vec![-200, -200, -50]);
        let min_head: Vec<i32> = wheel_chunks(i32::MIN, 200).take(5).collect();
        assert_eq!(min_head, vec![-200; 5]);

        assert_eq!(normalize_newlines("a\r\nb\rc\n\r"), "a\nb\nc\n\n");
        let steps = text_typing_steps("a\r\nb\nc\rd\r");
        assert_eq!(
            steps,
            vec![
                TypingStep::Units([b'a' as u16, 0], 1),
                TypingStep::Enter,
                TypingStep::Units([b'b' as u16, 0], 1),
                TypingStep::Enter,
                TypingStep::Units([b'c' as u16, 0], 1),
                TypingStep::Enter,
                TypingStep::Units([b'd' as u16, 0], 1),
                TypingStep::Enter,
            ]
        );
        assert_eq!(
            text_typing_steps("\u{1F600}"),
            vec![TypingStep::Units([0xD83D, 0xDE00], 2)]
        );

        assert!(point_in_rect((10.0, 20.0), (10, 20, 50, 40)));
        assert!(!point_in_rect((-0.5, 10.0), (0, 0, 50, 40)));
        assert!(!point_in_rect((59.6, 20.0), (10, 20, 50, 40)));
        assert!(!point_in_rect((60.0, 20.0), (10, 20, 50, 40)));
        assert!(!point_in_rect((f32::NAN, 20.0), (0, 0, 100, 100)));
        assert!(!point_in_rect((f32::INFINITY, 20.0), (0, 0, 100, 100)));
        assert!(point_in_rect((i32::MAX as f32, 5.0), (i32::MAX - 10, 0, 20, 10)));
        assert!(!point_in_rect((10.0, 10.0), (0, 0, 0, 10)));
    }

    #[test]
    fn pace_at_does_not_burst_after_stall() {
        let path: Vec<Point> = (0..8).map(|i| (i as f32 * 10.0, 0.0)).collect();
        let stop = AtomicBool::new(false);
        let mut times = Vec::new();
        let finished = pace_at(&path, 2000.0, &stop, |at, _, _| {
            times.push(Instant::now());
            if at == 2 {
                // Simulate an OS preemption / 15.6ms timer overshoot stall mid-stroke.
                thread::sleep(Duration::from_millis(20));
            }
        });
        assert!(finished);
        assert_eq!(times.len(), 8);
        // Points after the stall (indices 3..8) must remain paced instead of bursting in <0.5ms.
        let post_stall_span = times[7].duration_since(times[3]);
        assert!(
            post_stall_span >= Duration::from_millis(10),
            "expected post-stall points to stay paced, got span {:?}",
            post_stall_span
        );
    }
}
