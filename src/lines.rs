// What an agent reads: one short line per control, and only what changed after that.
use std::collections::BTreeMap;

pub type Seen = BTreeMap<u32, String>;

/// Most change lines one reply carries before pointing at `see`.
pub const MAX_CHANGES: usize = 30;
pub const MAX_LINES: usize = 120;
const MAX_NAME: usize = 80;
const MAX_VALUE: usize = 60;
const MAX_CELL: usize = 32;
const MAX_CELLS: usize = 6;

/// Parse a strict `x,y,w,h` rectangle where every component is an `i32` and `w, h >= 1`.
pub fn parse_rect(text: &str) -> Option<(i32, i32, i32, i32)> {
    let mut parts = text.split(',').map(|p| p.trim().parse::<i32>().ok());
    let x = parts.next()??;
    let y = parts.next()??;
    let w = parts.next()??;
    let h = parts.next()??;
    if parts.next().is_some() || w < 1 || h < 1 {
        return None;
    }
    Some((x, y, w, h))
}

/// True when a standalone label (such as `"Name:"` or `"Email *"`) repeats an adjacent control's name.
pub fn same_label(label: &str, control: &str) -> bool {
    fn clean(s: &str) -> &str {
        s.trim().trim_end_matches([':', '*', ' ']).trim()
    }
    let a = clean(label);
    let b = clean(control);
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

/// One line of text, cut to length, so a long value cannot flood a reply.
pub fn clip(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{cut}...")
}

/// UIA control types, by the numbers Windows gives them.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn role(kind: i32) -> Option<&'static str> {
    Some(match kind {
        50000 | 50031 => "button",
        50001 => "calendar",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "link",
        50006 => "image",
        50007 | 50024 => "item",
        50011 => "menuitem",
        50012 => "progress",
        50013 => "radio",
        50015 => "slider",
        50016 => "spinner",
        50019 => "tab",
        50020 => "",
        50029 => "row",
        50030 => "document",
        50035 => "header",
        _ => return None,
    })
}

/// Parts of a window that never help an agent, along with everything inside them.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn skipped(kind: i32) -> bool {
    matches!(kind, 50014 | 50022 | 50027 | 50037 | 50038)
}

/// The buttons every window has. Store apps list them outside any title bar.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_window_chrome(automation_id: &str) -> bool {
    matches!(automation_id, "Minimize" | "Maximize" | "Restore" | "Close" | "TitleBar" | "SystemMenuBar" | "SystemMenuBarItem" | "view_0" | "view_1")
}

/// Rows read as one line: their plain text joins the row instead of adding lines.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_row(kind: i32) -> bool {
    matches!(kind, 50007 | 50024 | 50029)
}

/// Containers that hold rows: a list, a tree, a data grid or a table.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_list(kind: i32) -> bool {
    matches!(kind, 50008 | 50023 | 50028 | 50036)
}

