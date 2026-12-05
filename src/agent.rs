//! Works out which agent is leasing a folder.

use crate::run;
use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const LIMIT: Duration = Duration::from_secs(1);

/// Program names, and the name shown for each.
const PROGRAMS: [(&str, &str); 22] = [
    ("claude", "claude"),
    ("claude-code", "claude"),
    ("codex", "codex"),
    ("cursor-agent", "cursor"),
    ("gemini", "gemini"),
    ("gemini-cli", "gemini"),
    ("antigravity", "antigravity"),
    ("agy", "antigravity"),
    ("opencode", "opencode"),
    ("copilot", "copilot"),
    ("copilot-cli", "copilot"),
    ("aider", "aider"),
    ("amp", "amp"),
    ("goose", "goose"),
    ("droid", "droid"),
    ("crush", "crush"),
    ("qwen", "qwen"),
    ("qwen-code", "qwen"),
    ("grok", "grok"),
    ("kiro-cli", "kiro"),
    ("muse", "muse"),
    ("auggie", "auggie"),
];

/// Variables that agents set for the commands they run.
const MARKERS: [(&str, &str); 7] = [
    ("CLAUDECODE", "claude"),
    ("CODEX_THREAD_ID", "codex"),
    ("CODEX_SANDBOX", "codex"),
    ("CURSOR_AGENT", "cursor"),
    ("GEMINI_CLI", "gemini"),
    ("OPENCODE", "opencode"),
    ("GOOSE_TERMINAL", "goose"),
];

/// The agent that called this process: `SUBLET_AGENT`, then the nearest agent
/// among its parents, then a variable. Parents come before variables because a
/// nested agent inherits the outer agent's variables.
pub fn detect() -> Option<String> {
    if let Some(name) = env::var("SUBLET_AGENT").ok().filter(|v| !v.is_empty()) {
        return is_valid(&name).then_some(name);
    }
    from_processes().or_else(|| from_env(|name| env::var(name).ok()))
}

pub fn is_valid(name: &str) -> bool {
    (1..=24).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn known(name: &str) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    PROGRAMS
        .iter()
        .find(|(program, _)| *program == name)
        .map(|(_, shown)| *shown)
}

fn from_env(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    let get = |name: &str| get(name).filter(|v| !v.is_empty());
    let named = get("AI_AGENT").and_then(|v| {
        // Such as `claude-code_2-1-331_agent`.
        let name = v.split(['_', '/', '@', ' ']).next().unwrap_or_default();
        match known(name) {
            Some(name) => Some(name.to_string()),
            None => is_valid(name).then(|| name.to_ascii_lowercase()),
        }
    });
    named.or_else(|| {
        MARKERS
            .iter()
            .find(|(variable, _)| get(variable).is_some())
            .map(|(_, shown)| shown.to_string())
    })
}

fn ps(args: &[&str]) -> Option<String> {
    let output = run::output(Command::new("/bin/ps").args(args), &[], LIMIT).ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn from_processes() -> Option<String> {
    let table = ps(&["-axww", "-o", "pid=,ppid=,comm="])?;
    let parent = rustix::process::getppid()?.as_raw_nonzero().get();
    nearest(&table, parent, |pid| {
        ps(&["-ww", "-o", "args=", "-p", &pid.to_string()])
    })
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// The process that macOS privacy settings hold responsible for `pid`.
    /// It is not in the SDK headers, but is part of the system library.
    fn responsibility_get_pid_responsible_for_pid(pid: i32) -> i32;
}

/// The program that macOS asks about when this process reads a disk, and its
/// process: an app, or a program such as `sshd`. None when that is sublet
/// itself, as in a scheduled run.
pub fn app() -> Option<(PathBuf, i32)> {
    let me = std::process::id() as i32;
    #[cfg(target_os = "macos")]
    // SAFETY: the function takes and returns process IDs, and touches no
    // memory of ours.
    let responsible = unsafe { responsibility_get_pid_responsible_for_pid(me) };
    #[cfg(not(target_os = "macos"))]
    let responsible = -1;
    if responsible == me {
        return None;
    }
    if responsible > 0 {
        let command = ps(&["-ww", "-o", "comm=", "-p", &responsible.to_string()])?;
        let command = command.trim();
        let path = PathBuf::from(bundle(command).unwrap_or(command));
        return path.is_absolute().then_some((path, responsible));
    }
    // Without an answer, the outermost app among the parents is the best guess.
    let table = ps(&["-axww", "-o", "pid=,ppid=,comm="])?;
    let parent = rustix::process::getppid()?.as_raw_nonzero().get();
    outermost_app(&table, parent).map(|(pid, path)| (PathBuf::from(path), pid))
}

fn outermost_app(table: &str, pid: i32) -> Option<(i32, &str)> {
    chain(table, pid)
        .into_iter()
        .rev()
        .find_map(|(pid, command)| Some((pid, bundle(command)?)))
}

/// The app that a program belongs to. An app's helpers are apps inside it.
fn bundle(command: &str) -> Option<&str> {
    let end = command.find(".app/Contents/")? + ".app".len();
    Some(&command[..end]).filter(|path| path.starts_with('/'))
}

/// Each process from `pid` up, with its command.
fn chain(table: &str, pid: i32) -> Vec<(i32, &str)> {
    let processes: HashMap<i32, (i32, &str)> = table
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(' ')?;
            let (parent, command) = rest.trim_start().split_once(' ')?;
            Some((pid.parse().ok()?, (parent.parse().ok()?, command.trim())))
        })
        .collect();
    let mut found = Vec::new();
    let mut pid = pid;
    for _ in 0..32 {
        let Some((parent, command)) = processes.get(&pid) else {
            break;
        };
        found.push((pid, *command));
        pid = *parent;
    }
    found
}

