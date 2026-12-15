//! macOS privacy settings that keep sublet from a disk.
//!
//! macOS asks about the app a command runs in, such as a terminal or an
//! agent's app, not about sublet. Scheduled cleanup runs on its own, so there
//! sublet itself needs access.

use crate::{agent, run, service};
use anyhow::Result;
use std::{
    env, fmt, fs,
    io::{self, BufRead, IsTerminal, Write},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::Duration,
};

/// Answering the macOS prompt can take a while.
const PROMPT_LIMIT: Duration = Duration::from_secs(120);
const COMMAND_LIMIT: Duration = Duration::from_secs(5);
/// What `errno` is when macOS privacy settings refuse.
const EPERM: i32 = 1;

/// A read that macOS privacy settings refused.
#[derive(Debug)]
pub struct Denied {
    pub path: PathBuf,
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let who = who();
        write!(
            f,
            "macOS does not let {} read {}. {}. An agent's sandbox can also block it",
            who.name,
            self.path.display(),
            advice(Setting::of(&self.path), who)
        )
    }
}

impl std::error::Error for Denied {}

/// Whether macOS privacy settings, rather than file permissions, refused.
pub fn is_denied(error: &io::Error) -> bool {
    error.raw_os_error() == Some(EPERM)
}

/// What macOS privacy settings refused in `error`, without the context.
pub fn denial(error: &anyhow::Error) -> Option<String> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<Denied>())
        .map(Denied::to_string)
}

/// Whether anything in `error` is a refusal by macOS privacy settings.
pub fn any_denied(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<Denied>() || cause.downcast_ref::<io::Error>().is_some_and(is_denied)
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Setting {
    /// External disks. Full Disk Access covers them too.
    Removable,
    /// A folder in Files & Folders, by its name there and the name `tccutil`
    /// uses.
    Folder(&'static str, &'static str),
    AllFiles,
}

/// Home folders that Files & Folders lists on their own.
const FOLDERS: [(&str, &str, &str); 3] = [
    ("Desktop", "Desktop Folder", "SystemPolicyDesktopFolder"),
    (
        "Documents",
        "Documents Folder",
        "SystemPolicyDocumentsFolder",
    ),
    (
        "Downloads",
        "Downloads Folder",
        "SystemPolicyDownloadsFolder",
    ),
];

impl Setting {
    fn of(path: &Path) -> Self {
        Self::within(path, env::var_os("HOME").map(PathBuf::from).as_deref())
    }

    fn within(path: &Path, home: Option<&Path>) -> Self {
        if path.starts_with("/Volumes") {
            return Self::Removable;
        }
        let folder = home.filter(|home| home.is_absolute()).and_then(|home| {
            FOLDERS
                .iter()
                .find(|(folder, ..)| path.starts_with(home.join(folder)))
        });
        match folder {
            Some((_, shown, service)) => Self::Folder(shown, service),
            None => Self::AllFiles,
        }
    }

    /// The name `tccutil` uses.
    fn service(self) -> &'static str {
        match self {
            Self::Removable => "SystemPolicyRemovableVolumes",
            Self::Folder(_, service) => service,
            Self::AllFiles => "SystemPolicyAllFiles",
        }
    }

    /// Full Disk Access is never asked for, so clearing it brings no prompt.
    fn can_prompt(self) -> bool {
        self != Self::AllFiles
    }

    /// The System Settings link. Apple documents this form for macOS 13 and
    /// later; the Files & Folders anchor is not documented.
    fn pane(self) -> &'static str {
        match self {
            Self::Folder(..) => {
                "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_FilesAndFolders"
            }
            // An app is listed under Removable Volumes only after macOS asked
            // about it, while Full Disk Access takes any app.
            Self::Removable | Self::AllFiles => {
                "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_AllFiles"
            }
        }
    }

    fn steps(self, who: &str) -> String {
        match self {
            Self::Folder(shown, _) => format!(
                "{PLACE} > Files & Folders, turn on {shown} for {who}, then quit and reopen it"
            ),
            // Apple lists Removable Volumes apart from Full Disk Access, and
            // does not say that one covers the other.
            Self::Removable => format!(
                "{PLACE} > Files & Folders, turn on Removable Volumes for {who} if it is listed. \
                 If not, add {who} with + under Full Disk Access and turn it on. Then quit and \
                 reopen {who}"
            ),
            Self::AllFiles => format!(
                "{PLACE} > Full Disk Access, add {who} with + and turn it on, then quit and \
                 reopen it"
            ),
        }
    }
}

