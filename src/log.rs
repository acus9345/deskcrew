// A record of every command agents give deskcrew, so the person can see afterwards which agent did
// what, and when. Typed text is left out, only its length is kept: it may be a password.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// The log is cut back to its newer half once it grows past this.
const KEEP_BYTES: u64 = 2_000_000;
const SHOWN_DEFAULT: usize = 30;
const REPLY_CHARS: usize = 160;

pub fn path() -> PathBuf {
    crate::shot::home().join("log.txt")
}

/// Add one command and how it went.
pub fn record(who: &str, words: &[String], ok: bool, reply: &str) {
    // A reply that is content, such as the clipboard or a file, is kept as its length only.
    let first: String = if crate::trace::reads_content(words) {
        length(reply)
    } else {
        reply.lines().next().unwrap_or("").trim().chars().take(REPLY_CHARS).collect()
    };
    let line = format!("{} {} {} {}  ->  {}\n", now(), quoted(who), if ok { "ok" } else { "failed" }, hidden(words), first);
    append_and_trim(&path(), &line, KEEP_BYTES);
}

fn append_line(file: &Path, line: &str) {
    if let Ok(mut out) = OpenOptions::new().create(true).append(true).open(file) {
        let _ = out.write_all(line.as_bytes());
    }
}

fn trim_and_append(file: &Path, text: &str, line: &str) -> std::io::Result<()> {
    // The middle, moved on to a character's start: a byte inside one cannot be cut at.
    let mut half = text.len() / 2;
    while !text.is_char_boundary(half) {
        half += 1;
    }
    let cut = text[half..].find('\n').map(|at| half + at + 1).unwrap_or(half);
    let kept = &text[cut..];
    let mut temp_name = file.as_os_str().to_os_string();
    temp_name.push(".tmp");
    let temp = PathBuf::from(temp_name);
    {
        let mut out = OpenOptions::new().write(true).create(true).truncate(true).open(&temp)?;
        if let Err(error) = out.write_all(kept.as_bytes()).and_then(|()| out.write_all(line.as_bytes())) {
            drop(out);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
    }
    if fs::rename(&temp, file).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(&temp);
    // On Windows a reader such as `deskcrew log` opens the file without delete sharing, so replace
    // it in place while holding the lock instead.
    let mut out = OpenOptions::new().write(true).create(true).truncate(true).open(file)?;
    out.write_all(kept.as_bytes())?;
    out.write_all(line.as_bytes())
}

fn append_and_trim(file: &Path, line: &str, keep_bytes: u64) {
    if let Some(folder) = file.parent() {
        let _ = fs::create_dir_all(folder);
    }
    let mut lock_name = file.as_os_str().to_os_string();
    lock_name.push(".lock");
    let lock_path = PathBuf::from(lock_name);
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).ok();
    let locked = lock.as_ref().is_some_and(|l| l.lock().is_ok());
    if locked
        && fs::metadata(file).is_ok_and(|m| m.len() > keep_bytes)
        && let Ok(text) = fs::read_to_string(file)
        && trim_and_append(file, &text, line).is_ok()
    {
        return;
    }
    append_line(file, line);
}

/// `deskcrew log [n]`: the last n commands, oldest first.
pub fn show(words: &[String]) -> String {
    let count = words.get(1).and_then(|n| n.parse().ok()).unwrap_or(SHOWN_DEFAULT);
    let Ok(text) = fs::read_to_string(path()) else { return format!("no commands logged yet ({})", path().display()) };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(count);
    let mut out = lines[start..].join("\n");
    out.push_str(&format!("\n({} of {} commands; the full log is {})", lines.len() - start, lines.len(), path().display()));
    out
}

fn quoted(word: &str) -> String {
    if word.is_empty() || word.contains(char::is_whitespace) || word.contains('"') {
        format!("\"{}\"", word.replace('"', "'"))
    } else {
        word.to_string()
    }
}

fn length(text: &str) -> String {
    format!("<{} characters>", text.chars().count())
}

/// The command as it was given, with typed text and file contents swapped for their length.
pub fn hidden(words: &[String]) -> String {
    hidden_words(words, true)
}

const FLAGS_WITH_VALUES: &[&str] = &[
    "-w", "--window", "--agent", "--session", "--with", "--button", "--hold", "--ms", "--timeout", "--expect", "--risk", "--region", "--edge", "--from", "--find", "--out",
];