/// Walks up from `pid`. `args` gives a process's whole command line, and is
/// asked only about script runners.
fn nearest(table: &str, pid: i32, args: impl Fn(i32) -> Option<String>) -> Option<String> {
    chain(table, pid).into_iter().find_map(|(pid, command)| {
        // A login shell starts with a dash.
        let command = command.trim_start_matches('-');
        let found = match base(command) {
            "node" | "bun" | "deno" | "python" | "python3" | "Python" => {
                args(pid).and_then(|args| script(&args))
            }
            _ => by_path(command),
        };
        found.map(String::from)
    })
}

/// The agent whose script a runner was given, after the runner's own options.
fn script(args: &str) -> Option<&'static str> {
    args.split_whitespace()
        .skip(1)
        .find(|arg| !arg.starts_with('-'))
        .and_then(by_path)
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Matches a program's file name, or its package folder for names such as
/// `claude/versions/2.1.0` and `@google/gemini-cli/dist/index.js`.
fn by_path(path: &str) -> Option<&'static str> {
    let file = Path::new(base(path));
    if let Some(name) = file.to_str().and_then(known) {
        return Some(name);
    }
    if matches!(
        file.extension().and_then(|e| e.to_str()),
        Some("js" | "mjs" | "cjs" | "py")
    ) && let Some(name) = file.file_stem().and_then(|s| s.to_str()).and_then(known)
    {
        return Some(name);
    }
    let parts: Vec<_> = path.split('/').collect();
    for pair in parts.windows(2) {
        if pair[1] == "versions"
            && let Some(name) = known(pair[0])
        {
            return Some(name);
        }
    }
    let after = path.rsplit_once("/node_modules/")?.1;
    after.split('/').take(2).find_map(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "    1     0 /sbin/launchd\n   10     1 /Applications/T3 Code (Nightly).app/Contents/MacOS/T3 Code (Nightly)\n   20    10 claude\n   30    20 /bin/zsh\n   40    30 /opt/homebrew/bin/codex\n   50    40 -zsh\n   60     1 node\n   70    60 /bin/zsh\n";

    #[test]
    fn the_nearest_agent_wins() {
        let none = |_| None;
        assert_eq!(nearest(TABLE, 30, none).as_deref(), Some("claude"));
        assert_eq!(nearest(TABLE, 50, none).as_deref(), Some("codex"));
        assert_eq!(nearest(TABLE, 10, none), None);
        assert_eq!(nearest(TABLE, 99, none), None);
        assert_eq!(nearest("5 5 loop\n", 5, none), None);
    }

    #[test]
    fn the_outermost_app_is_asked() {
        assert_eq!(
            outermost_app(TABLE, 50),
            Some((10, "/Applications/T3 Code (Nightly).app"))
        );
        assert_eq!(outermost_app(TABLE, 70), None);
        let helpers = "1 0 /sbin/launchd\n\
            2 1 /Applications/Code.app/Contents/MacOS/Electron\n\
            3 2 /Applications/Code.app/Contents/Frameworks/Code Helper.app/Contents/MacOS/Code Helper\n\
            4 3 /bin/zsh\n";
        assert_eq!(
            outermost_app(helpers, 4),
            Some((2, "/Applications/Code.app"))
        );
        let looped = "5 5 /x/A.app/Contents/MacOS/A\n";
        assert_eq!(outermost_app(looped, 5), Some((5, "/x/A.app")));
    }

    #[test]
    fn script_runners_are_matched_by_script() {
        let run = |script: &'static str| {
            nearest(TABLE, 70, move |pid| {
                assert_eq!(pid, 60);
                Some(script.to_string())
            })
        };
        for (args, name) in [
            (
                "node /x/node_modules/@google/gemini-cli/dist/index.js -p hi",
                Some("gemini"),
            ),
            ("node /opt/homebrew/bin/gemini", Some("gemini")),
            ("node /x/server.js --name claude", None),
            (
                "node --no-warnings --x=4096 /opt/homebrew/bin/gemini",
                Some("gemini"),
            ),
            ("python3 -u /opt/homebrew/bin/aider", Some("aider")),
            ("node", None),
        ] {
            assert_eq!(run(args).as_deref(), name, "{args}");
        }
    }

    #[test]
    fn program_paths() {
        for (path, name) in [
            (
                "/Users/x/.local/share/claude/versions/2.1.331",
                Some("claude"),
            ),
            (
                "/Applications/Claude.app/Contents/MacOS/Claude",
                Some("claude"),
            ),
            ("/x/claude/zsh", None),
            ("/x/claudette", None),
        ] {
            assert_eq!(by_path(path), name, "{path}");
        }
    }

    #[test]
    fn variables() {
        let with = |name: &'static str, value: &'static str| {
            from_env(move |n| (n == name).then(|| value.to_string()))
        };
        assert_eq!(
            with("AI_AGENT", "claude-code_2-1-331_agent").as_deref(),
            Some("claude")
        );
        assert_eq!(with("AI_AGENT", "newbot_1").as_deref(), Some("newbot"));
        assert_eq!(with("AI_AGENT", "\u{1b}[2J"), None);
        assert_eq!(with("CODEX_THREAD_ID", "x").as_deref(), Some("codex"));
        assert_eq!(with("CLAUDECODE", ""), None);
        assert_eq!(with("HOME", "/x"), None);
    }

    #[test]
    fn names_are_short_and_plain() {
        assert!(is_valid("my-bot_1.0"));
        for bad in ["", "a b", "é", "a\n", &"x".repeat(25)] {
            assert!(!is_valid(bad));
        }
    }
}