const PLACE: &str = "In System Settings > Privacy & Security";

/// What to tell the person when scheduled cleanup's access to `path` timed
/// out: macOS may be showing a privacy prompt for the job, which nobody can
/// answer. `program` is the sublet file that the job runs. A program outside
/// an app is listed under Removable Volumes only after macOS asked about it,
/// so Full Disk Access is the setting that always works.
pub fn waiting(path: &Path, program: &Path) -> String {
    let setting = Setting::of(path);
    let what = match setting {
        Setting::Removable => "removable volumes".to_string(),
        Setting::Folder(shown, _) => format!("your {shown}"),
        Setting::AllFiles => path.display().to_string(),
    };
    // Elsewhere, such as on a network disk, the disk itself may not answer.
    let otherwise = match setting.can_prompt() {
        true => String::new(),
        false => format!(
            ". If sublet has Full Disk Access already, the disk that has {} may not be answering",
            path.display()
        ),
    };
    format!(
        "macOS may be waiting for you to allow sublet to use {what}. Give sublet Full Disk \
         Access: {PLACE} > Full Disk Access, add {} with + and turn it on. Do this again after \
         each upgrade of sublet, such as with brew upgrade, because macOS treats the new file as \
         a new program{otherwise}",
        program.display()
    )
}

/// What to do, starting with a restart when the program changed on disk.
fn advice(setting: Setting, who: &Who) -> String {
    let steps = setting.steps(&who.name);
    match who.updated {
        // macOS tracks a program by its signature, which an update in place
        // breaks for the copy that is running.
        true => format!(
            "{} was updated while it was running, so quit and reopen it first. If that does \
             not help: {steps}",
            who.name
        ),
        false => steps,
    }
}

/// The name of the program macOS asks about, such as `T3 Code`.
pub fn app_name() -> &'static str {
    &who().name
}

struct Who {
    name: String,
    app: Option<PathBuf>,
    /// The program changed on disk after it started.
    updated: bool,
}

/// The app macOS asks about, found once.
fn who() -> &'static Who {
    static WHO: OnceLock<Who> = OnceLock::new();
    WHO.get_or_init(|| match agent::app() {
        Some((app, pid)) => {
            let name = match app.extension().is_some_and(|e| e == "app") {
                true => app.file_stem().map(|n| n.to_string_lossy().into_owned()),
                // A program outside an app is added by its path.
                false => Some(app.display().to_string()),
            };
            Who {
                name: name
                    .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
                    .unwrap_or_else(|| "the app you run sublet in".into()),
                updated: updated_since_start(&app, pid),
                app: Some(app),
            }
        }
        // Scheduled cleanup runs on its own.
        None if service::is_scheduled_run() => Who {
            name: "sublet".into(),
            app: None,
            updated: false,
        },
        None => Who {
            name: "the app you run sublet in".into(),
            app: None,
            updated: false,
        },
    })
}

/// Whether `program` changed on disk after process `pid` started. An update
/// renames a new app folder into place or rewrites the program. Status times
/// are not used, because macOS changes them when it adds metadata.
fn updated_since_start(program: &Path, pid: i32) -> bool {
    let changed = [program.to_path_buf(), program.join("Contents/Info.plist")]
        .iter()
        .filter_map(|path| fs::metadata(path).ok())
        .map(|meta| meta.mtime())
        .max();
    let mut command = Command::new("/bin/ps");
    command.args(["-o", "etime=", "-p", &pid.to_string()]);
    let running = run::output(&mut command, &[], COMMAND_LIMIT)
        .ok()
        .and_then(|output| parse_elapsed(&String::from_utf8_lossy(&output.stdout)));
    match (changed, running) {
        (Some(changed), Some(running)) => {
            let started = crate::scan::now().saturating_sub(running) as i64;
            // Allow for a launch that writes into its own folder.
            changed > started + 60
        }
        _ => false,
    }
}

