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
        let who = &who().name;
        let setting = Setting::of(&self.path);
        write!(
            f,
            "macOS does not let {who} read {}. In System Settings > {}, {}. An agent's \
             sandbox can also block it",
            self.path.display(),
            setting.place(),
            setting.steps(who)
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

    fn pane(self) -> &'static str {
        match self {
            Self::Folder(..) => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"
            }
            Self::Removable | Self::AllFiles => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"
            }
        }
    }

    fn place(self) -> &'static str {
        match self {
            Self::Folder(..) => "Privacy & Security > Files & Folders",
            Self::Removable | Self::AllFiles => "Privacy & Security > Full Disk Access",
        }
    }

    fn steps(self, who: &str) -> String {
        match self {
            Self::Folder(shown, _) => format!("turn on {shown} for {who}"),
            // Files & Folders lists Removable Volumes only for an app that
            // macOS asked about before, which agents' apps often were not.
            Self::Removable | Self::AllFiles => {
                format!("add {who} with + and turn it on, then quit and reopen it")
            }
        }
    }
}

/// The name of the program macOS asks about, such as `T3 Code`.
pub fn app_name() -> &'static str {
    &who().name
}

struct Who {
    name: String,
    app: Option<PathBuf>,
}

/// The app macOS asks about, found once.
fn who() -> &'static Who {
    static WHO: OnceLock<Who> = OnceLock::new();
    WHO.get_or_init(|| match agent::app() {
        Some(app) => Who {
            name: app
                .file_name()
                .map(|name| {
                    let name = name.to_string_lossy();
                    name.strip_suffix(".app").unwrap_or(&name).to_string()
                })
                .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
                .unwrap_or_else(|| "the app you run sublet in".into()),
            app: Some(app),
        },
        // Scheduled cleanup runs on its own.
        None if service::is_scheduled_run() => Who {
            name: "sublet".into(),
            app: None,
        },
        None => Who {
            name: "the app you run sublet in".into(),
            app: None,
        },
    })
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
    writeln!(output, "macOS does not let {} read {name}.", who.name)?;
    write!(output, "Ask macOS for access now? [Y/n] ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    if answer.trim().to_ascii_lowercase().starts_with('n') {
        return Ok(false);
    }
    // macOS asks only once, so an earlier answer is cleared first. This changes
    // only this app's answer for this setting.
    if let Some(id) = who.app.as_deref().and_then(bundle_id) {
        let mut command = Command::new("/usr/bin/tccutil");
        command.args(["reset", setting.service(), &id]);
        let _ = run::output(&mut command, &[], COMMAND_LIMIT);
        writeln!(output, "Answer the macOS prompt if one appears.")?;
    }
    let target = path.to_path_buf();
    if run::limited(PROMPT_LIMIT, move || Ok(fs::read_dir(target)?)).is_ok() {
        writeln!(output, "{} can read {name} now.", who.name)?;
        return Ok(true);
    }
    let mut command = Command::new("/usr/bin/open");
    command.arg(setting.pane());
    let opened = run::output(&mut command, &[], COMMAND_LIMIT).is_ok_and(|o| o.status.success());
    let place = setting.place();
    let start = if opened {
        format!("In {place}, which is open now")
    } else {
        format!("In System Settings, under {place}")
    };
    writeln!(
        output,
        "{start}, {}. Then run `sublet space list` again.",
        setting.steps(&who.name)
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
        assert_eq!(documents.steps("T"), "turn on Documents Folder for T");
        assert_eq!(of("/Users/a/Documentsx"), Setting::AllFiles);
        assert_eq!(of("/Users/b/Desktop/x"), Setting::AllFiles);
        let relative = Setting::within(Path::new("Desktop/x"), Some(Path::new("")));
        assert_eq!(relative, Setting::AllFiles);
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
        assert!(text.ends_with("Ask macOS for access now? [Y/n] "));
    }
}
