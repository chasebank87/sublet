//! The dashboard.

mod runlist;

use crate::{
    blocked, brand, duration,
    merge::GitHub,
    procs,
    runs::State,
    scan, scans,
    space::{self, LOCAL},
    stop,
    store::{
        Folder, Lease, OVERSIZE_QUIET, Outcome, REAP_BUSY, SCAN_LIMIT, Shown, Store, Target,
        is_same_folder,
    },
    text,
};
use anyhow::{Result, ensure};
use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols::border,
    text::{Line, Span},
    widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
};
use std::{
    collections::{HashMap, HashSet},
    env,
    io::{self, IsTerminal},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

const REFRESH: Duration = Duration::from_secs(5);
const MIN_WIDTH: u16 = 60;
const MIN_HEIGHT: u16 = 15;
/// The width from which the agent is shown.
const AGENT_WIDTH: u16 = 76;
const MESSAGE_TIME: Duration = Duration::from_secs(8);

const ASCII_BORDER: border::Set = border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

#[derive(Clone, Copy)]
struct Theme {
    unicode: bool,
    color: bool,
}

impl Theme {
    fn from_env() -> Self {
        Self {
            unicode: text::unicode(),
            color: env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
        }
    }

    fn fg(&self, color: Color) -> Style {
        if self.color {
            Style::new().fg(color)
        } else {
            Style::new()
        }
    }

    fn block(&self) -> Block<'static> {
        Block::bordered().border_set(if self.unicode {
            border::ROUNDED
        } else {
            ASCII_BORDER
        })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Status {
    Checking,
    Active,
    Idle,
    Due,
    /// The last measure failed, so the size shown is older.
    Stale,
    /// Processes could not be listed, so whether it is in use is not known.
    Unknown,
    Unreadable,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Checking => "checking",
            Self::Active => "in use",
            Self::Idle => "idle",
            Self::Due => "due",
            Self::Stale => "stale",
            Self::Unknown => "unknown",
            Self::Unreadable => "error",
        }
    }

    fn color(self) -> Color {
        match self {
            Self::Checking => Color::DarkGray,
            Self::Active => Color::Green,
            Self::Idle => Color::Reset,
            Self::Due => Color::Yellow,
            Self::Stale | Self::Unknown => Color::Magenta,
            Self::Unreadable => Color::Red,
        }
    }
}

/// What measuring a folder found. The rest is worked out from the lease, so a
/// renewal shows at once.
#[derive(Clone)]
struct Measure {
    bytes: u64,
    newest: u64,
    /// `None` when processes could not be listed.
    busy: Option<bool>,
    /// When the folder was walked, in Unix seconds.
    at: u64,
}

#[derive(Clone)]
struct Item {
    shown: Shown,
    /// The last measure that worked, kept when a later one fails.
    last: Option<Measure>,
    /// Why the latest measure failed, if it did.
    problem: Option<String>,
    /// `last` is a saved walk shown before processes were listed.
    pending: bool,
}

impl Item {
    fn lease(&self) -> &Lease {
        &self.shown.lease
    }

    fn found(&self) -> Option<&Measure> {
        self.last.as_ref()
    }

    fn bytes(&self) -> Option<u64> {
        Some(self.found()?.bytes)
    }

    fn last_used(&self, now: u64) -> Option<u64> {
        let found = self.found()?;
        let scan = scan::Scan {
            newest: found.newest,
            bytes: found.bytes,
            own: found.bytes,
        };
        Some(self.lease().last_used(&scan, now))
    }

    /// Whether the folder is larger than its max.
    fn is_over(&self) -> bool {
        self.bytes()
            .zip(self.shown.max)
            .is_some_and(|(bytes, max)| bytes > max)
    }

    /// When cleanup may delete it, for its age or its size.
    fn due_at(&self, now: u64) -> Option<u64> {
        let used = self.last_used(now)?;
        let due = self.shown.due_at(used);
        Some(match self.is_over() {
            true => due.min(used.saturating_add(OVERSIZE_QUIET)),
            false => due,
        })
    }

    /// The time left, or how long cleanup is late, after a minus.
    fn expires(&self, now: u64) -> Option<String> {
        let due = self.due_at(now)?;
        Some(match now.saturating_sub(due) {
            late if late >= 60 => format!("-{}", duration::format(late)),
            _ => duration::format(due.saturating_sub(now)),
        })
    }

    fn status(&self, now: u64) -> Status {
        match (&self.last, &self.problem) {
            (None, None) => Status::Checking,
            (Some(_), None) if self.pending => Status::Checking,
            (None, Some(_)) => Status::Unreadable,
            // An old size cannot show that a folder is due.
            (Some(_), Some(_)) => Status::Stale,
            (Some(Measure { busy: None, .. }), None) => Status::Unknown,
            (
                Some(Measure {
                    busy: Some(true), ..
                }),
                None,
            ) => Status::Active,
            (Some(found), None) => {
                let due = match self.last_used(now) {
                    Some(used) if now > self.shown.due_at(used) => true,
                    Some(used) => self.is_over() && now.saturating_sub(used) >= OVERSIZE_QUIET,
                    None => false,
                };
                // A walk this old may have missed later use.
                match due && now.saturating_sub(found.at) > STALE_AFTER {
                    true => Status::Stale,
                    false if due => Status::Due,
                    false => Status::Idle,
                }
            }
        }
    }
}

/// A storage space, or the sublet folder, with its free space.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    /// The space's ID, or `None` for the sublet folder.
    id: Option<String>,
    name: String,
    limit: Option<u64>,
    /// Free bytes and the pool they come from, or why the space cannot be used.
    disk: Result<(u64, String), String>,
}

enum Update {
    /// The leases that exist, before their folders are measured.
    Leases(Vec<Shown>, usize),
    Measured(String, Folder, Result<Measure, String>),
    /// Walks saved by an earlier dashboard or by cleanup, shown while
    /// processes are listed.
    Saved(Vec<(String, Folder, Measure)>),
    /// The spaces in the order they are tried, the sublet folder last.
    Places(Vec<Place>),
    /// Spaces that macOS keeps from an agent's app, one line each.
    Blocked(Vec<String>),
    /// The result of a change.
    Message(String),
    /// What terminating folders unused for this long would delete.
    Preview(u64, Result<Tally, String>),
    /// Why records or processes cannot be read, if they cannot.
    ListError(Option<String>),
    ProcessError(Option<String>),
    /// The run records and host numbers.
    Runs(Box<runlist::Snapshot>),
}

/// What the table lists. `w` switches between them, so the minimum size
/// still holds.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Listing {
    Folders,
    Runs,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sort {
    Due,
    Size,
    Used,
    Project,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Self::Due => Self::Size,
            Self::Size => Self::Used,
            Self::Used => Self::Project,
            Self::Project => Self::Due,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Due => "expires",
            Self::Size => "size",
            Self::Used => "last used",
            Self::Project => "project",
        }
    }
}

/// What the free space in the header covers.
#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    /// All connected disks together.
    Total,
    /// Each space side by side.
    Each,
    /// One space, whose leases are the only ones listed.
    Space,
}

impl View {
    fn next(self) -> Self {
        match self {
            Self::Total => Self::Each,
            Self::Each => Self::Space,
            Self::Space => Self::Total,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Total => "total",
            Self::Each => "each",
            Self::Space => "space",
        }
    }
}

/// An open dialog, holding the lease chosen when it opened.
#[derive(Clone, PartialEq, Debug)]
enum Dialog {
    Release {
        id: String,
        folder: Folder,
        what: String,
    },
    Lifespan {
        id: String,
        folder: Folder,
        what: String,
        current: String,
        input: String,
        error: bool,
    },
    /// Asks how long a folder must be unused to be terminated.
    Cutoff { input: String, error: bool },
    /// Confirms terminating folders unused for `idle` seconds. Opens while
    /// they are counted, with no tally, so that no key pressed before the
    /// count is shown can confirm it.
    Terminate { idle: u64, tally: Option<Tally> },
    /// Confirms ending a run, or taking it off the waitlist when it has not
    /// started.
    EndRun {
        ticket: String,
        what: String,
        ending: Ending,
    },
}

/// What `r` does to a run, by the state it showed when the dialog opened.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ending {
    /// Its command and the processes under it get SIGTERM.
    Run,
    /// It is taken off the waitlist. One that started since keeps running,
    /// because the user did not agree to end it.
    Waitlist,
    /// Its processes are gone, so only its record is taken back.
    Gone,
}

#[derive(PartialEq, Debug)]
enum Action {
    None,
    Quit,
    Release(String, Folder),
    SetIdle(String, Folder, u64),
    /// Counts what terminating would delete, without deleting it.
    Preview(u64),
    /// Deletes the folders that a preview counted, if they are still due.
    Terminate(u64, Tally),
    /// Ends the run with this ticket, as `sublet release --run` does.
    EndRun(String, Ending),
}

/// What `sublet terminate --idle` deletes, or would delete.
#[derive(Clone, Debug, Default, PartialEq)]
struct Tally {
    folders: usize,
    bytes: u64,
    /// Due, but in use.
    in_use: usize,
    /// Due but kept for another reason, or not checked.
    others: usize,
    /// The folders counted in `folders`.
    targets: HashSet<Target>,
}

impl Tally {
    fn add(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Deleted(deleted)
            | Outcome::WouldDelete(deleted)
            | Outcome::Trashed { deleted, .. } => {
                self.folders += 1;
                self.bytes = self.bytes.saturating_add(deleted.bytes);
                self.targets.insert(deleted.target());
            }
            Outcome::Busy { reason, .. } if reason.starts_with("in use") => self.in_use += 1,
            Outcome::Busy { .. } | Outcome::Kept { .. } => self.others += 1,
            _ => {}
        }
    }

    /// The folders, such as "3 folders".
    fn folders(&self) -> String {
        match self.folders {
            1 => "1 folder".into(),
            n => format!("{n} folders"),
        }
    }

    /// The folders that stay, if any.
    fn stays(&self) -> Option<String> {
        Some(match (self.in_use, self.others) {
            (0, 0) => return None,
            (1, 0) => "1 in use stays.".into(),
            (n, 0) => format!("{n} in use stay."),
            (0, 1) => "1 other stays.".into(),
            (0, m) => format!("{m} others stay."),
            (n, 1) => format!("{n} in use and 1 other stay."),
            (n, m) => format!("{n} in use and {m} others stay."),
        })
    }

    /// The result of a run that was to delete `planned` folders.
    fn done(&self, planned: usize) -> String {
        let bytes = text::bytes(self.bytes);
        let text = match self.folders {
            0 => "Deleted nothing.".into(),
            n if n < planned => format!("Deleted {n} of {planned} folders, {bytes}."),
            _ => format!("Deleted {}, {bytes}.", self.folders()),
        };
        match planned.saturating_sub(self.folders) {
            0 => text,
            1 => format!(
                "{text} 1 stays, because it was used since the check or could not be deleted."
            ),
            n => format!(
                "{text} {n} stay, because they were used since the check or could not be deleted."
            ),
        }
    }
}

/// Runs `sublet terminate --idle`. Without `only`, only counts what it would
/// delete. With `only`, deletes those folders that are still due, and no
/// others.
fn terminate(
    store: &Store,
    idle: u64,
    only: Option<HashSet<Target>>,
    github: &mut GitHub,
) -> Result<Tally> {
    let mut tally = Tally::default();
    let dry_run = only.is_none();
    let mut store = store.capped(idle);
    if let Some(only) = only {
        store = store.only(only);
    }
    store.reap(dry_run, github, |outcome| tally.add(&outcome))?;
    Ok(tally)
}

/// Why nothing can be deleted while `sublet reap` runs.
const CLEANING: &str =
    "Cleanup is running now. Try again when it is done; `sublet service status` shows it.";

struct App {
    theme: Theme,
    items: Vec<Item>,
    loaded: bool,
    bad: usize,
    /// `None` until the spaces are checked.
    places: Option<Vec<Place>>,
    sort: Sort,
    view: View,
    /// The space that `View::Space` shows, or `None` for the sublet folder.
    space: Option<String>,
    selected: Option<String>,
    dialog: Option<Dialog>,
    message: String,
    /// When the message goes away, unless a change is running.
    message_end: Option<Instant>,
    list_error: Option<String>,
    process_error: Option<String>,
    blocked: Vec<String>,
    /// Ends the count that `Dialog::Terminate` waits for.
    counting: Option<Arc<AtomicBool>>,
    /// Saved walks by lease ID, for leases listed after they arrive.
    saved: HashMap<String, (Folder, Measure)>,
    now: u64,
    /// Only the resize message is visible.
    small: bool,
    table: Listing,
    board: runlist::Board,
}

impl App {
    fn new(theme: Theme) -> Self {
        Self {
            theme,
            items: Vec::new(),
            loaded: false,
            bad: 0,
            places: None,
            sort: Sort::Due,
            view: View::Total,
            space: None,
            selected: None,
            dialog: None,
            message: String::new(),
            message_end: None,
            list_error: None,
            process_error: None,
            blocked: Vec::new(),
            counting: None,
            saved: HashMap::new(),
            now: scan::now(),
            small: false,
            table: Listing::Folders,
            board: runlist::Board::new(),
        }
    }

    fn update(&mut self, update: Update) {
        match update {
            Update::Leases(leases, bad) => {
                let row = self.row();
                let mut old: HashMap<_, _> = self
                    .items
                    .drain(..)
                    .map(|item| (item.lease().id.clone(), item))
                    .collect();
                self.items = leases
                    .into_iter()
                    .map(|shown| {
                        // A new folder has not been measured.
                        let old = old
                            .remove(&shown.lease.id)
                            .filter(|item| is_same(item.shown.folder, shown.folder));
                        let saved = || {
                            let (folder, measure) = self.saved.get(&shown.lease.id)?;
                            is_same(*folder, shown.folder).then(|| measure.clone())
                        };
                        let (last, problem, pending) = match old {
                            Some(item) => (item.last, item.problem, item.pending),
                            None => match saved() {
                                Some(measure) => (Some(measure), None, true),
                                None => (None, None, false),
                            },
                        };
                        Item {
                            shown,
                            last,
                            problem,
                            pending,
                        }
                    })
                    .collect();
                self.bad = bad;
                self.loaded = true;
                self.arrange(row);
            }
            Update::Measured(id, folder, measure) => {
                let row = self.row();
                let same = |i: &&mut Item| i.lease().id == id && is_same(i.shown.folder, folder);
                // A folder that was replaced meanwhile is measured next time.
                if let Some(item) = self.items.iter_mut().find(same) {
                    item.pending = false;
                    match measure {
                        Ok(measure) => {
                            item.last = Some(measure);
                            item.problem = None;
                        }
                        // The last good size stays, marked stale.
                        Err(error) => item.problem = Some(error),
                    }
                }
                self.arrange(row);
            }
            Update::Saved(saved) => {
                let row = self.row();
                for (id, folder, measure) in saved {
                    let fresh = |i: &&mut Item| {
                        i.lease().id == id && is_same(i.shown.folder, folder) && i.last.is_none()
                    };
                    if let Some(item) = self.items.iter_mut().find(fresh) {
                        item.last = Some(measure.clone());
                        item.pending = true;
                    }
                    self.saved.insert(id, (folder, measure));
                }
                self.arrange(row);
            }
            Update::Places(places) => {
                let row = self.row();
                self.places = Some(places);
                self.arrange(row);
            }
            Update::Blocked(blocked) => self.blocked = blocked,
            Update::Message(message) => {
                self.message = message;
                self.message_end = Some(Instant::now() + MESSAGE_TIME);
            }
            Update::Preview(idle, result) => {
                let waiting = matches!(
                    &self.dialog,
                    Some(Dialog::Terminate { idle: shown, tally: None }) if *shown == idle
                );
                let message = match result {
                    // The count was canceled.
                    _ if !waiting => "Terminate was canceled".into(),
                    Err(e) => e,
                    Ok(tally) if tally.folders == 0 => {
                        let cutoff = duration::format(idle);
                        let mut text = format!("Nothing unused for {cutoff} to delete.");
                        if let Some(stays) = tally.stays() {
                            text = format!("{text} {stays}");
                        }
                        text
                    }
                    Ok(tally) => {
                        self.dialog = Some(Dialog::Terminate {
                            idle,
                            tally: Some(tally),
                        });
                        self.message.clear();
                        return;
                    }
                };
                if waiting {
                    self.dialog = None;
                }
                self.update(Update::Message(message));
            }
            Update::ListError(error) => self.list_error = error,
            Update::ProcessError(error) => self.process_error = error,
            Update::Runs(snapshot) => self.board.update(*snapshot),
        }
    }

    /// Shows a message until the running change finishes.
    fn working(&mut self) {
        self.message = "Working".into();
        self.message_end = None;
    }

    fn clear_message(&mut self) {
        if self.message_end.take().is_some() {
            self.message.clear();
        }
    }

    /// The line below the table.
    fn note(&self) -> String {
        if !self.message.is_empty() {
            return self.message.clone();
        }
        if self.table == Listing::Runs {
            return self.board.note(self.now, self.theme.unicode);
        }
        if let Some(error) = &self.list_error {
            return error.clone();
        }
        let selected = self.index().map(|i| &self.items[i]);
        let mut note = match selected {
            None => String::new(),
            Some(item) => {
                let lease = item.lease();
                let mut note = String::new();
                if self.view != View::Space && self.groups().len() > 1 {
                    note.push_str(&format!("space: {}  ", self.space_name(&lease.space)));
                }
                // A long path may be cut off, so it comes last.
                if let Some(agent) = &lease.agent {
                    note.push_str(&format!("agent: {agent}  "));
                }
                if item.shown.orphan {
                    note.push_str("(missing) ");
                }
                note.push_str(&lease.project.display().to_string());
                if let Some(merge) = lease.merge_note() {
                    note = format!("until: {merge}  {note}");
                }
                if let Some(max) = item.shown.max.filter(|_| item.is_over()) {
                    note = format!("over max {}  {note}", text::bytes(max));
                }
                if let Some(found) = item.found() {
                    let age = self.now.saturating_sub(found.at);
                    if age >= 60 {
                        note = format!("measured {} ago  {note}", duration::format(age));
                    }
                }
                if let Some(error) = &item.problem {
                    note = format!("{error}  {note}");
                }
                note
            }
        };
        if let Some(error) = &self.process_error {
            note = format!("{error}  {note}");
        }
        if !self.blocked.is_empty() {
            let lines = self.blocked.join(". ");
            note = format!("{lines}. Run `sublet space list`.  {note}");
        }
        if self.bad > 0 {
            note = format!(
                "{} unreadable records. Run `sublet list`.  {note}",
                self.bad
            );
        }
        note
    }

