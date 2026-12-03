//! The rule for agents, and offering to install it.

use crate::{
    store::{self, write_atomic},
    text,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env, fs,
    io::{self, BufRead, IsTerminal, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub const RULE: &str = include_str!("rule.md");
const START: &str = "<!-- sublet:start -->";
const END: &str = "<!-- sublet:end -->";

pub fn skill() -> String {
    format!(
        "---\nname: sublet\ndescription: Lease a disposable folder before creating build output, \
         test data, scratch databases, datasets, caches or temporary files. Worktrees are only \
         for code.\n---\n\n{RULE}"
    )
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Rule,
    Skill,
}

#[derive(Debug)]
pub struct Target {
    pub kind: Kind,
    pub path: PathBuf,
}

/// The agent files for this user and project. Instruction files that are one
/// file through links are listed once.
pub fn targets(home: &Path, project: &Path) -> Vec<Target> {
    let mut found: Vec<Target> = Vec::new();
    let mut seen = Vec::new();
    let rules = [
        (home.join(".claude/CLAUDE.md"), true),
        (home.join(".codex/AGENTS.md"), true),
        (project.join("CLAUDE.md"), false),
        (project.join("AGENTS.md"), false),
    ];
    for (path, is_user) in rules {
        // A missing project file is not offered, so setup never adds one.
        let offered = path.exists() || (is_user && path.parent().is_some_and(Path::is_dir));
        let real = path.canonicalize().unwrap_or_else(|_| path.clone());
        if offered && !seen.contains(&real) {
            seen.push(real);
            found.push(Target {
                kind: Kind::Rule,
                path,
            });
        }
    }
    for base in [
        home.join(".claude"),
        home.join(".agents"),
        project.join(".claude"),
        project.join(".agents"),
    ] {
        let path = base.join("skills/sublet/SKILL.md");
        if base.is_dir() && !found.iter().any(|target| target.path == path) {
            found.push(Target {
                kind: Kind::Skill,
                path,
            });
        }
    }
    found
}

/// Where the block starts and ends, if present.
fn find_block(contents: &str) -> Result<Option<(usize, usize)>> {
    let starts: Vec<_> = contents.match_indices(START).collect();
    let ends: Vec<_> = contents.match_indices(END).collect();
    match (&starts[..], &ends[..]) {
        ([], []) => Ok(None),
        ([(start, _)], [(end, _)]) if start < end => Ok(Some((*start, end + END.len()))),
        _ => bail!("the sublet markers are damaged; fix or remove them by hand"),
    }
}

fn with_block(contents: &str) -> Result<String> {
    let block = format!("{START}\n{RULE}{END}");
    Ok(match find_block(contents)? {
        Some((start, end)) => format!("{}{block}{}", &contents[..start], &contents[end..]),
        None if contents.is_empty() => format!("{block}\n"),
        None => format!("{contents}\n{block}\n"),
    })
}

fn without_block(contents: &str) -> Result<Option<String>> {
    let Some((start, end)) = find_block(contents)? else {
        return Ok(None);
    };
    let before = &contents[..start];
    let after = &contents[end..];
    // Undo the separators that `with_block` added at the end of a file.
    Ok(Some(if after == "\n" {
        before.strip_suffix('\n').unwrap_or(before).to_string()
    } else {
        format!("{before}{after}")
    }))
}

fn is_generated(contents: &str) -> bool {
    let head: String = contents
        .chars()
        .take(2000)
        .collect::<String>()
        .to_lowercase();
    [
        "managed by",
        "overwritten",
        "do not edit",
        "auto-generated",
        "automatically generated",
    ]
    .iter()
    .any(|sign| head.contains(sign))
}

#[derive(Debug, PartialEq)]
enum Change {
    Nothing(&'static str),
    Write(String),
    Delete,
}

#[derive(Debug)]
struct Plan {
    /// The contents this plan is based on.
    current: Option<String>,
    change: Change,
    notes: Vec<&'static str>,
}

fn read(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            ensure!(!path.is_symlink(), "it is a link to a missing file");
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

fn plan(target: &Target, remove: bool) -> Result<Plan> {
    let current = read(&target.path)?;
    let mut notes = Vec::new();
    let text = current.clone().unwrap_or_default();
    let change = match (target.kind, remove) {
        (Kind::Rule, false) => {
            let new = with_block(&text)?;
            if new == text {
                Change::Nothing("already up to date")
            } else {
                Change::Write(new)
            }
        }
        (Kind::Rule, true) => match without_block(&text)? {
            Some(new) => Change::Write(new),
            None => Change::Nothing("has no sublet rule"),
        },
        (Kind::Skill, false) if text == skill() => Change::Nothing("already up to date"),
        (Kind::Skill, false) => {
            if current.is_some() {
                notes.push("a different sublet skill exists and will be replaced");
            }
            Change::Write(skill())
        }
        (Kind::Skill, true) if current.is_none() => Change::Nothing("not installed"),
        (Kind::Skill, true) if text == skill() => Change::Delete,
        (Kind::Skill, true) => Change::Nothing("was changed, so it is kept"),
    };
    if target.kind == Kind::Rule && is_generated(&text) {
        notes.push(
            "another tool seems to manage this file and may undo this; edit its source instead",
        );
    }
    Ok(Plan {
        current,
        change,
        notes,
    })
}

fn apply(target: &Target, change: &Change) -> Result<()> {
    // Write through a link, so the link itself stays.
    let path = target
        .path
        .canonicalize()
        .unwrap_or_else(|_| target.path.clone());
    match change {
        Change::Nothing(_) => {}
        Change::Write(contents) => {
            let parent = path.parent().context("no parent folder")?;
            fs::create_dir_all(parent)?;
            let mode = fs::metadata(&path).map_or(0o644, |meta| meta.permissions().mode() & 0o7777);
            write_atomic(&path, contents.as_bytes(), mode)?;
        }
        Change::Delete => {
            // Removes a link itself, not its destination.
            fs::remove_file(&target.path)?;
            if target.kind == Kind::Skill {
                // Only succeeds when the skill folder is empty.
                let _ = target.path.parent().map(fs::remove_dir);
            }
        }
    }
    Ok(())
}

pub fn run(file: Option<PathBuf>, yes: bool, remove: bool) -> Result<()> {
    let interactive = io::stdin().is_terminal();
    let targets = match file {
        Some(path) => vec![Target {
            kind: Kind::Rule,
            path,
        }],
        None => targets(&store::home()?, &store::project_root(&env::current_dir()?)?),
    };
    if !yes && !interactive {
        bail!("setup asks before each change, so run it in a terminal, or use --file with --yes");
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout();
    run_with(&targets, yes, remove, &mut input, &mut output)
}

fn run_with(
    targets: &[Target],
    yes: bool,
    remove: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<()> {
    if targets.is_empty() {
        writeln!(
            output,
            "Found no agent files. Use --file <path>, or copy `sublet instructions`."
        )?;
    }
    let unicode = text::unicode();
    let mut failed = false;
    for target in targets {
        let name = text::clean(&target.path.display().to_string(), unicode);
        let plan = match self::plan(target, remove) {
            Ok(plan) => plan,
            Err(e) => {
                failed = true;
                writeln!(output, "{name}: skipped, {e:#}")?;
                continue;
            }
        };
        if let Change::Nothing(why) = plan.change {
            writeln!(output, "{name}: {why}")?;
            continue;
        }
        for note in &plan.notes {
            writeln!(output, "Note: {note}.")?;
        }
        let what = match target.kind {
            Kind::Rule => "rule",
            Kind::Skill => "skill",
        };
        let verb = if remove { "Remove" } else { "Add" };
        let join = if remove { "from" } else { "to" };
        if !yes {
            write!(output, "{verb} the sublet {what} {join} {name}? [y/N] ")?;
            output.flush()?;
            let mut answer = String::new();
            let read = input.read_line(&mut answer)?;
            if read == 0 || !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
                writeln!(output, "Unchanged.")?;
                continue;
            }
        }
        // The file may have changed while the question was open.
        let result = self::plan(target, remove).and_then(|latest| {
            ensure!(
                latest.current == plan.current,
                "it changed while waiting; run setup again"
            );
            apply(target, &latest.change)
        });
        match result {
            Ok(()) => writeln!(output, "{name}: done")?,
            Err(e) => {
                failed = true;
                writeln!(output, "{name}: failed, {e:#}")?;
            }
        }
    }
    ensure!(!failed, "some files were not changed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn go(target: Target, answer: &str, remove: bool) -> (Result<()>, String) {
        let mut output = Vec::new();
        let result = run_with(
            &[target],
            false,
            remove,
            &mut answer.as_bytes(),
            &mut output,
        );
        (result, String::from_utf8(output).unwrap())
    }

    fn rule(path: &Path) -> Target {
        Target {
            kind: Kind::Rule,
            path: path.into(),
        }
    }

    #[test]
    fn only_yes_changes_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("CLAUDE.md");
        for answer in ["", "\n", "n\n", "no\n", "maybe\n"] {
            fs::write(&file, "mine").unwrap();
            go(rule(&file), answer, false).0.unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
        }
        for answer in ["y\n", "YES\n"] {
            fs::write(&file, "mine").unwrap();
            go(rule(&file), answer, false).0.unwrap();
            assert!(fs::read_to_string(&file).unwrap().contains(START));
        }
    }

    #[test]
    fn install_repeat_and_remove_restore_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("AGENTS.md");
        for original in ["", "mine", "mine\n", "# a\r\n\r\nb\r\n", "\u{feff}x", "\n"] {
            fs::write(&file, original).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
            go(rule(&file), "y\n", false).0.unwrap();
            let once = fs::read_to_string(&file).unwrap();
            assert!(once.starts_with(original));
            assert!(go(rule(&file), "y\n", false).1.contains("up to date"));
            assert_eq!(fs::read_to_string(&file).unwrap(), once);
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o640
            );
            go(rule(&file), "y\n", true).0.unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), original);
        }
    }

    #[test]
    fn updates_an_old_block_in_place() {
        let old = format!("top\n{START}\nold\n{END}\nbottom\n");
        let new = with_block(&old).unwrap();
        assert!(new.starts_with("top\n") && new.ends_with("\nbottom\n") && !new.contains("old\n"));
        assert_eq!(without_block(&new).unwrap().unwrap(), "top\n\nbottom\n");
    }

    #[test]
    fn damaged_markers_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("CLAUDE.md");
        for bad in [
            START.to_string(),
            END.to_string(),
            format!("{END}{START}"),
            format!("{START}{START}{END}"),
        ] {
            fs::write(&file, &bad).unwrap();
            for remove in [false, true] {
                assert!(go(rule(&file), "y\n", remove).0.is_err());
                assert_eq!(fs::read_to_string(&file).unwrap(), bad);
            }
        }
    }

    #[test]
    fn writes_through_links_and_warns_about_generated_files() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real"), dir.path().join("CLAUDE.md"));
        fs::write(&real, "Managed by X. Overwritten on apply.\n").unwrap();
        symlink(&real, &link).unwrap();
        let (result, output) = go(rule(&link), "y\n", false);
        result.unwrap();
        assert!(output.contains("edit its source"));
        assert!(link.is_symlink() && fs::read_to_string(&real).unwrap().contains(START));
    }

    #[test]
    fn skills_are_replaced_with_notice_and_removed_only_if_unmodified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skills/sublet/SKILL.md");
        let target = || Target {
            kind: Kind::Skill,
            path: path.clone(),
        };
        go(target(), "y\n", false).0.unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), skill());
        fs::write(&path, "mine").unwrap();
        assert!(go(target(), "y\n", true).1.contains("kept"));
        assert!(go(target(), "y\n", false).1.contains("will be replaced"));
        go(target(), "y\n", true).0.unwrap();
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn lists_shared_files_once() {
        let dir = tempfile::tempdir().unwrap();
        let (home, project) = (dir.path().join("h"), dir.path().join("p"));
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("AGENTS.md"), "x").unwrap();
        symlink("AGENTS.md", project.join("CLAUDE.md")).unwrap();
        let found = targets(&home, &project);
        assert_eq!(found.iter().filter(|t| t.kind == Kind::Rule).count(), 2);
        assert_eq!(found.iter().filter(|t| t.kind == Kind::Skill).count(), 1);
    }

    #[test]
    fn edits_made_while_asking_are_kept() {
        struct Editing(PathBuf, &'static [u8]);
        impl io::Read for Editing {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.1.read(buf)
            }
        }
        impl BufRead for Editing {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                fs::write(&self.0, "newer")?;
                Ok(self.1)
            }
            fn consume(&mut self, n: usize) {
                self.1 = &self.1[n..];
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("CLAUDE.md");
        fs::write(&file, "old").unwrap();
        let mut input = Editing(file.clone(), b"y\n");
        assert!(run_with(&[rule(&file)], false, false, &mut input, &mut Vec::new()).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "newer");
        let skill = dir.path().join("skill/SKILL.md");
        fs::create_dir(skill.parent().unwrap()).unwrap();
        let target = Target {
            kind: Kind::Skill,
            path: skill.clone(),
        };
        let mut input = Editing(skill.clone(), b"y\n");
        assert!(run_with(&[target], false, false, &mut input, &mut Vec::new()).is_err());
        assert_eq!(fs::read_to_string(&skill).unwrap(), "newer");
    }

    #[test]
    fn offers_user_files_from_the_home_folder() {
        let dir = tempfile::tempdir().unwrap();
        for agent in [".claude", ".codex", ".agents"] {
            fs::create_dir(dir.path().join(agent)).unwrap();
        }
        let found = targets(dir.path(), dir.path());
        assert_eq!(found.iter().filter(|t| t.kind == Kind::Rule).count(), 2);
        assert_eq!(found.iter().filter(|t| t.kind == Kind::Skill).count(), 2);
    }
}
