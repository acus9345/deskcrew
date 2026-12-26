// Work around the desktop rather than in a window: processes, shell commands, web pages, files,
// the registry, notifications and system settings. These run in the command itself, with no
// service, and keep replies short like the rest.
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_OUTPUT: usize = 20_000;
const MAX_LIST: usize = 300;
const MAX_FOUND: usize = 200;
const MAX_FIND_DEPTH: usize = 12;
const RUN_DEFAULT_MS: u64 = 60_000;
const RUN_MOST_MS: u64 = 600_000;
const FETCH_SECONDS: u64 = 30;
// Processes an agent must never end: the system itself, the person's desktop, and session login.
#[cfg(windows)]
const VITAL: [&str; 12] = ["system", "smss", "csrss", "wininit", "winlogon", "lsass", "services", "svchost", "dwm", "fontdrvhost", "registry", "memory compression"];
#[cfg(target_os = "macos")]
const VITAL: [&str; 12] = ["launchd", "kernel_task", "windowserver", "loginwindow", "systemuiserver", "coreservicesd", "securityd", "opendirectoryd", "configd", "logd", "notifyd", "distnoted"];
#[cfg(target_os = "linux")]
const VITAL: [&str; 12] = ["systemd", "init", "kthreadd", "xorg", "xvfb", "xwayland", "gnome-shell", "dbus-daemon", "dbus-broker", "systemd-logind", "gdm", "lightdm"];

pub const COMMANDS: [&str; 9] = ["processes", "kill", "run", "fetch", "file", "reg", "notify", "settings", "browsers"];

pub const HELP: &str = "\
Beyond windows: processes [filter]     kill pid|name [--force]     run \"command\" [--ms N]
fetch URL [--raw]     notify \"title\" \"message\"     settings [page]     reg get|list|set (Windows)
browsers on|off|status   Edge, Chrome and Brave keep drawing windows others cover (a browser policy: on and off need an administrator; ask the person first)
file list|read|write|append|find|copy|move|trash ...   write and copy refuse to overwrite without --force; trash uses the Recycle Bin
log [n]     the last n commands agents gave deskcrew, with who, when and how each went (typed text shows only its length)";

fn cut(text: &str) -> String {
    if text.chars().count() <= MAX_OUTPUT {
        return text.to_string();
    }
    let kept: String = text.chars().take(MAX_OUTPUT).collect();
    format!("{kept}\n... cut at {MAX_OUTPUT} characters")
}

/// How long output may keep coming after the command itself has ended.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// A pipe read on its own thread, so what has come can be taken without waiting for its end.
struct Collected {
    kept: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    finished: std::sync::mpsc::Receiver<()>,
}

impl Collected {
    /// What came, once the pipe ends or the deadline passes, whichever is first.
    fn take(self, deadline: Instant) -> Vec<u8> {
        let _ = self.finished.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        std::mem::take(&mut *self.kept.lock().unwrap())
    }
}

fn collect(mut pipe: impl Read + Send + 'static) -> Collected {
    let kept = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (done, finished) = std::sync::mpsc::channel();
    let into = kept.clone();
    thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(read) = pipe.read(&mut chunk) {
            if read == 0 {
                break;
            }
            into.lock().unwrap().extend_from_slice(&chunk[..read]);
        }
        let _ = done.send(());
    });
    Collected { kept, finished }
}

/// Run a command with a time limit. Output and errors come back together.
fn run_command(mut command: Command, limit: Duration, label: &str) -> Result<(String, Option<i32>), String> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("could not start {label}: {e}"))?;
    let reader = collect(child.stdout.take().ok_or("no output")?);
    let errors = collect(child.stderr.take().ok_or("no output")?);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(status);
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    // A process the command left running can keep the pipes open for ever: what came by the time
    // limit, or a moment after the command ended, is the output.
    let deadline = (started + limit).max(Instant::now() + PIPE_GRACE);
    let mut text = String::from_utf8_lossy(&reader.take(deadline)).into_owned();
    let errors = String::from_utf8_lossy(&errors.take(deadline)).into_owned();
    if !errors.trim().is_empty() {
        text.push_str(&errors);
    }
    match status {
        Some(status) => Ok((text, status.code())),
        None => Err(format!("{}stopped after {} ms", cut(text.trim_end()) + if text.trim().is_empty() { "" } else { "\n" }, limit.as_millis())),
    }
}

