#![allow(dead_code)]

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static STAMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Returns a short hex identifier unique within the current test process.
pub fn unique_stamp() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let seq = STAMP_SEQ.fetch_add(1, Ordering::Relaxed) as u64;
    format!("{:x}", millis.wrapping_add(seq) & 0xFF_FFFF)
}

/// Resolves the `deskcrew` binary to invoke, honoring `DESKCREW_BIN` (for CI universal
/// binaries like `out/deskcrew`) before falling back to Cargo's built binary.
pub fn deskcrew_bin() -> PathBuf {
    env::var_os("DESKCREW_BIN")
        .filter(|b| !b.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(option_env!("CARGO_BIN_EXE_deskcrew").unwrap_or("deskcrew")))
}

/// Resolves a helper script or asset under `tests/<name>`.
pub fn test_script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join(name)
}

/// Temporary working directory for a live test run, removed on `Drop` unless
/// `DESKCREW_KEEP_TEST_DIR` is set or [`WorkDir::keep`] is called.
pub struct WorkDir {
    path: PathBuf,
    stamp: String,
    keep: bool,
}

impl WorkDir {
    pub fn new(prefix: &str) -> Self {
        let stamp = unique_stamp();
        let path = env::temp_dir().join(format!("{prefix}-{stamp}"));
        fs::create_dir_all(&path).expect("create test work dir");
        let keep = env::var_os("DESKCREW_KEEP_TEST_DIR").is_some();
        Self { path, stamp, keep }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn stamp(&self) -> &str {
        &self.stamp
    }

    pub fn join(&self, name: impl AsRef<Path>) -> PathBuf {
        self.path.join(name)
    }

    pub fn keep(mut self) -> Self {
        self.keep = true;
        self
    }
}

impl AsRef<Path> for WorkDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if !self.keep && !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Structured pass/skip/fail tracker for live desktop suites.
#[derive(Default, Debug)]
pub struct Report {
    pub passed: usize,
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
}

impl Report {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check(&mut self, name: &str, ok: bool, detail: impl AsRef<str>) -> bool {
        let line: String = detail.as_ref().replace('\n', " | ").chars().take(150).collect();
        println!("{} {name} - {line}", if ok { "ok  " } else { "FAIL" });
        if ok {
            self.passed += 1;
        } else {
            self.failed.push(name.to_string());
        }
        ok
    }

    pub fn skip(&mut self, name: &str, reason: impl AsRef<str>) {
        let line: String = reason.as_ref().replace('\n', " | ").chars().take(150).collect();
        println!("SKIP {name} - {line}");
        self.skipped.push(name.to_string());
    }

    pub fn finish(&self) {
        if self.skipped.is_empty() {
            println!("{} passed, {} failed", self.passed, self.failed.len());
        } else {
            println!(
                "{} passed, {} skipped, {} failed",
                self.passed,
                self.skipped.len(),
                self.failed.len()
            );
        }
        assert!(self.failed.is_empty(), "failed: {:?}", self.failed);
    }
}

/// Configurable `deskcrew` CLI runner supporting binary overrides and environment tweaks.
#[derive(Clone, Debug)]
pub struct Runner {
    bin: PathBuf,
    env_set: Vec<(String, String)>,
    env_remove: Vec<String>,
}

impl Default for Runner {
    fn default() -> Self {
        Self::new()
    }
}

impl Runner {
    pub fn new() -> Self {
        Self { bin: deskcrew_bin(), env_set: Vec::new(), env_remove: Vec::new() }
    }

    pub fn with_bin(bin: impl Into<PathBuf>) -> Self {
        Self { bin: bin.into(), env_set: Vec::new(), env_remove: Vec::new() }
    }

    pub fn bin(&self) -> &Path {
        &self.bin
    }

    pub fn env(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.env_set.push((key.into(), val.into()));
        self
    }

    pub fn env_remove(mut self, key: impl Into<String>) -> Self {
        self.env_remove.push(key.into());
        self
    }

    fn apply_env(&self, cmd: &mut Command) {
        for key in &self.env_remove {
            cmd.env_remove(key);
        }
        for (key, val) in &self.env_set {
            cmd.env(key, val);
        }
    }

    pub fn command(&self, agent: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.args(["--agent", agent]).args(args);
        self.apply_env(&mut cmd);
        cmd
    }

    pub fn raw_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args);
        self.apply_env(&mut cmd);
        cmd
    }

    pub fn run(&self, agent: &str, args: &[&str]) -> (bool, String) {
        run_command(self.command(agent, args))
    }

    pub fn run_raw(&self, args: &[&str]) -> (bool, String) {
        run_command(self.raw_command(args))
    }
}