const BOOL_FLAGS: &[&str] = &[
    "--real", "--mouse", "--fast", "--force", "-f", "--full", "-a", "--all", "--right", "--double", "--triple", "--middle", "--back", "--forward", "--paste", "--dry", "--marks", "--rulers",
    "--gone", "--changed", "--screen", "--front", "--cdp", "--smooth", "--fill", "--close", "--raw", "--shots", "--brief",
];

const SYSTEM_FLAGS_WITH_VALUES: &[&str] = &["--agent", "--session", "--ms", "--from"];
const SYSTEM_BOOL_FLAGS: &[&str] = &["--force", "--raw"];

fn hidden_words(words: &[String], expand_do: bool) -> String {
    // Positions of the words that are not known flags or their values.
    let mut plain = Vec::new();
    let mut skip = false;
    let mut literal = false;
    for (at, word) in words.iter().enumerate() {
        if literal {
            plain.push(at);
            continue;
        }
        if skip {
            skip = false;
            continue;
        }
        if word == "--" {
            literal = true;
            continue;
        }
        let is_file = plain.first().is_some_and(|&i| words[i] == "file");
        let (valued, bools) = if is_file {
            (SYSTEM_FLAGS_WITH_VALUES, SYSTEM_BOOL_FLAGS)
        } else {
            (FLAGS_WITH_VALUES, BOOL_FLAGS)
        };
        if valued.contains(&word.as_str()) {
            skip = true;
            continue;
        }
        if bools.contains(&word.as_str()) {
            continue;
        }
        plain.push(at);
    }
    let command = plain.first().map(|&at| words[at].as_str()).unwrap_or("");
    let secret: Vec<usize> = match command {
        // The text is the value after any target: type [control] "text", set control "value".
        "type" | "set" | "fill" if plain.len() >= 3 => plain[2..].to_vec(),
        "type" | "set" | "fill" if plain.len() == 2 => vec![plain[1]],
        "clip" if plain.get(1).is_some_and(|&at| words[at] == "set") => plain.get(2..).unwrap_or(&[]).to_vec(),
        "file" if plain.get(1).is_some_and(|&at| matches!(words[at].as_str(), "write" | "append")) => plain.get(3..).unwrap_or(&[]).to_vec(),
        _ => Vec::new(),
    };
    words
        .iter()
        .enumerate()
        .map(|(at, word)| {
            if secret.contains(&at) {
                length(word)
            } else if expand_do && command == "do" && plain.get(1) == Some(&at) {
                quoted(&hidden_steps(word))
            } else {
                quoted(word)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The steps of a `do` script, with the text of each `set` and `type` step swapped for its length.
fn hidden_steps(script: &str) -> String {
    crate::lines::split_steps(script)
        .into_iter()
        .map(|step| hidden_words(&step, false))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The time now in UTC, as 2026-11-13 09:12:05Z.
pub fn now() -> String {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Days since 1970 to a calendar date (Howard Hinnant's method).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn typed_text_is_left_out() {
        assert_eq!(hidden(&words(&["type", "e3", "hunter2", "-w", "Login"])), "type e3 <7 characters> -w Login");
        assert_eq!(hidden(&words(&["set", "Password", "hunter2"])), "set Password <7 characters>");
        assert_eq!(hidden(&words(&["clip", "set", "secret text"])), "clip set <11 characters>");
        assert_eq!(hidden(&words(&["file", "write", "/tmp/a.txt", "top secret"])), "file write /tmp/a.txt <10 characters>");
        assert_eq!(hidden(&words(&["file", "append", "/tmp/a.txt", "more secret"])), "file append /tmp/a.txt <11 characters>");
        assert_eq!(hidden(&words(&["file", "append", "/tmp/a.txt", "--", "--secret"])), "file append /tmp/a.txt -- <8 characters>");
        assert_eq!(hidden(&words(&["click", "Save", "--real"])), "click Save --real");
    }

    #[test]
    fn do_scripts_keep_their_steps_but_not_their_text() {
        let script = "set Name 'Ada Lovelace'; check 'Gift wrap'; type e3 \"pw\"; click Submit";
        assert_eq!(hidden(&words(&["do", script, "-w", "Form"])), "do \"set Name <12 characters>; check 'Gift wrap'; type e3 <2 characters>; click Submit\" -w Form");
        assert_eq!(hidden(&words(&["type", "e3", "--", "--my-secret"])), "type e3 -- <11 characters>");
        assert_eq!(hidden(&words(&["set", "e3", "--", "-p"])), "set e3 -- <2 characters>");

        let semi = hidden(&words(&["do", "set Field 'part1;SECRET_AFTER_SEMI'"]));
        assert_eq!(semi, "do \"set Field <23 characters>\"");
        assert!(!semi.contains("SECRET_AFTER_SEMI"));

        let paste = hidden(&words(&["do", "type 'SECRET_BEFORE_PASTE' --paste"]));
        assert_eq!(paste, "do \"type <19 characters> --paste\"");
        assert!(!paste.contains("SECRET_BEFORE_PASTE"));

        let target_paste = hidden(&words(&["do", "type e3 'SECRET' --paste"]));
        assert_eq!(target_paste, "do \"type e3 <6 characters> --paste\"");
        assert!(!target_paste.contains("SECRET"));
    }

    #[test]
    fn dash_prefixed_secrets_and_file_content_are_redacted() {
        let do_dashed = hidden(&words(&["do", "type e3 '--hunter3'"]));
        assert_eq!(do_dashed, "do \"type e3 <9 characters>\"");
        assert!(!do_dashed.contains("hunter3"));

        let do_short = hidden(&words(&["do", "type e3 '-x' --paste; set Password '--secret' --real; fill Token '--tok' --ms 500 --expect Done"]));
        assert_eq!(do_short, "do \"type e3 <2 characters> --paste; set Password <8 characters> --real; fill Token <5 characters> --ms 500 --expect Done\"");
        assert!(!do_short.contains("-x") && !do_short.contains("--secret") && !do_short.contains("--tok"));

        assert_eq!(hidden(&words(&["type", "e3", "--hunter3"])), "type e3 <9 characters>");
        assert_eq!(hidden(&words(&["set", "e3", "-p", "-w", "Login"])), "set e3 <2 characters> -w Login");
        assert_eq!(hidden(&words(&["clip", "set", "--clip-secret"])), "clip set <13 characters>");

        let pem_line = format!("{0}BEGIN PRIVATE KEY{0} abc", "-----");
        let pem = hidden(&words(&["file", "write", "/tmp/a.txt", &pem_line]));
        assert_eq!(pem, "file write /tmp/a.txt <31 characters>");
        assert!(!pem.contains("PRIVATE KEY"));

        let dashed_append = hidden(&words(&["file", "append", "/tmp/a.txt", "--more-secret"]));
        assert_eq!(dashed_append, "file append /tmp/a.txt <13 characters>");
        assert!(!dashed_append.contains("more-secret"));

        assert_eq!(hidden(&words(&["file", "write", "--force", "/tmp/a.txt", "--more-secret"])), "file write --force /tmp/a.txt <13 characters>");
        assert_eq!(hidden(&words(&["file", "write", "/tmp/a.txt", "--paste"])), "file write /tmp/a.txt <7 characters>");
        assert_eq!(hidden(&words(&["file", "write", "/tmp/a.txt", "--", "--force"])), "file write /tmp/a.txt -- <7 characters>");
    }

    #[test]
    fn dates_come_out_right() {
        let line = now();
        assert_eq!(line.len(), 20);
        assert!(line.starts_with("20"));
    }

    #[test]
    fn concurrent_trimming_keeps_newly_written_lines() {
        let dir = std::env::temp_dir().join(format!("deskcrew-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("log.txt");

        let seed: String = (0..80).map(|i| format!("old entry {i:04} padding text\n")).collect();
        fs::write(&file, &seed).unwrap();
        let keep_bytes = (seed.len() - 100) as u64;

        std::thread::scope(|scope| {
            for worker in 0..8 {
                let file = &file;
                scope.spawn(move || {
                    for seq in 0..4 {
                        append_and_trim(file, &format!("marker-{worker}-{seq}\n"), keep_bytes);
                    }
                });
            }
        });

        let final_text = fs::read_to_string(&file).unwrap();
        for worker in 0..8 {
            for seq in 0..4 {
                let marker = format!("marker-{worker}-{seq}");
                assert!(final_text.lines().any(|line| line == marker), "missing {marker}");
            }
        }
        assert!(final_text.len() < seed.len());
        assert!(!dir.join("log.txt.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