/// Run a command line through the shell, with a time limit. Output and errors come back together.
pub fn shell(line: &str, limit: Duration) -> Result<(String, Option<i32>), String> {
    #[cfg(windows)]
    let command = {
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", &format!("[Console]::OutputEncoding = [Text.Encoding]::UTF8; {line}")]);
        command
    };
    #[cfg(not(windows))]
    let command = {
        let mut command = Command::new(if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/sh" });
        command.args(["-c", line]);
        command
    };
    run_command(command, limit, "the shell")
}

fn run(line: &str, ms: Option<u64>) -> Result<String, String> {
    let limit = Duration::from_millis(ms.unwrap_or(RUN_DEFAULT_MS).min(RUN_MOST_MS));
    let (text, code) = shell(line, limit)?;
    let body = cut(text.trim_end());
    match code {
        Some(0) => Ok(if body.is_empty() { "ok".into() } else { body }),
        Some(code) => Err(format!("{}exit code {code}", if body.is_empty() { String::new() } else { format!("{body}\n") })),
        None => Err(format!("{body}\nended without an exit code")),
    }
}

/// A process list as `pid name` lines, with the window title where it has one.
fn processes(filter: Option<&str>) -> Result<String, String> {
    let wanted = filter.map(str::to_lowercase);
    let mut all: Vec<(u32, String)> = crate::client::processes().into_iter().map(|(pid, (_, name))| (pid, name)).collect();
    all.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    #[cfg(windows)]
    let titles: std::collections::HashMap<u32, String> = crate::win::list().into_iter().map(|w| (crate::win::content_pid(w.hwnd), w.title)).collect();
    #[cfg(target_os = "macos")]
    let titles: std::collections::HashMap<u32, String> = crate::mac::apps::list()
        .into_iter()
        .filter(|w| w.pid > 0 && !w.title.is_empty())
        .map(|w| (w.pid as u32, w.title))
        .collect();
    #[cfg(target_os = "linux")]
    let titles: std::collections::HashMap<u32, String> = {
        let mut map = std::collections::HashMap::new();
        if crate::linux::x::has_display() {
            for w in crate::linux::x::list() {
                if w.pid > 0 && !w.title.is_empty() {
                    map.entry(w.pid).or_insert(w.title);
                }
            }
        }
        if let Ok(frames) = crate::linux::atspi::windows() {
            for f in frames {
                if f.pid > 0 && !f.title.is_empty() {
                    map.entry(f.pid).or_insert(f.title);
                }
            }
        }
        map
    };
    let shown: Vec<String> = all
        .iter()
        .filter(|(pid, name)| wanted.as_ref().is_none_or(|w| name.contains(w) || titles.get(pid).is_some_and(|t| t.to_lowercase().contains(w))))
        .take(MAX_LIST)
        .map(|(pid, name)| match titles.get(pid) {
            Some(title) => format!("{pid} {name} \"{}\"", crate::lines::clip(title, 60)),
            None => format!("{pid} {name}"),
        })
        .collect();
    Ok(if shown.is_empty() { "no processes match".into() } else { shown.join("\n") })
}

/// This command and every process above it, so an agent cannot end itself or its own shell.
fn ancestors() -> Vec<u32> {
    let all = crate::client::processes();
    let mut chain = vec![std::process::id()];
    while let Some((parent, _)) = all.get(chain.last().unwrap_or(&0)) {
        if chain.contains(parent) || *parent == 0 {
            break;
        }
        chain.push(*parent);
    }
    chain
}

fn kill(target: &str, force: bool) -> Result<String, String> {
    let all = crate::client::processes();
    let wanted = target.to_lowercase();
    let wanted = wanted.strip_suffix(".exe").unwrap_or(&wanted).to_string();
    let matches: Vec<(u32, String)> = match target.parse::<u32>() {
        Ok(pid) => all.get(&pid).map(|(_, name)| vec![(pid, name.clone())]).ok_or(format!("no process {pid}"))?,
        Err(_) => all.iter().filter(|(_, (_, name))| *name == wanted).map(|(pid, (_, name))| (*pid, name.clone())).collect(),
    };
    if matches.is_empty() {
        return Err(format!("no process named '{target}'"));
    }
    let mine = ancestors();
    for (pid, name) in &matches {
        if VITAL.contains(&name.as_str()) || *pid <= 4 {
            return Err(format!("refused: {name} ({pid}) is part of the operating system"));
        }
        if mine.contains(pid) {
            return Err(format!("refused: {name} ({pid}) is running this agent"));
        }
        if (name == "explorer" || name == "finder" || name == "dock") && !force {
            return Err(format!("{name} is the person's desktop: ask them, then add --force"));
        }
    }
    if matches.len() > 1 && !force {
        return Err(format!("'{target}' matches {} processes ({}): ask the person, then add --force to end them all", matches.len(), matches.iter().map(|m| m.0.to_string()).collect::<Vec<_>>().join(", ")));
    }
    let mut ended = Vec::new();
    for (pid, name) in &matches {
        end(*pid).map_err(|why| format!("could not end {name} ({pid}): {why}"))?;
        ended.push(format!("{name} ({pid})"));
    }
    Ok(format!("ended {}", ended.join(", ")))
}

#[cfg(windows)]
fn end(pid: u32) -> Result<(), String> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess},
    };
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return Err("Windows refused (it may run as administrator)".into());
        }
        let done = TerminateProcess(handle, 1) != 0;
        CloseHandle(handle);
        if done { Ok(()) } else { Err("Windows refused".into()) }
    }
}

#[cfg(not(windows))]
fn end(pid: u32) -> Result<(), String> {
    let done = Command::new("/bin/kill").arg(pid.to_string()).status().map_err(|e| e.to_string())?;
    if done.success() { Ok(()) } else { Err("the system refused".into()) }
}

/// A web page as readable text: scripts, styles and tags dropped, entities and spacing tidied.
fn page_text(html: &str) -> String {
    // ASCII lowercasing keeps every byte where it was, so offsets found in `lower` fit `html`.
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() / 3);
    let mut at = 0;
    let bytes = html.as_bytes();
    while at < bytes.len() {
        if bytes[at] == b'<' {
            let rest = &lower[at..];
            let skip_to = ["script", "style", "noscript", "svg"]
                .iter()
                .find(|tag| rest.starts_with(&format!("<{tag}")))
                .and_then(|tag| rest.find(&format!("</{tag}>")).map(|end| at + end + tag.len() + 3));
            let end = skip_to.unwrap_or_else(|| rest.find('>').map_or(bytes.len(), |end| at + end + 1));
            let tag = &lower[at..end.min(lower.len())];
            if ["<p", "<br", "<div", "<li", "<tr", "<h1", "<h2", "<h3", "<h4", "</p", "</div", "</li", "</h"].iter().any(|t| tag.starts_with(t)) {
                out.push('\n');
            } else {
                out.push(' ');
            }
            at = end;
            continue;
        }
        let next = html[at..].find('<').map_or(html.len(), |n| at + n);
        out.push_str(&html[at..next]);
        at = next;
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'");
    let mut lines: Vec<String> = Vec::new();
    for line in decoded.lines() {
        let flat = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !flat.is_empty() && lines.last() != Some(&flat) {
            lines.push(flat);
        }
    }
    lines.join("\n")
}

#[cfg(any(not(windows), test))]
fn unix_fetch_command(url: &str) -> Command {
    let curl = if Path::new("/usr/bin/curl").exists() { "/usr/bin/curl" } else { "curl" };
    let mut command = Command::new(curl);
    command.args(["-sSL", "--max-time", &FETCH_SECONDS.to_string(), "--"]).arg(url);
    command
}

#[cfg(any(windows, test))]
fn windows_fetch_command(url: &str) -> Command {
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &format!(
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; $ProgressPreference = 'SilentlyContinue'; (Invoke-WebRequest -UseBasicParsing -TimeoutSec {FETCH_SECONDS} -Uri $env:DESKCREW_FETCH_URL).Content"
        ),
    ]);
    command.env("DESKCREW_FETCH_URL", url);
    command
}

fn fetch(url: &str, raw: bool) -> Result<String, String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("fetch takes an http:// or https:// address".into());
    }
    #[cfg(windows)]
    let (command, label) = (windows_fetch_command(url), "powershell.exe");
    #[cfg(not(windows))]
    let (command, label) = (unix_fetch_command(url), "curl");
    let (body, code) = run_command(command, Duration::from_secs(FETCH_SECONDS + 5), label)?;
    if code != Some(0) {
        return Err(format!("could not fetch {url}: {}", crate::lines::clip(body.trim(), 300)));
    }
    let text = if raw { body.trim().to_string() } else { page_text(&body) };
    Ok(cut(text.trim()))
}

fn size_text(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.1} KB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

/// Whether a lower-case file name fits what `file find` was given: a pattern with `*` or `?`
/// matches the whole name, anything else any part of it.
fn name_fits(name: &str, wanted: &str) -> bool {
    if !wanted.contains(['*', '?']) {
        return name.contains(wanted);
    }
    let (name, pattern): (Vec<char>, Vec<char>) = (name.chars().collect(), wanted.chars().collect());
    // The classic wildcard walk: on a mismatch, let the last `*` take one more letter.
    let (mut at, mut want, mut star, mut taken) = (0, 0, None, 0);
    while at < name.len() {
        match pattern.get(want) {
            Some('*') => {
                star = Some(want);
                taken = at;
                want += 1;
            }
            Some(&letter) if letter == '?' || letter == name[at] => {
                at += 1;
                want += 1;
            }
            _ => match star {
                Some(from) => {
                    want = from + 1;
                    taken += 1;
                    at = taken;
                }
                None => return false,
            },
        }
    }
    pattern[want..].iter().all(|c| *c == '*')
}