/// A role for a container only worth listing because it can be acted on.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn container_role(kind: i32) -> &'static str {
    match kind {
        50008 => "list",
        50023 => "tree",
        50028 | 50036 => "table",
        50009 | 50010 => "menu",
        50018 => "tabs",
        50021 => "toolbar",
        50033 => "pane",
        _ => "group",
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parts {
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub states: Vec<&'static str>,
    pub cells: Vec<String>,
}

pub fn line(parts: &Parts) -> String {
    let mut out = parts.role.clone();
    if !parts.name.is_empty() {
        if !out.is_empty() {
            out.push(' ');
        }
        if parts.name.starts_with('#') {
            out.push_str(&parts.name);
        } else {
            out.push('"');
            out.push_str(&clip(&parts.name, MAX_NAME));
            out.push('"');
        }
    }
    if let Some(value) = &parts.value {
        out.push_str(" =");
        out.push_str(&clip(value, MAX_VALUE));
    }
    for state in &parts.states {
        out.push_str(" [");
        out.push_str(state);
        out.push(']');
    }
    for cell in parts.cells.iter().take(MAX_CELLS) {
        out.push_str(" | ");
        out.push_str(&clip(cell, MAX_CELL));
    }
    out
}

fn runs(refs: &[u32]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut at = 0;
    while at < refs.len() {
        let mut end = at;
        while end + 1 < refs.len() && refs[end + 1] == refs[end] + 1 {
            end += 1;
        }
        out.push(if end == at { format!("e{}", refs[at]) } else { format!("e{}-e{}", refs[at], refs[end]) });
        at = end + 1;
    }
    out.join(" ")
}

/// New and changed controls as whole lines, then everything gone on one line.
pub fn changes(old: &Seen, new: &Seen) -> Vec<String> {
    let mut out = Vec::new();
    for (id, text) in new {
        match old.get(id) {
            None => out.push(format!("+ e{id} {text}")),
            Some(before) if before != text => out.push(format!("~ e{id} {text}")),
            _ => {}
        }
    }
    let gone: Vec<u32> = old.keys().filter(|id| !new.contains_key(id)).copied().collect();
    if !gone.is_empty() {
        out.push(format!("- {}", runs(&gone)));
    }
    out
}

/// Changes as a reply, capped. False when some were left out, so `see` still owes them.
pub fn change_report(old: &Seen, new: &Seen) -> (Vec<String>, bool) {
    let mut lines = changes(old, new);
    if lines.len() <= MAX_CHANGES {
        return (lines, true);
    }
    let left = lines.len() - MAX_CHANGES;
    lines.truncate(MAX_CHANGES);
    lines.push(format!("... {left} more changes: see"));
    (lines, false)
}

/// One screenful of lines from `from`, with the way to the rest.
pub fn page(seen: &Seen, find: Option<&str>, from: usize) -> Vec<String> {
    let needle = find.map(str::to_lowercase);
    let matched: Vec<String> = seen
        .iter()
        .filter(|(_, text)| needle.as_ref().is_none_or(|n| text.to_lowercase().contains(n)))
        .map(|(id, text)| format!("e{id} {text}"))
        .collect();
    let total = matched.len();
    let mut out: Vec<String> = matched.into_iter().skip(from).take(MAX_LINES).collect();
    let shown_end = from.saturating_add(out.len());
    if shown_end < total {
        out.push(format!("... {} more: see --from {} or --find word", total - shown_end, from.saturating_add(MAX_LINES)));
    }
    out
}

/// Valid states accepted by `is <control> <state>`.
pub const VALID_STATES: [&str; 7] = ["on", "off", "open", "closed", "selected", "enabled", "disabled"];

/// Reject an empty or whitespace-only control target before lookup.
pub fn require_target(word: &str) -> Result<&str, String> {
    if word.trim().is_empty() {
        return Err("target cannot be empty".into());
    }
    Ok(word)
}

/// A step's route that did nothing to the window: a wait, or a control already as asked.
pub fn idle_route(route: &str) -> bool {
    matches!(route, "found" | "gone" | "waited") || route.starts_with("already ")
}

/// What a wait says when its time runs out.
pub fn wait_timed_out(text: &str, gone: bool) -> String {
    if gone { format!("timed out waiting for '{text}' to go") } else { format!("timed out waiting for '{text}'") }
}

/// Reject an empty or whitespace-only `wait` / `--expect` query.
pub fn require_wait_text(text: &str) -> Result<&str, String> {
    if text.trim().is_empty() {
        return Err("wait text cannot be empty".into());
    }
    Ok(text)
}

/// Reject an empty or whitespace-only app name for `launch`.
pub fn require_app(app: &str) -> Result<&str, String> {
    if app.trim().is_empty() {
        return Err("launch needs an app".into());
    }
    Ok(app)
}

/// Reject an empty or whitespace-only window selector.
pub fn require_window(spec: &str) -> Result<&str, String> {
    if spec.trim().is_empty() {
        return Err("window target cannot be empty".into());
    }
    Ok(spec)
}

/// Validate a state name for `is`, returning its canonical lowercase form or an error listing valid states.
pub fn parse_state(wanted: &str) -> Result<&'static str, String> {
    match wanted.to_ascii_lowercase().as_str() {
        "on" => Ok("on"),
        "off" => Ok("off"),
        "open" => Ok("open"),
        "closed" => Ok("closed"),
        "selected" => Ok("selected"),
        "enabled" => Ok("enabled"),
        "disabled" => Ok("disabled"),
        _ => Err(format!("unknown state '{wanted}': use {}", VALID_STATES.join("|"))),
    }
}

/// Evaluate `is <control> <state>` against a control's reported states.
pub fn check_state(states: &[&str], wanted: &str) -> Result<bool, String> {
    match parse_state(wanted)? {
        "enabled" => Ok(!states.contains(&"disabled")),
        canonical => Ok(states.contains(&canonical)),
    }
}

