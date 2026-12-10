//! Finds out whether a lease's branch was merged.
//!
//! Only a merged GitHub pull request that contains the branch's latest commit
//! counts. Any other answer keeps the folder.

use crate::run;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    env,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

const GIT_LIMIT: Duration = Duration::from_secs(3);
const GH_LIMIT: Duration = Duration::from_secs(10);
/// All GitHub requests in one cleanup.
const TOTAL_LIMIT: Duration = Duration::from_secs(60);
/// A longer answer may be cut off, so it proves nothing.
const MAX_PULLS: usize = 30;
const MAX_COMMITS: usize = 100;

/// The branch whose merge ends a lease.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// The repository's shared Git folder, which outlives a worktree.
    pub git_dir: PathBuf,
    /// Tells that folder from a later one at its path.
    pub git_id: (u64, i64),
    /// The worktree's own Git folder, which moves and unmounting do not change.
    pub tree_dir: PathBuf,
    /// The GitHub repository that pull requests go to, as `owner/name`.
    pub repo: String,
    pub branch: String,
    /// The default branch, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// The branch's commit at the last lease.
    pub leased: String,
    /// The branch's latest commit that cleanup saw.
    pub tip: String,
    /// The first lease on this branch. Earlier merges are ignored.
    pub since: u64,
    /// Different for each lease, so that an answer about an earlier one is
    /// dropped.
    pub stamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<Ended>,
}

/// A merge that was confirmed for the leased and latest commits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ended {
    pub at: u64,
    pub pull: u64,
}

impl Binding {
    pub fn is_valid(&self) -> bool {
        self.git_dir.is_absolute()
            && self.tree_dir.is_absolute()
            && is_repo(&self.repo)
            && is_branch(&self.branch)
            && self.default.as_deref().is_none_or(is_branch)
            && is_commit(&self.leased)
            && is_commit(&self.tip)
    }

    /// Whether both track the same branch.
    pub fn same_branch(&self, other: &Self) -> bool {
        self.git_dir == other.git_dir
            && self.git_id == other.git_id
            && self.repo == other.repo
            && self.branch == other.branch
    }

    fn is_default(&self, branch: &str) -> bool {
        match &self.default {
            Some(default) => default == branch,
            None => matches!(branch, "main" | "master"),
        }
    }
}

