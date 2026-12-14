//! The rule for agents, and offering to install it.

use crate::{
    store::{self, write_atomic},
    text,
};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, BufRead, IsTerminal, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub const RULE: &str = include_str!("rule.md");
const START: &str = "<!-- sublet:start -->";
const END: &str = "<!-- sublet:end -->";

/// The skill that 0.1.0 wrote, which has no hash line.
const OLD_SKILL: &str = "f9f695f6fb76e36a11f145bfe202deb5daeb7557292db049a7e7092207eb5965";
const HASH_START: &str = "<!-- sublet:skill ";
const HASH_END: &str = " -->\n";

fn digest(text: &str) -> String {
    let hash = Sha256::digest(text.as_bytes());
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether some version of sublet wrote this skill and nobody changed it.
fn is_unmodified(text: &str) -> bool {
    let hashed = text.rfind(HASH_START).is_some_and(|start| {
        let (body, line) = text.split_at(start);
        line == format!("{HASH_START}{}{HASH_END}", digest(body))
    });
    hashed || digest(text) == OLD_SKILL
}

/// The skill file. Its last line is a hash of the rest, so that later versions
/// can tell whether it was changed.
pub fn skill() -> String {
    let body = skill_body();
    let hash = digest(&body);
    format!("{body}{HASH_START}{hash}{HASH_END}")
}

fn skill_body() -> String {
    format!(
        "---\nname: sublet\ndescription: Lease a disposable folder before creating build output, \
         test data, scratch databases, datasets, caches or temporary files, and run builds and \
         tests through `sublet run`. Worktrees are only for code.\n---\n\n{RULE}"
    )
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Rule,
    Skill,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Job {
    Add,
    Remove,
    /// Only what is installed already.
    Update,
}

pub const OUTDATED: &str =
    "A rule or skill from another version is installed. Run `sublet setup --update`.";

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
    let mut seen = Vec::new();
    for base in [
        home.join(".claude"),
        home.join(".agents"),
        project.join(".claude"),
        project.join(".agents"),
    ] {
        let path = base.join("skills/sublet/SKILL.md");
        // A link to the file itself is its own entry, so that both are removed.
        let real = resolve(path.parent().unwrap_or(&path));
        if base.is_dir() && !seen.contains(&real) {
            seen.push(real);
            found.push(Target {
                kind: Kind::Skill,
                path,
            });
        }
    }
    found
}

/// The path with links followed as far as it exists.
fn resolve(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|dir| {
            let rest = path.strip_prefix(dir).ok()?;
            let real = dir.canonicalize().ok()?;
            // Joining an empty path would add a slash.
            Some(if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            })
        })
        .unwrap_or_else(|| path.to_path_buf())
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