/// A file's text: UTF-8 or UTF-16 by its byte order mark, UTF-8, UTF-16 without a mark, and
/// otherwise the system's own code page on Windows. None for a file that is not text.
fn file_text(bytes: &[u8]) -> Option<String> {
    let utf16 = |bytes: &[u8], big: bool| {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|pair| if big { u16::from_be_bytes(*pair) } else { u16::from_le_bytes(*pair) }).collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return Some(String::from_utf8_lossy(rest).into_owned());
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return Some(utf16(rest, false));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return Some(utf16(rest, true));
    }
    let head = &bytes[..bytes.len().min(4096)];
    if head.contains(&0) {
        // Plain text in UTF-16 without a mark has a zero beside nearly every Latin letter.
        let zeros = |odd: usize| head.iter().skip(odd).step_by(2).filter(|b| **b == 0).count();
        let (half, paired) = (head.len() / 2, bytes.len().is_multiple_of(2));
        let guess = match (zeros(0), zeros(1)) {
            (even, odd) if paired && odd * 10 >= half * 4 && even * 10 < half => Some(utf16(bytes, false)),
            (even, odd) if paired && even * 10 >= half * 4 && odd * 10 < half => Some(utf16(bytes, true)),
            _ => None,
        };
        // Numbers stored two bytes at a time look the same: text has few control characters.
        return guess.filter(|text| reads_as_text(text));
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_string()),
        Err(_) => Some(system_code_page(bytes)),
    }
}

/// Whether decoded text looks like writing: at most one in twenty of its characters is a control
/// character other than a tab or line break, or a letter that could not be decoded.
fn reads_as_text(text: &str) -> bool {
    let odd = text.chars().filter(|c| (c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\x0c')) || *c == '\u{FFFD}').count();
    odd * 20 <= text.chars().count()
}

/// Text in the code page Windows uses for programs that are not Unicode, such as GBK on a Chinese
/// system. Elsewhere, UTF-8 with the bytes that do not fit replaced.
#[cfg(windows)]
fn system_code_page(bytes: &[u8]) -> String {
    use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
    let Ok(length) = i32::try_from(bytes.len()) else { return String::from_utf8_lossy(bytes).into_owned() };
    unsafe {
        let needed = MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), length, std::ptr::null_mut(), 0);
        if needed <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), length, wide.as_mut_ptr(), needed);
        String::from_utf16_lossy(&wide[..written.max(0) as usize])
    }
}

#[cfg(not(windows))]
fn system_code_page(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn find(root: &Path, wanted: &str, depth: usize, found: &mut Vec<String>) {
    if depth > MAX_FIND_DEPTH || found.len() >= MAX_FOUND {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name_fits(&name, wanted) {
            found.push(path.display().to_string());
            if found.len() >= MAX_FOUND {
                return;
            }
        }
        if entry.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()) {
            find(&path, wanted, depth + 1, found);
        }
    }
}

fn file(words: &[String], force: bool, from: usize) -> Result<String, String> {
    let usage = "file list|read|write|append|find|copy|move|trash ...";
    let (verb, rest) = words.split_first().ok_or(usage)?;
    let path = |at: usize| rest.get(at).map(PathBuf::from).ok_or(format!("file {verb} needs a path"));
    match verb.as_str() {
        "list" => {
            let folder = path(0).unwrap_or_else(|_| PathBuf::from("."));
            let mut entries: Vec<_> = fs::read_dir(&folder).map_err(|e| format!("{}: {e}", folder.display()))?.flatten().collect();
            entries.sort_by_key(|e| (!e.file_type().is_ok_and(|t| t.is_dir()), e.file_name()));
            let total = entries.len();
            let mut out: Vec<String> = entries
                .iter()
                .take(MAX_LIST)
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    match e.metadata() {
                        Ok(m) if m.is_dir() => format!("{name}/"),
                        Ok(m) => format!("{name}  {}", size_text(m.len())),
                        Err(_) => name,
                    }
                })
                .collect();
            if total > MAX_LIST {
                out.push(format!("... {} more", total - MAX_LIST));
            }
            Ok(if out.is_empty() { "empty".into() } else { out.join("\n") })
        }
        "read" => {
            let file = path(0)?;
            if file.is_dir() {
                return Err(format!("{} is a folder: file list shows what is in it", file.display()));
            }
            let bytes = fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            let text = file_text(&bytes).ok_or_else(|| format!("{} is not text ({})", file.display(), size_text(bytes.len() as u64)))?;
            let body: Vec<&str> = text.lines().skip(from).collect();
            Ok(cut(&body.join("\n")))
        }
        "write" | "append" => {
            let file = path(0)?;
            let text = rest.get(1).ok_or(format!("file {verb} needs a path and the text"))?;
            if verb == "write" && file.exists() && !force {
                return Err(format!("{} already exists: add --force to replace it, or use file append", file.display()));
            }
            let failed = |e: std::io::Error| format!("could not {verb} {}: {e}", file.display());
            if let Some(folder) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(folder).map_err(|e| format!("could not make the folder {}: {e}", folder.display()))?;
            }
            if verb == "write" {
                fs::write(&file, text).map_err(failed)?;
            } else {
                use std::io::Write;
                let mut handle = fs::OpenOptions::new().create(true).append(true).open(&file).map_err(failed)?;
                handle.write_all(text.as_bytes()).map_err(failed)?;
            }
            Ok(format!("{} {}", if verb == "write" { "wrote" } else { "added to" }, file.display()))
        }
        "find" => {
            let (root, wanted) = match rest {
                [wanted] => (PathBuf::from("."), wanted),
                [root, wanted, ..] => (PathBuf::from(root), wanted),
                _ => return Err("file find [folder] name-part or pattern such as *.txt".into()),
            };
            let mut found = Vec::new();
            find(&root, &wanted.to_lowercase(), 0, &mut found);
            if found.len() >= MAX_FOUND {
                found.push(format!("... stopped at {MAX_FOUND}: narrow the folder or the name"));
            }
            Ok(if found.is_empty() { "nothing found".into() } else { found.join("\n") })
        }
        "copy" | "move" => {
            let (from_path, to) = (path(0)?, path(1)?);
            match from_path.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(format!("{} does not exist", from_path.display())),
                Err(e) => return Err(format!("{}: {e}", from_path.display())),
                Ok(_) => {}
            }
            // A path ending in a slash names a folder, which must be there.
            if rest[1].chars().last().is_some_and(std::path::is_separator) && !to.is_dir() {
                return Err(format!("the folder {} does not exist", to.display()));
            }
            let to = if to.is_dir() { to.join(from_path.file_name().ok_or("that path has no file name")?) } else { to };
            if to.symlink_metadata().is_ok() && !force {
                return Err(format!("{} already exists: add --force to replace it", to.display()));
            }
            if let Some(folder) = to.parent().filter(|p| !p.as_os_str().is_empty() && !p.is_dir()) {
                return Err(format!("the folder {} does not exist", folder.display()));
            }
            let failed = |e: std::io::Error| format!("could not {verb} {} to {}: {e}", from_path.display(), to.display());
            if verb == "copy" {
                if same_file(&from_path, &to) {
                    return Err(format!("{} and {} are the same file", from_path.display(), to.display()));
                }
                fs::copy(&from_path, &to).map_err(failed)?;
            } else {
                move_entry(&from_path, &to).map_err(failed)?;
            }
            Ok(format!("{} {} to {}", if verb == "copy" { "copied" } else { "moved" }, from_path.display(), to.display()))
        }
        "trash" => {
            let file = path(0)?;
            if file.symlink_metadata().is_err() {
                return Err(format!("{} does not exist", file.display()));
            }
            trash(&file)?;
            Ok(format!("moved {} to the {}", file.display(), if cfg!(windows) { "Recycle Bin" } else { "Trash" }))
        }
        _ => Err(usage.into()),
    }
}