    /// The selected lease's position in `items`, if it is listed.
    fn index(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        let index = self.items.iter().position(|item| item.lease().id == *id)?;
        self.lists(&self.items[index]).then_some(index)
    }

    /// The selected lease's position among the listed ones.
    fn row(&self) -> Option<usize> {
        let index = self.index()?;
        self.listed().iter().position(|i| *i == index)
    }

    /// Whether the table lists this lease.
    fn lists(&self, item: &Item) -> bool {
        self.view != View::Space || item.lease().space == self.current()
    }

    /// The positions in `items` of the leases that the table lists.
    fn listed(&self) -> Vec<usize> {
        let current = self.current();
        (0..self.items.len())
            .filter(|i| self.view != View::Space || self.items[*i].lease().space == current)
            .collect()
    }

    /// The space that `View::Space` shows, or the first one if it is gone.
    fn current(&self) -> Option<String> {
        let groups = self.groups();
        match groups.contains(&self.space) {
            true => self.space.clone(),
            false => groups[0].clone(),
        }
    }

    /// The position of the shown space in `groups()`, from 0.
    fn position(&self) -> usize {
        let current = self.current();
        self.groups()
            .iter()
            .position(|id| *id == current)
            .unwrap_or(0)
    }

    /// Sorts, and keeps the same lease selected. If it is gone, selects the row
    /// that took its place.
    fn arrange(&mut self, row: Option<usize>) {
        let now = self.now;
        // Breaks ties the same way each time.
        let place = |item: &Item| {
            let lease = item.lease();
            (lease.project.clone(), lease.name.clone())
        };
        match self.sort {
            Sort::Due => self
                .items
                .sort_by_cached_key(|i| (i.due_at(now).unwrap_or(u64::MAX), place(i))),
            Sort::Size => self
                .items
                .sort_by_cached_key(|i| (std::cmp::Reverse(i.bytes()), place(i))),
            Sort::Used => self
                .items
                .sort_by_cached_key(|i| (std::cmp::Reverse(i.last_used(now)), place(i))),
            Sort::Project => self.items.sort_by_cached_key(place),
        }
        if self.index().is_none() {
            let listed = self.listed();
            let row = row.unwrap_or(0).min(listed.len().saturating_sub(1));
            self.selected = listed.get(row).map(|i| self.items[*i].lease().id.clone());
        }
    }

    /// The spaces in the order they are tried, then any that leases name but
    /// that are not known, then the sublet folder.
    fn groups(&self) -> Vec<Option<String>> {
        let mut groups: Vec<_> = self
            .places
            .iter()
            .flatten()
            .map(|place| place.id.clone())
            .filter(Option::is_some)
            .collect();
        let mut unknown: Vec<_> = self
            .items
            .iter()
            .map(|item| &item.lease().space)
            .filter(|id| id.is_some() && !groups.contains(id))
            .cloned()
            .collect();
        unknown.sort_unstable();
        unknown.dedup();
        groups.extend(unknown);
        groups.push(None);
        groups
    }

    fn place(&self, id: &Option<String>) -> Option<&Place> {
        self.places.iter().flatten().find(|place| place.id == *id)
    }

    fn space_name(&self, id: &Option<String>) -> String {
        let name = match (self.place(id), id) {
            (Some(place), _) => place.name.clone(),
            (None, None) => LOCAL.into(),
            (None, Some(_)) if self.places.is_none() => "space".into(),
            (None, Some(_)) => "unknown space".into(),
        };
        text::clean(&name, self.theme.unicode)
    }

    /// Shows the next or the previous space.
    fn turn(&mut self, forward: bool) {
        let groups = self.groups();
        let (count, at) = (groups.len(), self.position());
        let at = if forward {
            (at + 1) % count
        } else {
            (at + count - 1) % count
        };
        self.space = groups[at].clone();
        self.arrange(None);
    }

    /// Free space on all connected disks, each pool of free space counted once.
    fn free(&self) -> Option<u64> {
        let places = self.places.as_ref()?;
        let mut disks = HashSet::new();
        let mut free: u64 = 0;
        for (bytes, disk) in places.iter().filter_map(|p| p.disk.as_ref().ok()) {
            if disks.insert(disk) {
                free = free.saturating_add(*bytes);
            }
        }
        Some(free)
    }

    fn step(&mut self, by: isize) {
        let listed = self.listed();
        let last = listed.len().saturating_sub(1);
        let row = self.row().unwrap_or(0).saturating_add_signed(by).min(last);
        self.selected = listed.get(row).map(|i| self.items[*i].lease().id.clone());
    }

    /// The whole project path, or its end when it is too long for a dialog.
    fn locate(&self, lease: &Lease) -> String {
        let path = text::clean(&lease.project.display().to_string(), self.theme.unicode);
        if Line::raw(path.as_str()).width() <= 50 {
            return path;
        }
        // Wide characters take two cells.
        let mut end = path.as_str();
        while Line::raw(end).width() > 47 {
            let mut chars = end.chars();
            chars.next();
            end = chars.as_str();
        }
        format!("...{end}")
    }

    fn describe(&self, lease: &Lease) -> String {
        text::clean(&lease.label(), self.theme.unicode)
    }

    fn key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return if key.code == KeyCode::Char('c') {
                Action::Quit
            } else {
                Action::None
            };
        }
        if self.small {
            return match key.code {
                KeyCode::Char('q') | KeyCode::Esc => Action::Quit,
                _ => Action::None,
            };
        }
        self.clear_message();
        match self.dialog.take() {
            Some(Dialog::Release { id, folder, what }) => match key.code {
                KeyCode::Char('y' | 'Y') => return Action::Release(id, folder),
                KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc => {}
                _ => self.dialog = Some(Dialog::Release { id, folder, what }),
            },
            Some(Dialog::Lifespan {
                id,
                folder,
                what,
                current,
                mut input,
                mut error,
            }) => {
                match key.code {
                    KeyCode::Esc => return Action::None,
                    KeyCode::Enter => match duration::parse(&input) {
                        Ok(idle) => return Action::SetIdle(id, folder, idle),
                        Err(_) => error = true,
                    },
                    KeyCode::Backspace => {
                        input.pop();
                        error = false;
                    }
                    KeyCode::Char(c) if c.is_ascii_alphanumeric() && input.len() < 8 => {
                        input.push(c);
                        error = false;
                    }
                    _ => {}
                }
                self.dialog = Some(Dialog::Lifespan {
                    id,
                    folder,
                    what,
                    current,
                    input,
                    error,
                });
            }
            Some(Dialog::Cutoff {
                mut input,
                mut error,
            }) => {
                match key.code {
                    KeyCode::Esc => return Action::None,
                    KeyCode::Enter => match duration::parse(&input) {
                        Ok(idle) => {
                            // Keys go to this dialog while the folders are counted.
                            self.dialog = Some(Dialog::Terminate { idle, tally: None });
                            return Action::Preview(idle);
                        }
                        Err(_) => error = true,
                    },
                    KeyCode::Backspace => {
                        input.pop();
                        error = false;
                    }
                    KeyCode::Char(c) if c.is_ascii_alphanumeric() && input.len() < 8 => {
                        input.push(c);
                        error = false;
                    }
                    _ => {}
                }
                self.dialog = Some(Dialog::Cutoff { input, error });
            }
            Some(Dialog::Terminate { idle, tally }) => match (key.code, tally) {
                (KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc, _) => {
                    // A count that still runs reads disks for nothing.
                    if let Some(stop) = self.counting.take() {
                        stop.store(true, Ordering::Relaxed);
                    }
                }
                // Only once the count is shown.
                (KeyCode::Char('y' | 'Y'), Some(tally)) => return Action::Terminate(idle, tally),
                (_, tally) => self.dialog = Some(Dialog::Terminate { idle, tally }),
            },
            Some(Dialog::EndRun {
                ticket,
                what,
                ending,
            }) => match key.code {
                KeyCode::Char('y' | 'Y') => return Action::EndRun(ticket, ending),
                KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc => {}
                _ => {
                    self.dialog = Some(Dialog::EndRun {
                        ticket,
                        what,
                        ending,
                    })
                }
            },
            None if self.table == Listing::Runs => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
                KeyCode::Up | KeyCode::Char('k') => self.board.step(-1),
                KeyCode::Down | KeyCode::Char('j') => self.board.step(1),
                KeyCode::PageUp => self.board.step(-10),
                KeyCode::PageDown => self.board.step(10),
                KeyCode::Home => self.board.step(isize::MIN),
                KeyCode::End => self.board.step(isize::MAX),
                KeyCode::Char('s') => self.board.next_sort(),
                KeyCode::Char('w') => self.table = Listing::Folders,
                KeyCode::Char('r') => self.dialog = self.board.dialog(self.theme.unicode),
                _ => {}
            },
            None => {
                let chosen = self.index().map(|i| &self.items[i].shown);
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
                    KeyCode::Up | KeyCode::Char('k') => self.step(-1),
                    KeyCode::Down | KeyCode::Char('j') => self.step(1),
                    KeyCode::PageUp => self.step(-10),
                    KeyCode::PageDown => self.step(10),
                    KeyCode::Home => self.step(isize::MIN),
                    KeyCode::End => self.step(isize::MAX),
                    KeyCode::Char('s') => {
                        self.sort = self.sort.next();
                        self.arrange(self.row());
                    }
                    KeyCode::Char('f') => {
                        self.view = self.view.next();
                        if self.view == View::Space {
                            // Start with the space of the selected lease.
                            self.space = match chosen {
                                Some(shown) => shown.lease.space.clone(),
                                None => self.current(),
                            };
                        }
                        self.arrange(None);
                    }
                    KeyCode::Char('w') => self.table = Listing::Runs,
                    KeyCode::Tab if self.view == View::Space => self.turn(true),
                    KeyCode::BackTab if self.view == View::Space => self.turn(false),
                    KeyCode::Char('r') => {
                        self.dialog = chosen.map(|shown| Dialog::Release {
                            id: shown.lease.id.clone(),
                            folder: shown.folder,
                            what: self.locate(&shown.lease),
                        });
                    }
                    KeyCode::Char('e') => {
                        self.dialog = chosen.map(|shown| Dialog::Lifespan {
                            id: shown.lease.id.clone(),
                            folder: shown.folder,
                            what: self.locate(&shown.lease),
                            current: format!(
                                "Now {}{}",
                                duration::format(shown.lease.idle),
                                if shown.lease.merge.is_some() {
                                    ", or sooner after a merge"
                                } else {
                                    ""
                                }
                            ),
                            input: String::new(),
                            error: false,
                        });
                    }
                    KeyCode::Char('t') => {
                        self.dialog = Some(Dialog::Cutoff {
                            input: String::new(),
                            error: false,
                        });
                    }
                    _ => {}
                }
            }
        }
        Action::None
    }

    fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.small = area.width < MIN_WIDTH || area.height < MIN_HEIGHT;
        if self.small {
            self.dialog = None;
            let text = format!("Resize to at least {MIN_WIDTH} by {MIN_HEIGHT}. Press q to quit.");
            let paragraph = Paragraph::new(text).wrap(Wrap { trim: true });
            frame.render_widget(paragraph, area);
            return;
        }
        if self.message_end.is_some_and(|end| Instant::now() >= end) {
            self.clear_message();
        }
        let note = self.note();
        let note = text::clean(&note, self.theme.unicode);
        // Wrapping at words leaves gaps, so allow for one more line.
        let lines_of = |text: &str| {
            let lines = Line::raw(text).width().div_ceil(usize::from(area.width));
            lines + usize::from(lines > 1)
        };
        let mut height = lines_of(&note).clamp(1, 4);
        let mut text = Vec::new();
        // A line about memory pressure comes before the note on runs.
        if self.table == Listing::Runs
            && let Some(pressure) = self.board.pressure(self.theme)
        {
            height += lines_of(&pressure.to_string()).max(1);
            text.push(pressure);
        }
        text.push(Line::raw(note));
        let height = height.min(6) as u16;
        let note = Paragraph::new(text).wrap(Wrap { trim: true });
        let [header, body, message, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(height),
            Constraint::Length(1),
        ])
        .areas(area);
        self.render_header(frame, header);
        if self.table == Listing::Runs {
            self.board.render(frame, body, self.theme, self.now);
        } else if self.items.is_empty() {
            self.render_empty(frame, body);
        } else {
            self.render_table(frame, body);
        }
        frame.render_widget(note, message);
        let arrows = if self.theme.unicode {
            "↑↓"
        } else {
            "up/down"
        };
        let tab = if self.view == View::Space {
            "tab space  "
        } else {
            ""
        };
        // Narrow terminals leave out what is chosen, then hints, then the
        // arrows.
        let sort = self.sort.label();
        let view = self.view.label();
        let choices = match self.table {
            Listing::Folders => {
                let mut choices = vec![
                    format!(
                        " {arrows} select  {tab}w runs  r release  e lifespan  t terminate  \
                     s sort:{sort}  f free:{view}  q quit"
                    ),
                    format!(
                        " {arrows} select  {tab}w runs  r release  e lifespan  t term  \
                     s sort:{sort}  f free:{view}  q quit"
                    ),
                    format!(
                        " {arrows} select  {tab}w runs  r release  e lifespan  t terminate  s sort  \
                     f free  q quit"
                    ),
                    format!(
                        " {arrows}  {tab}w runs  r release  e lifespan  t term  s sort  f free  q quit"
                    ),
                    format!(
                        " {arrows}  w runs  r release  e lifespan  t term  s sort  f free  q quit"
                    ),
                    " w runs  r release  e lifespan  t term  s sort  f free  q quit".into(),
                    " w runs  r release  e life  t term  s sort  f free  q quit".into(),
                ];
                // With one space shown, `tab` matters more than `w`.
                if self.view == View::Space {
                    choices.insert(
                        4,
                        format!(
                            " {arrows}  {tab}r release  e lifespan  t term  s sort  f free  q quit"
                        ),
                    );
                }
                choices
            }
            Listing::Runs => {
                let sort = self.board.sort.label();
                vec![
                    format!(" {arrows} select  w folders  r end run  s sort:{sort}  q quit"),
                    format!(" {arrows} select  w folders  r end run  s sort  q quit"),
                    format!(" {arrows}  w folders  r end run  s sort  q quit"),
                    " w folders  r end run  s sort  q quit".into(),
                ]
            }
        };
        let fits = |help: &&String| Line::raw(help.as_str()).width() <= usize::from(area.width);
        let last = choices.last().cloned().unwrap_or_default();
        let help = choices.iter().find(fits).cloned().unwrap_or(last);
        frame.render_widget(
            Paragraph::new(help).style(self.theme.fg(Color::DarkGray)),
            keys,
        );
        if let Some(dialog) = &self.dialog {
            self.render_dialog(frame, area, dialog);
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let bold = self.theme.fg(Color::Cyan).add_modifier(Modifier::BOLD);
        let title = format!(" {} sublet", brand::icon(self.theme.unicode));
        let room = usize::from(area.width).saturating_sub(Line::raw(title.as_str()).width() + 2);
        let summary = format!("{} ", self.summary(room));
        let width = Line::raw(summary.as_str()).width() as u16;
        let [left, right] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(width)]).areas(area);
        frame.render_widget(Paragraph::new(Span::styled(title, bold)), left);
        frame.render_widget(Paragraph::new(summary), right);
    }

    /// The leases, what they use and the free space, in `room` cells. The
    /// count goes first when there is not room, then spaces in `View::Each`.
    fn summary(&self, room: usize) -> String {
        if !self.loaded {
            return String::new();
        }
        let listed: Vec<_> = self.listed().into_iter().map(|i| &self.items[i]).collect();
        let total: u64 = listed.iter().filter_map(|item| item.bytes()).sum();
        let pending = listed.iter().any(|item| item.last.is_none());
        let leases = match listed.len() {
            1 => "1 lease".to_string(),
            n => format!("{n} leases"),
        };
        let leased = format!(
            "{}{} leased",
            text::bytes(total),
            if pending { "+" } else { "" }
        );
        let mut free = Vec::new();
        match self.view {
            View::Total => free.push(format!(
                "{} free",
                self.free().map_or("-".into(), text::bytes)
            )),
            View::Each => {
                let parts: Vec<_> = self
                    .places
                    .iter()
                    .flatten()
                    .map(|place| {
                        let name = text::clean(&place.name, self.theme.unicode);
                        match &place.disk {
                            Ok((bytes, _)) => format!("{name} {}", text::bytes(*bytes)),
                            Err(_) => format!("{name} away"),
                        }
                    })
                    .collect();
                let gap = if self.theme.unicode { " \u{b7} " } else { ", " };
                if parts.is_empty() {
                    free.push("- free".into());
                }
                for shown in (1..=parts.len()).rev() {
                    let mut text = format!("free: {}", parts[..shown].join(gap));
                    if shown < parts.len() {
                        text.push_str(&format!("{gap}+{}", parts.len() - shown));
                    }
                    free.push(text);
                }
                // Long names can leave no room for even one space.
                if !parts.is_empty() {
                    free.push(format!(
                        "{} free",
                        self.free().map_or("-".into(), text::bytes)
                    ));
                }
            }
            View::Space => {
                let current = self.current();
                free.push(match self.place(&current) {
                    None if self.places.is_none() => "checking".into(),
                    None => "not listed".into(),
                    Some(Place { disk: Err(_), .. }) => "unavailable".into(),
                    Some(Place {
                        disk: Ok((bytes, _)),
                        limit,
                        ..
                    }) => match limit {
                        Some(limit) => format!(
                            "{} free  limit {}",
                            text::bytes(*bytes),
                            text::bytes(*limit)
                        ),
                        None => format!("{} free", text::bytes(*bytes)),
                    },
                });
            }
        }
        let mut choices = vec![format!("{leases}  {leased}  {}", free[0])];
        choices.extend(free.iter().map(|free| format!("{leased}  {free}")));
        choices.extend(free.last().cloned());
        // Cores and memory in use by runs go first when there is not room.
        if let Some(runs) = self.board.summary(self.theme.unicode) {
            choices.insert(0, format!("{runs}  {}", choices[0]));
        }
        let fits = |text: &&String| Line::raw(text.as_str()).width() <= room;
        let last = choices.last().cloned().unwrap_or_default();
        choices.iter().find(fits).cloned().unwrap_or(last)
    }

    fn render_empty(&self, frame: &mut Frame, area: Rect) {
        let mut lines = vec![Line::raw("")];
        if self.loaded {
            for line in brand::logo(self.theme.unicode).lines() {
                lines.push(Line::raw(format!("  {line}")));
            }
            lines.push(Line::raw(""));
            lines.push(Line::raw(format!("  {}", brand::TAGLINE)));
            lines.push(Line::raw(""));
            lines.push(Line::raw("  No leases yet. Create one with:"));
            lines.push(Line::raw("  sublet lease --idle 1d"));
        } else {
            lines.push(Line::raw("  Loading"));
        }
        frame.render_widget(Paragraph::new(lines).block(self.theme.block()), area);
    }

    fn render_table(&self, frame: &mut Frame, area: Rect) {
        let agents = area.width >= AGENT_WIDTH;
        // The borders, the mark of the selected row, and the other columns
        // with a gap before each.
        let others = 2 + 2 + 9 + 3 * 8 + 4 + if agents { 12 } else { 0 };
        let room = usize::from(area.width.saturating_sub(others)).max(14);
        let row = |item: &Item| -> Row<'static> {
            let lease = item.lease();
            let ago = item.last_used(self.now).map_or("-".into(), |used| {
                duration::format(self.now.saturating_sub(used))
            });
            let left = item.expires(self.now).unwrap_or_else(|| "-".into());
            let status = item.status(self.now);
            let mut cells = vec![
                Cell::new(fit(&self.describe(lease), room, self.theme.unicode)),
                Cell::new(item.bytes().map_or("-".into(), text::bytes)),
                Cell::new(ago),
                Cell::new(left),
                Cell::new(Span::styled(status.label(), self.theme.fg(status.color()))),
            ];
            if agents {
                cells.insert(
                    1,
                    Cell::new(lease.agent.clone().unwrap_or_else(|| "-".into())),
                );
            }
            Row::new(cells)
        };
        let mut block = self.theme.block();
        if self.view == View::Space {
            let groups = self.groups();
            let gap = if self.theme.unicode { " \u{b7}" } else { "," };
            block = block.title(format!(
                " {}{gap} {} of {} ",
                self.space_name(&self.current()),
                self.position() + 1,
                groups.len()
            ));
        }
        let listed = self.listed();
        if listed.is_empty() {
            let text = format!("  No leases on {}.", self.space_name(&self.current()));
            let lines = vec![Line::raw(""), Line::raw(text)];
            frame.render_widget(Paragraph::new(lines).block(block), area);
            return;
        }
        let rows: Vec<_> = listed.iter().map(|i| row(&self.items[*i])).collect();
        let mut widths = vec![
            Constraint::Min(14),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(8),
        ];
        let mut titles = vec!["PROJECT / NAME", "SIZE", "USED", "EXPIRES", "STATUS"];
        if agents {
            widths.insert(1, Constraint::Length(11));
            titles.insert(1, "AGENT");
        }
        let header = Row::new(titles).style(Style::new().add_modifier(Modifier::BOLD));
        let table = Table::new(rows, widths)
            .header(header)
            .block(block)
            .highlight_symbol("> ")
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = TableState::new().with_selected(self.row());
        frame.render_stateful_widget(table, area, &mut state);
    }

    fn render_dialog(&self, frame: &mut Frame, area: Rect, dialog: &Dialog) {
        let (title, lines) = match dialog {
            Dialog::Release { what, id, .. } => (
                " Release ",
                vec![
                    Line::raw("Delete this folder and everything in it?"),
                    Line::raw(what.clone()),
                    Line::raw(id.clone()),
                    Line::raw(""),
                    Line::raw("y delete   n cancel"),
                ],
            ),
            Dialog::Lifespan {
                what,
                current,
                input,
                error,
                id,
                ..
            } => (
                " Lifespan ",
                vec![
                    Line::raw(what.clone()),
                    Line::raw(id.clone()),
                    Line::raw(current.clone()),
                    Line::raw(format!("Delete after this long unused: {input}_")),
                    Line::raw(if *error {
                        "Use 15m to 365d, such as 12h, 2d or 1mo"
                    } else {
                        ""
                    }),
                    Line::raw("Enter save   Esc cancel"),
                ],
            ),
            Dialog::Cutoff { input, error } => (
                " Terminate ",
                vec![
                    Line::raw("Delete every folder unused for this long,"),
                    Line::raw("whatever its lifespan."),
                    Line::raw(format!("Unused for: {input}_")),
                    Line::raw(if *error {
                        "Use 15m to 365d, such as 12h, 2d or 1mo"
                    } else {
                        ""
                    }),
                    Line::raw(""),
                    Line::raw("Enter check   Esc cancel"),
                ],
            ),
            Dialog::Terminate { idle, tally: None } => (
                " Terminate ",
                vec![
                    Line::raw(format!(
                        "Counting folders unused for {} or more.",
                        duration::format(*idle)
                    )),
                    Line::raw(""),
                    Line::raw(""),
                    Line::raw(""),
                    Line::raw("Esc cancel"),
                ],
            ),
            Dialog::EndRun {
                ticket,
                what,
                ending: Ending::Run,
            } => (
                " End run ",
                vec![
                    Line::raw(format!("End run {ticket}?")),
                    Line::raw(what.clone()),
                    Line::raw("Its command and the processes under it get SIGTERM,"),
                    Line::raw("and SIGKILL if they still run 10 seconds later."),
                    Line::raw(""),
                    Line::raw("y end   n cancel"),
                ],
            ),
            Dialog::EndRun {
                ticket,
                what,
                ending: Ending::Gone,
            } => (
                " Take back run ",
                vec![
                    Line::raw(format!("Take back run {ticket}?")),
                    Line::raw(what.clone()),
                    Line::raw("Its sublet process and command are gone,"),
                    Line::raw("so nothing gets a signal."),
                    Line::raw(""),
                    Line::raw("y take back   n cancel"),
                ],
            ),
            Dialog::EndRun {
                ticket,
                what,
                ending: Ending::Waitlist,
            } => (
                " Take off waitlist ",
                vec![
                    Line::raw(format!("Take run {ticket} off the waitlist?")),
                    Line::raw(what.clone()),
                    Line::raw("Its sublet run exits with 75, and nothing runs."),
                    Line::raw(""),
                    Line::raw(""),
                    Line::raw("y remove   n cancel"),
                ],
            ),
            Dialog::Terminate {
                idle,
                tally: Some(tally),
            } => (
                " Terminate ",
                vec![
                    Line::raw(format!(
                        "Delete {} unused for {} or more?",
                        tally.folders(),
                        duration::format(*idle)
                    )),
                    Line::raw(format!("They use {}.", text::bytes(tally.bytes))),
                    Line::raw(tally.stays().unwrap_or_default()),
                    Line::raw(""),
                    Line::raw("y delete   n cancel"),
                ],
            ),
        };
        let width = 54.min(area.width);
        let dialog = Rect {
            x: (area.width - width) / 2,
            y: (area.height - 8) / 2,
            width,
            height: 8,
        };
        frame.render_widget(Clear, dialog);
        frame.render_widget(
            Paragraph::new(lines).block(self.theme.block().title(title)),
            dialog,
        );
    }
}