fn run_command(mut cmd: Command) -> (bool, String) {
    let output = cmd.output().expect("deskcrew runs");
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let text = match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => format!("{stdout}\n{stderr}"),
        (false, true) => stdout,
        (true, false) => stderr,
        (true, true) => String::new(),
    };
    (output.status.success(), text)
}

/// Convenience wrapper invoking [`Runner::new`] for `agent` and `args`.
pub fn dc(agent: &str, args: &[&str]) -> (bool, String) {
    Runner::new().run(agent, args)
}

/// A throwaway GUI child process that records events to a log file and is killed + reaped on `Drop`.
pub struct ThrowawayWindow {
    child: Child,
    log: PathBuf,
}

impl ThrowawayWindow {
    /// Spawns `cmd` and waits up to `timeout` for `ready_marker` to appear in `log` (stopping
    /// early if the child exits), followed by a short 200ms settle pause.
    pub fn spawn(mut cmd: Command, log: PathBuf, ready_marker: &str, timeout: Duration) -> Self {
        let child = cmd.spawn().expect("throwaway window spawns");
        let mut window = Self { child, log };
        if !ready_marker.is_empty() {
            let started = Instant::now();
            while !window.logged(ready_marker) && started.elapsed() < timeout {
                if let Ok(Some(_)) = window.child.try_wait() {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            thread::sleep(Duration::from_millis(200));
        }
        window
    }

    /// Like [`ThrowawayWindow::spawn`], redirecting the child's stdout and stderr into `log`.
    pub fn spawn_capturing_output(
        mut cmd: Command,
        log: PathBuf,
        ready_marker: &str,
        timeout: Duration,
    ) -> Self {
        let file = fs::File::create(&log).expect("create throwaway log");
        let err_file = file.try_clone().expect("clone throwaway log");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(err_file));
        Self::spawn(cmd, log, ready_marker, timeout)
    }

    /// Fallible variant of [`ThrowawayWindow::spawn`] returning an error if spawning fails,
    /// the child exits before logging `ready_marker`, or `timeout` elapses.
    pub fn try_spawn(
        mut cmd: Command,
        log: PathBuf,
        ready_marker: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        let child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        let mut window = Self { child, log };
        if !ready_marker.is_empty() {
            let started = Instant::now();
            loop {
                if window.logged(ready_marker) {
                    thread::sleep(Duration::from_millis(200));
                    return Ok(window);
                }
                if let Ok(Some(status)) = window.child.try_wait() {
                    if window.logged(ready_marker) {
                        return Ok(window);
                    }
                    return Err(format!(
                        "window exited early ({status}) before '{ready_marker}': {}",
                        window.text().trim()
                    ));
                }
                if started.elapsed() >= timeout {
                    return Err(format!(
                        "timed out after {}ms waiting for '{ready_marker}': {}",
                        timeout.as_millis(),
                        window.text().trim()
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        Ok(window)
    }

    /// Fallible variant of [`ThrowawayWindow::spawn_capturing_output`].
    pub fn try_spawn_capturing_output(
        mut cmd: Command,
        log: PathBuf,
        ready_marker: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        let file = fs::File::create(&log)
            .map_err(|e| format!("create log {}: {e}", log.display()))?;
        let err_file = file
            .try_clone()
            .map_err(|e| format!("clone log {}: {e}", log.display()))?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(err_file));
        Self::try_spawn(cmd, log, ready_marker, timeout)
    }

    pub fn log_path(&self) -> &Path {
        &self.log
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    pub fn logged(&self, wanted: &str) -> bool {
        self.text().lines().any(|line| line.contains(wanted))
    }

    pub fn count(&self, wanted: &str) -> usize {
        self.text().matches(wanted).count()
    }

    pub fn line_count(&self, wanted: &str) -> usize {
        self.text().lines().filter(|line| line.contains(wanted)).count()
    }

    pub fn wait_for(&self, wanted: &str) -> bool {
        self.wait_for_timeout(wanted, Duration::from_secs(3))
    }

    pub fn wait_for_timeout(&self, wanted: &str, timeout: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if self.logged(wanted) {
                return true;
            }
            thread::sleep(Duration::from_millis(30));
        }
        false
    }

    pub fn wait_for_count(&self, wanted: &str, at_least: usize, timeout: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if self.count(wanted) >= at_least {
                return true;
            }
            thread::sleep(Duration::from_millis(30));
        }
        false
    }

    pub fn wait_for_line_count(&self, wanted: &str, at_least: usize, timeout: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if self.line_count(wanted) >= at_least {
                return true;
            }
            thread::sleep(Duration::from_millis(30));
        }
        false
    }

    pub fn clear_log(&self) {
        let _ = fs::write(&self.log, "");
    }

    pub fn close(self) {}
}

impl Drop for ThrowawayWindow {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Extracts the element ref (e.g. `e3`) from the first line of `reply` containing `text`.
pub fn ref_of(reply: &str, text: &str) -> String {
    reply
        .lines()
        .find(|l| l.contains(text))
        .and_then(|l| l.split_whitespace().next())
        .map(|r| r.trim_start_matches(['+', '~']).to_string())
        .unwrap_or_default()
}

/// Extracts the `.png` path from a `deskcrew shot` reply.
pub fn shot_path(reply: &str) -> Option<String> {
    for line in reply.lines() {
        if let Some((prefix, rest)) = line.rsplit_once(".png") {
            let trimmed = prefix.trim();
            if !trimmed.is_empty()
                && !prefix.ends_with(char::is_whitespace)
                && (rest.is_empty() || rest.starts_with(char::is_whitespace))
            {
                return Some(format!("{trimmed}.png"));
            }
        }
    }
    None
}

/// Extracts the numeric `scale <N>` value from a `deskcrew shot` reply, if present.
pub fn shot_scale(reply: &str) -> Option<f32> {
    let (_, after) = reply.split_once("scale ")?;
    after.split_whitespace().next()?.parse().ok()
}

/// Decoded 8-bit PNG screenshot image.
pub struct Picture {
    pub pixels: Vec<u8>,
    pub line: usize,
    pub width: u32,
    pub height: u32,
    channels: usize,
}

impl Picture {
    pub fn open(path: impl AsRef<Path>) -> Self {
        Self::try_open(path).expect("shot exists")
    }

    pub fn try_open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let mut decoder = png::Decoder::new(file);
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder
            .read_info()
            .map_err(|e| format!("png header {}: {e}", path.display()))?;
        let mut pixels = vec![0; reader.output_buffer_size()];
        let info = reader
            .next_frame(&mut pixels)
            .map_err(|e| format!("png body {}: {e}", path.display()))?;
        let channels = match info.color_type {
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            png::ColorType::Grayscale => 1,
            png::ColorType::GrayscaleAlpha => 2,
            other => return Err(format!("unsupported png color type {other:?}")),
        };
        Ok(Self { pixels, line: info.line_size, width: info.width, height: info.height, channels })
    }

    pub fn rgb(&self, x: u32, y: u32) -> (u8, u8, u8) {
        let at = (y as usize) * self.line + (x as usize) * self.channels;
        match self.channels {
            3 | 4 => (self.pixels[at], self.pixels[at + 1], self.pixels[at + 2]),
            1 | 2 => {
                let v = self.pixels[at];
                (v, v, v)
            }
            _ => (0, 0, 0),
        }
    }

    pub fn find_color(&self, target: (u8, u8, u8), tolerance: u8) -> Option<(u32, u32)> {
        for y in 0..self.height {
            for x in 0..self.width {
                if color_close(self.rgb(x, y), target, tolerance) {
                    return Some((x, y));
                }
            }
        }
        None
    }

    pub fn find_color_bbox(
        &self,
        target: (u8, u8, u8),
        tolerance: u8,
    ) -> Option<(u32, u32, u32, u32)> {
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0;
        let mut max_y = 0;
        let mut found = false;
        for y in 0..self.height {
            for x in 0..self.width {
                if color_close(self.rgb(x, y), target, tolerance) {
                    found = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        found.then_some((min_x, min_y, max_x, max_y))
    }

    pub fn count_color(&self, target: (u8, u8, u8), tolerance: u8) -> usize {
        let mut count = 0;
        for y in 0..self.height {
            for x in 0..self.width {
                if color_close(self.rgb(x, y), target, tolerance) {
                    count += 1;
                }
            }
        }
        count
    }
}

pub fn color_close(a: (u8, u8, u8), b: (u8, u8, u8), tolerance: u8) -> bool {
    a.0.abs_diff(b.0) <= tolerance
        && a.1.abs_diff(b.1) <= tolerance
        && a.2.abs_diff(b.2) <= tolerance
}

pub fn picture(path: impl AsRef<Path>) -> Picture {
    Picture::open(path)
}

/// Writes an 8-bit RGB PNG filled with `rgb` (handy for clipboard image round-trip tests).
pub fn write_solid_png(
    path: impl AsRef<Path>,
    width: u32,
    height: u32,
    rgb: (u8, u8, u8),
) -> Result<(), String> {
    let path = path.as_ref();
    let file = fs::File::create(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("png header {}: {e}", path.display()))?;
    let mut data = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for _ in 0..((width as usize) * (height as usize)) {
        data.extend_from_slice(&[rgb.0, rgb.1, rgb.2]);
    }
    writer
        .write_image_data(&data)
        .map_err(|e| format!("png write {}: {e}", path.display()))
}