/// True when a token looks like an option flag (`--foo` or `-x`), as opposed to a bare `-`,
/// a negative number/coordinate such as `-5` or `-1920,0,800,600`, or multi-word text containing
/// whitespace such as `"-foo bar"`, `"--- divider"`, or `"-- sql comment"`.
pub fn is_flag_like(word: &str) -> bool {
    if word.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(rest) = word.strip_prefix("--") {
        !rest.is_empty()
    } else if let Some(rest) = word.strip_prefix('-') {
        rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
    } else {
        false
    }
}

/// Format an unknown-flag error, reminding the caller to put `--` before text starting with `-`,
/// and omitting the rejected token for value-bearing commands (`type`, `set`, `fill`, `clip set`,
/// `file write|append`) so passwords starting with `-` are never echoed or logged.
pub fn unknown_flag_error(rest: &[String], word: &str) -> String {
    let sensitive = match rest.first().map(String::as_str) {
        Some("type" | "set" | "fill") => true,
        Some("clip") => rest.get(1).map(String::as_str) == Some("set"),
        Some("file") => matches!(rest.get(1).map(String::as_str), Some("write" | "append")),
        _ => false,
    };
    if sensitive {
        "unknown flag (put -- before text starting with '-')".into()
    } else {
        format!("unknown flag '{word}' (put -- before text starting with '-')")
    }
}

/// Validate control targets and wait queries in a step before any step in a batch runs.
pub fn validate_step_targets(words: &[String]) -> Result<(), String> {
    let Some((verb, rest)) = words.split_first() else {
        return Err("empty step in do".into());
    };
    match (verb.as_str(), rest) {
        (
            "click" | "hover" | "clear" | "toggle" | "check" | "uncheck" | "expand" | "collapse" | "show",
            [word, ..],
        ) => {
            require_target(word)?;
        }
        ("set", [word, ..]) => {
            require_target(word)?;
        }
        ("select", [word, item]) => {
            require_target(word)?;
            if item.trim().is_empty() {
                return Err("select item cannot be empty".into());
            }
        }
        ("select", [word]) => {
            require_target(word)?;
        }
        ("type", [word, _]) => {
            require_target(word)?;
        }
        ("drag", [from, to]) => {
            require_target(from)?;
            require_target(to)?;
        }
        ("scroll", _) => {
            if let Some(at) = rest.iter().position(|w| matches!(w.to_ascii_lowercase().as_str(), "up" | "down" | "left" | "right"))
                && let Some(word) = rest[..at].first()
            {
                require_target(word)?;
            }
        }
        ("draw", [first, tail @ ..]) if !tail.is_empty() && first.trim().is_empty() => {
            require_target(first)?;
        }
        ("down", [button, target, ..])
            if matches!(button.to_ascii_lowercase().as_str(), "left" | "right" | "middle" | "back" | "forward") =>
        {
            require_target(target)?;
        }
        ("wait" | "expect", [text]) => {
            require_wait_text(text)?;
        }
        _ => {}
    }
    Ok(())
}

/// One token parsed from a `do` script, remembering whether quotes appeared in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    pub quoted: bool,
}

/// Split a `do` script into non-empty token steps, rejecting empty or separator-only scripts.
pub fn parse_do_tokens(script: &str) -> Result<Vec<Vec<Token>>, String> {
    let steps = split_step_tokens(script);
    if steps.is_empty() {
        return Err("do needs at least one step".into());
    }
    Ok(steps)
}

/// A command line's pieces, honouring quotes, for the steps of `do`.
#[allow(dead_code)]
pub fn split_steps(script: &str) -> Vec<Vec<String>> {
    split_step_tokens(script)
        .into_iter()
        .map(|step| step.into_iter().map(|tok| tok.text).collect())
        .collect()
}