/// Shortens the project in `project / name` to fit `room` cells. The name at
/// the end is what tells rows apart.
fn fit(label: &str, room: usize, unicode: bool) -> String {
    let width = |text: &str| Line::raw(text).width();
    let dots = if unicode { "\u{2026}" } else { "..." };
    if width(label) <= room {
        return label.into();
    }
    let Some((project, name)) = label.rsplit_once(" / ") else {
        return label.into();
    };
    let mut project = project.to_string();
    while project.pop().is_some() {
        let short = format!("{project}{dots} / {name}");
        if width(&short) <= room {
            return short;
        }
    }
    name.into()
}

/// Names the free space a disk draws on. APFS volumes in one container share
/// it, and their device is the container's, such as /dev/disk3 for
/// /dev/disk3s5 or /dev/disk3s1s1.
fn pool(kind: &str, from: &str) -> String {
    if kind == "apfs"
        && let Some(rest) = from.strip_prefix("/dev/disk")
    {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            return format!("/dev/disk{}", &rest[..digits]);
        }
    }
    from.into()
}

/// Runs `work` every few seconds, or when woken, until the dashboard closes.
fn repeat(wake: &Receiver<()>, work: impl FnMut() -> Result<(), Closed>) {
    repeat_every(wake, REFRESH, work);
}

/// Runs `work` every `every`, or when woken, until the dashboard closes.
fn repeat_every(
    wake: &Receiver<()>,
    every: Duration,
    mut work: impl FnMut() -> Result<(), Closed>,
) {
    while work().is_ok() {
        match wake.recv_timeout(every) {
            Err(RecvTimeoutError::Disconnected) => return,
            _ => while wake.try_recv().is_ok() {},
        }
    }
}

/// The dashboard no longer receives updates.
struct Closed;

impl From<mpsc::SendError<Update>> for Closed {
    fn from(_: mpsc::SendError<Update>) -> Self {
        Self
    }
}

/// Reads the records, which stays fast while folders are measured.
fn list(store: &Store, updates: &Sender<Update>) -> Result<(), Closed> {
    let result = store.show();
    let error = result.as_ref().err().map(|e| format!("{e:#}"));
    updates.send(Update::ListError(error))?;
    if let Ok((leases, bad)) = result {
        updates.send(Update::Leases(leases, bad.len()))?;
    }
    Ok(())
}

/// Checks each space and the sublet folder, which can wait for a slow disk.
fn places(store: &Store, updates: &Sender<Update>) -> Result<(), Closed> {
    fn disk(path: &Path) -> Result<(u64, String), String> {
        let path = path.to_path_buf();
        crate::run::limited(space::LIMIT, move || {
            // `statvfs` cannot count the blocks of a large disk.
            let stat = rustix::fs::statfs(&path)?;
            let text = |chars: &[std::ffi::c_char]| -> String {
                let bytes: Vec<u8> = chars
                    .iter()
                    .map(|c| *c as u8)
                    .take_while(|c| *c != 0)
                    .collect();
                String::from_utf8_lossy(&bytes).into_owned()
            };
            let free = stat.f_bavail.saturating_mul(stat.f_bsize.into());
            let pool = pool(&text(&stat.f_fstypename), &text(&stat.f_mntfromname));
            Ok((free, pool))
        })
        .map_err(|e| format!("{e:#}"))
    }
    // Records that cannot be read are reported by `list`.
    let spaces = store.spaces().unwrap_or_default();
    let mut places: Vec<_> = spaces
        .into_iter()
        .map(|space| Place {
            disk: space
                .check()
                .map_err(|e| format!("{e:#}"))
                .and_then(|()| disk(&space.path)),
            id: Some(space.id),
            name: space.name,
            limit: space.limit,
        })
        .collect();
    places.push(Place {
        id: None,
        name: LOCAL.into(),
        limit: store.local_limit().ok().flatten(),
        disk: disk(store.root()),
    });
    let now = crate::scan::now();
    let blocked = blocked::load(store, now)
        .iter()
        .filter_map(|block| {
            let place = places
                .iter()
                .find(|p| p.id.as_ref() == Some(&block.space))?;
            Some(blocked::line(block, &place.name, now))
        })
        .collect();
    updates.send(Update::Places(places))?;
    updates.send(Update::Blocked(blocked))?;
    Ok(())
}

/// A folder walked longer ago than this is not shown as due, because it may
/// have been used since.
const STALE_AFTER: u64 = 30 * 60;
/// A walk is repeated after this many times as long as it took.
const WALK_SPACING: u64 = 30;
/// The least time between walks of one folder.
const WALK_MIN: Duration = Duration::from_secs(30);
/// The most time between walks of one folder that is not in use.
const WALK_MAX: Duration = Duration::from_secs(15 * 60);
/// The time between walks of a folder that is too big to walk in time.
const WALK_FAILED: Duration = Duration::from_secs(2 * 60 * 60);
/// How long a folder never walked is walked before the others get a turn.
const QUICK_WALK: Duration = Duration::from_secs(2);
/// The least time between saves of the walks.
const SAVE_EVERY: Duration = Duration::from_secs(5);

/// What the dashboard knows about each folder's walks across passes, so that
/// a large folder is not walked on every pass.
struct Schedule {
    walks: HashMap<String, Walk>,
    /// Folders were walked since the last save.
    unsaved: bool,
    saved_at: Option<Instant>,
    /// The saved walks are not shown yet.
    loaded: bool,
    /// When this pass listed the leases, in Unix seconds. Walks that another
    /// writer saved since are kept, even of leases this list lacks.
    listed_at: u64,
}

/// Whether what was measured is the folder shown, if it exists at all.
fn is_same(one: Folder, other: Folder) -> bool {
    one == other || is_same_folder(one, other)
}

#[derive(Clone)]
struct Walk {
    folder: Folder,
    /// The last walk that worked.
    found: Option<scans::Saved>,
    /// When the last walk, good or not, finished, in Unix seconds.
    at: u64,
    took: Duration,
    /// The last walk failed. One that only ran out of time waits like any
    /// other, and other errors are tried again on the next pass.
    failed: Option<bool>,
    /// The folder was in use at some point since the last walk.
    was_busy: bool,
    /// What the last walk saw, if it ran out of time.
    stopped: Option<scans::Saved>,
}

impl Walk {
    fn from_saved(saved: scans::Saved) -> Self {
        Self {
            folder: saved.folder,
            found: (!saved.partial).then_some(saved),
            at: saved.at,
            took: Duration::from_millis(saved.took_ms),
            // One that had less time than the dashboard gives is tried again.
            failed: saved
                .partial
                .then_some(saved.took_ms >= SCAN_LIMIT.as_millis() as u64),
            was_busy: false,
            stopped: saved.partial.then_some(saved),
        }
    }

    /// Whether the folder should be walked now, given whether it is in use.
    fn is_due(&self, folder: Folder, busy: Option<bool>, now: u64) -> bool {
        if !is_same_folder(self.folder, folder) || self.failed == Some(false) {
            return true;
        }
        // It stopped being used, so its last use and size have moved on.
        if self.failed.is_none() && self.was_busy && busy == Some(false) {
            return true;
        }
        let wait = match self.failed {
            // It would most likely run out of time again.
            Some(true) => WALK_FAILED,
            _ => self
                .took
                .saturating_mul(WALK_SPACING as u32)
                .clamp(WALK_MIN, WALK_MAX),
        };
        now.saturating_sub(self.at) >= wait.as_secs()
    }
}

impl Schedule {
    fn new() -> Self {
        Self {
            walks: HashMap::new(),
            unsaved: false,
            saved_at: None,
            loaded: false,
            listed_at: 0,
        }
    }

    /// Starts from the walks that an earlier dashboard saved.
    fn load(store: &Store) -> Self {
        let mut schedule = Self::new();
        schedule.walks = scans::load(store.root())
            .into_iter()
            .map(|(id, saved)| (id, Walk::from_saved(saved)))
            .collect();
        schedule.loaded = true;
        schedule
    }

    /// Saves the walks of the leases that still exist, at most every
    /// `SAVE_EVERY`.
    fn save(&mut self, store: &Store, leases: &[Lease], walks: &mut HashMap<String, Walk>) {
        if !self.unsaved || self.saved_at.is_some_and(|at| at.elapsed() < SAVE_EVERY) {
            return;
        }
        let ids: HashSet<_> = leases.iter().map(|lease| lease.id.as_str()).collect();
        walks.retain(|id, _| ids.contains(id.as_str()));
        let saved = walks
            .iter()
            .filter_map(|(id, walk)| {
                let found = walk
                    .found
                    .filter(|found| is_same(found.folder, walk.folder));
                Some((id.clone(), found.or(walk.stopped)?))
            })
            .collect();
        // Only a head start is lost if this fails.
        let _ = scans::save(store.root(), saved, &ids, self.listed_at);
        self.unsaved = false;
        self.saved_at = Some(Instant::now());
    }
}