/// Seconds from `ps -o etime`, which looks like `[[dd-]hh:]mm:ss`.
fn parse_elapsed(text: &str) -> Option<u64> {
    let text = text.trim();
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let mut seconds = 0;
    let parts: Vec<_> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    for part in parts {
        seconds = seconds * 60 + part.parse::<u64>().ok()?;
    }
    Some(days * 86_400 + seconds)
}

fn bundle_id(app: &Path) -> Option<String> {
    let info = app.join("Contents/Info");
    let mut command = Command::new("/usr/bin/defaults");
    command.arg("read").arg(info).arg("CFBundleIdentifier");
    let output = run::output(&mut command, &[], COMMAND_LIMIT).ok()?;
    let id = String::from_utf8(output.stdout).ok()?.trim().to_string();
    let valid = output.status.success()
        && !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    valid.then_some(id)
}

/// Asks macOS again to let the app read `path`, when a person runs sublet in a
/// terminal. Opens System Settings when that does not work. Returns whether
/// `path` can be read now.
pub fn request(name: &str, path: &Path) -> Result<bool> {
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    if !interactive || agent::detect().is_some() {
        return Ok(false);
    }
    request_with(name, path, &mut io::stdin().lock(), &mut io::stdout())
}

fn request_with(
    name: &str,
    path: &Path,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<bool> {
    let who = who();
    let setting = Setting::of(path);
    // Clearing the answer needs the app's bundle ID.
    let id = who.app.as_deref().and_then(bundle_id);
    let ask = setting.can_prompt() && !who.updated && id.is_some();
    writeln!(output, "macOS does not let {} read {name}.", who.name)?;
    match ask {
        true => write!(output, "Ask macOS for access now? [Y/n] ")?,
        false => write!(output, "Open System Settings now? [Y/n] ")?,
    }
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    if answer.trim().to_ascii_lowercase().starts_with('n') {
        return Ok(false);
    }
    // macOS asks only once, so an earlier answer is cleared first. This changes
    // only this app's answer for this setting. Full Disk Access has no prompt.
    if let Some(id) = id.filter(|_| ask) {
        let mut command = Command::new("/usr/bin/tccutil");
        command.args(["reset", setting.service(), &id]);
        let reset = run::output(&mut command, &[], COMMAND_LIMIT).is_ok_and(|o| o.status.success());
        if reset {
            writeln!(output, "Answer the macOS prompt if one appears.")?;
            let target = path.to_path_buf();
            if run::limited(PROMPT_LIMIT, move || Ok(fs::read_dir(target)?)).is_ok() {
                writeln!(output, "{} can read {name} now.", who.name)?;
                return Ok(true);
            }
        }
    }
    let mut command = Command::new("/usr/bin/open");
    command.arg(setting.pane());
    let opened = run::output(&mut command, &[], COMMAND_LIMIT).is_ok_and(|o| o.status.success());
    if opened {
        let pane = match setting {
            Setting::Folder(..) => "Files & Folders",
            Setting::Removable | Setting::AllFiles => "Full Disk Access",
        };
        writeln!(output, "System Settings is open at {pane}.")?;
    }
    writeln!(
        output,
        "{}. Then run `sublet space list` again.",
        advice(setting, who)
    )?;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_place_has_its_setting() {
        let home = Some(Path::new("/Users/a"));
        let of = |path: &str| Setting::within(Path::new(path), home);
        assert_eq!(of("/Volumes/SSD/sublet"), Setting::Removable);
        assert_eq!(of("/Volumesx/a"), Setting::AllFiles);
        assert_eq!(of("/Users/a/sublet"), Setting::AllFiles);
        let documents = of("/Users/a/Documents/sublet");
        assert_eq!(documents.service(), "SystemPolicyDocumentsFolder");
        assert!(
            documents
                .steps("T")
                .contains("turn on Documents Folder for T, then quit")
        );
        assert!(
            of("/Volumes/A")
                .steps("T")
                .contains("Removable Volumes for T if it is listed")
        );
        assert!(!Setting::AllFiles.can_prompt() && of("/Volumes/A").can_prompt());
        let pane = of("/Volumes/A").pane();
        assert!(pane.contains("com.apple.settings.PrivacySecurity.extension?Privacy_AllFiles"));
        assert_eq!(of("/Users/a/Documentsx"), Setting::AllFiles);
        assert_eq!(of("/Users/b/Desktop/x"), Setting::AllFiles);
        let relative = Setting::within(Path::new("Desktop/x"), Some(Path::new("")));
        assert_eq!(relative, Setting::AllFiles);
    }

    #[test]
    fn a_wait_says_what_to_allow() {
        let program = Path::new("/opt/homebrew/Cellar/sublet/1.0.0/bin/sublet");
        let text = waiting(Path::new("/Volumes/SSD/sublet"), program);
        assert!(text.starts_with(crate::pending::WAITING), "{text}");
        assert!(text.contains("to use removable volumes."), "{text}");
        assert!(
            text.contains("Full Disk Access, add /opt/homebrew/Cellar/sublet/1.0.0/bin/sublet"),
            "{text}"
        );
        let text = waiting(Path::new("/srv/sublet"), program);
        assert!(text.contains("to use /srv/sublet."), "{text}");
        assert!(
            text.contains("the disk that has /srv/sublet may not be"),
            "{text}"
        );
        let text = waiting(Path::new("/Volumes/SSD/sublet"), program);
        assert!(!text.contains("may not be answering"), "{text}");
    }

    #[test]
    fn reads_elapsed_times() {
        assert_eq!(parse_elapsed(" 05:03\n"), Some(303));
        assert_eq!(parse_elapsed("01:00:00"), Some(3600));
        assert_eq!(parse_elapsed("2-00:00:01"), Some(172_801));
        for bad in ["", "5", "a:b", "1:2:3:4", "x-00:01"] {
            assert_eq!(parse_elapsed(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_updated_app_is_told_to_reopen_first() {
        let who = |updated| Who {
            name: "T".into(),
            app: None,
            updated,
        };
        let text = advice(Setting::AllFiles, &who(true));
        assert!(text.starts_with("T was updated while it was running, so quit and reopen it"));
        assert!(text.contains("If that does not help: In System Settings"));
        assert!(advice(Setting::AllFiles, &who(false)).starts_with("In System Settings"));
    }

    #[test]
    fn only_privacy_refusals_count() {
        assert!(is_denied(&io::Error::from_raw_os_error(EPERM)));
        // EACCES comes from the folder's own permissions.
        assert!(!is_denied(&io::Error::from_raw_os_error(13)));
        let error = anyhow::Error::new(io::Error::from_raw_os_error(EPERM)).context("read x");
        assert!(any_denied(&error));
        let error = anyhow::Error::new(Denied {
            path: "/Volumes/A".into(),
        })
        .context("x");
        assert!(any_denied(&error));
        assert!(!any_denied(&anyhow::anyhow!("other")));
    }

    #[test]
    fn no_changes_without_a_yes() {
        let dir = tempfile::tempdir().unwrap();
        let mut output = Vec::new();
        let asked = request_with("ssd", dir.path(), &mut &b"n\n"[..], &mut output).unwrap();
        assert!(!asked);
        let text = String::from_utf8(output).unwrap();
        assert!(text.starts_with("macOS does not let ") && text.contains(" read ssd.\n"));
        assert!(text.ends_with("now? [Y/n] "));
    }
}