/// Like `split_steps`, preserving whether each word was quoted so flag parsers never treat
/// quoted literals as option flags.
pub fn split_step_tokens(script: &str) -> Vec<Vec<Token>> {
    let mut steps = Vec::new();
    let mut step = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    let mut quoted = false;
    let mut chars = script.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            // Match Windows CommandLineToArgvW semantics: backslashes are literal unless followed
            // by the active quote, where 2n -> n backslashes + close, 2n+1 -> n backslashes + quote.
            Some(q) if c == '\\' => {
                let mut slashes = 1usize;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    slashes += 1;
                }
                if chars.peek() == Some(&q) {
                    for _ in 0..(slashes / 2) {
                        word.push('\\');
                    }
                    if slashes % 2 == 1 {
                        word.push(chars.next().unwrap());
                    }
                } else {
                    for _ in 0..slashes {
                        word.push('\\');
                    }
                }
            }
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
                quoted = true;
            }
            None if c == ';' || c == '\n' || c.is_whitespace() => {
                if started {
                    step.push(Token { text: std::mem::take(&mut word), quoted });
                    started = false;
                    quoted = false;
                }
                if (c == ';' || c == '\n') && !step.is_empty() {
                    steps.push(std::mem::take(&mut step));
                }
            }
            None => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        step.push(Token { text: word, quoted });
    }
    if !step.is_empty() {
        steps.push(step);
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_and_controls_already_as_asked_did_nothing() {
        for route in ["found", "gone", "waited", "already off", "already open"] {
            assert!(idle_route(route), "{route}");
        }
        for route in ["default", "show", "wheel", "message", "", "alreadyx"] {
            assert!(!idle_route(route), "{route}");
        }
        assert_eq!(wait_timed_out("zzz", true), "timed out waiting for 'zzz' to go");
        assert_eq!(wait_timed_out("zzz", false), "timed out waiting for 'zzz'");
    }

    fn seen(items: &[(u32, &str)]) -> Seen {
        items.iter().map(|(id, text)| (*id, text.to_string())).collect()
    }

    #[test]
    fn a_line_says_only_what_is_there() {
        let button = Parts { role: "button".into(), name: "Save".into(), ..Parts::default() };
        assert_eq!(line(&button), r#"button "Save""#);
        let text = Parts { name: "Ready".into(), ..Parts::default() };
        assert_eq!(line(&text), r#""Ready""#);
        let unnamed = Parts { role: "button".into(), name: "#closeBtn".into(), ..Parts::default() };
        assert_eq!(line(&unnamed), "button #closeBtn");
        let check = Parts { role: "checkbox".into(), name: "Wrap".into(), states: vec!["on"], ..Parts::default() };
        assert_eq!(line(&check), r#"checkbox "Wrap" [on]"#);
        let row = Parts { role: "item".into(), name: "a.txt".into(), cells: vec!["1 KB".into(), "Text".into()], ..Parts::default() };
        assert_eq!(line(&row), r#"item "a.txt" | 1 KB | Text"#);
        let field = Parts { role: "edit".into(), name: "Name".into(), value: Some("Ann".into()), ..Parts::default() };
        assert_eq!(line(&field), r#"edit "Name" =Ann"#);
    }

    #[test]
    fn long_text_is_cut_and_flattened() {
        assert_eq!(clip("a\n  b", 10), "a b");
        assert_eq!(clip("abcdef", 3), "abc...");
        assert_eq!(clip("字元對應表", 2), "字元...");
        assert!(same_label("Name:", "Name"));
        assert!(same_label("Email *", "email"));
        assert!(!same_label("Status: ready", "Status"));
        assert!(!same_label("", "Name"));
    }

    #[test]
    fn scrollbars_and_title_bars_are_left_out() {
        for kind in [50014, 50022, 50027, 50037, 50038] {
            assert!(skipped(kind));
        }
        assert!(!skipped(50000));
    }

    #[test]
    fn changes_list_additions_edits_and_removals() {
        let old = seen(&[(1, "a"), (2, "b"), (3, "c"), (4, "d"), (7, "x")]);
        let new = seen(&[(1, "a"), (2, "B"), (9, "new")]);
        assert_eq!(changes(&old, &new), ["~ e2 B", "+ e9 new", "- e3-e4 e7"]);
    }

    #[test]
    fn no_change_is_empty() {
        let same = seen(&[(1, "a")]);
        assert!(changes(&same, &same).is_empty());
    }

    #[test]
    fn a_flood_of_changes_is_capped_and_says_so() {
        let new: Seen = (0..50).map(|i| (i, "x".to_string())).collect();
        let (lines, complete) = change_report(&Seen::new(), &new);
        assert_eq!(lines.len(), MAX_CHANGES + 1);
        assert!(!complete);
        assert!(lines.last().unwrap().contains("20 more"));
    }

    #[test]
    fn pages_filter_and_point_at_the_rest() {
        let all: Seen = (0..200).map(|i| (i, format!("row {i}"))).collect();
        let first = page(&all, None, 0);
        assert_eq!(first.len(), MAX_LINES + 1);
        assert!(first.last().unwrap().contains("--from 120"));
        assert_eq!(page(&all, Some("ROW 199"), 0), ["e199 row 199"]);
        assert_eq!(page(&all, None, 180).len(), 20);
    }

    #[test]
    fn steps_split_on_semicolons_outside_quotes() {
        assert_eq!(
            split_steps(r#"click e1; set e2 "a; b" ; key enter"#),
            vec![vec!["click", "e1"], vec!["set", "e2", "a; b"], vec!["key", "enter"]]
        );
        assert_eq!(split_steps("set e1 ''"), vec![vec!["set", "e1", ""]]);
    }

    #[test]
    fn page_saturates_near_usize_max_and_steps_handle_escaped_quotes_and_windows_paths() {
        let all = seen(&[(1, "a"), (2, "b")]);
        assert!(page(&all, None, usize::MAX).is_empty());
        assert!(page(&all, None, usize::MAX - 1).is_empty());
        assert_eq!(
            split_steps(r#"set e1 "say \"hi\""; set e2 'it\'s fine'; set e3 "C:\Users\Alice\notes.txt"; set e4 "foo\\"; click e5"#),
            vec![
                vec!["set", "e1", r#"say "hi""#],
                vec!["set", "e2", "it's fine"],
                vec!["set", "e3", r#"C:\Users\Alice\notes.txt"#],
                vec!["set", "e4", r#"foo\"#],
                vec!["click", "e5"],
            ]
        );
    }

    #[test]
    fn parse_rect_rejects_malformed_or_non_positive_boxes() {
        assert_eq!(parse_rect("10, 20, 300, 400"), Some((10, 20, 300, 400)));
        assert_eq!(parse_rect("-1920, -100, 800, 600"), Some((-1920, -100, 800, 600)));
        assert_eq!(parse_rect("10,abc,20,30,40"), None);
        assert_eq!(parse_rect("10,20,30"), None);
        assert_eq!(parse_rect("10,20,30,40,50"), None);
        assert_eq!(parse_rect("10,20,0,40"), None);
        assert_eq!(parse_rect("10,20,40,-5"), None);
        assert_eq!(parse_rect(""), None);
    }

    #[test]
    fn empty_targets_wait_text_apps_and_windows_are_rejected() {
        for blank in ["", " ", "\t\n"] {
            assert!(require_target(blank).is_err());
            assert!(require_wait_text(blank).is_err());
            assert!(require_window(blank).is_err());
            assert!(require_app(blank).is_err());
        }
        assert_eq!(require_target("e3").unwrap(), "e3");
        assert_eq!(require_target("Save").unwrap(), "Save");
        assert_eq!(require_wait_text("Ready").unwrap(), "Ready");
        assert_eq!(require_window("Notepad").unwrap(), "Notepad");
        assert_eq!(require_app("chrome").unwrap(), "chrome");
    }

    #[test]
    fn state_checks_validate_known_states_and_list_valid_ones_on_error() {
        assert_eq!(check_state(&["on"], "on"), Ok(true));
        assert_eq!(check_state(&["on"], "ON"), Ok(true));
        assert_eq!(check_state(&["on"], "off"), Ok(false));
        assert_eq!(check_state(&[], "enabled"), Ok(true));
        assert_eq!(check_state(&["disabled"], "enabled"), Ok(false));
        assert_eq!(check_state(&["disabled"], "disabled"), Ok(true));
        assert_eq!(check_state(&["open"], "open"), Ok(true));
        assert_eq!(check_state(&["closed"], "closed"), Ok(true));
        assert_eq!(check_state(&["selected"], "selected"), Ok(true));

        let err = check_state(&["on"], "bogus").unwrap_err();
        assert!(err.contains("bogus"), "{err}");
        for valid in VALID_STATES {
            assert!(err.contains(valid), "missing '{valid}' in '{err}'");
        }
        assert!(parse_state("").is_err());
    }

    #[test]
    fn flag_like_detects_unknown_flags_without_breaking_negatives_minus_or_spaced_text() {
        assert!(is_flag_like("--bogus-flag"));
        assert!(is_flag_like("--foo=bar"));
        assert!(is_flag_like("-z"));
        assert!(is_flag_like("-abc"));
        assert!(is_flag_like("---"));
        assert!(!is_flag_like("--"));
        assert!(!is_flag_like("-"));
        assert!(!is_flag_like("-5"));
        assert!(!is_flag_like("-1920,0,800,600"));
        assert!(!is_flag_like("-10,20"));
        assert!(!is_flag_like("-foo bar"));
        assert!(!is_flag_like("--- divider"));
        assert!(!is_flag_like("-- sql comment"));
        assert!(!is_flag_like("-foo\tbar"));
        assert!(!is_flag_like("e3"));
        assert!(!is_flag_like(""));
    }

    #[test]
    fn unknown_flag_error_redacts_secrets_and_hints_double_dash() {
        let type_err = unknown_flag_error(&["type".into(), "e3".into()], "-Hunter2pass");
        assert!(!type_err.contains("Hunter2pass"), "{type_err}");
        assert!(type_err.contains("--"), "{type_err}");

        let set_err = unknown_flag_error(&["set".into(), "Password".into()], "--Secret99");
        assert!(!set_err.contains("Secret99"), "{set_err}");
        assert!(set_err.contains("--"), "{set_err}");

        let clip_err = unknown_flag_error(&["clip".into(), "set".into()], "-TopSecret");
        assert!(!clip_err.contains("TopSecret"), "{clip_err}");
        assert!(clip_err.contains("--"), "{clip_err}");

        let click_err = unknown_flag_error(&["click".into(), "e3".into()], "--bogus-flag");
        assert!(click_err.contains("--bogus-flag"), "{click_err}");
        assert!(click_err.contains("--"), "{click_err}");
    }

    #[test]
    fn validate_step_targets_catches_empty_targets_and_allows_valid_values() {
        let to_vec = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(validate_step_targets(&to_vec(&["click", ""])).is_err());
        assert!(validate_step_targets(&to_vec(&["hover", "  "])).is_err());
        assert!(validate_step_targets(&to_vec(&["set", "", "val"])).is_err());
        assert!(validate_step_targets(&to_vec(&["type", "", "hello"])).is_err());
        assert!(validate_step_targets(&to_vec(&["select", "", "Japan"])).is_err());
        assert!(validate_step_targets(&to_vec(&["select", "e3", ""])).is_err());
        assert!(validate_step_targets(&to_vec(&["drag", "e1", ""])).is_err());
        assert!(validate_step_targets(&to_vec(&["scroll", "", "down", "-3"])).is_err());
        assert!(validate_step_targets(&to_vec(&["draw", "", "rect 0,0 10,10"])).is_err());
        assert!(validate_step_targets(&to_vec(&["down", "left", ""])).is_err());
        assert!(validate_step_targets(&to_vec(&["wait", ""])).is_err());

        assert!(validate_step_targets(&to_vec(&["set", "e3", ""])).is_ok());
        assert!(validate_step_targets(&to_vec(&["type", "hello"])).is_ok());
        assert!(validate_step_targets(&to_vec(&["type", "e3", "hello"])).is_ok());
        assert!(validate_step_targets(&to_vec(&["scroll", "e3", "down", "-3"])).is_ok());
        assert!(validate_step_targets(&to_vec(&["scroll", "down", "-3"])).is_ok());
        assert!(validate_step_targets(&to_vec(&["key", "-"])).is_ok());
        assert!(validate_step_targets(&to_vec(&["key", "ctrl+-"])).is_ok());
        assert!(validate_step_targets(&to_vec(&["down", "shift"])).is_ok());
        assert!(validate_step_targets(&to_vec(&["draw", "rect 0,0 10,10"])).is_ok());
    }

    #[test]
    fn parse_do_tokens_tracks_quotes_and_rejects_empty_scripts() {
        for empty in ["", "   ", ";;;", " ; ; \n ; "] {
            assert!(parse_do_tokens(empty).is_err(), "expected error for {empty:?}");
        }
        let steps = parse_do_tokens("click e1; ;; type '-foo bar'; set e2 ''").unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(
            steps[0],
            vec![Token { text: "click".into(), quoted: false }, Token { text: "e1".into(), quoted: false }]
        );
        assert_eq!(
            steps[1],
            vec![Token { text: "type".into(), quoted: false }, Token { text: "-foo bar".into(), quoted: true }]
        );
        assert_eq!(
            steps[2],
            vec![
                Token { text: "set".into(), quoted: false },
                Token { text: "e2".into(), quoted: false },
                Token { text: "".into(), quoted: true },
            ]
        );
    }
}