fn measure(store: &Store, updates: &Sender<Update>, schedule: &mut Schedule) -> Result<(), Closed> {
    schedule.listed_at = scan::now();
    let Ok((leases, _)) = store.list() else {
        return Ok(());
    };
    let mut error = None;
    let walks = std::sync::Mutex::new(std::mem::take(&mut schedule.walks));
    let walked = AtomicBool::new(false);
    // Saved walks show at once, before processes are listed, which can
    // take seconds.
    if schedule.loaded {
        let saved = walks
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, walk)| {
                let found = walk.found?;
                let measure = Measure {
                    bytes: found.bytes,
                    newest: found.newest,
                    busy: None,
                    at: found.at,
                };
                Some((id.clone(), found.folder, measure))
            })
            .collect();
        updates.send(Update::Saved(saved))?;
    }
    // Processes are listed in each place first, the sublet folder before a
    // disk that may be slow. Each disk is waited for once.
    let mut checked: HashMap<_, Result<Option<procs::InUse>, String>> = HashMap::new();
    for on_space in [false, true] {
        for lease in leases.iter().filter(|l| l.space.is_some() == on_space) {
            checked.entry(lease.space.clone()).or_insert_with(|| {
                store.verify(lease).map_err(|e| format!("{e:#}"))?;
                // One slow answer must not hide the state of every folder.
                let busy = store
                    .leases_of(lease)
                    .and_then(|dir| procs::in_use(&dir).or_else(|_| procs::in_use(&dir)));
                if busy.is_err() {
                    store.verify(lease).map_err(|e| format!("{e:#}"))?;
                }
                error = error
                    .take()
                    .or(busy.as_ref().err().map(|e| format!("{e:#}")));
                Ok(busy.ok())
            });
        }
    }
    let checked = &checked;
    // The saved walks show before any folder is walked.
    if std::mem::take(&mut schedule.loaded) {
        let walks = walks.lock().unwrap();
        for lease in &leases {
            let Some(found) = walks.get(&lease.id).and_then(|walk| walk.found) else {
                continue;
            };
            let Some(Ok(busy)) = checked.get(&lease.space) else {
                continue;
            };
            let measure = Measure {
                bytes: found.bytes,
                newest: found.newest,
                busy: busy.as_ref().map(|busy| busy.contains_key(&lease.id)),
                at: found.at,
            };
            updates.send(Update::Measured(
                lease.id.clone(),
                found.folder,
                Ok(measure),
            ))?;
        }
    }
    // A slow disk comes after the sublet folder.
    for on_space in [false, true] {
        let mut group: Vec<_> = leases
            .iter()
            .filter(|lease| lease.space.is_some() == on_space)
            .collect();
        // Folders never walked go first, then those walked longest ago.
        {
            let walks = walks.lock().unwrap();
            group.sort_by_key(|lease| walks.get(&lease.id).map(|walk| walk.at));
        }
        // A disk that fails one folder is not waited for again.
        let away = std::sync::Mutex::new(HashMap::<Option<String>, String>::new());
        let walked = &walked;
        let measure_one = |lease: &&Lease| {
            let busy = match checked.get(&lease.space) {
                Some(Ok(busy)) => busy,
                Some(Err(e)) => return (None, Some(Err(e.clone()))),
                None => return (None, None),
            };
            if let Some(e) = away.lock().unwrap().get(&lease.space) {
                return (None, Some(Err(e.clone())));
            }
            let busy = busy.as_ref().map(|busy| busy.contains_key(&lease.id));
            let now = scan::now();
            let folder = match store.folder(lease) {
                Ok(folder) => folder,
                Err(e) => return (None, Some(Err(format!("{e:#}")))),
            };
            let last = walks.lock().unwrap().get(&lease.id).cloned();
            if let Some(walk) = last.as_ref().filter(|walk| !walk.is_due(folder, busy, now)) {
                let mut walks = walks.lock().unwrap();
                if let Some(walk) = walks.get_mut(&lease.id) {
                    walk.was_busy |= busy == Some(true);
                }
                // A failed walk keeps its error on screen until the next one.
                if walk.failed == Some(true) {
                    return (folder, Some(Err(scan::TooSlow::default().to_string())));
                }
                let found = walk.found.filter(|_| walk.failed.is_none());
                let measure = found.map(|found| {
                    Ok(Measure {
                        bytes: found.bytes,
                        newest: found.newest,
                        busy,
                        at: found.at,
                    })
                });
                return (folder, measure);
            }
            // A folder never walked gets a short walk first, so that a few
            // large folders do not hold up the sizes of all the small ones.
            let quick = last.is_none().then_some(QUICK_WALK);
            let started = Instant::now();
            let result = store.scan_within(lease, now, quick).and_then(|scan| {
                let after = store.folder(lease)?;
                Ok((scan, after == folder))
            });
            let took = started.elapsed();
            let done = scan::now();
            // A walk that ran out of time had a disk that answered.
            if result.as_ref().is_err_and(|e| !scan::is_too_slow(e))
                && let Err(e) = store.verify(lease)
            {
                away.lock()
                    .unwrap()
                    .insert(lease.space.clone(), format!("{e:#}"));
            }
            let measure = match result {
                // It gets a full walk on the next pass, and shows as checking
                // until then.
                Err(e) if quick.is_some() && scan::is_too_slow(&e) => {
                    walks.lock().unwrap().insert(
                        lease.id.clone(),
                        Walk {
                            folder,
                            found: None,
                            at: done,
                            took,
                            failed: Some(false),
                            was_busy: busy == Some(true),
                            stopped: None,
                        },
                    );
                    None
                }
                // Replaced meanwhile, so it is measured next time.
                Ok((_, false)) => {
                    walks.lock().unwrap().remove(&lease.id);
                    None
                }
                Ok((scan, true)) => {
                    let found = scans::Saved {
                        folder,
                        bytes: scan.bytes,
                        newest: scan.newest,
                        at: done,
                        took_ms: took.as_millis().try_into().unwrap_or(u64::MAX),
                        partial: false,
                    };
                    let walk = Walk {
                        was_busy: busy == Some(true),
                        ..Walk::from_saved(found)
                    };
                    walks.lock().unwrap().insert(lease.id.clone(), walk);
                    walked.store(true, Ordering::Relaxed);
                    Some(Ok(Measure {
                        bytes: scan.bytes,
                        newest: scan.newest,
                        busy,
                        at: done,
                    }))
                }
                Err(e) => {
                    let mut walks = walks.lock().unwrap();
                    let found = walks
                        .get(&lease.id)
                        .and_then(|walk| walk.found)
                        .filter(|found| is_same(found.folder, folder));
                    let stopped = scan::seen_before_stop(&e).map(|newest| scans::Saved {
                        folder,
                        bytes: 0,
                        newest,
                        at: done,
                        took_ms: took.as_millis().try_into().unwrap_or(u64::MAX),
                        partial: true,
                    });
                    walked.fetch_or(stopped.is_some(), Ordering::Relaxed);
                    walks.insert(
                        lease.id.clone(),
                        Walk {
                            folder,
                            found,
                            at: done,
                            took,
                            failed: Some(stopped.is_some()),
                            was_busy: busy == Some(true),
                            stopped,
                        },
                    );
                    Some(Err(format!("{e:#}")))
                }
            };
            (folder, measure)
        };
        let mut closed = false;
        crate::run::each(
            &group,
            crate::run::MEASURERS,
            measure_one,
            |index, (folder, measure)| {
                let Some(measure) = measure else {
                    return true;
                };
                // Saved during a long pass too, so quitting loses little.
                schedule.unsaved |= walked.swap(false, Ordering::Relaxed);
                schedule.save(store, &leases, &mut walks.lock().unwrap());
                let id = group[index].id.clone();
                let sent = updates
                    .send(Update::ProcessError(error.clone()))
                    .and_then(|()| updates.send(Update::Measured(id, folder, measure)));
                closed = sent.is_err();
                !closed
            },
        );
        if closed {
            schedule.walks = walks.into_inner().unwrap();
            return Err(Closed);
        }
    }
    let mut walks = walks.into_inner().unwrap();
    schedule.unsaved |= walked.into_inner();
    schedule.save(store, &leases, &mut walks);
    schedule.walks = walks;
    updates.send(Update::ProcessError(error))?;
    Ok(())
}

pub fn run(store: Store) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "the dashboard needs a terminal; use `sublet list` instead"
    );
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ] {
        signal_hook::flag::register(signal, stop.clone())?;
    }
    // Reading from a closed terminal can block forever, so leave anyway.
    {
        let stop = stop.clone();
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(100));
            }
            thread::sleep(Duration::from_secs(1));
            // A stalled terminal can block this, so do not wait for it.
            thread::spawn(|| {
                let _ = ratatui::try_restore();
            });
            thread::sleep(Duration::from_secs(1));
            std::process::exit(1);
        });
    }
    // try_init also restores the terminal on panic.
    let terminal = ratatui::try_init();
    let result = match terminal {
        Ok(terminal) => drive(terminal, Arc::new(store), &stop),
        Err(e) => Err(e.into()),
    };
    ratatui::restore();
    result
}

/// Ends a run from the runs table, as `sublet release --run` does, and says
/// what happened. A run the user agreed to take off the waitlist is only
/// taken off it, even if it started since.
fn end_run(root: &Path, ticket: String, ending: Ending) -> String {
    let which = match ending {
        Ending::Waitlist => stop::Which::Waiting(ticket),
        Ending::Run | Ending::Gone => stop::Which::Ticket(ticket),
    };
    match stop::release(root, &which) {
        Ok(lines) => {
            let message = lines.join(" ");
            match message.contains("started in the meantime") {
                true => format!("{message} Press r again to end it."),
                false => message,
            }
        }
        // The run left the table between the dialog and `y`, so what the
        // user asked for is done. The table shows it gone at its next read.
        Err(e) => match e.downcast_ref::<stop::Missing>() {
            Some(stop::Missing {
                ticket,
                was: Some(State::Running),
            }) => format!("Took back run {ticket}. Its processes were already gone."),
            Some(stop::Missing {
                ticket,
                was: Some(State::Waiting | State::Kept),
            }) => format!("Run {ticket} had already left the waitlist."),
            Some(stop::Missing { ticket, was: None }) => format!("Run {ticket} is already gone."),
            None => format!("{e:#}"),
        },
    }
}