fn is_repo(text: &str) -> bool {
    let part = |p: &str| {
        (1..=100).contains(&p.len())
            && !p.starts_with(['-', '.'])
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    // A name can be `.github`.
    matches!(text.split_once('/'), Some((owner, name))
        if part(owner) && part(name.strip_prefix('.').unwrap_or(name)))
}

fn is_branch(text: &str) -> bool {
    (1..=255).contains(&text.len())
        && !text.starts_with('-')
        && !text.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn is_commit(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn git_options() -> [&'static str; 6] {
    [
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        // The paths are exact, so nothing is found by accident.
        "-c",
        "safe.bareRepository=all",
    ]
}

/// Runs a read-only Git command that cannot prompt, use the network or run
/// programs the repository configures. Returns the exit code, the output, and
/// whether there were no complaints.
fn git(dir: &Path, args: &[&str]) -> Result<(Option<i32>, String, bool)> {
    let program = run::find("git").context("cannot find git")?;
    let mut command = Command::new(program);
    for (name, _) in env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command
        .args(git_options())
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        // Local history edits prove nothing.
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null");
    let output = run::output(&mut command, &[], GIT_LIMIT)?;
    let text = String::from_utf8(output.stdout).context("git output is not UTF-8")?;
    let quiet = output.stderr.is_empty();
    Ok((
        output.status.code(),
        text.trim_end_matches('\n').into(),
        quiet,
    ))
}

/// The output of a command that must succeed.
fn git_ok(dir: &Path, args: &[&str]) -> Result<String> {
    match git(dir, args)? {
        (Some(0), text, _) => Ok(text),
        _ => bail!("git could not read {}", dir.display()),
    }
}

/// The branch checked out, or `None` for a detached HEAD.
fn head(dir: &Path) -> Result<Option<String>> {
    match git(dir, &["symbolic-ref", "--quiet", "HEAD"])? {
        (Some(0), name, _) => Ok(name.strip_prefix("refs/heads/").map(String::from)),
        (Some(1), _, _) => Ok(None),
        _ => bail!("git could not read HEAD in {}", dir.display()),
    }
}

/// A branch's commit, or `None` when the branch does not exist.
fn commit(dir: &Path, branch: &str) -> Result<Option<String>> {
    let name = format!("refs/heads/{branch}");
    // Unlike `rev-parse`, this tells names apart that differ only in case, and
    // complains about a branch that it cannot read.
    let args = ["for-each-ref", "--format=%(refname) %(objectname)", &name];
    let (code, list, quiet) = git(dir, &args)?;
    // It also lists branches below this name.
    let found = list
        .lines()
        .find_map(|line| line.strip_prefix(&name)?.strip_prefix(' '));
    match (code, found) {
        (Some(0), Some(id)) if is_commit(id) => Ok(Some(id.into())),
        (Some(0), None) if quiet => Ok(None),
        _ => bail!("git could not read {branch}"),
    }
}

fn identity(dir: &Path) -> Result<(u64, i64)> {
    use std::os::{macos::fs::MetadataExt as _, unix::fs::MetadataExt as _};
    let path = dir.to_path_buf();
    let meta = run::limited(GIT_LIMIT, move || Ok(path.symlink_metadata()?))
        .with_context(|| format!("read {}", dir.display()))?;
    Ok((meta.ino(), meta.st_birthtime()))
}

/// Describes the branch checked out in `project`. Uses no network. An error
/// says why a merge cannot be tracked here.
pub fn bind(project: &Path, now: u64) -> Result<Binding> {
    let git_dir = git_ok(
        project,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .context("this is not a Git repository")?;
    let branch = head(project)?.context("no branch is checked out")?;
    let tip = commit(project, &branch)?.context("the branch has no commits")?;
    let (remote, repo) = base_repo(project)?;
    let folder = format!("refs/remotes/{remote}/");
    let head_ref = format!("{folder}HEAD");
    let default = match git(project, &["symbolic-ref", "--quiet", &head_ref])? {
        (Some(0), name, _) => name.strip_prefix(&folder).map(String::from),
        _ => None,
    };
    let canonical = |dir: String| {
        PathBuf::from(dir)
            .canonicalize()
            .context("read the Git folder")
    };
    let git_dir = canonical(git_dir)?;
    let binding = Binding {
        git_id: identity(&git_dir)?,
        git_dir,
        tree_dir: canonical(git_ok(project, &["rev-parse", "--absolute-git-dir"])?)?,
        repo,
        branch,
        default,
        leased: tip.clone(),
        tip,
        since: now,
        stamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64,
        ended: None,
    };
    ensure!(
        !binding.is_default(&binding.branch),
        "{} is the default branch",
        binding.branch
    );
    ensure!(
        binding.is_valid()
            && binding.git_dir.to_str().is_some()
            && binding.tree_dir.to_str().is_some(),
        "the branch or repository name is not supported"
    );
    Ok(binding)
}

/// The remote and GitHub repository that pull requests go to: the one chosen
/// with `gh repo set-default`, then `upstream`, `origin`, or the only remote.
fn base_repo(project: &Path) -> Result<(String, String)> {
    // Git applies `insteadOf` settings here, as it does when it pushes.
    let remotes = git_ok(project, &["remote", "-v"])?;
    let mut urls: Vec<(&str, &str)> = Vec::new();
    for line in remotes.lines() {
        let Some((remote, rest)) = line.split_once('\t') else {
            continue;
        };
        if let Some((url, _)) = rest.rsplit_once(" (fetch)")
            && !urls.iter().any(|(name, _)| *name == remote)
        {
            urls.push((remote, url));
        }
    }
    let args = [
        "config",
        "--null",
        "--get-regexp",
        r"^remote\..*\.gh-resolved$",
    ];
    let (_, text, _) = git(project, &args)?;
    let mut chosen = None;
    for entry in text.split('\0') {
        let Some((key, value)) = entry.split_once('\n') else {
            continue;
        };
        let key = key.strip_prefix("remote.").unwrap_or(key);
        if let Some(remote) = key.strip_suffix(".gh-resolved") {
            chosen = Some((remote, value));
        }
    }
    // A remote elsewhere does not hide one on GitHub.
    let repos: Vec<(&str, String)> = urls
        .iter()
        .filter_map(|(remote, url)| Some((*remote, github_repo(url)?)))
        .collect();
    let find = |name: &str| repos.iter().find(|(remote, _)| *remote == name);
    let picked = match chosen {
        Some((remote, "base")) => find(remote),
        Some((remote, value)) => {
            // Without a host, it is on the remote's own host.
            let repo = match value.strip_prefix("github.com/") {
                Some(repo) => repo,
                None => {
                    find(remote).context("the chosen remote is not on github.com")?;
                    value
                }
            };
            ensure!(is_repo(repo), "the default GitHub repository is not valid");
            return Ok((remote.into(), repo.into()));
        }
        None => find("upstream")
            .or_else(|| find("origin"))
            .or_else(|| repos.first().filter(|_| repos.len() == 1)),
    };
    let (remote, repo) = picked.context("there is no remote on github.com")?;
    Ok((remote.to_string(), repo.clone()))
}

/// `owner/name` from a github.com URL.
fn github_repo(url: &str) -> Option<String> {
    let path = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (host, path) = rest.split_once('/')?;
        let host = host.rsplit('@').next()?;
        match host.to_ascii_lowercase().as_str() {
            "github.com" | "www.github.com" | "ssh.github.com:443" | "github.com:22" => path,
            _ => return None,
        }
    } else {
        let (host, path) = url.split_once(':')?;
        if !host.rsplit('@').next()?.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    };
    let path = path.trim_matches('/');
    let repo = path.strip_suffix(".git").unwrap_or(path);
    is_repo(repo).then(|| repo.to_string())
}

/// The branch's latest commit: the local branch, or the recorded commit when
/// the branch was deleted, as it usually is after a merge. A Git folder or
/// branch that cannot be read is an error.
pub fn latest(binding: &Binding) -> Result<String> {
    ensure!(
        identity(&binding.git_dir)? == binding.git_id,
        "another repository is in its place"
    );
    Ok(commit(&binding.git_dir, &binding.branch)?.unwrap_or_else(|| binding.tip.clone()))
}

/// Whether the tracked Git folder was deleted or replaced, which a later
/// cleanup cannot fix.
pub fn is_replaced(binding: &Binding) -> bool {
    matches!(is_gone(&binding.git_dir), Ok(true))
        || identity(&binding.git_dir).is_ok_and(|id| id != binding.git_id)
}

/// Whether `tip` is the leased commit or follows it.
fn follows(binding: &Binding, tip: &str) -> Result<bool> {
    let args = ["merge-base", "--is-ancestor", &binding.leased, tip];
    Ok(binding.leased == tip || matches!(git(&binding.git_dir, &args)?, (Some(0), _, _)))
}

fn is_gone(path: &Path) -> Result<bool> {
    let target = path.to_path_buf();
    run::limited(GIT_LIMIT, move || match target.symlink_metadata() {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    })
    .with_context(|| format!("read {}", path.display()))
}

/// Why a confirmed merge must not delete the folder now, if anything. The
/// worktree may hold newer work, or have moved to another branch or place.
pub fn blocked(binding: &Binding, project: &Path) -> Option<String> {
    let check = || -> Result<Option<String>> {
        if latest(binding)? != binding.tip {
            return Ok(Some(format!("{} has newer commits", binding.branch)));
        }
        if !is_gone(project)? {
            let dir = git_ok(
                project,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?;
            let dir = run::limited(GIT_LIMIT, || Ok(PathBuf::from(dir).canonicalize()?))?;
            if dir != binding.git_dir {
                return Ok(Some("another repository is in its place".into()));
            }
            if let Some(why) = wrong_branch(binding, project)? {
                return Ok(Some(why));
            }
        }
        // A worktree that moved away still has its own Git folder.
        if is_gone(&binding.tree_dir)? {
            return Ok(None);
        }
        wrong_branch(binding, &binding.tree_dir)
    };
    check().unwrap_or_else(|e| Some(format!("{e:#}")))
}

fn wrong_branch(binding: &Binding, dir: &Path) -> Result<Option<String>> {
    Ok(match head(dir)? {
        Some(name) if name == binding.branch || binding.is_default(&name) => None,
        Some(name) => Some(format!("{name} is checked out")),
        None => parked(binding, dir)?,
    })
}

/// Why a detached HEAD blocks, if it does. One that holds the merged tip and
/// that some branch, remote branch or tag holds, such as `origin/main` or a
/// release tag, does not.
fn parked(binding: &Binding, dir: &Path) -> Result<Option<String>> {
    let fail = || anyhow!("git could not read HEAD in {}", dir.display());
    match git(dir, &["merge-base", "--is-ancestor", &binding.tip, "HEAD"])? {
        (Some(0), _, _) => {}
        (Some(1), _, _) => return Ok(Some("no branch is checked out".into())),
        _ => return Err(fail()),
    }
    let args = [
        "for-each-ref",
        "--count=1",
        "--contains",
        "HEAD",
        "--format=%(refname)",
        "refs/heads",
        "refs/remotes",
        "refs/tags",
    ];
    match git(dir, &args)? {
        (Some(0), refs, _) if refs.is_empty() => Ok(Some(
            "a detached HEAD has commits that no branch has".into(),
        )),
        (Some(0), _, _) => Ok(None),
        _ => Err(fail()),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Merged {
        pull: u64,
    },
    /// GitHub answered, and the branch is not merged.
    NotMerged(String),
    /// Nothing is known.
    Unknown(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
    number: u64,
    state: String,
    merged_at: Option<String>,
    head_ref_name: String,
    head_ref_oid: String,
    /// The head branch is in another repository, such as a fork.
    #[serde(default)]
    is_cross_repository: bool,
    #[serde(default)]
    head_repository_owner: Option<Owner>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Owner {
    login: String,
}

#[derive(Deserialize)]
struct Commits {
    commits: Vec<Commit>,
}

#[derive(Deserialize)]
struct Commit {
    oid: String,
}

/// Asks GitHub through `gh`, with limits for one cleanup.
pub struct GitHub {
    program: Option<PathBuf>,
    /// Time left for requests. Other work in a cleanup does not use it up.
    left: Duration,
    pulls: HashMap<(String, String), Result<Vec<Pull>, String>>,
    commits: HashMap<(String, u64), Result<HashSet<String>, String>>,
    /// Why no more requests are made.
    pub stopped: Option<String>,
}

impl GitHub {
    pub fn new() -> Self {
        Self::with(run::find("gh"))
    }

    pub fn with(program: Option<PathBuf>) -> Self {
        Self {
            program,
            left: TOTAL_LIMIT,
            pulls: HashMap::new(),
            commits: HashMap::new(),
            stopped: None,
        }
    }

    /// Whether a merged pull request ends at `tip`, or contains `tip` and the
    /// leased commit.
    pub fn ask(&mut self, binding: &Binding, tip: &str) -> Answer {
        match self.evidence(binding, tip) {
            Ok(answer) => answer,
            Err(reason) => Answer::Unknown(reason),
        }
    }

    fn evidence(&mut self, binding: &Binding, tip: &str) -> Result<Answer, String> {
        let pulls = self.pulls(&binding.repo, &binding.branch)?;
        if pulls.len() >= MAX_PULLS {
            return Err(format!("{} has too many pull requests", binding.branch));
        }
        let pulls: Vec<_> = pulls
            .into_iter()
            .filter(|pull| pull.head_ref_name == binding.branch)
            .collect();
        // `--head` matches the branch name in any fork, so an open pull
        // request from another repository counts only when it ends at the
        // latest commit, or comes from the same owner as the merged one.
        let open: Vec<_> = pulls.iter().filter(|pull| pull.state == "OPEN").collect();
        let is_open = |number| Ok(Answer::NotMerged(format!("pull request {number} is open")));
        if let Some(pull) = open
            .iter()
            .find(|pull| !pull.is_cross_repository || pull.head_ref_oid == tip)
        {
            return is_open(pull.number);
        }
        for pull in &pulls {
            let merged = pull.merged_at.as_deref().and_then(parse_time);
            if pull.state != "MERGED" || merged.is_none_or(|at| at < binding.since) {
                continue;
            }
            let mut has = |commit: &str| -> Result<bool, String> {
                Ok(pull.head_ref_oid == commit
                    || self.commits(&binding.repo, pull.number)?.contains(commit))
            };
            // The leased commit must be in it too, so that a rewritten branch
            // keeps what was leased before. A commit from before the branch's
            // own is not listed, but the latest commit follows it. A branch
            // rewritten here and merged as it is, such as an amended commit,
            // ends with the pull request's head.
            let contained = pull.head_ref_oid == tip
                || has(tip)? && (follows(binding, tip).unwrap_or(false) || has(&binding.leased)?);
            if contained {
                let same_owner = open.iter().find(|other| {
                    pull.is_cross_repository
                        && other.head_repository_owner == pull.head_repository_owner
                });
                if let Some(other) = same_owner {
                    return is_open(other.number);
                }
                return Ok(Answer::Merged { pull: pull.number });
            }
        }
        Ok(Answer::NotMerged(format!(
            "{} is not merged",
            binding.branch
        )))
    }

    fn pulls(&mut self, repo: &str, branch: &str) -> Result<Vec<Pull>, String> {
        let key = (repo.to_string(), branch.to_string());
        if let Some(known) = self.pulls.get(&key) {
            return known.clone();
        }
        let limit = MAX_PULLS.to_string();
        let head = format!("--head={branch}");
        let result = self.request(
            repo,
            &[
                "pr",
                "list",
                &head,
                "--state=all",
                "--limit",
                &limit,
                "--json",
                "number,state,mergedAt,headRefName,headRefOid,isCrossRepository,headRepositoryOwner",
            ],
        );
        self.pulls.insert(key, result.clone());
        result
    }

    /// A pull request's commits, or an error when the list may be cut off.
    fn commits(&mut self, repo: &str, pull: u64) -> Result<HashSet<String>, String> {
        let key = (repo.to_string(), pull);
        if let Some(known) = self.commits.get(&key) {
            return known.clone();
        }
        let number = pull.to_string();
        let result = self
            .request::<Commits>(repo, &["pr", "view", &number, "--json", "commits"])
            .and_then(|list| {
                if list.commits.len() >= MAX_COMMITS {
                    return Err(format!("pull request {pull} has too many commits"));
                }
                Ok(list.commits.into_iter().map(|c| c.oid).collect())
            });
        self.commits.insert(key, result.clone());
        result
    }

    fn request<T: serde::de::DeserializeOwned>(
        &mut self,
        repo: &str,
        args: &[&str],
    ) -> Result<T, String> {
        if let Some(reason) = &self.stopped {
            return Err(reason.clone());
        }
        let left = self.left;
        if left.is_zero() {
            return Err(self.stop("GitHub checks took too long".into()));
        }
        let Some(program) = &self.program else {
            return Err(self.stop("cannot find gh".into()));
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .arg("--repo")
            .arg(format!("github.com/{repo}"))
            .current_dir("/")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1");
        for name in [
            "GH_REPO",
            "GH_HOST",
            "GH_DEBUG",
            "DEBUG",
            "GH_FORCE_TTY",
            "CLICOLOR_FORCE",
        ] {
            command.env_remove(name);
        }
        let start = Instant::now();
        let output = run::output(&mut command, &[], left.min(GH_LIMIT));
        self.left = left.saturating_sub(start.elapsed());
        let output = match output {
            Ok(output) => output,
            // Only the total limit ends the others, so one slow answer does not.
            Err(e) => return Err(format!("{e:#}")),
        };
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            // These would fail for every other repository too.
            if output.status.code() == Some(4) || error.contains("gh auth login") {
                return Err(self.stop("gh is not signed in; run `gh auth login`".into()));
            }
            if error.to_lowercase().contains("rate limit") {
                return Err(self.stop("GitHub's rate limit was reached".into()));
            }
            if error.contains("HTTP 401") {
                return Err(self.stop("GitHub refused gh's sign-in".into()));
            }
            if error.contains("error connecting") || error.contains("dial tcp") {
                return Err(self.stop("GitHub cannot be reached".into()));
            }
            return Err(format!("gh could not read {repo}"));
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|_| format!("gh gave an unexpected answer for {repo}"))
    }

    fn stop(&mut self, reason: String) -> String {
        self.stopped = Some(reason.clone());
        reason
    }
}

/// Unix seconds from a time such as `2026-12-03T05:40:29Z`.
fn parse_time(text: &str) -> Option<u64> {
    let parse = || -> Result<u64> {
        let text = text.strip_suffix('Z').context("not UTC")?;
        let (date, time) = text.split_once('T').context("no time")?;
        let numbers = |text: &str, mark| -> Result<Vec<u64>> {
            text.split(mark)
                .map(|n| n.parse::<u64>().map_err(|e| anyhow!(e)))
                .collect()
        };
        let time = time.split('.').next().unwrap_or(time);
        let (date, time) = (numbers(date, '-')?, numbers(time, ':')?);
        let ([year, month, day], [hour, minute, second]) = (&date[..], &time[..]) else {
            bail!("wrong shape");
        };
        ensure!(
            (1970..=9999).contains(year)
                && (1..=12).contains(month)
                && (1..=31).contains(day)
                && *hour < 24
                && *minute < 60
                && *second < 61
        );
        Ok(crate::clock::days(*year, *month, *day) * 86_400 + hour * 3600 + minute * 60 + second)
    };
    parse().ok()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    pub fn sh(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .arg(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    /// A repository on branch `feat/x`, one commit ahead of `main`.
    pub fn repo(dir: &Path) -> PathBuf {
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        sh(&repo, &["init", "-q", "-b", "main"]);
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
        sh(
            &repo,
            &["remote", "add", "origin", "https://github.com/o/r.git"],
        );
        sh(&repo, &["switch", "-q", "-c", "feat/x"]);
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "b"]);
        repo.canonicalize().unwrap()
    }

    /// A `gh` that prints `list` or `view`, after running `before`.
    pub fn fake_gh(dir: &Path, list: &str, view: &str, before: &str) -> PathBuf {
        fs::write(dir.join("list"), list).unwrap();
        fs::write(dir.join("view"), view).unwrap();
        let program = dir.join("gh");
        let log = dir.join("calls");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\n{before}\ncat '{}'/\"$2\"\n",
            log.display(),
            dir.display()
        );
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    pub fn pull(state: &str, merged: &str, oid: &str) -> String {
        format!(
            r#"[{{"number":7,"state":"{state}","mergedAt":{merged},"headRefName":"feat/x","headRefOid":"{oid}","baseRefName":"main"}}]"#
        )
    }

    const LATER: &str = "\"2100-01-01T00:00:00Z\"";

    #[test]
    fn reads_remotes() {
        for (url, repo) in [
            ("https://github.com/o/r.git", Some("o/r")),
            ("https://user:secret@github.com/o/r", Some("o/r")),
            ("git@github.com:o/r.git", Some("o/r")),
            ("ssh://git@github.com/o/r.git", Some("o/r")),
            ("ssh://git@ssh.github.com:443/o/r.git", Some("o/r")),
            ("https://github.com.evil.com/o/r", None),
            ("https://evil.com/github.com/o/r", None),
            ("https://gitlab.com/o/r", None),
            ("https://github.com/o", None),
            ("https://github.com/o/r/x", None),
            ("git@github.com:-o/r", None),
            ("https://github.com/o/.github", Some("o/.github")),
            ("https://github.com/o/..", None),
            ("https://github.com/o/.", None),
            ("https://github.com/../r", None),
            ("/local/path", None),
            ("ext::sh -c x", None),
        ] {
            assert_eq!(github_repo(url).as_deref(), repo, "{url}");
        }
    }

    #[test]
    fn chooses_the_base_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        assert_eq!(bind(&repo, 5).unwrap().repo, "o/r");
        sh(
            &repo,
            &["remote", "add", "upstream", "git@github.com:up/r.git"],
        );
        assert_eq!(bind(&repo, 5).unwrap().repo, "up/r");
        let rewrite = "url.https://github.com/new/.insteadOf";
        sh(&repo, &["config", rewrite, "git@github.com:up/"]);
        assert_eq!(bind(&repo, 5).unwrap().repo, "new/r");
        sh(&repo, &["config", "--unset", rewrite]);
        sh(
            &repo,
            &["remote", "set-url", "upstream", "https://gitlab.com/up/r"],
        );
        assert_eq!(bind(&repo, 5).unwrap().repo, "o/r");
        sh(&repo, &["config", "remote.origin.gh-resolved", "base"]);
        assert_eq!(bind(&repo, 5).unwrap().repo, "o/r");
        sh(&repo, &["config", "remote.origin.gh-resolved", "other/r"]);
        assert_eq!(bind(&repo, 5).unwrap().repo, "other/r");
        // The same setting on another host must not send its name to GitHub.
        sh(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "https://ghe.example/org/secret",
            ],
        );
        assert!(bind(&repo, 5).is_err());
        sh(
            &repo,
            &["config", "remote.origin.gh-resolved", "github.com/other/r"],
        );
        assert_eq!(bind(&repo, 5).unwrap().repo, "other/r");
    }

    #[test]
    fn binds_only_a_feature_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        let binding = bind(&repo, 5).unwrap();
        assert_eq!(binding.branch, "feat/x");
        assert_eq!(binding.tip, sh(&repo, &["rev-parse", "HEAD"]));
        assert_eq!(binding.git_dir, repo.join(".git"));
        sh(&repo, &["worktree", "add", "-q", "-b", "feat/y", "../wt"]);
        let linked = bind(&dir.path().join("wt"), 5).unwrap();
        assert_eq!(
            (linked.git_dir, &linked.branch[..]),
            (binding.git_dir, "feat/y")
        );
        let refused = |text: &str| {
            let error = format!("{:#}", bind(&repo, 5).unwrap_err());
            assert!(error.contains(text), "{error}");
        };
        sh(&repo, &["switch", "-q", "main"]);
        refused("default branch");
        sh(&repo, &["switch", "-q", "--detach"]);
        refused("no branch");
        sh(&repo, &["switch", "-q", "--orphan", "empty"]);
        refused("no commits");
        sh(&repo, &["switch", "-q", "feat/x"]);
        sh(&repo, &["update-ref", "refs/remotes/origin/feat/x", "HEAD"]);
        sh(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/feat/x",
            ],
        );
        refused("default branch");
        sh(
            &repo,
            &["remote", "set-url", "origin", "https://gitlab.com/o/r"],
        );
        refused("github.com");
        sh(&repo, &["remote", "remove", "origin"]);
        refused("github.com");
        assert!(bind(dir.path(), 5).is_err());
    }

    #[test]
    fn only_a_merged_pull_request_with_the_tip_counts() {
        let dir = tempfile::tempdir().unwrap();
        let mut binding = bind(&repo(dir.path()), 5).unwrap();
        let tip = binding.tip.clone();
        let other = "0".repeat(40);
        let has_tip = format!(r#"{{"commits":[{{"oid":"{tip}"}}]}}"#);
        let many = format!(
            r#"{{"commits":[{}]}}"#,
            vec![format!(r#"{{"oid":"{tip}"}}"#); MAX_COMMITS].join(",")
        );
        let one = pull("MERGED", LATER, &tip);
        let too_many = format!("[{}]", vec![&one[1..one.len() - 1]; MAX_PULLS].join(","));
        let reused = pull("MERGED", "\"1970-01-01T00:00:04Z\"", &tip);
        let open = pull("OPEN", "null", &other);
        let both = format!("{},{}", &one[..one.len() - 1], &open[1..]);
        let renamed = one.replace("feat/x", "feat/z");
        // Someone else's fork with a branch of the same name.
        let fork = |list: &str, number: u64, owner: &str| {
            list.replace(
                r#""number":7,"#,
                &format!(
                    r#""number":{number},"isCrossRepository":true,"headRepositoryOwner":{{"login":"{owner}"}},"#
                ),
            )
        };
        let join = |a: &str, b: &str| format!("{},{}", &a[..a.len() - 1], &b[1..]);
        let with_fork = join(&one, &fork(&open, 8, "stranger"));
        let with_fork_at_tip = join(&one, &fork(&pull("OPEN", "null", &tip), 8, "stranger"));
        // The user's own fork: a merged pull request and a newer open one.
        let own_fork = join(&fork(&one, 7, "me"), &fork(&open, 8, "me"));
        let other_forks = join(&fork(&one, 7, "me"), &fork(&open, 8, "stranger"));
        let merged = Answer::Merged { pull: 7 };
        let cases: [(&str, &str, &str); 16] = [
            (&one, "", "merged"),
            (&pull("MERGED", LATER, &other), &has_tip, "merged"),
            (&pull("MERGED", LATER, &other), r#"{"commits":[]}"#, "not"),
            (&pull("MERGED", LATER, &other), &many, "unknown"),
            (&pull("MERGED", LATER, &other), "{", "unknown"),
            (&pull("CLOSED", "null", &tip), "", "not"),
            (&pull("OPEN", "null", &tip), "", "not"),
            (&reused, "", "not"),
            (&both, "", "not"),
            (&with_fork, "", "merged"),
            (&with_fork_at_tip, "", "not"),
            (&own_fork, "", "not"),
            (&other_forks, "", "merged"),
            (&renamed, "", "not"),
            (&too_many, "", "unknown"),
            ("[]", "", "not"),
        ];
        for (list, view, expected) in cases {
            let gh = fake_gh(dir.path(), list, view, "");
            let answer = GitHub::with(Some(gh)).ask(&binding, &tip);
            let kind = match &answer {
                Answer::Merged { .. } => "merged",
                Answer::NotMerged(_) => "not",
                Answer::Unknown(_) => "unknown",
            };
            assert_eq!(kind, expected, "{list} {view}");
            if kind == "merged" {
                assert_eq!(answer, merged);
            }
        }
        // A rewritten branch counts when it was merged as it is, but not when
        // the pull request only contains it and not what was leased.
        binding.leased = "1".repeat(40);
        let gh = fake_gh(dir.path(), &one, "", "");
        let answer = GitHub::with(Some(gh)).ask(&binding, &tip);
        assert_eq!(answer, merged);
        let later = pull("MERGED", LATER, &other);
        let gh = fake_gh(dir.path(), &later, &has_tip, "");
        let answer = GitHub::with(Some(gh)).ask(&binding, &tip);
        assert!(matches!(answer, Answer::NotMerged(_)));
        binding.leased = tip.clone();
        binding.since = u64::MAX;
        let gh = fake_gh(dir.path(), &one, "", "");
        assert!(matches!(
            GitHub::with(Some(gh)).ask(&binding, &tip),
            Answer::NotMerged(_)
        ));
    }

    #[test]
    fn failures_are_unknown_and_shared_ones_stop() {
        let dir = tempfile::tempdir().unwrap();
        let binding = bind(&repo(dir.path()), 5).unwrap();
        for (before, stops) in [
            (
                "echo 'To get started, run: gh auth login' >&2; exit 4",
                true,
            ),
            ("echo 'API rate limit exceeded' >&2; exit 1", true),
            (
                "echo 'error connecting to api.github.com' >&2; exit 1",
                true,
            ),
            (
                "echo 'Could not resolve to a Repository' >&2; exit 1",
                false,
            ),
            ("echo garbage; exit 0", false),
        ] {
            let gh = fake_gh(dir.path(), "", "", before);
            let _ = fs::remove_file(dir.path().join("calls"));
            let mut github = GitHub::with(Some(gh));
            for _ in 0..2 {
                let answer = github.ask(&binding, &binding.tip);
                assert!(matches!(answer, Answer::Unknown(_)), "{before}");
            }
            assert_eq!(github.stopped.is_some(), stops, "{before}");
            let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
            assert_eq!(calls.lines().count(), 1);
            assert!(calls.contains("--head=feat/x") && calls.contains("github.com/o/r"));
        }
        let mut none = GitHub::with(None);
        assert!(matches!(
            none.ask(&binding, &binding.tip),
            Answer::Unknown(_)
        ));
    }

    #[test]
    fn newer_work_and_other_branches_block() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        let mut binding = bind(&repo, 5).unwrap();
        let blocked = |binding: &Binding| super::blocked(binding, &repo);
        binding.ended = Some(Ended { at: 9, pull: 7 });
        assert_eq!(blocked(&binding), None);
        sh(&repo, &["switch", "-q", "main"]);
        assert_eq!(blocked(&binding), None);
        sh(&repo, &["switch", "-q", "-c", "other"]);
        assert!(blocked(&binding).unwrap().contains("other is checked out"));
        sh(&repo, &["switch", "-q", "--detach"]);
        assert!(
            blocked(&binding)
                .unwrap()
                .contains("no branch is checked out")
        );
        // Detached at the tip, which feat/x holds.
        sh(&repo, &["switch", "-q", "--detach", "feat/x"]);
        assert_eq!(blocked(&binding), None);
        sh(&repo, &["switch", "-q", "feat/x"]);
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "c"]);
        assert!(blocked(&binding).unwrap().contains("newer commits"));
        sh(&repo, &["switch", "-q", "main"]);
        assert!(blocked(&binding).is_some());
        sh(&repo, &["branch", "-q", "-D", "feat/x"]);
        assert_eq!(blocked(&binding), None);
        // Another branch of a stack is not the default branch.
        sh(&repo, &["switch", "-q", "-c", "feat/base"]);
        assert!(blocked(&binding).is_some());
        // The folder moved, but its worktree is on another branch.
        assert!(super::blocked(&binding, &dir.path().join("gone")).is_some());
        sh(&repo, &["switch", "-q", "main"]);
        assert_eq!(super::blocked(&binding, &dir.path().join("gone")), None);
        // Another repository took its place, even on main.
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        sh(&other, &["init", "-q", "-b", "main"]);
        assert!(
            super::blocked(&binding, &other)
                .unwrap()
                .contains("another repository")
        );
        // An unreadable branch is not a deleted one.
        let file = repo.join(".git/refs/heads/feat/x");
        fs::write(&file, "garbage").unwrap();
        assert!(latest(&binding).is_err() && blocked(&binding).is_some());
        fs::remove_file(&file).unwrap();
        assert!(latest(&binding).is_ok());
        // A branch below its name does not make it unreadable.
        fs::remove_dir(repo.join(".git/refs/heads/feat/x")).unwrap_or_default();
        sh(&repo, &["branch", "-q", "feat/x/sub"]);
        assert_eq!(latest(&binding).unwrap(), binding.tip);
        // Nor does one that differs only in case stand in for it.
        sh(&repo, &["branch", "-q", "-D", "feat/x/sub"]);
        sh(&repo, &["branch", "-q", "feat/X", "main"]);
        assert_eq!(latest(&binding).unwrap(), binding.tip);
        // Another repository took the Git folder's place.
        let mut replaced = binding.clone();
        replaced.git_id.0 += 1;
        assert!(latest(&replaced).is_err() && super::blocked(&replaced, &repo).is_some());
        binding.git_dir = dir.path().join("gone");
        assert!(super::blocked(&binding, &dir.path().join("gone")).is_some());
    }

    #[test]
    fn a_detached_head_with_the_merged_tip_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        let first = sh(&repo, &["rev-parse", "main"]);
        let mut binding = bind(&repo, 5).unwrap();
        let blocked = |binding: &Binding| super::blocked(binding, &repo);
        binding.ended = Some(Ended { at: 9, pull: 7 });
        sh(&repo, &["switch", "-q", "main"]);
        sh(&repo, &["merge", "-q", "--no-ff", "feat/x", "-m", "m"]);
        sh(&repo, &["switch", "-q", "--detach", "main"]);
        assert_eq!(blocked(&binding), None);
        // The worktree's own Git folder says the same.
        assert_eq!(super::blocked(&binding, &dir.path().join("gone")), None);
        sh(&repo, &["branch", "-q", "-D", "feat/x"]);
        assert_eq!(blocked(&binding), None);
        // New work on a detached HEAD may be lost.
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "new"]);
        assert!(blocked(&binding).unwrap().contains("no branch has"));
        // A tag keeps it.
        sh(&repo, &["tag", "v1"]);
        assert_eq!(blocked(&binding), None);
        // A HEAD from before the tip does not hold it.
        sh(&repo, &["switch", "-q", "--detach", &first]);
        assert!(
            blocked(&binding)
                .unwrap()
                .contains("no branch is checked out")
        );
    }

    #[test]
    fn works_in_worktrees_of_bare_repositories() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, bare) = (repo(dir.path()), dir.path().join("bare"));
        sh(
            &repo,
            &["clone", "-q", "--bare", ".", bare.to_str().unwrap()],
        );
        let url = "https://github.com/o/r";
        sh(&bare, &["remote", "set-url", "origin", url]);
        sh(&bare, &["worktree", "add", "-q", "../tree", "feat/x"]);
        let binding = bind(&dir.path().join("tree"), 5).unwrap();
        // The setting that some people use to forbid this by accident.
        let options = git_options();
        assert!(options.contains(&"safe.bareRepository=all"));
        assert_eq!(latest(&binding).unwrap(), binding.tip);
        assert_eq!(super::blocked(&binding, &dir.path().join("tree")), None);
    }

    #[test]
    fn only_requests_use_up_the_time_limit() {
        let dir = tempfile::tempdir().unwrap();
        let binding = bind(&repo(dir.path()), 5).unwrap();
        let mut github = GitHub::with(Some(fake_gh(dir.path(), "[]", "", "sleep 0.3")));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(github.left, TOTAL_LIMIT);
        github.ask(&binding, &binding.tip);
        let used = TOTAL_LIMIT - github.left;
        assert!(used >= Duration::from_millis(300) && used < Duration::from_secs(9));
        github.left = Duration::ZERO;
        github.pulls.clear();
        assert!(matches!(
            github.ask(&binding, &binding.tip),
            Answer::Unknown(_)
        ));
        assert!(github.stopped.is_some());
    }

    #[test]
    fn local_history_edits_prove_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        let binding = bind(&repo, 5).unwrap();
        sh(&repo, &["switch", "-q", "--orphan", "rewritten"]);
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "z"]);
        let tip = sh(&repo, &["rev-parse", "HEAD"]);
        assert!(!follows(&binding, &tip).unwrap());
        sh(&repo, &["replace", "--graft", &tip, &binding.leased]);
        sh(
            &repo,
            &["merge-base", "--is-ancestor", &binding.leased, &tip],
        );
        assert!(!follows(&binding, &tip).unwrap());
    }

    #[test]
    fn reads_times() {
        assert_eq!(parse_time("1970-01-02T00:00:01Z"), Some(86_401));
        assert_eq!(parse_time("2026-12-03T05:40:29Z"), Some(1_796_276_429));
        assert_eq!(parse_time("2024-02-29T00:00:00.5Z"), Some(1_709_164_800));
        for bad in [
            "",
            "2026-12-03",
            "2026-13-03T00:00:00Z",
            "2026-12-03T05:40:29+01:00",
        ] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn grafts_prove_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        let binding = bind(&repo, 5).unwrap();
        sh(&repo, &["switch", "-q", "--orphan", "rewritten"]);
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "z"]);
        let tip = sh(&repo, &["rev-parse", "HEAD"]);
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        let graft = format!("{tip} {}\n", binding.leased);
        fs::write(repo.join(".git/info/grafts"), graft).unwrap();
        // Plain Git believes it.
        sh(
            &repo,
            &["merge-base", "--is-ancestor", &binding.leased, &tip],
        );
        assert!(!follows(&binding, &tip).unwrap());
    }

    #[test]
    fn git_variables_are_ignored() {
        for name in ["GIT_DIR", "GIT_COMMON_DIR"] {
            let output = Command::new(env::current_exe().unwrap())
                .args(["--exact", "--ignored", "merge::tests::child_binds"])
                .env(name, "/nonexistent")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            let passed = output.status.success() && text.contains("1 passed");
            assert!(passed, "{text}");
        }
    }

    #[test]
    #[ignore = "run by git_variables_are_ignored"]
    fn child_binds() {
        // By hand, because `sh` keeps some of these variables.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repo/.git");
        fs::create_dir_all(path.join("refs/heads/feat")).unwrap();
        fs::create_dir_all(path.join("objects")).unwrap();
        fs::write(path.join("HEAD"), "ref: refs/heads/feat/x\n").unwrap();
        let error = bind(&dir.path().join("repo"), 5).unwrap_err();
        // It looked in this repository, which has no commits.
        assert!(format!("{error:#}").contains("no commits"), "{error:#}");
    }

    #[test]
    fn a_repository_is_known_by_inode_and_birth_time() {
        use std::os::{macos::fs::MetadataExt as _, unix::fs::MetadataExt as _};
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        let binding = bind(&repo, 5).unwrap();
        let meta = fs::metadata(repo.join(".git")).unwrap();
        assert_eq!(binding.git_id, (meta.ino(), meta.st_birthtime()));
        let mut later = binding.clone();
        later.git_id.1 += 1;
        assert!(latest(&later).is_err());
    }

    #[test]
    fn another_repository_is_another_branch() {
        let dir = tempfile::tempdir().unwrap();
        let binding = bind(&repo(dir.path()), 5).unwrap();
        assert!(binding.same_branch(&binding.clone()));
        let changes: [fn(&mut Binding); 4] = [
            |b| b.git_dir.push("x"),
            |b| b.git_id.1 += 1,
            |b| b.repo = "other/r".into(),
            |b| b.branch = "feat/z".into(),
        ];
        for change in changes {
            let mut other = binding.clone();
            change(&mut other);
            assert!(!binding.same_branch(&other), "{other:?}");
        }
    }

    #[test]
    fn the_chosen_remote_wins_or_nothing_does() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        let up = "https://github.com/up/r";
        sh(&repo, &["remote", "add", "upstream", up]);
        sh(&repo, &["config", "remote.origin.gh-resolved", "base"]);
        assert_eq!(bind(&repo, 5).unwrap().repo, "o/r");
        // Its value names another host.
        let host = "ghe.example.com/o/r";
        sh(&repo, &["config", "remote.origin.gh-resolved", host]);
        assert!(bind(&repo, 5).is_err());
        // The chosen remote is elsewhere, so no other one is used instead.
        sh(&repo, &["config", "--unset", "remote.origin.gh-resolved"]);
        sh(&repo, &["config", "remote.upstream.gh-resolved", "base"]);
        sh(
            &repo,
            &["remote", "set-url", "upstream", "https://ghe.example/up/r"],
        );
        assert!(bind(&repo, 5).is_err());
        // Nothing says which of two is meant.
        sh(&repo, &["config", "--unset", "remote.upstream.gh-resolved"]);
        sh(&repo, &["remote", "set-url", "upstream", up]);
        sh(&repo, &["remote", "rename", "upstream", "a"]);
        sh(&repo, &["remote", "rename", "origin", "b"]);
        assert!(bind(&repo, 5).is_err());
    }

    #[test]
    fn a_merge_needs_a_time_since_tracking_began() {
        let dir = tempfile::tempdir().unwrap();
        let binding = bind(&repo(dir.path()), 5).unwrap();
        for (time, merged) in [
            ("null", false),
            ("\"bad\"", false),
            ("\"1970-01-01T00:00:04Z\"", false),
            ("\"1970-01-01T00:00:05Z\"", true),
        ] {
            let list = pull("MERGED", time, &binding.tip);
            let gh = fake_gh(dir.path(), &list, "", "");
            let answer = GitHub::with(Some(gh)).ask(&binding, &binding.tip);
            assert_eq!(answer == Answer::Merged { pull: 7 }, merged, "{time}");
        }
    }
}