fn plan(target: &Target, job: Job) -> Result<Plan> {
    let current = read(&target.path)?;
    let mut notes = Vec::new();
    let text = current.clone().unwrap_or_default();
    let remove = job == Job::Remove;
    let change = match (target.kind, remove) {
        (Kind::Rule, false) if job == Job::Update && find_block(&text)?.is_none() => {
            Change::Nothing("has no sublet rule")
        }
        (Kind::Skill, false) if job == Job::Update && current.is_none() => {
            Change::Nothing("not installed")
        }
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
        (Kind::Skill, false) if job == Job::Update && !is_unmodified(&text) => {
            Change::Nothing("was changed, so it is kept")
        }
        (Kind::Skill, false) => {
            if current.is_some() && !is_unmodified(&text) {
                notes.push("a different sublet skill exists and will be replaced");
            }
            Change::Write(skill())
        }
        (Kind::Skill, true) if current.is_none() => Change::Nothing("not installed"),
        (Kind::Skill, true) if is_unmodified(&text) => Change::Delete,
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

/// Where `--update` looks, which is the same from each project for files in
/// the home folder.
fn installed(home: &Path) -> Vec<Target> {
    let mut found = targets(home, home);
    let project = env::current_dir()
        .map_err(Into::into)
        .and_then(|cwd| store::project_root(&cwd));
    if let Ok(project) = project {
        let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        for target in targets(home, &project) {
            if !found.iter().any(|t| real(&t.path) == real(&target.path)) {
                found.push(target);
            }
        }
    }
    found
}

/// Whether an installed rule or skill differs from this version's.
pub fn is_outdated() -> bool {
    let Ok(home) = store::home() else {
        return false;
    };
    has_updates(&installed(&home))
}

fn has_updates(targets: &[Target]) -> bool {
    targets.iter().any(|target| {
        plan(target, Job::Update).is_ok_and(|plan| matches!(plan.change, Change::Write(_)))
    })
}

pub fn run(file: Option<PathBuf>, yes: bool, job: Job) -> Result<()> {
    let interactive = io::stdin().is_terminal();
    let mut targets = match file {
        Some(path) => vec![Target {
            kind: Kind::Rule,
            path,
        }],
        None if job == Job::Update => installed(&store::home()?),
        None => targets(&store::home()?, &store::project_root(&env::current_dir()?)?),
    };
    if job == Job::Remove {
        links_first(&mut targets);
    }
    // What it changes was added with consent.
    let yes = yes || job == Job::Update;
    if !yes && !interactive {
        bail!("setup asks before each change, so run it in a terminal, or use --file with --yes");
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout();
    run_with(&targets, yes, job, &mut input, &mut output)
}

/// Removing a file first would leave its links pointing at nothing.
fn links_first(targets: &mut [Target]) {
    let links = |path: &Path| {
        let mut path = path.to_path_buf();
        let mut count = 0;
        while let Ok(next) = fs::read_link(&path) {
            path = path.parent().unwrap_or(Path::new("/")).join(next);
            count += 1;
            if count == 40 {
                break;
            }
        }
        count
    };
    targets.sort_by_key(|target| std::cmp::Reverse(links(&target.path)));
}

fn run_with(
    targets: &[Target],
    yes: bool,
    job: Job,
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
        let plan = match self::plan(target, job) {
            Ok(plan) => plan,
            Err(e) => {
                failed = true;
                writeln!(output, "{name}: skipped, {e:#}")?;
                continue;
            }
        };
        if let Change::Nothing(why) = plan.change {
            if job == Job::Update && matches!(why, "has no sublet rule" | "not installed") {
                continue;
            }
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
        let remove = job == Job::Remove;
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
        let result = self::plan(target, job).and_then(|latest| {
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
    if job == Job::Update {
        writeln!(output, "Other files are unchanged.")?;
    }
    ensure!(!failed, "some files were not changed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    impl From<bool> for Job {
        fn from(remove: bool) -> Self {
            if remove { Self::Remove } else { Self::Add }
        }
    }

    fn go(target: Target, answer: &str, job: impl Into<Job>) -> (Result<()>, String) {
        let mut output = Vec::new();
        let result = run_with(
            &[target],
            false,
            job.into(),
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
        assert!(run_with(&[rule(&file)], false, Job::Add, &mut input, &mut Vec::new()).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "newer");
        let skill = dir.path().join("skill/SKILL.md");
        fs::create_dir(skill.parent().unwrap()).unwrap();
        let target = Target {
            kind: Kind::Skill,
            path: skill.clone(),
        };
        let mut input = Editing(skill.clone(), b"y\n");
        assert!(run_with(&[target], false, Job::Add, &mut input, &mut Vec::new()).is_err());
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

    #[test]
    fn skills_from_other_versions_are_recognized() {
        let body = "---\nname: sublet\n---\nolder text\n";
        let older = format!("{body}{HASH_START}{}{HASH_END}", digest(body));
        assert!(is_unmodified(&older) && is_unmodified(&skill()));
        for changed in [
            older.replace("older", "other"),
            format!("{older}mine\n"),
            body.to_string(),
            String::new(),
        ] {
            assert!(!is_unmodified(&changed), "{changed}");
        }
    }

    #[test]
    fn linked_skill_folders_are_listed_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".claude/skills")).unwrap();
        fs::create_dir(dir.path().join(".agents")).unwrap();
        symlink("../.claude/skills", dir.path().join(".agents/skills")).unwrap();
        let found = targets(dir.path(), dir.path());
        assert_eq!(found.iter().filter(|t| t.kind == Kind::Skill).count(), 1);
    }

    #[test]
    fn removes_a_chain_of_links_from_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = ["a", "b", "c"].map(|name| dir.path().join(name)).into();
        fs::write(&paths[0], skill()).unwrap();
        symlink(&paths[0], &paths[1]).unwrap();
        symlink(&paths[1], &paths[2]).unwrap();
        let target = |i: usize| Target {
            kind: Kind::Skill,
            path: paths[i].clone(),
        };
        let mut found = vec![target(1), target(0), target(2)];
        links_first(&mut found);
        run_with(&found, true, Job::Remove, &mut &b""[..], &mut Vec::new()).unwrap();
        assert!(fs::read_dir(dir.path()).map_or(true, |dir| dir.count() == 0));
    }

    #[test]
    fn removes_a_skill_and_its_link() {
        for (real, link) in [(".claude", ".agents"), (".agents", ".claude")] {
            let dir = tempfile::tempdir().unwrap();
            let file = |base: &str| dir.path().join(base).join("skills/sublet/SKILL.md");
            for base in [real, link] {
                fs::create_dir_all(file(base).parent().unwrap()).unwrap();
            }
            fs::write(file(real), skill()).unwrap();
            symlink(file(real), file(link)).unwrap();
            let mut found = targets(dir.path(), dir.path());
            links_first(&mut found);
            run_with(&found, true, Job::Remove, &mut &b""[..], &mut Vec::new()).unwrap();
            assert!(!file(real).exists() && !file(link).is_symlink());
        }
    }

    #[test]
    fn updates_only_what_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("CLAUDE.md");
        let path = dir.path().join("skills/sublet/SKILL.md");
        let skill_target = || Target {
            kind: Kind::Skill,
            path: path.clone(),
        };
        let update = |target: Target| {
            let outdated = has_updates(std::slice::from_ref(&target));
            let mut output = Vec::new();
            run_with(&[target], true, Job::Update, &mut &b""[..], &mut output).unwrap();
            (outdated, String::from_utf8(output).unwrap())
        };
        // Nothing is added.
        fs::write(&file, "mine").unwrap();
        assert!(!update(rule(&file)).0 && !update(skill_target()).0);
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
        assert!(!path.exists());
        // An old rule is updated, and text around it stays.
        fs::write(&file, format!("top\n{START}\nold\n{END}\nbottom\n")).unwrap();
        assert!(update(rule(&file)).0 && !update(rule(&file)).0);
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains(RULE) && text.starts_with("top\n") && text.ends_with("\nbottom\n"));
        // A skill is updated unless someone changed it.
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = "older\n";
        fs::write(
            &path,
            format!("{body}{HASH_START}{}{HASH_END}", digest(body)),
        )
        .unwrap();
        assert!(update(skill_target()).0);
        assert_eq!(fs::read_to_string(&path).unwrap(), skill());
        fs::write(&path, "mine").unwrap();
        let (outdated, output) = update(skill_target());
        assert!(!outdated && output.contains("kept"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
    }

    /// The skill that 0.3.0 wrote, before the rule covered runs.
    const SKILL_0_3_0: &str = include_str!("testdata/skill-0.3.0.md");

    #[test]
    fn update_replaces_the_skill_from_0_3_0() {
        assert!(is_unmodified(SKILL_0_3_0));
        assert_ne!(SKILL_0_3_0, skill());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skills/sublet/SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, SKILL_0_3_0).unwrap();
        let target = Target {
            kind: Kind::Skill,
            path: path.clone(),
        };
        assert!(has_updates(std::slice::from_ref(&target)));
        let mut output = Vec::new();
        run_with(&[target], true, Job::Update, &mut &b""[..], &mut output).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), skill());
    }

    #[test]
    fn the_rule_covers_runs() {
        let example = "dir=$(sublet lease --name cargo --idle 1d) && CARGO_TARGET_DIR=\"$dir\" \
                       sublet run --name cargo -- cargo test";
        // Once in the storage section and once in the runs section, so both
        // show one pattern.
        assert_eq!(RULE.matches(example).count(), 2, "{RULE}");
        let runs = RULE.find("## Builds and tests").unwrap();
        assert!(RULE.find("## Storage").unwrap() < runs);
        assert!(!RULE.contains("\" cargo test") && !RULE.contains("\" npm test"));
        for text in [
            "Exit code 75",
            "within 2 minutes",
            "Exit code 125",
            "-jobs \"$SUBLET_CPU\"",
            "--size large",
        ] {
            assert!(RULE[runs..].contains(text), "{text}");
        }
        // Sizes come only from flags, built-in sizes and the default until
        // sublet measures runs.
        assert!(!RULE.contains("learns"), "{RULE}");
    }

    #[test]
    fn update_covers_home_and_project_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (home, project) = (base.join("home"), base.join("project"));
        for path in [home.join(".claude"), project.join(".git")] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(project.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let output = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("setup::tests::child_updates")
            .current_dir(&project)
            .env("HOME", &home)
            .env("SUBLET_TEST_HOME", &home)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let error = String::from_utf8_lossy(&output.stderr);
        let passed = output.status.success() && text.contains("1 passed");
        assert!(passed, "{text}{error}");
    }

    #[test]
    #[ignore = "run by update_covers_home_and_project_files"]
    fn child_updates() {
        // Run alone, this would change the real home folder.
        let Some(home) = env::var_os("SUBLET_TEST_HOME").map(PathBuf::from) else {
            return;
        };
        assert_eq!(store::home().unwrap(), home);
        let project = env::current_dir().unwrap();
        let old = format!("{START}\nold\n{END}\n");
        let user = home.join(".claude/CLAUDE.md");
        let files = [user, home.join("AGENTS.md"), project.join("AGENTS.md")];
        for file in &files {
            fs::write(file, "mine").unwrap();
        }
        let found = installed(&home);
        for file in &files {
            let count = found.iter().filter(|t| t.path == *file).count();
            assert_eq!(count, 1, "{}", file.display());
        }
        assert!(!is_outdated());
        for file in &files {
            fs::write(file, &old).unwrap();
            assert!(is_outdated(), "{}", file.display());
            run(None, false, Job::Update).unwrap();
            assert!(!is_outdated());
            assert!(fs::read_to_string(file).unwrap().contains(RULE));
        }
    }
}