fn copy_entry(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(from)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, to)?;
        }
        #[cfg(windows)]
        {
            if fs::metadata(from).is_ok_and(|m| m.is_dir()) {
                std::os::windows::fs::symlink_dir(&target, to)?;
            } else {
                std::os::windows::fs::symlink_file(&target, to)?;
            }
        }
        Ok(())
    } else if meta.is_dir() {
        fs::create_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_entry(&entry.path(), &to.join(entry.file_name()))?;
        }
        let _ = fs::set_permissions(to, meta.permissions());
        Ok(())
    } else {
        fs::copy(from, to)?;
        Ok(())
    }
}

fn remove_entry(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn temp_sibling(to: &Path) -> PathBuf {
    let parent = to.parent().unwrap_or(Path::new("."));
    let pid = std::process::id();
    for n in 0u64.. {
        let candidate = parent.join(format!(".deskcrew-move-{pid}-{n}"));
        if candidate.symlink_metadata().is_err() {
            return candidate;
        }
    }
    unreachable!()
}

fn move_across_devices(from: &Path, to: &Path) -> std::io::Result<()> {
    let tmp = temp_sibling(to);
    if let Err(err) = copy_entry(from, &tmp) {
        let _ = remove_entry(&tmp);
        return Err(err);
    }
    let existed = to.symlink_metadata().is_ok();
    if let Err(err) = fs::rename(&tmp, to) {
        if existed && remove_entry(to).is_ok() {
            if let Err(err2) = fs::rename(&tmp, to) {
                let _ = remove_entry(&tmp);
                return Err(err2);
            }
        } else {
            let _ = remove_entry(&tmp);
            return Err(err);
        }
    }
    // The original may be half deleted by now, so the copy has to stay.
    remove_entry(from).map_err(|err| {
        std::io::Error::new(err.kind(), format!("everything was copied, but not all of the original could be deleted ({err}). Check {} and delete what is left", from.display()))
    })
}

/// Whether both paths lead to one file. Copying it onto itself would empty it on Linux and macOS.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((fs::metadata(a), fs::metadata(b)), (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino()))
    }
    #[cfg(not(unix))]
    {
        matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
    }
}

/// Rename `from` to `to`, falling back to copy + remove when they live on different filesystems.
fn move_entry(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => move_across_devices(from, to),
        Err(err) => Err(err),
    }
}

/// Into the Recycle Bin, so the person can get it back.
#[cfg(windows)]
fn trash(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::{FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW, SHFileOperationW};
    let full = fs::canonicalize(path).map_err(|e| e.to_string())?;
    let text = full.display().to_string();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    // The list of paths ends with two nulls.
    let wide: Vec<u16> = text.encode_utf16().chain([0, 0]).collect();
    let mut operation: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    operation.wFunc = FO_DELETE;
    operation.pFrom = wide.as_ptr();
    operation.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT) as u16;
    match unsafe { SHFileOperationW(&mut operation) } {
        0 if operation.fAnyOperationsAborted == 0 => Ok(()),
        code => Err(format!("Windows could not move it to the Recycle Bin (code {code})")),
    }
}

#[cfg(target_os = "macos")]
fn trash(path: &Path) -> Result<(), String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or("no home folder")?;
    let bin = home.join(".Trash");
    fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    let name = path.file_name().ok_or("that path has no name")?;
    let mut target = bin.join(name);
    let mut n = 1;
    while target.symlink_metadata().is_ok() {
        target = bin.join(format!("{} {n}", name.to_string_lossy()));
        n += 1;
    }
    move_entry(path, &target).map_err(|e| e.to_string())
}

/// The registry, through Windows' own reg tool. Writing is limited to the person's own settings.
#[cfg(windows)]
fn reg(words: &[String]) -> Result<String, String> {
    let usage = "reg get KEY [name] | reg list KEY | reg set HKCU\\KEY name value";
    let (verb, rest) = words.split_first().ok_or(usage)?;
    let mut command = Command::new("reg.exe");
    match (verb.as_str(), rest) {
        ("get", [key]) | ("list", [key]) => {
            command.args(["query", key]);
        }
        ("get", [key, name]) => {
            command.args(["query", key, "/v", name]);
        }
        ("set", [key, name, value]) => {
            let upper = key.to_uppercase();
            if !(upper.starts_with("HKCU\\") || upper.starts_with("HKEY_CURRENT_USER\\")) {
                return Err("reg set only changes the person's own settings, under HKCU".into());
            }
            command.args(["add", key, "/v", name, "/t", "REG_SZ", "/d", value, "/f"]);
        }
        _ => return Err(usage.into()),
    }
    let (text, code) = run_command(command, Duration::from_secs(15), "reg.exe")?;
    let text = text.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
    match code {
        Some(0) => Ok(cut(if text.is_empty() { "ok" } else { &text })),
        _ => Err(if text.is_empty() { "the registry refused".into() } else { text }),
    }
}

/// Percent-encode a path per the freedesktop.org Trash specification (RFC 2396).
#[cfg(any(target_os = "linux", test))]
fn trashinfo_percent_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn absolute_trash_path(path: &Path) -> Result<PathBuf, String> {
    let name = path.file_name().ok_or("that path has no name")?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => fs::canonicalize(p),
        _ => std::env::current_dir().and_then(fs::canonicalize),
    };
    match parent {
        Ok(dir) => Ok(dir.join(name)),
        Err(_) => fs::canonicalize(path).map_err(|e| e.to_string()),
    }
}

#[cfg(any(target_os = "linux", test))]
fn trash_deletion_date() -> String {
    #[cfg(not(windows))]
    if let Ok(out) = Command::new("date").arg("+%Y-%m-%dT%H:%M:%S").output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !text.is_empty() {
            return text;
        }
    }
    crate::log::now().trim_end_matches('Z').replace(' ', "T")
}

