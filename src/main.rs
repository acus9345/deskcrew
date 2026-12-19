// deskcrew - every agent gets its own cursor on the desktop.
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
compile_error!("deskcrew runs on Windows, macOS and Linux (X11) only");

#[cfg(windows)]
mod act;
#[cfg(windows)]
mod apps;
#[cfg(windows)]
mod behind;
#[cfg(windows)]
mod borrow;
mod cdp;
mod client;
#[cfg(windows)]
mod demo;
mod lines;
mod log;
#[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
mod look;
mod mcp;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
#[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
mod motion;
#[cfg(windows)]
mod overlay;
#[cfg(target_os = "macos")]
#[path = "mac/overlay.rs"]
mod overlay;
#[cfg(windows)]
mod paint;
#[cfg(windows)]
mod pen;
#[cfg(windows)]
mod pipe;
#[cfg(unix)]
#[path = "mac/pipe.rs"]
mod pipe;
#[cfg(windows)]
mod real;
#[cfg(windows)]
mod service;
// The drawing code's tests reach the overlay by this name on every system.
#[cfg(all(target_os = "linux", test))]
use linux::overlay;
#[cfg(target_os = "linux")]
use linux::service;
#[cfg(target_os = "macos")]
use mac::service;
mod setup;
mod shot;
mod system;
mod trace;
#[cfg(windows)]
mod uia;
#[cfg(windows)]
mod win;

fn main() {
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if matches!(args.first().map(String::as_str), Some("service")) {
        service::run();
        return;
    }
    if matches!(args.first().map(String::as_str), Some("mcp")) {
        mcp::serve();
        return;
    }
    let mut words = args.clone();
    let who = match client::agent(&mut words) {
        Ok(who) => who,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    };
    match words.first().map(String::as_str) {
        Some("--version" | "-V") => println!("deskcrew {}", env!("CARGO_PKG_VERSION")),
        Some("setup") => std::process::exit(setup::run()),
        #[cfg(windows)]
        Some("demo") => {
            let number = |flag: &str, default: u64| {
                words.iter().position(|a| a == flag).and_then(|i| words.get(i + 1)).and_then(|s| s.parse().ok()).unwrap_or(default)
            };
            if words.iter().any(|a| a == "--typing") {
                demo::typing();
            } else {
                demo::run(number("--seconds", 12), number("--linger", 0));
            }
        }
        Some("log") => println!("{}", log::show(&words)),
        Some("session" | "trace") => {
            let reply = if words[0] == "session" { trace::session_command(&who, &words[1..]) } else { trace::trace_command(&who, &words[1..]) };
            match reply {
                Ok(text) => println!("{text}"),
                Err(text) => {
                    println!("{text}");
                    std::process::exit(1);
                }
            }
        }
        None | Some("help" | "--help" | "-h") => println!("{}
{}
{}", service::HELP, system::HELP, trace::HELP),
        _ => {
            // Processes, files, the shell and the like need no window, so they skip the service.
            if let Some(session) = prepare_system(&who, &mut words) {
                let started = std::time::Instant::now();
                if let Some(reply) = system::handle(&words) {
                    let (ok, text) = match &reply {
                        Ok(text) => (true, text),
                        Err(text) => (false, text),
                    };
                    log::record(&who, &words, ok, text);
                    if let Some(session) = &session {
                        session.record(&who, &words, ok, text, started.elapsed(), None, None);
                    }
                    match reply {
                        Ok(text) => println!("{text}"),
                        Err(text) => {
                            println!("{text}");
                            std::process::exit(1);
                        }
                    }
                    return;
                }
            }
            // Stopping the service needs no display: with none, there is no service to stop.
            #[cfg(target_os = "linux")]
            if words.first().is_none_or(|verb| verb != "quit")
                && let Some(problem) = linux::x::display_problem()
            {
                eprintln!("{problem}");
                std::process::exit(1);
            }
            std::process::exit(client::run(args))
        }
    }
}

/// Strip `--session` before checking whether the command belongs to `system::handle`, so
/// `deskcrew --session ID run "echo hi"` skips the desktop service just like `deskcrew run ...`.
fn prepare_system(who: &str, words: &mut Vec<String>) -> Option<Option<trace::Session>> {
    let mut candidate = words.clone();
    let session = trace::session_of(who, &mut candidate);
    if system::is_command(&candidate) {
        *words = candidate;
        Some(session)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_flag_before_system_command_stays_out_of_service() {
        let mut words: Vec<String> = ["--session", "s-none", "run", "echo hi"].into_iter().map(String::from).collect();
        assert!(prepare_system("test-agent", &mut words).is_some());
        assert_eq!(words, vec!["run", "echo hi"]);
        assert_eq!(system::handle(&words).unwrap().unwrap(), "hi");

        let mut desktop: Vec<String> = ["--session", "s-none", "click", "Save"].into_iter().map(String::from).collect();
        assert!(prepare_system("test-agent", &mut desktop).is_none());
        assert_eq!(desktop, vec!["--session", "s-none", "click", "Save"]);
    }
}