fn drive(
    mut terminal: ratatui::DefaultTerminal,
    store: Arc<Store>,
    stop: &AtomicBool,
) -> Result<()> {
    let (updates, inbox) = mpsc::channel();
    let (wake, woken) = mpsc::channel();
    let (wake_measure, woken_measure) = mpsc::channel();
    let (wake_places, woken_places) = mpsc::channel();
    let (wake_runs, woken_runs) = mpsc::channel();
    // Runs change by the second, so they are read more often than folders.
    // This thread never takes the store's lock.
    {
        let (store, updates) = (store.clone(), updates.clone());
        thread::spawn(move || {
            repeat_every(&woken_runs, runlist::EVERY, || {
                Ok(updates.send(Update::Runs(Box::new(runlist::read(store.root()))))?)
            })
        });
    }
    {
        let (store, updates) = (store.clone(), updates.clone());
        thread::spawn(move || repeat(&woken_places, || places(&store, &updates)));
    }
    {
        let (store, updates) = (store.clone(), updates.clone());
        thread::spawn(move || repeat(&woken, || list(&store, &updates)));
    }
    {
        let (store, updates) = (store.clone(), updates.clone());
        thread::spawn(move || {
            let mut schedule = Schedule::load(&store);
            repeat(&woken_measure, || measure(&store, &updates, &mut schedule));
        });
    }
    let mut app = App::new(Theme::from_env());
    if crate::setup::is_outdated() {
        app.update(Update::Message(crate::setup::OUTDATED.into()));
    }
    let mut work = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        while let Ok(update) = inbox.try_recv() {
            app.update(update);
        }
        app.now = scan::now();
        terminal.draw(|frame| app.render(frame))?;
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let action = app.key(key);
        // Quitting need not wait for a preview, which changes nothing.
        let changes = !matches!(action, Action::Preview(_));
        let job: Box<dyn FnOnce(&Store) -> Update + Send> = match action {
            Action::None => continue,
            Action::Quit => break,
            Action::Release(id, folder) => Box::new(move |store| {
                Update::Message(match store.release_shown(&id, folder) {
                    Ok(released) => released.describe(&id),
                    Err(e) => format!("{e:#}"),
                })
            }),
            Action::SetIdle(id, folder, idle) => Box::new(move |store| {
                Update::Message(match store.set_idle(&id, folder, idle) {
                    Ok(()) => format!("{id} now lasts {}", duration::format(idle)),
                    Err(e) => format!("{e:#}"),
                })
            }),
            Action::Preview(idle) => Box::new({
                let stop = Arc::new(AtomicBool::new(false));
                app.counting = Some(stop.clone());
                move |store| {
                    // Nothing could be deleted after the count either.
                    let tally = match store.is_reaping() {
                        true => Err(CLEANING.into()),
                        false => terminate(
                            &store.capped(idle).stopped_by(stop.clone()),
                            idle,
                            None,
                            &mut GitHub::new(),
                        )
                        .map_err(|e| format!("{e:#}")),
                    };
                    // Another count may have started since this one was
                    // canceled, and its dialog must not get this answer.
                    match stop.load(Ordering::Relaxed) {
                        true => Update::Message("Terminate was canceled".into()),
                        false => Update::Preview(idle, tally),
                    }
                }
            }),
            Action::EndRun(ticket, ending) => {
                Box::new(move |store| Update::Message(end_run(store.root(), ticket, ending)))
            }
            Action::Terminate(idle, preview) => Box::new(move |store| {
                let planned = preview.targets.len();
                let only = Some(preview.targets);
                Update::Message(match terminate(store, idle, only, &mut GitHub::new()) {
                    Ok(tally) => tally.done(planned),
                    Err(e) if e.to_string() == REAP_BUSY => CLEANING.into(),
                    Err(e) => format!("{e:#}"),
                })
            }),
        };
        app.working();
        let (store, updates) = (store.clone(), updates.clone());
        let wakes = [
            wake.clone(),
            wake_measure.clone(),
            wake_places.clone(),
            wake_runs.clone(),
        ];
        let handle = thread::spawn(move || {
            let _ = updates.send(job(&store));
            for wake in wakes {
                let _ = wake.send(());
            }
        });
        if changes {
            work.push(handle);
        }
    }
    let busy = || work.iter().any(|job| !job.is_finished());
    if busy() && !stop.load(Ordering::Relaxed) {
        ratatui::restore();
        warn!("Finishing the last change");
        while busy() && !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn lease(id: &str, project: &str) -> Lease {
        serde_json::from_value(serde_json::json!({
            "version": 1, "id": id, "project": project, "name": "build",
            "idle": 172_800, "last_lease": 0
        }))
        .unwrap()
    }

    const FOLDER: Folder = Some((1, 2, 3, 4));

    fn shown(id: &str, project: &str) -> Shown {
        Shown {
            lease: lease(id, project),
            folder: FOLDER,
            orphan: false,
            max: None,
        }
    }

    fn app(unicode: bool, color: bool) -> App {
        let mut app = App::new(Theme { unicode, color });
        app.now = 1_000_000;
        app.update(Update::Leases(
            vec![shown("a", "/x/my-app"), shown("b", "/x/api")],
            0,
        ));
        app.selected = Some("a".into());
        for (id, bytes, newest) in [("a", 84_200_000_000, 999_000), ("b", 5_000, 800_000)] {
            let measure = Measure {
                bytes,
                newest,
                busy: Some(id == "a"),
                at: 1_000_000,
            };
            app.update(Update::Measured(id.into(), FOLDER, Ok(measure)));
        }
        app
    }

    fn draw(app: &mut App, width: u16, height: u16) -> (String, ratatui::buffer::Buffer) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text = buffer.content.iter().map(|cell| cell.symbol()).collect();
        (text, buffer)
    }

    fn press(app: &mut App, code: KeyCode) -> Action {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn a_folder_over_its_max_is_due_once_quiet() {
        let mut app = app(true, true);
        let mut big = shown("c", "/x/big");
        big.max = Some(1_000);
        app.update(Update::Leases(vec![big], 0));
        app.selected = Some("c".into());
        for (newest, status) in [(999_500, Status::Idle), (999_000, Status::Due)] {
            let measure = Measure {
                bytes: 5_000,
                newest,
                busy: Some(false),
                at: 1_000_000,
            };
            app.update(Update::Measured("c".into(), FOLDER, Ok(measure)));
            let item = &app.items[app.index().unwrap()];
            assert_eq!(item.status(app.now), status);
            assert_eq!(item.due_at(app.now), Some(newest + OVERSIZE_QUIET));
            assert!(
                app.note().starts_with("over max 1.0 KB  "),
                "{}",
                app.note()
            );
        }
    }

    #[test]
    fn a_lease_whose_project_is_gone_is_due_an_hour_after_last_use() {
        let mut app = app(true, true);
        let mut gone = shown("c", "/x/gone");
        gone.orphan = true;
        app.update(Update::Leases(vec![gone], 0));
        app.selected = Some("c".into());
        for (newest, status) in [(app.now - 600, Status::Idle), (app.now - 7200, Status::Due)] {
            let measure = Measure {
                bytes: 1,
                newest,
                busy: Some(false),
                at: 1_000_000,
            };
            app.update(Update::Measured("c".into(), FOLDER, Ok(measure)));
            let item = &app.items[app.index().unwrap()];
            assert_eq!(item.status(app.now), status);
            assert_eq!(item.due_at(app.now), Some(newest + 3600));
        }
    }

    #[test]
    fn fits_normal_and_minimum_sizes() {
        for (width, height) in [(100, 30), (60, 15)] {
            let (text, _) = draw(&mut app(true, true), width, height);
            for part in [
                "my-app / build",
                "84.2 GB",
                "in use",
                "due",
                "2 leases",
                "q quit",
                "r release",
                "t term",
            ] {
                assert!(text.contains(part), "{part} at {width}x{height}");
            }
        }
        let text = draw(&mut app(false, true), 60, 15).0;
        assert!(text.contains("t term") && text.contains("q quit"));
        assert!(
            draw(&mut app(true, true), 100, 30)
                .0
                .contains("t terminate")
        );
    }

    #[test]
    fn small_terminals_get_a_message() {
        for (width, height) in [(59, 15), (60, 14), (10, 3), (1, 1)] {
            draw(&mut app(true, true), width, height);
        }
        assert!(draw(&mut app(true, true), 59, 15).0.contains("Resize"));
        let mut app = app(true, true);
        press(&mut app, KeyCode::Char('e'));
        draw(&mut app, 40, 10);
        for code in ['r', 'y', 's'] {
            assert_eq!(press(&mut app, KeyCode::Char(code)), Action::None);
            assert_eq!(app.dialog, None);
        }
        assert_eq!(press(&mut app, KeyCode::Char('q')), Action::Quit);
        draw(&mut app, 60, 15);
        press(&mut app, KeyCode::Char('r'));
        assert!(app.dialog.is_some());
    }

    #[test]
    fn ascii_output_is_ascii() {
        let mut app = app(false, true);
        app.update(Update::Leases(vec![shown("c", "/x/caf\u{e9}\u{202e}")], 0));
        for code in [
            KeyCode::Null,
            KeyCode::Char('r'),
            KeyCode::Esc,
            KeyCode::Char('e'),
        ] {
            press(&mut app, code);
            let (text, _) = draw(&mut app, 80, 20);
            assert!(text.is_ascii(), "{text}");
        }
        app.dialog = None;
        app.update(Update::Leases(vec![], 0));
        let (text, _) = draw(&mut app, 80, 20);
        assert!(text.is_ascii() && text.contains("sublet lease --idle 1d"));
    }

    #[test]
    fn no_color_uses_no_color() {
        let (_, buffer) = draw(&mut app(true, false), 80, 20);
        assert!(
            buffer
                .content
                .iter()
                .all(|c| c.fg == Color::Reset && c.bg == Color::Reset)
        );
        let (_, buffer) = draw(&mut app(true, true), 80, 20);
        assert!(buffer.content.iter().any(|c| c.fg == Color::Green));
    }

    #[test]
    fn control_characters_are_replaced() {
        let mut app = app(true, true);
        app.update(Update::Leases(vec![shown("c", "/x/a\x1b[31m\u{9b}")], 0));
        app.update(Update::Message("bad\x1b[2J".into()));
        let (text, _) = draw(&mut app, 80, 20);
        assert!(!text.chars().any(char::is_control));
    }

    #[test]
    fn release_needs_confirmation_and_keeps_its_target() {
        let mut app = app(true, true);
        assert_eq!(app.selected.as_deref(), Some("a"));
        press(&mut app, KeyCode::Char('r'));
        assert!(draw(&mut app, 60, 15).0.contains("Delete this folder"));
        let (text, _) = draw(&mut app, 60, 15);
        assert!(text.contains("/x/my-app") && text.contains("y delete"));
        app.update(Update::Leases(vec![shown("b", "/x/api")], 0));
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Action::Release("a".into(), FOLDER)
        );
        for cancel in [KeyCode::Char('n'), KeyCode::Esc] {
            press(&mut app, KeyCode::Char('r'));
            assert_eq!(press(&mut app, cancel), Action::None);
            assert_eq!(app.dialog, None);
        }
    }

    #[test]
    fn lifespan_is_checked() {
        let mut app = app(true, true);
        press(&mut app, KeyCode::Char('e'));
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert!(draw(&mut app, 60, 15).0.contains("15m to 365d"));
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Action::SetIdle("a".into(), FOLDER, 259_200)
        );
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(press(&mut app, KeyCode::Esc), Action::None);
        assert_eq!(app.dialog, None);
    }

    const THREE_DAYS: u64 = 259_200;

    fn tally(folders: usize, in_use: usize, others: usize) -> Tally {
        Tally {
            folders,
            bytes: 12_300_000_000,
            in_use,
            others,
            ..Tally::default()
        }
    }

    #[test]
    fn terminate_asks_for_a_cutoff_then_confirms() {
        let mut app = app(true, true);
        press(&mut app, KeyCode::Char('t'));
        assert!(draw(&mut app, 60, 15).0.contains("Unused for: _"));
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert!(draw(&mut app, 60, 15).0.contains("15m to 365d"));
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(press(&mut app, KeyCode::Enter), Action::Preview(THREE_DAYS));
        app.working();
        assert!(
            draw(&mut app, 60, 15)
                .0
                .contains("Counting folders unused for 3d")
        );
        // Keys pressed while counting cannot confirm what is not shown yet.
        for code in [KeyCode::Char('y'), KeyCode::Enter, KeyCode::Char('x')] {
            assert_eq!(press(&mut app, code), Action::None);
        }
        assert!(matches!(
            app.dialog,
            Some(Dialog::Terminate { tally: None, .. })
        ));
        app.update(Update::Preview(THREE_DAYS, Ok(tally(2, 1, 0))));
        let text = draw(&mut app, 60, 15).0;
        for part in [
            "Delete 2 folders unused for 3d or more?",
            "They use 12.3 GB.",
            "1 in use stays.",
            "y delete",
        ] {
            assert!(text.contains(part), "{part}");
        }
        assert!(!text.contains("Working"));
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Action::Terminate(THREE_DAYS, tally(2, 1, 0))
        );
        let count = |app: &mut App| {
            for code in [KeyCode::Char('t'), KeyCode::Char('3'), KeyCode::Char('d')] {
                press(app, code);
            }
            assert_eq!(press(app, KeyCode::Enter), Action::Preview(THREE_DAYS));
        };
        for cancel in [KeyCode::Char('n'), KeyCode::Char('q'), KeyCode::Esc] {
            count(&mut app);
            app.update(Update::Preview(THREE_DAYS, Ok(tally(1, 0, 0))));
            assert_eq!(press(&mut app, cancel), Action::None);
            assert_eq!(app.dialog, None);
        }
        // Canceled while counting, so the count opens nothing.
        count(&mut app);
        assert_eq!(press(&mut app, KeyCode::Esc), Action::None);
        app.update(Update::Preview(THREE_DAYS, Ok(tally(1, 0, 0))));
        assert_eq!(app.dialog, None);
        assert!(draw(&mut app, 100, 20).0.contains("Terminate was canceled"));
        assert_eq!(press(&mut app, KeyCode::Char('y')), Action::None);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(press(&mut app, KeyCode::Esc), Action::None);
        assert_eq!(app.dialog, None);
    }

    #[test]
    fn the_lease_name_stays_when_a_row_is_too_narrow() {
        let label = "t3-c9dd0ce7-8f141fd44b088a73 / cargo-a";
        assert_eq!(fit(label, 80, true), label);
        assert_eq!(fit(label, 16, true), "t3-c9\u{2026} / cargo-a");
        assert_eq!(fit(label, 16, false), "t3-... / cargo-a");
        assert_eq!(fit(label, 8, true), "cargo-a");
        let mut app = app(true, true);
        app.update(Update::Leases(
            vec![shown("a", &format!("/x/{}", "p".repeat(60)))],
            0,
        ));
        for width in [60, 80, 140] {
            let text = draw(&mut app, width, 15).0;
            assert!(text.contains(" / build "), "{width}: {text}");
        }
    }

    #[test]
    fn a_late_folder_shows_how_late() {
        let mut app = app(true, true);
        app.now = 800_000 + 172_800 + 3 * 3600;
        assert!(draw(&mut app, 100, 20).0.contains(" -3h "));
    }

    #[test]
    fn esc_stops_the_count() {
        let mut app = app(true, true);
        let stop = Arc::new(AtomicBool::new(false));
        app.counting = Some(stop.clone());
        app.dialog = Some(Dialog::Terminate {
            idle: THREE_DAYS,
            tally: None,
        });
        press(&mut app, KeyCode::Esc);
        assert!(stop.load(Ordering::Relaxed));
        app.update(Update::Preview(THREE_DAYS, Err("canceled".into())));
        assert!(draw(&mut app, 100, 20).0.contains("Terminate was canceled"));
    }

    /// A folder that is too big to walk is not walked again on every open.
    #[test]
    fn a_walk_that_ran_out_of_time_waits_for_hours() {
        let saved = scans::Saved {
            folder: FOLDER,
            bytes: 0,
            newest: 1,
            at: 1_000,
            took_ms: 60_000,
            partial: true,
        };
        let walk = Walk::from_saved(saved);
        assert!(walk.found.is_none());
        assert!(!walk.is_due(FOLDER, Some(false), 1_000 + 7_199));
        assert!(walk.is_due(FOLDER, Some(false), 1_000 + 7_200));
        // Cleanup's walk under its lock has only 5 seconds.
        let short = scans::Saved {
            took_ms: 5_000,
            ..saved
        };
        assert!(Walk::from_saved(short).is_due(FOLDER, Some(false), 1_001));
    }

    #[test]
    fn terminate_does_not_ask_when_nothing_would_go() {
        let mut app = app(true, true);
        app.dialog = Some(Dialog::Terminate {
            idle: THREE_DAYS,
            tally: None,
        });
        app.update(Update::Preview(THREE_DAYS, Ok(tally(0, 2, 1))));
        assert_eq!(app.dialog, None);
        assert!(
            draw(&mut app, 100, 20)
                .0
                .contains("Nothing unused for 3d to delete. 2 in use and 1 other stay.")
        );
        app.dialog = Some(Dialog::Terminate {
            idle: THREE_DAYS,
            tally: None,
        });
        app.update(Update::Preview(
            THREE_DAYS,
            Err("another reap is running".into()),
        ));
        assert_eq!(app.dialog, None);
        assert!(
            draw(&mut app, 100, 20)
                .0
                .contains("another reap is running")
        );
    }

    #[test]
    fn a_late_preview_does_not_take_over_another_dialog() {
        let mut app = app(true, true);
        press(&mut app, KeyCode::Char('r'));
        app.update(Update::Preview(THREE_DAYS, Ok(tally(1, 0, 0))));
        assert!(draw(&mut app, 100, 20).0.contains("Terminate was canceled"));
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Action::Release("a".into(), FOLDER)
        );
    }

    #[test]
    fn terminate_results_read_plainly() {
        assert_eq!(tally(3, 0, 0).done(3), "Deleted 3 folders, 12.3 GB.");
        assert_eq!(tally(1, 1, 0).done(1), "Deleted 1 folder, 12.3 GB.");
        assert_eq!(
            tally(1, 0, 0).done(2),
            "Deleted 1 of 2 folders, 12.3 GB. 1 stays, because it was used since the check \
             or could not be deleted."
        );
        assert_eq!(
            tally(0, 0, 0).done(2),
            "Deleted nothing. 2 stay, because they were used since the check or could not be \
             deleted."
        );
        assert_eq!(
            tally(2, 3, 1).stays().unwrap(),
            "3 in use and 1 other stay."
        );
    }

    #[test]
    fn terminate_counts_then_deletes_unused_folders() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("one");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join(".git"), "gitdir: x").unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let lease = |name| {
            let (_, path) = store
                .lease(&project, Some(name), Some(7 * 86_400), None)
                .unwrap();
            path
        };
        let path = lease("default");
        std::fs::write(path.join("f"), vec![0; 10_000]).unwrap();
        store.advance(3 * 3600);
        // A program that another test is starting holds the lock a moment.
        let run = |idle: u64, only: Option<HashSet<Target>>| loop {
            match terminate(&store, idle, only.clone(), &mut GitHub::with(None)) {
                Err(e) if e.to_string().contains("another reap") => {
                    thread::sleep(Duration::from_millis(20));
                }
                result => break result.unwrap(),
            }
        };
        assert_eq!(run(86_400, None).folders, 0);
        let preview = run(3600, None);
        assert_eq!(preview.folders, 1);
        assert!(preview.bytes >= 10_000, "{preview:?}");
        assert!(path.exists());
        assert_eq!(run(3600, Some(preview.targets.clone())), preview);
        assert!(!path.exists());

        // Only the folders counted go, and only while they are still due.
        let (kept, used, late) = (lease("kept"), lease("used"), lease("late"));
        store.advance(3 * 3600);
        lease("late");
        let preview = run(3600, None);
        assert_eq!(preview.folders, 2, "{preview:?}");
        store.advance(3 * 3600);
        lease("used");
        let done = run(3600, Some(preview.targets.clone()));
        assert_eq!(done.folders, 1, "{done:?}");
        assert!(!kept.exists() && used.exists() && late.exists());
        assert!(
            done.done(preview.targets.len())
                .starts_with("Deleted 1 of 2 folders")
        );
    }

    #[test]
    fn selection_survives_sorting_and_refresh() {
        let mut app = app(true, true);
        for _ in 0..4 {
            press(&mut app, KeyCode::Char('s'));
            assert_eq!(app.selected.as_deref(), Some("a"));
        }
        app.update(Update::Leases(
            vec![shown("c", "/x/c"), shown("a", "/x/my-app")],
            0,
        ));
        assert_eq!(app.selected.as_deref(), Some("a"));
        app.update(Update::Leases(vec![shown("c", "/x/c")], 0));
        assert_eq!(app.selected.as_deref(), Some("c"));
        app.update(Update::Leases(vec![], 0));
        assert_eq!(app.selected, None);
        for code in [
            KeyCode::Down,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::Char('r'),
        ] {
            assert_eq!(press(&mut app, code), Action::None);
        }
    }

    #[test]
    fn movement_stays_in_range() {
        let mut app = app(true, true);
        for code in [
            KeyCode::End,
            KeyCode::Down,
            KeyCode::PageDown,
            KeyCode::Home,
            KeyCode::Up,
        ] {
            press(&mut app, code);
            assert!(app.index().is_some());
        }
    }

    #[test]
    fn a_renewal_shows_at_once() {
        let mut app = app(true, true);
        let row = |app: &mut App| {
            let text = draw(app, 100, 20).0;
            let start = text.find("api / build").unwrap();
            text[start..].chars().take(97).collect::<String>()
        };
        assert!(row(&mut app).contains("due"));
        let mut renewed = shown("b", "/x/api");
        renewed.lease.last_lease = 1_000_000;
        renewed.lease.idle = 7 * 86_400;
        app.update(Update::Leases(vec![renewed], 0));
        for _ in 0..2 {
            let row = row(&mut app);
            assert!(
                row.contains("idle") && row.contains(" 7d ") && !row.contains("due"),
                "{row}"
            );
            // A measurement that started before the renewal.
            let measure = Measure {
                bytes: 1,
                newest: 800_000,
                busy: Some(false),
                at: 1_000_000,
            };
            app.update(Update::Measured("b".into(), FOLDER, Ok(measure)));
        }
    }

    #[test]
    fn a_replaced_folder_is_measured_again_and_keeps_the_dialog_target() {
        let mut app = app(true, true);
        press(&mut app, KeyCode::Char('r'));
        let mut replaced = shown("a", "/x/my-app");
        replaced.folder = Some((1, 9, 9, 9));
        app.update(Update::Leases(vec![replaced], 0));
        assert!(draw(&mut app, 100, 20).0.contains("checking"));
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Action::Release("a".into(), FOLDER)
        );
    }

    #[test]
    fn messages_go_away_and_errors_stay() {
        let mut app = app(true, true);
        app.update(Update::Message("Released x".into()));
        assert!(draw(&mut app, 100, 20).0.contains("Released x"));
        press(&mut app, KeyCode::Down);
        assert!(!draw(&mut app, 100, 20).0.contains("Released x"));
        app.working();
        press(&mut app, KeyCode::Down);
        assert!(draw(&mut app, 100, 20).0.contains("Working"));
        app.update(Update::Message("done".into()));
        app.message_end = Some(Instant::now());
        app.update(Update::ProcessError(Some("lsof broke".into())));
        app.update(Update::Measured(
            "a".into(),
            FOLDER,
            Err("cannot read f".into()),
        ));
        press(&mut app, KeyCode::Home);
        app.selected = Some("a".into());
        let text = draw(&mut app, 100, 20).0;
        // The size from before stays, marked stale.
        for part in [
            "lsof broke",
            "cannot read f",
            "/x/my-app",
            "stale",
            "84.2 GB",
        ] {
            assert!(text.contains(part), "{part}");
        }
        app.update(Update::ProcessError(None));
        assert!(!draw(&mut app, 100, 20).0.contains("lsof broke"));
        app.update(Update::ListError(Some("no records".into())));
        assert!(draw(&mut app, 100, 20).0.contains("no records"));
    }

    #[test]
    fn a_failed_measure_keeps_the_last_size_until_one_works() {
        let mut app = app(true, true);
        let item = |app: &App| {
            app.items
                .iter()
                .find(|i| i.lease().id == "b")
                .cloned()
                .unwrap()
        };
        app.update(Update::Measured("b".into(), FOLDER, Err("slow".into())));
        assert_eq!(item(&app).status(app.now), Status::Stale);
        assert_eq!(item(&app).bytes(), Some(5_000));
        // Renewing the lease keeps both the size and the error.
        app.update(Update::Leases(
            vec![shown("a", "/x/my-app"), shown("b", "/x/api")],
            0,
        ));
        assert_eq!(item(&app).status(app.now), Status::Stale);
        let measure = Measure {
            bytes: 6_000,
            newest: 999_500,
            busy: Some(false),
            at: 1_000_000,
        };
        app.update(Update::Measured("b".into(), FOLDER, Ok(measure)));
        assert_eq!(item(&app).status(app.now), Status::Idle);
        assert_eq!(item(&app).problem, None);
    }

    #[test]
    fn saved_walks_show_sizes_while_processes_are_listed() {
        let saved = |bytes| Measure {
            bytes,
            newest: 999_000,
            busy: None,
            at: 999_000,
        };
        // Saved walks can arrive before or after the leases are listed.
        let mut app = App::new(Theme {
            unicode: true,
            color: true,
        });
        app.now = 1_000_000;
        app.update(Update::Saved(vec![("a".into(), FOLDER, saved(7))]));
        app.update(Update::Leases(
            vec![shown("a", "/x/a"), shown("b", "/x/b")],
            0,
        ));
        app.update(Update::Saved(vec![
            ("b".into(), FOLDER, saved(9)),
            ("c".into(), FOLDER, saved(1)),
        ]));
        let item = |app: &App, id: &str| {
            app.items
                .iter()
                .find(|i| i.lease().id == id)
                .cloned()
                .unwrap()
        };
        for (id, bytes) in [("a", 7), ("b", 9)] {
            assert_eq!(item(&app, id).bytes(), Some(bytes));
            // Not "unknown": processes are still being listed.
            assert_eq!(item(&app, id).status(app.now), Status::Checking);
        }
        let walked = Measure {
            busy: Some(true),
            ..saved(8)
        };
        app.update(Update::Measured("a".into(), FOLDER, Ok(walked)));
        assert_eq!(item(&app, "a").status(app.now), Status::Active);
        // A saved walk does not replace a newer one, or fit another folder.
        app.update(Update::Saved(vec![("a".into(), FOLDER, saved(1))]));
        assert_eq!(item(&app, "a").bytes(), Some(8));
        let mut other = shown("d", "/x/d");
        other.folder = Some((9, 9, 9, 9));
        app.update(Update::Saved(vec![("d".into(), FOLDER, saved(1))]));
        app.update(Update::Leases(vec![other], 0));
        assert_eq!(item(&app, "d").bytes(), None);
    }

    #[test]
    fn a_folder_never_measured_shows_its_error() {
        let mut app = app(true, true);
        app.update(Update::Leases(vec![shown("c", "/x/c")], 0));
        app.update(Update::Measured("c".into(), FOLDER, Err("slow".into())));
        assert_eq!(app.items[0].status(app.now), Status::Unreadable);
        assert_eq!(app.items[0].bytes(), None);
    }

    #[test]
    fn an_old_walk_does_not_show_a_folder_as_due() {
        let mut app = app(true, true);
        let measure = |at| Measure {
            bytes: 1,
            newest: 800_000,
            busy: Some(false),
            at,
        };
        let status = |app: &App| {
            let item = app.items.iter().find(|i| i.lease().id == "b").unwrap();
            item.status(app.now)
        };
        app.update(Update::Measured("b".into(), FOLDER, Ok(measure(app.now))));
        assert_eq!(status(&app), Status::Due);
        let old = app.now - 3600;
        app.update(Update::Measured("b".into(), FOLDER, Ok(measure(old))));
        assert_eq!(status(&app), Status::Stale);
    }

    #[test]
    fn unknown_use_still_shows_the_size() {
        let mut app = app(true, true);
        let measure = Measure {
            bytes: 7_000,
            newest: 999_500,
            busy: None,
            at: 1_000_000,
        };
        app.update(Update::Measured("b".into(), FOLDER, Ok(measure)));
        let item = app.items.iter().find(|i| i.lease().id == "b").unwrap();
        assert_eq!(item.status(app.now), Status::Unknown);
        assert_eq!(item.bytes(), Some(7_000));
    }

    #[test]
    fn shows_the_agent_missing_projects_and_merges() {
        let mut app = app(true, true);
        let mut item = shown("a", "/x/my-app");
        item.orphan = true;
        item.lease.agent = Some("claude".into());
        item.lease.merge = Some(Default::default());
        app.update(Update::Leases(vec![item, shown("b", "/x/api")], 0));
        let wide = draw(&mut app, 100, 20).0;
        for part in ["AGENT", "claude", "(missing)", "until: merge"] {
            assert!(wide.contains(part), "{part}");
        }
        let narrow = draw(&mut app, 60, 15).0;
        assert!(!narrow.contains("AGENT") && narrow.contains("agent: claude"));
        press(&mut app, KeyCode::Char('e'));
        assert!(
            draw(&mut app, 60, 15)
                .0
                .contains("Now 2d, or sooner after a merge")
        );
    }

    #[test]
    fn wide_paths_keep_their_end() {
        let mut app = app(true, true);
        let path = format!("/x/{}/final-name", "\u{6771}".repeat(26));
        app.update(Update::Leases(vec![shown("c", &path)], 0));
        press(&mut app, KeyCode::Char('r'));
        assert!(draw(&mut app, 80, 20).0.contains("/final-name"));
    }

    #[test]
    fn ties_sort_by_project() {
        let mut app = app(true, true);
        app.update(Update::Leases(
            vec![shown("z", "/x/z"), shown("y", "/x/a")],
            0,
        ));
        for _ in 0..4 {
            assert_eq!(app.items[0].lease().id, "y");
            press(&mut app, KeyCode::Char('s'));
        }
    }

    /// What `measure` sends for each lease, and the last process error.
    type Sent = Vec<(String, Folder, Result<Measure, String>)>;
    fn measured(store: &Store) -> (Sent, Option<String>) {
        let (send, receive) = mpsc::channel();
        assert!(measure(store, &send, &mut Schedule::new()).is_ok());
        drop(send);
        let (mut sent, mut error) = (Vec::new(), None);
        for update in receive {
            match update {
                Update::Measured(id, folder, result) => sent.push((id, folder, result)),
                Update::ProcessError(e) => error = e,
                _ => {}
            }
        }
        (sent, error)
    }

    #[test]
    fn measures_each_disk_by_itself_and_reports_one_that_is_away() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let lease = |name: &str| {
            let cwd = base.join(name);
            std::fs::create_dir(&cwd).unwrap();
            store.lease(&cwd, Some("x"), Some(3600), None).unwrap()
        };
        // Its ID sorts last.
        let (local, _) = lease("z");
        let disk = base.join("disk");
        crate::space::add(&store, &disk, Some("d".into()), None, None).unwrap();
        let (away, path) = lease("a");
        let (second, _) = lease("b");
        assert!(away.space.is_some() && local.space.is_none());

        let open = std::fs::File::create(path.join("f")).unwrap();
        let (sent, error) = measured(&store);
        assert_eq!((sent.len(), error), (3, None));
        assert_eq!(sent[0].0, local.id);
        for (id, folder, result) in &sent {
            let lease = [&local, &away, &second]
                .into_iter()
                .find(|l| l.id == *id)
                .unwrap();
            assert!(folder.is_some());
            assert_eq!(*folder, store.folder(lease).unwrap());
            let busy = result.as_ref().unwrap().busy;
            assert_eq!(busy, Some(*id == away.id), "{id}");
        }
        drop(open);

        std::fs::rename(&disk, base.join("off")).unwrap();
        let (sent, error) = measured(&store);
        assert_eq!((sent.len(), error), (3, None));
        assert!(sent[0].0 == local.id && sent[0].2.is_ok());
        for (id, folder, result) in &sent[1..] {
            let reason = result.as_ref().err().expect(id);
            assert!(reason.contains("space d is not available"), "{reason}");
            assert_eq!(*folder, None);
        }
        let shown = store.show().unwrap().0;
        assert!(
            shown
                .iter()
                .all(|s| s.folder.is_some() == s.lease.space.is_none())
        );
    }

    /// What one pass with `schedule` sends for each lease.
    fn pass(store: &Store, schedule: &mut Schedule) -> Sent {
        let (send, receive) = mpsc::channel();
        assert!(measure(store, &send, schedule).is_ok());
        drop(send);
        receive
            .into_iter()
            .filter_map(|update| match update {
                Update::Measured(id, folder, result) => Some((id, folder, result)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_folder_is_walked_again_only_when_due() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().join("home")).unwrap();
        let cwd = dir.path().join("a");
        std::fs::create_dir(&cwd).unwrap();
        let leased = store.lease(&cwd, Some("x"), Some(3600), None).unwrap();
        let mut schedule = Schedule::new();
        let first = pass(&store, &mut schedule);
        let size = first[0].2.as_ref().unwrap().bytes;
        std::fs::write(leased.1.join("f"), vec![1; 100_000]).unwrap();
        // Walked a moment ago, so the last walk is sent again.
        let second = pass(&store, &mut schedule);
        assert_eq!(second[0].2.as_ref().unwrap().bytes, size);
        // Once it is due, the folder is walked.
        schedule.walks.values_mut().for_each(|walk| walk.at = 0);
        let third = pass(&store, &mut schedule);
        assert!(third[0].2.as_ref().unwrap().bytes > size);
        // A new dashboard starts from the saved walks.
        schedule.saved_at = None;
        schedule.unsaved = true;
        let mut walks = std::mem::take(&mut schedule.walks);
        schedule.save(&store, &store.list().unwrap().0, &mut walks);
        let mut loaded = Schedule::load(&store);
        assert_eq!(loaded.walks.len(), 1);
        let bytes = third[0].2.as_ref().unwrap().bytes;
        let walk = loaded.walks.values().next().unwrap();
        assert_eq!(walk.found.unwrap().bytes, bytes);
        // It shows the saved walk first.
        let fourth = pass(&store, &mut loaded);
        assert_eq!(fourth[0].2.as_ref().unwrap().bytes, bytes);
    }

    #[test]
    fn when_a_walk_is_due() {
        let saved = scans::Saved {
            folder: FOLDER,
            bytes: 1,
            newest: 1,
            at: 1_000,
            took_ms: 1_000,
            partial: false,
        };
        let walk = Walk::from_saved(saved);
        // 30 times one second.
        assert!(!walk.is_due(FOLDER, Some(false), 1_029));
        assert!(walk.is_due(FOLDER, Some(false), 1_030));
        // A new folder, or one that stopped being used, is walked at once.
        assert!(walk.is_due(Some((9, 9, 9, 9)), Some(false), 1_001));
        let busy = Walk {
            was_busy: true,
            ..walk.clone()
        };
        assert!(!busy.is_due(FOLDER, Some(true), 1_001));
        assert!(busy.is_due(FOLDER, Some(false), 1_001));
        // A slow walk waits at most 15 minutes, and a failed one that was
        // not slow is tried again on the next pass.
        let slow = Walk {
            took: Duration::from_secs(600),
            ..walk.clone()
        };
        assert!(!slow.is_due(FOLDER, None, 1_899));
        assert!(slow.is_due(FOLDER, None, 1_900));
        let failed = Walk {
            failed: Some(false),
            ..walk
        };
        assert!(failed.is_due(FOLDER, None, 1_001));
    }

    #[test]
    fn use_is_unknown_when_processes_cannot_be_listed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().join("home")).unwrap();
        let cwd = dir.path().join("a");
        std::fs::create_dir(&cwd).unwrap();
        store.lease(&cwd, Some("x"), Some(3600), None).unwrap();
        std::fs::rename(store.leases(), dir.path().join("moved")).unwrap();
        let (sent, error) = measured(&store);
        assert_eq!(sent[0].2.as_ref().ok().unwrap().busy, None);
        assert!(error.is_some());
    }

    fn place(id: Option<&str>, name: &str, disk: Result<(u64, String), String>) -> Place {
        Place {
            id: id.map(Into::into),
            name: name.into(),
            limit: None,
            disk,
        }
    }

    /// `a` is on the space `ssd`, and `b` in the sublet folder.
    fn spaced() -> App {
        let mut app = app(true, true);
        let mut on_ssd = shown("a", "/x/my-app");
        on_ssd.lease.space = Some("0123456789abcdef".into());
        app.update(Update::Leases(vec![shown("b", "/x/api"), on_ssd], 0));
        let mut ssd = place(
            Some("0123456789abcdef"),
            "ssd",
            Ok((100_000_000_000, "/dev/disk4".into())),
        );
        ssd.limit = Some(200_000_000_000);
        app.update(Update::Places(vec![
            ssd,
            place(None, LOCAL, Ok((50_000_000_000, "/dev/disk3".into()))),
        ]));
        app
    }

    /// The first line of the screen.
    fn header(app: &mut App, width: u16) -> String {
        let text = draw(app, width, 20).0;
        text.chars().take(usize::from(width)).collect()
    }

    #[test]
    fn the_total_counts_every_connected_disk_once() {
        let mut app = spaced();
        for width in [100, 60] {
            let header = header(&mut app, width);
            assert!(
                header.contains("150.0 GB free") && header.contains("sublet"),
                "{header}"
            );
        }
        let text = draw(&mut app, 100, 20).0;
        assert!(text.contains("space: ssd  agent") || text.contains("space: ssd  /x/my-app"));
        assert!(!text.contains("ssd  100"));
        app.update(Update::Places(vec![
            place(Some("0123456789abcdef"), "ssd", Err("not connected".into())),
            place(
                Some("fedcba9876543210"),
                "other",
                Ok((7_000_000_000, "/dev/disk3".into())),
            ),
            place(None, LOCAL, Ok((7_000_000_000, "/dev/disk3".into()))),
        ]));
        assert!(header(&mut app, 100).contains("2 leases  84.2 GB leased  7.0 GB free"));
    }

    #[test]
    fn each_space_is_shown_side_by_side() {
        let mut app = spaced();
        app.update(Update::Places(vec![
            place(
                Some("0123456789abcdef"),
                "ssd",
                Ok((100_000_000_000, "/dev/disk4".into())),
            ),
            place(Some("fedcba9876543210"), "archive", Err("away".into())),
            place(None, LOCAL, Ok((50_000_000_000, "/dev/disk3".into()))),
        ]));
        press(&mut app, KeyCode::Char('f'));
        let wide = header(&mut app, 120);
        assert!(
            wide.contains("2 leases  84.2 GB leased  free: ssd 100.0 GB \u{b7} archive away \u{b7} local 50.0 GB"),
            "{wide}"
        );
        // The count goes first, then the spaces that do not fit.
        let narrow = header(&mut app, 60);
        assert!(
            narrow.contains("sublet") && !narrow.contains("leases"),
            "{narrow}"
        );
        assert!(
            narrow.contains("free: ssd 100.0 GB") && narrow.contains("+"),
            "{narrow}"
        );
        assert!(draw(&mut app, 100, 20).0.contains("f free:each"));
        app.theme.unicode = false;
        assert!(header(&mut app, 120).contains("ssd 100.0 GB, archive away, local 50.0 GB"));
    }

    #[test]
    fn one_space_at_a_time() {
        let mut app = spaced();
        app.selected = Some("b".into());
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('f'));
        // It starts with the space of the selected lease.
        let text = draw(&mut app, 100, 20).0;
        assert!(
            text.contains("local \u{b7} 2 of 2") && text.contains("api / build"),
            "{text}"
        );
        assert!(!text.contains("my-app") && !text.contains("space: "));
        assert!(header(&mut app, 100).contains("1 lease  5.0 KB leased  50.0 GB free"));
        assert!(text.contains("tab space") && text.contains("f free:space"));

        press(&mut app, KeyCode::Tab);
        let text = draw(&mut app, 100, 20).0;
        assert!(text.contains("ssd \u{b7} 1 of 2") && text.contains("my-app / build"));
        assert!(!text.contains("api / build"));
        assert!(header(&mut app, 100).contains("84.2 GB leased  100.0 GB free  limit 200.0 GB"));
        assert_eq!(app.selected.as_deref(), Some("a"));
        // Only listed leases can be chosen.
        press(&mut app, KeyCode::End);
        assert_eq!(app.selected.as_deref(), Some("a"));
        press(&mut app, KeyCode::Char('r'));
        assert!(matches!(&app.dialog, Some(Dialog::Release { id, .. }) if id == "a"));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.selected.as_deref(), Some("b"));
        // The help fits by leaving out what is chosen.
        let narrow = draw(&mut app, 60, 15).0;
        assert!(narrow.contains("s sort  f free  q quit"), "{narrow}");
        assert!(draw(&mut app, 70, 15).0.contains("tab space"));
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.view, View::Total);
        assert_eq!(press(&mut app, KeyCode::Tab), Action::None);
        assert_eq!(app.listed().len(), 2);
    }

    #[test]
    fn the_shown_space_stays_when_spaces_change() {
        let mut app = spaced();
        app.places = None;
        app.selected = Some("b".into());
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('f'));
        assert!(draw(&mut app, 100, 20).0.contains("local \u{b7} 2 of 2"));
        app.update(Update::Places(vec![
            place(
                Some("0123456789abcdef"),
                "ssd",
                Ok((1, "/dev/disk4".into())),
            ),
            place(Some("fedcba9876543210"), "archive", Err("away".into())),
            place(None, LOCAL, Ok((1, "/dev/disk3".into()))),
        ]));
        let text = draw(&mut app, 100, 20).0;
        assert!(text.contains("local \u{b7} 3 of 3") && text.contains("api / build"));
        assert_eq!(app.selected.as_deref(), Some("b"));
        // A space that is removed falls back to the first.
        app.space = Some("0000000000000000".into());
        assert!(draw(&mut app, 100, 20).0.contains("ssd \u{b7} 1 of 3"));
    }

    #[test]
    fn a_long_name_keeps_the_title() {
        let mut app = spaced();
        app.update(Update::Places(vec![
            place(
                Some("0123456789abcdef"),
                &"x".repeat(32),
                Ok((1, "/dev/disk4".into())),
            ),
            place(None, LOCAL, Ok((2_000, "/dev/disk3".into()))),
        ]));
        press(&mut app, KeyCode::Char('f'));
        let narrow = header(&mut app, 60);
        assert!(
            narrow.contains("sublet") && narrow.contains("2.0 KB free"),
            "{narrow}"
        );
    }

    #[test]
    fn a_space_without_leases_says_so() {
        let mut app = spaced();
        app.update(Update::Places(vec![
            place(Some("fedcba9876543210"), "archive", Err("away".into())),
            place(None, LOCAL, Ok((1, "/dev/disk3".into()))),
        ]));
        app.view = View::Space;
        app.space = Some("fedcba9876543210".into());
        app.arrange(None);
        let text = draw(&mut app, 100, 20).0;
        assert!(text.contains("No leases on archive.") && text.contains("archive \u{b7} 1 of 3"));
        assert!(header(&mut app, 100).contains("0 leases  0 B leased  unavailable"));
        assert_eq!(app.selected, None);
        assert_eq!(press(&mut app, KeyCode::Char('r')), Action::None);
        assert_eq!(app.dialog, None);
        // A space that leases name but that is not listed.
        press(&mut app, KeyCode::Tab);
        assert!(
            draw(&mut app, 100, 20)
                .0
                .contains("unknown space \u{b7} 2 of 3")
        );
        assert!(header(&mut app, 100).contains("not listed"));
    }

    #[test]
    fn apfs_volumes_share_their_container() {
        assert_eq!(pool("apfs", "/dev/disk3s5"), "/dev/disk3");
        assert_eq!(pool("apfs", "/dev/disk3s1s1"), "/dev/disk3");
        assert_eq!(pool("apfs", "/dev/disk12"), "/dev/disk12");
        assert_eq!(pool("hfs", "/dev/disk4s2"), "/dev/disk4s2");
        assert_eq!(pool("apfs", "map auto_home"), "map auto_home");
    }

    #[test]
    fn without_spaces_nothing_names_one() {
        let mut app = app(true, true);
        app.update(Update::Places(vec![place(
            None,
            LOCAL,
            Ok((1_000, "/dev/disk3".into())),
        )]));
        let text = draw(&mut app, 100, 30).0;
        assert!(text.contains("1.0 KB free") && !text.contains("space: "));
        app.places = None;
        assert!(header(&mut app, 100).contains("- free"));
    }

    #[test]
    fn places_lists_each_space_then_the_sublet_folder() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let disk = base.join("disk");
        let space = crate::space::add(&store, &disk, Some("d".into()), Some(5), None).unwrap();
        let listed = || {
            let (send, receive) = mpsc::channel();
            assert!(places(&store, &send).is_ok());
            drop(send);
            match receive.into_iter().next() {
                Some(Update::Places(places)) => places,
                _ => panic!("no places"),
            }
        };
        let found = listed();
        assert_eq!(found.len(), 2);
        assert_eq!(
            (found[0].id.as_ref(), found[0].limit),
            (Some(&space.id), Some(5))
        );
        assert_eq!((found[1].id.as_ref(), &*found[1].name), (None, LOCAL));
        // Both are on the same disk here.
        let disks: Vec<_> = found.iter().map(|p| &p.disk.as_ref().unwrap().1).collect();
        assert_eq!(disks[0], disks[1]);

        std::fs::rename(&disk, base.join("off")).unwrap();
        let found = listed();
        let reason = found[0].disk.as_ref().unwrap_err();
        assert!(reason.contains("space d is not available"), "{reason}");
        assert!(found[1].disk.is_ok());
    }

    #[test]
    fn a_measurement_of_another_folder_is_dropped() {
        let mut app = app(true, true);
        let measure = Measure {
            bytes: 1,
            newest: 0,
            busy: Some(false),
            at: 1_000_000,
        };
        let other = Some((1, 9, 9, 9));
        app.update(Update::Measured("a".into(), other, Ok(measure)));
        let item = app.items.iter().find(|i| i.lease().id == "a").unwrap();
        assert_eq!(item.bytes(), Some(84_200_000_000));
    }

    use crate::{
        admit::Host,
        host::{GB, Machine, Pressure},
        runs::{Ask, Run, Source, State},
        runview::{self, Status as RunStatus},
    };

    /// A 16-core, 64 GB Mac with the default budget: 14 cores, 48 GB and a
    /// 3.2 GB floor.
    fn host(pressure: Pressure) -> Host {
        let machine = Machine {
            cores: 16,
            memory: 64 * GB,
        };
        Host {
            budget: crate::host::Settings::default().budget(machine),
            avail: 12 * GB,
            pressure,
            spare: 16,
        }
    }

    fn run(ticket: &str, project: &str, name: &str, cpu: u32, memory: u64, now: u64) -> Run {
        let ask = Ask {
            project: project.into(),
            name: name.into(),
            program: "cargo".into(),
            args: crate::runs::hash_args(&["cargo", "test"]),
            agent: Some("claude".into()),
            cpu,
            memory,
            source: Source::BuiltIn,
        };
        let mut run = Run::new(ask, 1, now - 1200).unwrap();
        run.ticket = ticket.into();
        run
    }

    /// Two running runs, one of them over its memory for 3 hours, one
    /// waiting and one kept, on the runs table.
    fn runs_app(unicode: bool, color: bool, pressure: Pressure) -> App {
        let mut app = app(unicode, color);
        app.board.set(runs_list(app.now), Some(host(pressure)));
        press(&mut app, KeyCode::Char('w'));
        app
    }

    /// What a read of the runs found.
    fn snapshot(runs: Vec<runview::Shown>, pressure: Pressure) -> Update {
        Update::Runs(Box::new(runlist::Snapshot {
            runs: Some((runs, 0, 0)),
            host: Some(host(pressure)),
            error: None,
            busy: false,
        }))
    }

    /// The runs in `runs_app`.
    fn runs_list(now: u64) -> Vec<runview::Shown> {
        let mut first = run("aaaaaaaaaaaaaaaa", "/x/my-app", "cargo", 6, 9 * GB, now);
        first.state = State::Running;
        first.granted = Some(4);
        first.started = Some(now - 600);
        first.live = Some(3 * GB);
        let mut over = run("bbbbbbbbbbbbbbbb", "/x/api", "npm", 2, 3 * GB, now);
        over.state = State::Running;
        over.granted = Some(2);
        over.started = Some(now - 3 * 60 * 60);
        over.live = Some(4 * GB);
        over.agent = None;
        let mut waiting = run("cccccccccccccccc", "/x/web", "cargo", 6, 9 * GB, now);
        waiting.seq = 3;
        let mut kept = run("dddddddddddddddd", "/x/lint", "lint", 1, GB, now);
        kept.state = State::Kept;
        kept.seq = 4;
        let shown = |run: Run, status| runview::Shown { run, status };
        vec![
            shown(first, RunStatus::Running),
            shown(over, RunStatus::Running),
            shown(waiting, RunStatus::Waiting(1)),
            shown(kept, RunStatus::Kept),
        ]
    }

    /// The screen's rows.
    fn rows(text: &str, width: u16) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        chars
            .chunks(usize::from(width))
            .map(|row| row.iter().collect())
            .collect()
    }

    /// Whether a row of the screen holds every part.
    fn row_with(text: &str, width: u16, parts: &[&str]) -> bool {
        rows(text, width)
            .iter()
            .any(|row| parts.iter().all(|part| row.contains(part)))
    }

    /// The text and color of a cell in the runs table: in the row that holds
    /// `row`, under the header `title`.
    fn column(
        text: &str,
        buffer: &ratatui::buffer::Buffer,
        row: &str,
        title: &str,
    ) -> (String, Color) {
        let width = buffer.area.width;
        let rows = rows(text, width);
        let header = rows.iter().position(|r| r.contains("PROJECT")).unwrap();
        let x = rows[header].chars().collect::<Vec<_>>();
        let at = (0..x.len())
            .find(|at| x[*at..].iter().take(title.len()).collect::<String>() == title)
            .unwrap();
        let y = (header + 1..rows.len())
            .find(|y| rows[*y].contains(row))
            .unwrap_or_else(|| panic!("{row}: {text}"));
        let cell: String = rows[y].chars().skip(at).collect();
        let cell = cell.split("  ").next().unwrap().trim().to_string();
        let fg = buffer.content[y * usize::from(width) + at].fg;
        (cell, fg)
    }

    /// The runs table with only these runs.
    fn only(runs: Vec<runview::Shown>) -> App {
        let mut app = runs_app(true, true, Pressure::Normal);
        app.update(snapshot(runs, Pressure::Normal));
        press(&mut app, KeyCode::Home);
        app
    }

    #[test]
    fn w_switches_between_folders_and_runs() {
        let mut app = app(true, true);
        for (width, height) in [(100, 30), (60, 15)] {
            let text = draw(&mut app, width, height).0;
            assert!(text.contains("w runs"), "{width}x{height}: {text}");
        }
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.table, Listing::Runs);
        let text = draw(&mut app, 100, 30).0;
        assert!(
            text.contains("Loading") && text.contains("w folders"),
            "{text}"
        );
        app.board.set(Vec::new(), Some(host(Pressure::Normal)));
        let text = draw(&mut app, 100, 30).0;
        assert!(
            text.contains("No runs. Put sublet run in front of a build")
                && text.contains("to lease it CPU and memory."),
            "{text}"
        );
        assert!(
            text.contains(" runs \u{b7} 0 running, 0 waiting "),
            "{text}"
        );
        // Keys for folders do nothing here.
        for code in ['e', 't', 'r'] {
            assert_eq!(press(&mut app, KeyCode::Char(code)), Action::None);
            assert_eq!(app.dialog, None);
        }
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.table, Listing::Folders);
        assert!(draw(&mut app, 100, 30).0.contains("my-app / build"));
    }

    #[test]
    fn runs_fit_normal_and_minimum_sizes() {
        for (width, height) in [(100, 30), (60, 15)] {
            let mut app = runs_app(true, true, Pressure::Normal);
            let text = draw(&mut app, width, height).0;
            for part in [
                "my-app / cargo",
                "api / npm",
                "web / cargo",
                "lint / lint",
                "10m",
                "3h",
                "w folders",
                "r end run",
                "q quit",
            ] {
                assert!(text.contains(part), "{part} at {width}x{height}: {text}");
            }
            // Each status is in its run's row, not only in the title.
            for parts in [
                ["my-app / cargo", "3/9 GB", "running"],
                ["api / npm", "4/3 GB", "over"],
                ["web / cargo", "-/9 GB", "waiting #1"],
                ["lint / lint", "-/1 GB", "kept"],
            ] {
                assert!(row_with(&text, width, &parts), "{parts:?}: {text}");
            }
            // The agent shows from a width of 76.
            assert_eq!(text.contains("AGENT"), width >= 76, "{width}");
        }
        for width in [75, 76] {
            let text = draw(&mut runs_app(true, true, Pressure::Normal), width, 20).0;
            assert_eq!(text.contains("AGENT"), width >= 76, "{width}: {text}");
        }
        let (text, buffer) = draw(&mut runs_app(true, true, Pressure::Normal), 100, 30);
        // A run with no agent shows `-`.
        assert_eq!(column(&text, &buffer, "api / npm", "AGENT").0, "-");
        assert_eq!(
            column(&text, &buffer, "my-app / cargo", "AGENT").0,
            "claude"
        );
        // Cores granted to a running run, and asked by a waiting one.
        assert_eq!(column(&text, &buffer, "my-app / cargo", "CPU").0, "4");
        assert_eq!(column(&text, &buffer, "web / cargo", "CPU").0, "6");
        // The pressure line and the longest note still leave the table and
        // the keys room at the minimum size.
        for unicode in [true, false] {
            let mut app = runs_app(unicode, true, Pressure::Warn);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Down);
            assert!(app.note().starts_with("Waiting"), "{}", app.note());
            let text = draw(&mut app, 60, 15).0;
            for part in ["Memory pressure is high", "PROJECT", "q quit", "sublet"] {
                assert!(text.contains(part), "{part}: {text}");
            }
            assert!(
                row_with(&text, 60, &["web / cargo", "waiting #1"]),
                "{text}"
            );
            assert!(row_with(&text, 60, &["my-app / cargo"]), "{text}");
        }
        // Too small either way.
        for (width, height) in [(59, 15), (60, 14), (40, 10)] {
            let mut app = runs_app(true, true, Pressure::Normal);
            let text = draw(&mut app, width, height).0;
            assert!(text.contains("Resize"), "{width}x{height}: {text}");
        }
        let mut app = runs_app(true, true, Pressure::Normal);
        let text = draw(&mut app, 100, 30).0;
        assert!(
            text.contains(" runs \u{b7} 2 running, 1 waiting "),
            "{text}"
        );
        assert!(text.contains("s sort:order"), "{text}");
        // Running runs come first, then the waitlist, then kept places.
        let at = |part: &str| text.find(part).unwrap();
        assert!(at("my-app / cargo") < at("api / npm"));
        assert!(at("api / npm") < at("web / cargo"));
        assert!(at("web / cargo") < at("lint / lint"));
    }

    #[test]
    fn the_header_shows_runs_first_and_drops_them_first() {
        let mut app = runs_app(true, true, Pressure::Normal);
        let wide = header(&mut app, 120);
        assert!(
            wide.contains("cpu 6/14 \u{b7} mem 13/48 GB \u{b7} 1 waiting  2 leases"),
            "{wide}"
        );
        let narrow = header(&mut app, 60);
        assert!(
            !narrow.contains("cpu") && narrow.contains("2 leases"),
            "{narrow}"
        );
        // Both tables show it.
        press(&mut app, KeyCode::Char('w'));
        assert!(header(&mut app, 120).contains("cpu 6/14"));
        app.theme.unicode = false;
        assert!(header(&mut app, 120).contains("cpu 6/14, mem 13/48 GB, 1 waiting"));
    }

    #[test]
    fn runs_in_ascii_and_without_color() {
        let mut app = runs_app(false, true, Pressure::Warn);
        for code in [KeyCode::Null, KeyCode::Char('r')] {
            press(&mut app, code);
            let text = draw(&mut app, 80, 20).0;
            assert!(text.is_ascii(), "{text}");
        }
        app.dialog = None;
        let text = draw(&mut app, 80, 20).0;
        assert!(text.contains(" runs, 2 running, 1 waiting "), "{text}");
        let (_, buffer) = draw(&mut runs_app(true, false, Pressure::Critical), 80, 20);
        assert!(
            buffer
                .content
                .iter()
                .all(|c| c.fg == Color::Reset && c.bg == Color::Reset)
        );
        // With color, each status has its own, and a run held over 2 hours
        // shows its time in yellow.
        let (text, buffer) = draw(&mut runs_app(true, true, Pressure::Normal), 100, 30);
        assert!(
            row_with(&text, 100, &["my-app / cargo", "running"]),
            "{text}"
        );
        // The table's rows, below its title, which also says "running".
        let color_of = |part: &str| {
            let width = usize::from(buffer.area.width);
            let symbols: Vec<&str> = buffer.content.iter().map(|c| c.symbol()).collect();
            let at = (2 * width..symbols.len())
                .find(|at| {
                    symbols[*at..]
                        .iter()
                        .take(part.len())
                        .copied()
                        .collect::<String>()
                        == part
                })
                .unwrap();
            buffer.content[at].fg
        };
        assert_eq!(color_of("running"), Color::Green);
        assert_eq!(color_of("over"), Color::Red);
        assert_eq!(color_of("waiting #1"), Color::Yellow);
        assert_eq!(color_of("kept"), Color::DarkGray);
        assert_eq!(color_of("3h"), Color::Yellow);
        assert_eq!(color_of("10m"), Color::Reset);
    }

    #[test]
    fn the_note_says_what_a_run_asked_for_and_why_it_waits() {
        let mut app = runs_app(true, true, Pressure::Normal);
        let pid = std::process::id();
        assert_eq!(
            app.note(),
            format!(
                "asked 6 cores \u{b7} granted 4 cores, 9 GB \u{b7} 3 GB in use \u{b7} waited \
                 10m \u{b7} pid {pid} \u{b7} /x/my-app"
            )
        );
        press(&mut app, KeyCode::Down);
        assert!(
            app.note().starts_with("Held over 2h. If it is a server"),
            "{}",
            app.note()
        );
        press(&mut app, KeyCode::Down);
        // 6 of 14 cores are held, so it may start, but the first run's
        // growth and the floor leave too little memory.
        let note = app.note();
        assert!(
            note.starts_with("Waiting for memory. It needs about 9 GB"),
            "{note}"
        );
        assert!(
            note.contains("asked 6 cores, 9 GB \u{b7} waited 20m"),
            "{note}"
        );
        press(&mut app, KeyCode::Down);
        assert!(
            app.note()
                .starts_with("Its sublet process stopped waiting.")
        );
        app.theme.unicode = false;
        assert!(
            app.note().contains("asked 1 core, 1 GB  waited 20m"),
            "{}",
            app.note()
        );
        // A line about memory pressure comes first.
        let text = draw(&mut runs_app(true, true, Pressure::Warn), 100, 30).0;
        assert!(
            text.contains("Memory pressure is high. Runs wait for 6.4 GB free, twice the floor."),
            "{text}"
        );
        let mut app = runs_app(true, true, Pressure::Critical);
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Up);
        let text = draw(&mut app, 60, 15).0;
        assert!(text.contains("Memory pressure is critical."), "{text}");
        assert!(
            text.contains("q quit") && text.contains("waiting #1"),
            "{text}"
        );
        assert!(
            app.note()
                .starts_with("Waiting, because memory pressure is critical.")
        );
    }

    #[test]
    fn ending_a_run_needs_confirmation() {
        let mut app = runs_app(true, true, Pressure::Normal);
        press(&mut app, KeyCode::Char('r'));
        let text = draw(&mut app, 60, 15).0;
        for part in [
            " End run ",
            "End run aaaaaaaaaaaaaaaa?",
            "my-app / cargo (cargo)",
            "get SIGTERM,",
            "10 seconds later",
            "y end   n cancel",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // Other keys leave it open.
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert!(app.dialog.is_some());
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Action::EndRun("aaaaaaaaaaaaaaaa".into(), Ending::Run)
        );
        for cancel in [KeyCode::Char('n'), KeyCode::Char('q'), KeyCode::Esc] {
            press(&mut app, KeyCode::Char('r'));
            assert_eq!(press(&mut app, cancel), Action::None);
            assert_eq!(app.dialog, None);
        }
        // A run that has not started is taken off the waitlist.
        press(&mut app, KeyCode::Down);
        for ticket in ["cccccccccccccccc", "dddddddddddddddd"] {
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Char('r'));
            let text = draw(&mut app, 60, 15).0;
            assert!(
                text.contains(" Take off waitlist ") && text.contains("y remove   n cancel"),
                "{text}"
            );
            assert!(text.contains("exits with 75"), "{text}");
            assert_eq!(
                press(&mut app, KeyCode::Char('y')),
                Action::EndRun(ticket.into(), Ending::Waitlist)
            );
            assert_eq!(app.dialog, None);
        }
        // The dialog names the chosen run.
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Down);
        let over = app.board.dialog(true);
        assert!(
            matches!(over, Some(Dialog::EndRun { ticket, .. }) if ticket == "bbbbbbbbbbbbbbbb")
        );
        // A run whose processes are gone is only taken back.
        let mut ended = run("eeeeeeeeeeeeeeee", "/x/old", "cargo", 2, GB, app.now);
        ended.state = State::Running;
        ended.granted = Some(2);
        ended.started = Some(app.now - 60);
        let shown = runview::Shown {
            run: ended,
            status: RunStatus::Ended,
        };
        app.update(snapshot(vec![shown], Pressure::Normal));
        press(&mut app, KeyCode::Char('r'));
        let text = draw(&mut app, 60, 15).0;
        for part in [" Take back run ", "are gone,", "y take back   n cancel"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("SIGTERM"), "{text}");
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Action::EndRun("eeeeeeeeeeeeeeee".into(), Ending::Gone)
        );
    }

    /// An orphaned run that uses more memory than it was granted.
    fn orphaned(now: u64) -> runview::Shown {
        let mut run = run("eeeeeeeeeeeeeeee", "/x/svc", "serve", 4, 8 * GB, now);
        run.state = State::Running;
        run.granted = Some(4);
        run.started = Some(now - 600);
        run.live = Some(12 * GB);
        run.seq = 5;
        runview::Shown {
            run,
            status: RunStatus::Orphaned,
        }
    }

    #[test]
    fn an_orphaned_run_counts_as_held_and_ends_with_r() {
        let mut app = runs_app(true, true, Pressure::Normal);
        let mut list = runs_list(app.now);
        list.insert(2, orphaned(app.now));
        app.update(snapshot(list, Pressure::Normal));
        let (text, buffer) = draw(&mut app, 120, 30);
        assert!(
            text.contains("cpu 10/14 \u{b7} mem 25/48 GB \u{b7} 1 waiting"),
            "{text}"
        );
        assert!(
            text.contains(" runs \u{b7} 3 running, 1 waiting "),
            "{text}"
        );
        // It is listed with the running runs. Orphaned wins over `over`.
        let at = |part: &str| text.find(part).unwrap();
        assert!(at("api / npm") < at("svc / serve") && at("svc / serve") < at("web / cargo"));
        assert!(
            row_with(&text, 120, &["svc / serve", "12/8 GB", "orphaned"]),
            "{text}"
        );
        let width = usize::from(buffer.area.width);
        let row = rows(&text, 120)
            .iter()
            .position(|row| row.contains("svc / serve"))
            .unwrap();
        let column = rows(&text, 120)[row].find("orphaned").unwrap();
        let column = rows(&text, 120)[row][..column].chars().count();
        assert_eq!(buffer.content[row * width + column].fg, Color::Magenta);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        let note = app.note();
        assert!(
            note.starts_with("Its sublet process stopped, and its command still runs."),
            "{note}"
        );
        assert!(note.contains("12 GB in use"), "{note}");
        press(&mut app, KeyCode::Char('r'));
        let text = draw(&mut app, 60, 15).0;
        assert!(
            text.contains(" End run ") && text.contains("y end   n cancel"),
            "{text}"
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Action::EndRun("eeeeeeeeeeeeeeee".into(), Ending::Run)
        );
    }

    #[test]
    fn the_chosen_run_stays_chosen_across_reads() {
        let mut app = runs_app(true, true, Pressure::Normal);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert!(app.note().ends_with("/x/web"), "{}", app.note());
        // A run put in front moves it down a row, and it stays chosen.
        let mut list = runs_list(app.now);
        list.insert(0, orphaned(app.now));
        app.update(snapshot(list.clone(), Pressure::Normal));
        assert!(app.note().ends_with("/x/web"), "{}", app.note());
        // Once it is gone, the run that took its row is chosen.
        list.retain(|shown| shown.run.ticket != "cccccccccccccccc");
        app.update(snapshot(list.clone(), Pressure::Normal));
        assert!(app.note().ends_with("/x/lint"), "{}", app.note());
        // A read while the dialog is open changes nothing it asks about.
        press(&mut app, KeyCode::Char('r'));
        list.reverse();
        app.update(snapshot(list, Pressure::Normal));
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Action::EndRun("dddddddddddddddd".into(), Ending::Waitlist)
        );
    }

    #[test]
    fn the_note_shows_messages_and_read_errors_first() {
        let mut app = runs_app(true, true, Pressure::Normal);
        app.update(Update::Message(
            "Ended run aaaaaaaaaaaaaaaa (cargo).".into(),
        ));
        assert_eq!(app.note(), "Ended run aaaaaaaaaaaaaaaa (cargo).");
        assert!(
            draw(&mut app, 60, 15)
                .0
                .contains("Ended run aaaaaaaaaaaaaaaa")
        );
        app.message.clear();
        app.update(Update::Runs(Box::new(runlist::Snapshot {
            runs: Some((runs_list(app.now), 2, 0)),
            host: Some(host(Pressure::Normal)),
            error: Some("read runs: broken".into()),
            busy: false,
        })));
        let note = app.note();
        assert!(
            note.starts_with("read runs: broken  2 unreadable run records. Run `sublet runs`."),
            "{note}"
        );
        app.update(snapshot(runs_list(app.now), Pressure::Normal));
        // One busy read keeps the last runs and says nothing. Several in a
        // row say why the table is not changing.
        let busy = || {
            Update::Runs(Box::new(runlist::Snapshot {
                runs: None,
                host: None,
                error: None,
                busy: true,
            }))
        };
        for _ in 0..2 {
            app.update(busy());
            assert!(app.note().starts_with("asked 6 cores"), "{}", app.note());
        }
        app.update(busy());
        let note = app.note();
        assert!(note.starts_with("runs.lock stayed busy"), "{note}");
        assert!(note.contains("asked 6 cores"), "{note}");
        app.update(snapshot(runs_list(app.now), Pressure::Normal));
        assert!(app.note().starts_with("asked 6 cores"), "{}", app.note());
    }

    #[test]
    fn a_waiting_run_is_not_held_up_by_runs_a_pass_skips() {
        let mut app = runs_app(true, true, Pressure::Normal);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        let alone = app.note();
        assert!(alone.starts_with("Waiting for memory."), "{alone}");
        let mut list = runs_list(app.now);
        // Gone, but not taken back yet, with the whole budget.
        let mut ended = run("eeeeeeeeeeeeeeee", "/x/old", "cargo", 14, 40 * GB, app.now);
        ended.state = State::Running;
        ended.granted = Some(14);
        ended.started = Some(app.now - 60);
        list.push(runview::Shown {
            run: ended,
            status: RunStatus::Ended,
        });
        // Paused, ahead in line.
        let mut paused = run("ffffffffffffffff", "/x/paused", "cargo", 6, 9 * GB, app.now);
        paused.seq = 2;
        list.push(runview::Shown {
            run: paused,
            status: RunStatus::Stopped,
        });
        // Kept, though its record still says it waits, ahead in line.
        let mut stale = run("0000000000000000", "/x/stale", "cargo", 6, 9 * GB, app.now);
        stale.seq = 1;
        list.push(runview::Shown {
            run: stale,
            status: RunStatus::Kept,
        });
        app.update(snapshot(list, Pressure::Normal));
        assert_eq!(app.note(), alone);
    }

    #[test]
    fn memory_columns_fit_a_large_mac() {
        let mut app = runs_app(true, true, Pressure::Normal);
        let mut big = run("eeeeeeeeeeeeeeee", "/x/big", "cargo", 8, 128 * GB, app.now);
        big.state = State::Running;
        big.granted = Some(8);
        big.started = Some(app.now - 60);
        big.live = Some(GB * 1005 / 10);
        let mut list = runs_list(app.now);
        list.insert(
            0,
            runview::Shown {
                run: big,
                status: RunStatus::Running,
            },
        );
        app.update(snapshot(list, Pressure::Normal));
        for (width, height) in [(100, 30), (60, 15)] {
            let text = draw(&mut app, width, height).0;
            assert!(
                row_with(&text, width, &["big / cargo", "100.5/128 GB", "running"]),
                "{width}x{height}: {text}"
            );
            assert!(
                row_with(&text, width, &["web / cargo", "waiting #1"]),
                "{text}"
            );
        }
    }

    #[test]
    fn ending_a_run_from_the_table_ends_it_and_it_leaves() {
        use crate::{procs::Proc, runs::Runs};
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let now = scan::now();
        let ticket = {
            let lock = runs.lock().unwrap();
            // Joining gives it a ticket of its own.
            let mut run = run("", "/x/my-app", "cargo", 2, GB, now);
            let holder = runs.join(&lock, &mut run).unwrap();
            run.state = State::Running;
            run.granted = Some(2);
            run.started = Some(now);
            run.command = Proc::of(child.id() as i32);
            holder.save(&run).unwrap();
            // Dropped, as if its sublet was killed.
            run.ticket
        };
        // A process that another test forks can hold a copy of the run's
        // lock until it starts its program.
        let deadline = Instant::now() + Duration::from_secs(30);
        while runs.is_held(&runs.lock().unwrap(), &ticket) {
            assert!(Instant::now() < deadline, "the run's lock is still held");
            thread::sleep(Duration::from_millis(10));
        }
        let listed = |root: &Path| {
            let (shown, _, _) = runlist::read(root).runs.unwrap();
            shown.iter().any(|shown| shown.run.ticket == ticket)
        };
        assert!(listed(dir.path()));
        // Agreeing to take it off the waitlist does not end it.
        let message = end_run(dir.path(), ticket.clone(), Ending::Waitlist);
        assert!(
            message
                .ends_with("started in the meantime, so it still runs. Press r again to end it."),
            "{message}"
        );
        assert!(listed(dir.path()));
        let message = end_run(dir.path(), ticket.clone(), Ending::Run);
        assert_eq!(
            message,
            format!("Ended run {ticket} (cargo, pid {}).", child.id())
        );
        child.wait().unwrap();
        assert!(!listed(dir.path()));
        // Pressing y after the run left says so, not that it does not exist.
        for ending in [Ending::Run, Ending::Gone, Ending::Waitlist] {
            let message = end_run(dir.path(), ticket.clone(), ending);
            assert_eq!(message, format!("Run {ticket} is already gone."));
        }
    }

    #[test]
    fn a_run_whose_processes_are_gone_is_taken_back() {
        use crate::{procs::Proc, runs::Runs};
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let now = scan::now();
        let ticket = {
            let lock = runs.lock().unwrap();
            let mut run = run("", "/x/my-app", "cargo", 2, GB, now);
            let holder = runs.join(&lock, &mut run).unwrap();
            run.state = State::Running;
            run.granted = Some(2);
            run.started = Some(now);
            run.command = Proc::of(child.id() as i32);
            holder.save(&run).unwrap();
            run.ticket
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while runs.is_held(&runs.lock().unwrap(), &ticket) {
            assert!(Instant::now() < deadline, "the run's lock is still held");
            thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let message = end_run(dir.path(), ticket.clone(), Ending::Gone);
        assert_eq!(
            message,
            format!("Took back run {ticket}. Its processes were already gone.")
        );
        assert!(runs.list().unwrap().0.is_empty());
    }

    #[test]
    fn the_folders_footer_keeps_tab_in_one_space() {
        let mut app = spaced();
        app.view = View::Space;
        let footer = |app: &mut App, width: u16| {
            let text = draw(app, width, 20).0;
            rows(&text, width).pop().unwrap()
        };
        let wide = footer(&mut app, 100);
        assert!(
            wide.contains("tab space") && wide.contains("w runs"),
            "{wide}"
        );
        // Where both do not fit, `tab` matters more, until even it does not.
        let middle = footer(&mut app, 70);
        assert!(
            middle.contains("tab space") && !middle.contains("w runs"),
            "{middle}"
        );
        let narrow = footer(&mut app, 60);
        assert!(
            narrow.contains("w runs") && !narrow.contains("tab"),
            "{narrow}"
        );
    }

    #[test]
    fn s_sorts_runs() {
        let mut app = runs_app(true, true, Pressure::Normal);
        press(&mut app, KeyCode::Char('s'));
        let text = draw(&mut app, 100, 30).0;
        assert!(text.contains("s sort:cpu"), "{text}");
        // 6 cores asked by the waiting run come before 4 granted.
        let at = |part: &str| text.find(part).unwrap();
        assert!(at("web / cargo") < at("my-app / cargo"));
        press(&mut app, KeyCode::Char('s'));
        press(&mut app, KeyCode::Char('s'));
        let text = draw(&mut app, 100, 30).0;
        assert!(text.contains("s sort:time"), "{text}");
        let at = |part: &str| text.find(part).unwrap();
        assert!(at("api / npm") < at("my-app / cargo"));
    }

    #[test]
    fn a_run_waiting_for_cores_says_how_many_are_free() {
        let now = 1_000_000;
        let mut big = run("aaaaaaaaaaaaaaaa", "/x/big", "cargo", 12, 2 * GB, now);
        big.state = State::Running;
        big.granted = Some(12);
        big.started = Some(now - 60);
        let mut waiting = run("bbbbbbbbbbbbbbbb", "/x/web", "cargo", 6, GB, now);
        waiting.seq = 2;
        let shown = |run: Run, status| runview::Shown { run, status };
        let mut app = only(vec![
            shown(big.clone(), RunStatus::Running),
            shown(waiting, RunStatus::Waiting(1)),
        ]);
        press(&mut app, KeyCode::Down);
        let note = app.note();
        assert!(
            note.starts_with("Waiting for 6 cores and 1 GB.") && note.contains("2 are free"),
            "{note}"
        );
        // One that fits starts at its next check.
        let mut small = run("cccccccccccccccc", "/x/lint", "lint", 2, GB, now);
        small.seq = 2;
        let mut app = only(vec![
            shown(big, RunStatus::Running),
            shown(small, RunStatus::Waiting(1)),
        ]);
        press(&mut app, KeyCode::Down);
        assert!(
            app.note()
                .starts_with("It has room, and starts at its next check."),
            "{}",
            app.note()
        );
    }

    #[test]
    fn memory_and_time_show_only_what_records_hold() {
        let now = 1_000_000;
        let running = |ticket: &str, name: &str, live, held: u64| {
            let mut run = run(ticket, "/x/app", name, 2, 2 * GB, now);
            run.state = State::Running;
            run.granted = Some(2);
            run.started = Some(now - held);
            run.live = live;
            runview::Shown {
                run,
                status: RunStatus::Running,
            }
        };
        let mut waiting = run("dddddddddddddddd", "/x/app", "wait", 2, GB, now);
        waiting.joined = now - 3 * 60 * 60;
        let mut app = only(vec![
            // No live number is not a measurement of nothing.
            running("aaaaaaaaaaaaaaaa", "none", None, 60),
            // At its grant is not over it.
            running("bbbbbbbbbbbbbbbb", "full", Some(2 * GB), runview::LONG),
            running("cccccccccccccccc", "long", Some(GB), runview::LONG + 60),
            runview::Shown {
                run: waiting,
                status: RunStatus::Waiting(1),
            },
        ]);
        let (text, buffer) = draw(&mut app, 100, 30);
        assert!(row_with(&text, 100, &["app / none", "-/2 GB", "running"]));
        assert!(row_with(&text, 100, &["app / full", "2/2 GB", "running"]));
        assert!(!text.contains("over"), "{text}");
        // Only time held turns yellow, after more than 2 hours.
        assert_eq!(column(&text, &buffer, "app / full", "TIME").1, Color::Reset);
        assert_eq!(
            column(&text, &buffer, "app / long", "TIME").1,
            Color::Yellow
        );
        assert_eq!(column(&text, &buffer, "app / wait", "TIME").1, Color::Reset);
    }

    #[test]
    fn the_pressure_line_comes_before_the_note_in_the_runs_table() {
        for (pressure, color) in [
            (Pressure::Warn, Color::Yellow),
            (Pressure::Critical, Color::Red),
        ] {
            let mut app = runs_app(true, true, pressure);
            let (text, buffer) = draw(&mut app, 100, 30);
            let rows = rows(&text, 100);
            let line = rows.iter().position(|r| r.contains("Memory pressure"));
            let note = rows.iter().position(|r| r.contains("asked 6 cores"));
            let (line, note) = (line.unwrap(), note.unwrap());
            assert!(line < note, "{text}");
            let x = rows[line].find("Memory").unwrap();
            assert_eq!(buffer.content[line * 100 + x].fg, color);
            press(&mut app, KeyCode::Char('w'));
            assert!(!draw(&mut app, 100, 30).0.contains("Memory pressure"));
        }
        let text = draw(&mut runs_app(true, true, Pressure::Normal), 100, 30).0;
        assert!(!text.contains("Memory pressure"), "{text}");
    }

    #[test]
    fn each_table_keeps_its_own_selection_and_dialogs_keep_the_table() {
        let mut app = runs_app(true, true, Pressure::Normal);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.selected.as_deref(), Some("a"));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('w'));
        assert!(app.note().starts_with("Waiting"), "{}", app.note());
        // `w` goes to an open dialog, so `y` ends the run the user sees.
        press(&mut app, KeyCode::Char('r'));
        press(&mut app, KeyCode::Char('w'));
        assert!(app.dialog.is_some());
        assert_eq!(app.table, Listing::Runs);
        // The waitlist dialog fits the minimum size in ASCII.
        app.dialog = None;
        app.theme.unicode = false;
        press(&mut app, KeyCode::Char('r'));
        let text = draw(&mut app, 60, 15).0;
        assert!(text.is_ascii(), "{text}");
        assert!(
            text.contains(" Take off waitlist ") && text.contains("y remove   n cancel"),
            "{text}"
        );
    }

    #[test]
    fn run_names_from_elsewhere_print_as_ascii() {
        let mut app = runs_app(false, true, Pressure::Normal);
        let mut odd = run(
            "ffffffffffffffff",
            "/x/caf\u{e9}",
            "b\u{fc}ild",
            2,
            GB,
            app.now,
        );
        odd.agent = Some("\u{e4}gent".into());
        odd.seq = 5;
        let mut list = runs_list(app.now);
        list.push(runview::Shown {
            run: odd,
            status: RunStatus::Kept,
        });
        app.update(snapshot(list, Pressure::Normal));
        press(&mut app, KeyCode::End);
        // The note is cleaned as it is drawn.
        assert!(app.note().contains("/x/caf\u{e9}"));
        let text = draw(&mut app, 100, 30).0;
        assert!(text.is_ascii() && text.contains("/x/caf"), "{text}");
        press(&mut app, KeyCode::Char('r'));
        let text = draw(&mut app, 100, 30).0;
        assert!(
            text.is_ascii() && text.contains("Take off waitlist"),
            "{text}"
        );
    }
}