#[cfg(any(target_os = "linux", test))]
fn trash_freedesktop(path: &Path, trash_dir: &Path) -> Result<(), String> {
    let (files, info) = (trash_dir.join("files"), trash_dir.join("info"));
    fs::create_dir_all(&files).and_then(|_| fs::create_dir_all(&info)).map_err(|e| e.to_string())?;
    let name = path.file_name().ok_or("that path has no name")?.to_string_lossy().into_owned();
    let full = absolute_trash_path(path)?;
    #[cfg(unix)]
    let encoded = {
        use std::os::unix::ffi::OsStrExt;
        trashinfo_percent_encode(full.as_os_str().as_bytes())
    };
    #[cfg(not(unix))]
    let encoded = trashinfo_percent_encode(full.to_string_lossy().as_bytes());
    let mut kept = name.clone();
    let mut n = 1;
    while files.join(&kept).symlink_metadata().is_ok() || info.join(format!("{kept}.trashinfo")).symlink_metadata().is_ok() {
        kept = format!("{name}.{n}");
        n += 1;
    }
    let dest = files.join(&kept);
    move_entry(path, &dest).map_err(|e| format!("could not move it to the trash: {e}"))?;
    let when = trash_deletion_date();
    let info_path = info.join(format!("{kept}.trashinfo"));
    let body = format!("[Trash Info]\nPath={encoded}\nDeletionDate={when}\n");
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&info_path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, body.as_bytes()));
    if let Err(err) = written {
        let _ = fs::remove_file(&info_path);
        let _ = move_entry(&dest, path);
        return Err(err.to_string());
    }
    Ok(())
}

/// The desktop's own trash, as the freedesktop.org spec lays it out, so a file manager can restore it.
#[cfg(target_os = "linux")]
fn trash(path: &Path) -> Result<(), String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or("no home folder")?;
    let data = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".local").join("share"));
    trash_freedesktop(path, &data.join("Trash"))
}

/// Let Edge, Chrome and Brave keep drawing a window that other windows cover, through their own
/// WindowOcclusionEnabled policy. A covered window then takes clicks, keys and accessibility like
/// any other, with no trick needed, and the browsers apply it while running. Windows lets only an
/// administrator write browser policies, even the person's own, so `on` and `off` write the
/// machine's and need a terminal opened as administrator; `status` reads both. `off` removes only
/// this value, and the policy key too if nothing else is in it.
#[cfg(windows)]
fn browsers(words: &[String]) -> Result<String, String> {
    let usage = "browsers on|off|status";
    let verb = match words {
        [verb] if matches!(verb.as_str(), "on" | "off" | "status") => verb.as_str(),
        _ => return Err(usage.into()),
    };
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $browsers = @(@('Edge', 'Microsoft\\Edge', 'msedge.exe'), @('Chrome', 'Google\\Chrome', 'chrome.exe'), @('Brave', 'BraveSoftware\\Brave', 'brave.exe')); \
         $verb = '{verb}'; $said = @(); \
         $admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator); \
         if ($verb -ne 'status' -and -not $admin) {{ Write-Output 'NOT-ADMIN'; exit 3 }}; \
         $read = {{ param($key) $v = Get-ItemProperty -Path $key -Name WindowOcclusionEnabled -ErrorAction SilentlyContinue; if ($v) {{ $v.WindowOcclusionEnabled }} }}; \
         foreach ($b in $browsers) {{ \
           $name, $sub, $exe = $b; \
           $machineKey = \"HKLM:\\SOFTWARE\\Policies\\$sub\"; $userKey = \"HKCU:\\SOFTWARE\\Policies\\$sub\"; \
           $installed = (Test-Path \"HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\$exe\") -or (Test-Path \"HKCU:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\$exe\"); \
           if ($verb -eq 'on' -and $installed) {{ New-Item -Path $machineKey -Force | Out-Null; New-ItemProperty -Path $machineKey -Name WindowOcclusionEnabled -Value 0 -PropertyType DWord -Force | Out-Null }} \
           if ($verb -eq 'off') {{ foreach ($key in $machineKey, $userKey) {{ if ($null -ne (& $read $key)) {{ Remove-ItemProperty -Path $key -Name WindowOcclusionEnabled; \
             $left = Get-Item -Path $key; if ($left.ValueCount -eq 0 -and $left.SubKeyCount -eq 0) {{ Remove-Item -Path $key }} }} }} }} \
           $machine = & $read $machineKey; $user = & $read $userKey; \
           $set = if ($null -ne $machine) {{ $machine }} else {{ $user }}; \
           if (-not $installed -and $null -eq $set) {{ continue }} \
           $state = if ($set -eq 0) {{ 'keeps drawing covered windows' }} else {{ 'stops drawing covered windows' }}; \
           if ($null -eq $set) {{ $state += ' (its default)' }}; \
           $said += \"${{name}}: $state\" }}; \
         if ($said.Count -eq 0) {{ 'no Edge, Chrome or Brave found' }} else {{ $said -join \"`n\" }}"
    );
    let (text, code) = shell(&script, Duration::from_secs(20))?;
    let text = text.trim().to_string();
    match (code, verb) {
        (Some(3), _) => Err(format!(
            "browsers {verb} needs an administrator: Windows lets only an administrator set browser policies. The person can run deskcrew browsers {verb} in a terminal opened as administrator"
        )),
        (Some(0), "on") => Ok(format!("{text}\nThe browsers take this while running. While a policy is set they say they are managed by an organization; browsers off takes it away.")),
        (Some(0), _) => Ok(text),
        _ => Err(format!("the registry refused: {}", crate::lines::clip(&text, 300))),
    }
}

#[cfg(not(windows))]
fn browsers(_words: &[String]) -> Result<String, String> {
    Err("browsers on|off is for Windows: on a Mac and Linux, browsers keep drawing covered windows already".into())
}

#[cfg(not(windows))]
fn reg(_words: &[String]) -> Result<String, String> {
    Err(if cfg!(target_os = "macos") { "a Mac has no registry: read settings with run \"defaults read ...\"" } else { "Linux has no registry: read settings with run \"gsettings get ...\"" }.into())
}

#[cfg(any(windows, test))]
fn windows_notify_command(title: &str, message: &str) -> Command {
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         $x = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
         $t = $x.GetElementsByTagName('text'); \
         [void]$t.Item(0).AppendChild($x.CreateTextNode($env:DESKCREW_NOTIFY_TITLE)); \
         [void]$t.Item(1).AppendChild($x.CreateTextNode($env:DESKCREW_NOTIFY_MESSAGE)); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe').Show([Windows.UI.Notifications.ToastNotification]::new($x))",
    ]);
    command.env("DESKCREW_NOTIFY_TITLE", title);
    command.env("DESKCREW_NOTIFY_MESSAGE", message);
    command
}

#[cfg(any(target_os = "macos", test))]
fn macos_notify_command(title: &str, message: &str) -> Command {
    let mut command = Command::new("/usr/bin/osascript");
    command.args([
        "-e",
        "display notification (system attribute \"DESKCREW_NOTIFY_MESSAGE\") with title (system attribute \"DESKCREW_NOTIFY_TITLE\")",
    ]);
    command.env("DESKCREW_NOTIFY_TITLE", title);
    command.env("DESKCREW_NOTIFY_MESSAGE", message);
    command
}

#[cfg(any(target_os = "linux", test))]
fn linux_notify_command(title: &str, message: &str) -> Command {
    let mut command = Command::new("notify-send");
    command.args(["--", title, message]);
    command
}

fn notify(title: &str, message: &str) -> Result<String, String> {
    #[cfg(windows)]
    let (command, label) = (windows_notify_command(title, message), "powershell.exe");
    #[cfg(target_os = "macos")]
    let (command, label) = (macos_notify_command(title, message), "osascript");
    #[cfg(target_os = "linux")]
    let (command, label) = (linux_notify_command(title, message), "notify-send");
    let (text, code) = run_command(command, Duration::from_secs(15), label)?;
    if code == Some(0) { Ok("shown".into()) } else { Err(format!("the notification was refused: {}", crate::lines::clip(text.trim(), 200))) }
}

fn clean_settings_page(page: Option<&str>) -> String {
    let filtered: String = page.unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    filtered.trim_start_matches('-').to_string()
}

#[cfg(any(target_os = "linux", test))]
fn linux_settings_command(page: Option<&str>) -> (Command, String) {
    let page = clean_settings_page(page);
    let mut command = Command::new("gnome-control-center");
    if !page.is_empty() {
        command.arg(&page);
    }
    let link = if page.is_empty() { "gnome-control-center".to_string() } else { page };
    (command, link)
}

/// A page of system settings, by its own name such as `display`, `bluetooth` or `sound`.
fn settings(page: Option<&str>) -> Result<String, String> {
    #[cfg(windows)]
    let (mut command, link) = {
        let page = clean_settings_page(page);
        let link = format!("ms-settings:{page}");
        let mut command = Command::new("explorer.exe");
        command.arg(&link);
        (command, link)
    };
    #[cfg(target_os = "macos")]
    let (mut command, link) = {
        let page = clean_settings_page(page);
        let link = if page.is_empty() { "x-apple.systempreferences:".to_string() } else { format!("x-apple.systempreferences:com.apple.{page}") };
        let mut command = Command::new("/usr/bin/open");
        command.arg(&link);
        (command, link)
    };
    #[cfg(target_os = "linux")]
    let (mut command, link) = linux_settings_command(page);
    command.spawn().map_err(|e| format!("could not open {link}: {e}"))?;
    Ok(format!("opened {link}: it takes the front, so work in it with see and click, then close it"))
}

#[derive(Default)]
struct SystemFlags {
    force: bool,
    raw: bool,
    ms: Option<u64>,
    from: usize,
    error: Option<String>,
}

fn parse_args(words: &[String]) -> (SystemFlags, Vec<String>) {
    let mut flags = SystemFlags::default();
    let mut plain = Vec::new();
    let mut at = 0;
    let mut literal = false;
    while at < words.len() {
        let word = words[at].as_str();
        if literal {
            plain.push(words[at].clone());
            at += 1;
            continue;
        }
        match word {
            "--" if at > 0 => {
                literal = true;
                at += 1;
            }
            "--force" => {
                flags.force = true;
                at += 1;
            }
            "--raw" => {
                flags.raw = true;
                at += 1;
            }
            "--ms" => {
                match words.get(at + 1).and_then(|n| n.parse::<u64>().ok()) {
                    Some(n) => flags.ms = Some(n),
                    None => {
                        flags.error.get_or_insert_with(|| "--ms needs a non-negative number of milliseconds".into());
                    }
                }
                at += if at + 1 < words.len() { 2 } else { 1 };
            }
            "--from" => {
                match words.get(at + 1).and_then(|n| n.parse::<usize>().ok()) {
                    Some(n) => flags.from = n,
                    None => {
                        flags.error.get_or_insert_with(|| "--from needs a non-negative line number".into());
                    }
                }
                at += if at + 1 < words.len() { 2 } else { 1 };
            }
            _ => {
                plain.push(words[at].clone());
                at += 1;
            }
        }
    }
    (flags, plain)
}

pub fn is_command(words: &[String]) -> bool {
    let (_, plain) = parse_args(words);
    plain.first().is_some_and(|verb| COMMANDS.contains(&verb.as_str()))
}

/// Run one of these commands, or None if the words are for the service.
pub fn handle(words: &[String]) -> Option<Result<String, String>> {
    let (flags, plain) = parse_args(words);
    let (verb, rest) = plain.split_first()?;
    if !COMMANDS.contains(&verb.as_str()) {
        return None;
    }
    if let Some(error) = flags.error {
        return Some(Err(error));
    }
    Some(match (verb.as_str(), rest) {
        ("processes", rest) => processes(rest.first().map(String::as_str)),
        ("kill", [target]) => kill(target, flags.force),
        ("run", [line]) => run(line, flags.ms),
        ("fetch", [url]) => fetch(url, flags.raw),
        ("file", rest) => file(rest, flags.force, flags.from),
        ("reg", rest) => reg(rest),
        ("browsers", rest) => browsers(rest),
        ("notify", [title, message]) => notify(title, message),
        ("notify", [message]) => notify("deskcrew", message),
        ("settings", rest) => settings(rest.first().map(String::as_str)),
        _ => Err(HELP.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_reads_as_text() {
        let html = "<html><head><style>p{}</style><script>var x=1;</script></head><body><h1>Title</h1><p>One &amp; two</p><div>Three</div></body></html>";
        assert_eq!(page_text(html), "Title\nOne & two\nThree");
    }

    #[test]
    fn a_move_or_copy_that_cannot_happen_names_the_path() {
        let folder = std::env::temp_dir().join(format!("deskcrew-move-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let from = folder.join("a.txt");
        fs::write(&from, "a").unwrap();
        let words = |list: &[&std::path::Path]| list.iter().map(|p| p.display().to_string()).collect::<Vec<_>>();
        let run = |verb: &str, to: String| file(&[verb.to_string(), from.display().to_string(), to], false, 0);
        let missing = folder.join("missing");
        for verb in ["move", "copy"] {
            let error = run(verb, missing.join("b.txt").display().to_string()).unwrap_err();
            assert!(error.contains("does not exist") && error.contains(&missing.display().to_string()), "{error}");
            let error = run(verb, format!("{}/", missing.display())).unwrap_err();
            assert!(error.contains("the folder") && error.contains("missing"), "{error}");
        }
        assert!(from.exists() && !missing.exists(), "nothing moved or made");
        let mut gone = words(&[&folder.join("nope.txt"), &folder.join("b.txt")]);
        gone.insert(0, "move".into());
        let error = file(&gone, false, 0).unwrap_err();
        assert!(error.contains("nope.txt") && error.contains("does not exist"), "{error}");
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_pattern_matches_the_whole_name_and_a_word_any_part() {
        assert!(name_fits("notes.txt", "*.txt"));
        assert!(name_fits("notes.txt", "note?.txt"));
        assert!(name_fits("notes.txt", "*"));
        assert!(name_fits("a.b.txt", "*.txt"));
        assert!(name_fits("report-2026.txt", "report*2026*"));
        assert!(!name_fits("notes.txt.bak", "*.txt"), "the whole name");
        assert!(!name_fits("notes.md", "*.txt"));
        assert!(!name_fits("note.txt", "note?.txt"), "? is one letter");
        assert!(name_fits("notes.txt", "otes"), "no wildcard: any part");
        assert!(name_fits("报告.txt", "*.txt"));
    }

    #[test]
    fn file_text_reads_marks_utf16_and_the_system_code_page() {
        let utf16 = |text: &str, big: bool| -> Vec<u8> { text.encode_utf16().flat_map(|u| if big { u.to_be_bytes() } else { u.to_le_bytes() }).collect() };
        let marked = |mark: &[u8], body: Vec<u8>| [mark.to_vec(), body].concat();
        // What PowerShell's Out-File writes: UTF-16 with its mark.
        assert_eq!(file_text(&marked(&[0xFF, 0xFE], utf16("hello 你好\r\n", false))).as_deref(), Some("hello 你好\r\n"));
        assert_eq!(file_text(&marked(&[0xFE, 0xFF], utf16("big", true))).as_deref(), Some("big"));
        assert_eq!(file_text(&marked(&[0xEF, 0xBB, 0xBF], "marked".as_bytes().to_vec())).as_deref(), Some("marked"));
        assert_eq!(file_text("plain 你好".as_bytes()).as_deref(), Some("plain 你好"));
        // UTF-16 without a mark.
        assert_eq!(file_text(&utf16("no mark here", false)).as_deref(), Some("no mark here"));
        assert_eq!(file_text(&utf16("no mark here", true)).as_deref(), Some("no mark here"));
        // A picture or program is not text.
        assert_eq!(file_text(&[0x89, b'P', b'N', b'G', 0, 0, 0, 13, 1, 2, 3, 0, 0, 7]), None);
        // Nor are small numbers stored two bytes each, as in quiet sound.
        let samples: Vec<u8> = (0u16..64).flat_map(|n| (n % 7 + 1).to_le_bytes()).collect();
        assert_eq!(file_text(&samples), None);
        // Bytes that are not UTF-8 are read in the system's own code page, never refused. These four
        // are letters in the Western, Japanese, Chinese and Korean code pages alike.
        let text = file_text(&[0xC4, 0xE3, 0xBA, 0xC3]).unwrap_or_default();
        assert!(!text.is_empty());
        #[cfg(windows)]
        if unsafe { windows_sys::Win32::Globalization::GetACP() } != 65001 {
            assert!(!text.contains('\u{FFFD}'), "read in the code page, not as broken UTF-8: {text:?}");
        }
    }

    #[test]
    fn files_are_written_once_and_trashed_not_deleted() {
        let dir = std::env::temp_dir().join(format!("deskcrew-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file_path = dir.join("a.txt").display().to_string();
        let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert!(file(&words(&["write", &file_path, "hello"]), false, 0).is_ok());
        assert!(file(&words(&["write", &file_path, "again"]), false, 0).unwrap_err().contains("--force"));
        assert!(file(&words(&["append", &file_path, " world"]), false, 0).is_ok());
        assert_eq!(file(&words(&["read", &file_path]), false, 0).unwrap(), "hello world");
        assert!(file(&words(&["find", &dir.display().to_string(), "A.T"]), false, 0).unwrap().ends_with("a.txt"));
        assert!(file(&words(&["find", &dir.display().to_string(), "*.txt"]), false, 0).unwrap().ends_with("a.txt"));
        assert_eq!(file(&words(&["find", &dir.display().to_string(), "*.md"]), false, 0).unwrap(), "nothing found");
        assert!(file(&words(&["read", &dir.display().to_string()]), false, 0).unwrap_err().contains("is a folder"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vital_and_own_processes_are_refused() {
        assert!(kill(&std::process::id().to_string(), true).unwrap_err().contains("running this agent"));
        let vital = if cfg!(windows) { "csrss" } else if cfg!(target_os = "macos") { "launchd" } else { "1" };
        assert!(kill(vital, true).unwrap_err().contains("operating system"));
    }

    #[test]
    fn other_words_go_to_the_service() {
        assert!(handle(&["click".to_string(), "e1".to_string()]).is_none());
        assert!(handle(&["run".to_string(), "echo hi".to_string()]).is_some());
    }

    #[test]
    fn fetch_commands_pass_url_without_shell_interpolation() {
        let hostile = "http://127.0.0.1:1/';echo PWNED_BY_FETCH;#";

        let unix = unix_fetch_command(hostile);
        let prog = unix.get_program().to_string_lossy();
        assert!(prog == "/usr/bin/curl" || prog == "curl", "unexpected program: {prog}");
        let args: Vec<String> = unix.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, vec!["-sSL", "--max-time", &FETCH_SECONDS.to_string(), "--", hostile]);

        let win = windows_fetch_command(hostile);
        let win_args: Vec<String> = win.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(win_args.iter().all(|a| !a.contains("PWNED_BY_FETCH")));
        let envs: Vec<(String, Option<String>)> = win.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        assert!(envs.contains(&("DESKCREW_FETCH_URL".into(), Some(hostile.into()))));
    }

    #[test]
    fn notify_commands_keep_apostrophes_and_guard_leading_dashes() {
        let title = "-urgent 'don't' \"drop\"";
        let message = "it's $(not) `injected`";

        let linux = linux_notify_command(title, message);
        assert_eq!(linux.get_program(), "notify-send");
        let linux_args: Vec<String> = linux.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(linux_args, vec!["--", title, message]);

        let mac = macos_notify_command(title, message);
        assert_eq!(mac.get_program(), "/usr/bin/osascript");
        let mac_args: Vec<String> = mac.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            mac_args,
            vec![
                "-e",
                "display notification (system attribute \"DESKCREW_NOTIFY_MESSAGE\") with title (system attribute \"DESKCREW_NOTIFY_TITLE\")",
            ]
        );
        assert!(mac_args.iter().all(|a| !a.contains(title) && !a.contains(message)));
        let mac_envs: Vec<(String, Option<String>)> = mac.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        assert!(mac_envs.contains(&("DESKCREW_NOTIFY_TITLE".into(), Some(title.into()))));
        assert!(mac_envs.contains(&("DESKCREW_NOTIFY_MESSAGE".into(), Some(message.into()))));

        let win = windows_notify_command(title, message);
        let win_args: Vec<String> = win.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(win_args.iter().all(|a| !a.contains(title) && !a.contains(message)));
        let envs: Vec<(String, Option<String>)> = win.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        assert!(envs.contains(&("DESKCREW_NOTIFY_TITLE".into(), Some(title.into()))));
        assert!(envs.contains(&("DESKCREW_NOTIFY_MESSAGE".into(), Some(message.into()))));
    }

    #[test]
    fn linux_settings_command_strips_leading_dashes() {
        assert_eq!(clean_settings_page(Some("universal-access")), "universal-access");
        assert_eq!(clean_settings_page(Some("--help")), "help");
        assert_eq!(clean_settings_page(Some(";--verbose")), "verbose");
        assert_eq!(clean_settings_page(Some("---")), "");

        let (cmd, link) = linux_settings_command(Some("--version"));
        assert_eq!(cmd.get_program(), "gnome-control-center");
        assert_eq!(link, "version");
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, vec!["version"]);
        assert!(args.iter().all(|a| !a.starts_with('-')));

        let (empty_cmd, empty_link) = linux_settings_command(Some("---"));
        assert_eq!(empty_link, "gnome-control-center");
        assert_eq!(empty_cmd.get_args().count(), 0);
    }

    #[test]
    fn double_dash_stops_flag_parsing_and_numeric_flags_are_validated() {
        let dir = std::env::temp_dir().join(format!("deskcrew-flags-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("literal.txt").display().to_string();
        let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();

        // `--force` after `--` is written as file content, not parsed as a flag.
        assert!(handle(&words(&["file", "write", &target, "--", "--force"])).unwrap().is_ok());
        assert_eq!(fs::read_to_string(&target).unwrap(), "--force");
        // Without a real `--force` before `--`, overwriting still fails.
        assert!(handle(&words(&["file", "write", &target, "--", "--force"])).unwrap().unwrap_err().contains("--force"));
        // With `--force` before `--`, overwriting works and `--raw` after `--` stays literal.
        assert!(handle(&words(&["file", "write", "--force", &target, "--", "--raw"])).unwrap().is_ok());
        assert_eq!(fs::read_to_string(&target).unwrap(), "--raw");

        let (flags, plain) = parse_args(&words(&["file", "write", &target, "--", "--ms", "-5", "--from", "abc", "--raw", "--force", "--"]));
        assert!(!flags.force && !flags.raw && flags.ms.is_none() && flags.from == 0 && flags.error.is_none());
        assert_eq!(plain, words(&["file", "write", &target, "--ms", "-5", "--from", "abc", "--raw", "--force", "--"]));

        // Invalid --ms and --from are validation errors on system commands.
        assert!(handle(&words(&["run", "echo hi", "--ms", "-5"])).unwrap().is_err());
        assert!(handle(&words(&["run", "echo hi", "--ms", "abc"])).unwrap().is_err());
        assert!(handle(&words(&["run", "echo hi", "--ms"])).unwrap().is_err());
        assert!(handle(&words(&["file", "read", &target, "--from", "-1"])).unwrap().is_err());
        assert!(handle(&words(&["file", "read", &target, "--from", "abc"])).unwrap().is_err());
        assert!(handle(&words(&["file", "read", &target, "--from"])).unwrap().is_err());

        // Non-system commands with invalid --ms still pass through to the service.
        assert!(handle(&words(&["wait", "Ready", "--ms", "abc"])).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trashinfo_percent_encoding_and_atomic_trash_work() {
        assert_eq!(
            trashinfo_percent_encode(b"/tmp/my file 100% #1?a=b\nline2.txt"),
            "/tmp/my%20file%20100%25%20%231%3Fa%3Db%0Aline2.txt"
        );
        assert_eq!(trashinfo_percent_encode("café/a-b_c.d~".as_bytes()), "caf%C3%A9/a-b_c.d~");

        let dir = std::env::temp_dir().join(format!("deskcrew-trash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src_dir = dir.join("src");
        let trash_dir = dir.join("Trash");
        fs::create_dir_all(&src_dir).unwrap();

        // Failing to trash a missing file must not leave an orphaned .trashinfo.
        let missing = src_dir.join("does not exist.txt");
        assert!(trash_freedesktop(&missing, &trash_dir).is_err());
        assert_eq!(fs::read_dir(trash_dir.join("info")).unwrap().count(), 0);

        // Trashing a file with spaces and '%' moves it and writes percent-encoded Path=.
        let special = src_dir.join("hello world 50%.txt");
        fs::write(&special, "payload").unwrap();
        trash_freedesktop(&special, &trash_dir).unwrap();
        assert!(!special.exists());
        assert_eq!(fs::read_to_string(trash_dir.join("files").join("hello world 50%.txt")).unwrap(), "payload");
        let info = fs::read_to_string(trash_dir.join("info").join("hello world 50%.txt.trashinfo")).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath="));
        assert!(info.contains("hello%20world%2050%25.txt\nDeletionDate="));
        assert!(!info.contains('\r'));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_device_move_handles_files_and_directories() {
        let dir = std::env::temp_dir().join(format!("deskcrew-xdev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tree/sub")).unwrap();

        let file_from = dir.join("a.txt");
        let file_to = dir.join("b.txt");
        fs::write(&file_from, "alpha").unwrap();
        move_across_devices(&file_from, &file_to).unwrap();
        assert!(!file_from.exists());
        assert_eq!(fs::read_to_string(&file_to).unwrap(), "alpha");

        // Replacing an existing file works.
        let file_from2 = dir.join("c.txt");
        fs::write(&file_from2, "beta").unwrap();
        move_across_devices(&file_from2, &file_to).unwrap();
        assert!(!file_from2.exists());
        assert_eq!(fs::read_to_string(&file_to).unwrap(), "beta");

        // Moving a directory tree recursively works.
        fs::write(dir.join("tree/sub/leaf.txt"), "leaf").unwrap();
        let dir_to = dir.join("moved-tree");
        move_across_devices(&dir.join("tree"), &dir_to).unwrap();
        assert!(!dir.join("tree").exists());
        assert_eq!(fs::read_to_string(dir_to.join("sub/leaf.txt")).unwrap(), "leaf");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_move_that_cannot_delete_the_original_keeps_the_copy() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("deskcrew-xdev-busy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (from, to) = (dir.join("from"), dir.join("to"));
        fs::create_dir_all(&from).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            fs::write(from.join(name), name).unwrap();
        }
        // Another program has one file open: it can be read (share 1) but not deleted.
        let busy = fs::OpenOptions::new().read(true).share_mode(1).open(from.join("c.txt")).unwrap();
        let error = move_across_devices(&from, &to).unwrap_err().to_string();
        drop(busy);
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            assert_eq!(fs::read_to_string(to.join(name)).unwrap(), name, "{name} is in the copy");
        }
        assert!(error.contains("everything was copied"), "{error}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copying_a_file_onto_itself_is_refused() {
        let dir = std::env::temp_dir().join(format!("deskcrew-self-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(&file, "alpha").unwrap();
        for to in [file.clone(), dir.join(".").join("a.txt"), dir.clone()] {
            let words = ["copy".to_string(), file.display().to_string(), to.display().to_string()];
            let error = super::file(&words, true, 0).unwrap_err();
            assert!(error.contains("same file"), "{error}");
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "alpha");
        let _ = fs::remove_dir_all(&dir);
    }
}
