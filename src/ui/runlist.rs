//! The runs table in `sublet top`, which `w` switches to: running runs
//! first, then the waitlist in order, then kept places.
//!
//! A thread of its own reads the run records and the host numbers every 2
//! seconds. It never takes the store's lock, and takes `runs.lock` only when
//! it is free, so a process stopped while it holds the lock never holds up
//! drawing.

use super::{Dialog, Ending, Theme};
use crate::{
    admit::{self, Decision, Host},
    host::{self, GB, Pressure},
    runs::{Run, State},
    runview::{self, LONG, Shown, Status},
    text,
};
use ratatui::{
    Frame,
    layout::{Constraint, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Cell, Paragraph, Row, Table, TableState},
};
use std::{path::Path, thread, time::Duration};

/// How often the runs thread reads.
pub(super) const EVERY: Duration = Duration::from_secs(2);
/// How many times one read tries `runs.lock`, and how long it waits between
/// tries. It is held for milliseconds, so a lock still busy after this is
/// left for the next read.
const TRIES: u32 = 10;
const TRY_AGAIN: Duration = Duration::from_millis(20);
/// How many reads in a row find `runs.lock` busy before the note says so.
/// Every pass holds it for a moment, so one busy read on a busy Mac means
/// nothing, and the table keeps the runs read last.
const BUSY_READS: u32 = 3;

/// What one read found. A part that could not be read is `None`, and the
/// table keeps showing the last one.
pub(super) struct Snapshot {
    /// The runs, the unreadable records and those of them still held.
    pub runs: Option<(Vec<Shown>, usize, usize)>,
    pub host: Option<Host>,
    pub error: Option<String>,
    /// `runs.lock` stayed busy, so the runs were not read.
    pub busy: bool,
}

/// Reads the run records and the host numbers.
pub(super) fn read(root: &Path) -> Snapshot {
    let mut errors = Vec::new();
    let mut runs = None;
    for _ in 0..TRIES {
        match runview::read_now(root) {
            Ok(Some((shown, bad, held_bad))) => {
                runs = Some((shown, bad.len(), held_bad));
                break;
            }
            Ok(None) => thread::sleep(TRY_AGAIN),
            Err(e) => {
                errors.push(format!("{e:#}"));
                break;
            }
        }
    }
    let busy = runs.is_none() && errors.is_empty();
    let host = Host::read(root)
        .map_err(|e| errors.push(format!("{e:#}")))
        .ok();
    Snapshot {
        runs,
        host,
        error: (!errors.is_empty()).then(|| errors.join(". ")),
        busy,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Sort {
    /// Running runs, then the waitlist in order, then kept places.
    Order,
    Cpu,
    Memory,
    Time,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Self::Order => Self::Cpu,
            Self::Cpu => Self::Memory,
            Self::Memory => Self::Time,
            Self::Time => Self::Order,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Order => "order",
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Time => "time",
        }
    }
}

/// What the runs table shows, and the run chosen in it.
pub(super) struct Board {
    /// `None` until the first read.
    runs: Option<Vec<Shown>>,
    /// Records that cannot be read.
    bad: usize,
    /// Those of them whose `sublet` still holds their lock, which a pass
    /// counts at the default size.
    held_bad: usize,
    host: Option<Host>,
    error: Option<String>,
    /// Reads in a row that found `runs.lock` busy.
    busy: u32,
    pub sort: Sort,
    /// The chosen run's ticket.
    selected: Option<String>,
}

/// Whether a run holds cores and memory now.
fn holds(status: Status) -> bool {
    matches!(status, Status::Running | Status::Orphaned)
}

/// The cores a run holds, or asks for while it waits.
fn cores(shown: &Shown) -> u32 {
    match shown.status {
        Status::Running | Status::Orphaned | Status::Ended => {
            shown.run.granted.unwrap_or(shown.run.cpu)
        }
        _ => shown.run.cpu,
    }
}

/// When a run started, or joined the waitlist while it waits, and whether
/// it started.
fn since(shown: &Shown) -> (u64, bool) {
    let run = &shown.run;
    match (shown.status, run.started) {
        (Status::Running | Status::Orphaned | Status::Ended, Some(started)) => (started, true),
        _ => (run.joined, false),
    }
}

/// How long a run has been held, or has waited, and whether it is held.
fn time(shown: &Shown, now: u64) -> (u64, bool) {
    let (since, held) = since(shown);
    (now.saturating_sub(since), held)
}

/// Whether a running run uses more memory than it reserved. Only a live
/// number from its record can show it. An orphaned run shows as orphaned
/// even when it is over, because ending it is up to the user, and the note
/// shows the memory it uses.
fn is_over(shown: &Shown) -> bool {
    shown.status == Status::Running && shown.run.live.is_some_and(|live| live > shown.run.memory)
}

/// Memory in GB with no unit, such as `9` or `0.5`.
fn gb(bytes: u64) -> String {
    let text = format!("{:.1}", bytes as f64 / GB as f64);
    text.strip_suffix(".0").unwrap_or(&text).to_string()
}

fn cores_text(n: u32) -> String {
    match n {
        1 => "1 core".into(),
        n => format!("{n} cores"),
    }
}

/// The project folder's name and the run's name, as folders show theirs.
fn label(run: &Run) -> String {
    match run.project.file_name() {
        Some(project) => format!("{} / {}", project.to_string_lossy(), run.name),
        // The root of the disk would read as "/ / name".
        None => format!("(root) / {}", run.name),
    }
}

/// Memory in use out of what a run reserved, such as `3/9 GB`, or `-/9 GB`
/// with no live number.
fn memory(shown: &Shown) -> String {
    let run = &shown.run;
    let live = match (holds(shown.status), run.live) {
        (true, Some(live)) => gb(live),
        _ => "-".into(),
    };
    format!("{live}/{} GB", gb(run.memory))
}

fn status(shown: &Shown) -> (String, Color) {
    match shown.status {
        _ if is_over(shown) => ("over".into(), Color::Red),
        Status::Running => ("running".into(), Color::Green),
        Status::Orphaned => ("orphaned".into(), Color::Magenta),
        Status::Waiting(place) => (format!("waiting #{place}"), Color::Yellow),
        Status::Stopped => ("stopped".into(), Color::DarkGray),
        Status::Kept => ("kept".into(), Color::DarkGray),
        Status::Ended => ("ended".into(), Color::DarkGray),
    }
}

impl Board {
    pub fn new() -> Self {
        Self {
            runs: None,
            bad: 0,
            held_bad: 0,
            host: None,
            error: None,
            busy: 0,
            sort: Sort::Order,
            selected: None,
        }
    }

    pub fn update(&mut self, snapshot: Snapshot) {
        let row = self.row();
        if let Some((runs, bad, held_bad)) = snapshot.runs {
            self.runs = Some(runs);
            self.bad = bad;
            self.held_bad = held_bad;
        }
        if let Some(host) = snapshot.host {
            self.host = Some(host);
        }
        self.error = snapshot.error;
        self.busy = match snapshot.busy {
            true => self.busy.saturating_add(1),
            false => 0,
        };
        self.arrange(row);
    }

    fn all(&self) -> &[Shown] {
        self.runs.as_deref().unwrap_or_default()
    }

    /// The runs in the order the table lists them.
    fn listed(&self) -> Vec<&Shown> {
        let mut listed: Vec<&Shown> = self.all().iter().collect();
        // A stable sort keeps the order runs are read in for ties.
        match self.sort {
            Sort::Order => {}
            Sort::Cpu => listed.sort_by_key(|shown| std::cmp::Reverse(cores(shown))),
            Sort::Memory => listed.sort_by_key(|shown| {
                std::cmp::Reverse(shown.run.memory.max(shown.run.live.unwrap_or(0)))
            }),
            // The longest first.
            Sort::Time => listed.sort_by_key(|shown| since(shown).0),
        }
        listed
    }

    /// The chosen run, if it is listed.
    fn chosen(&self) -> Option<&Shown> {
        let ticket = self.selected.as_ref()?;
        self.all().iter().find(|shown| shown.run.ticket == *ticket)
    }

    /// The chosen run's position among the listed ones.
    fn row(&self) -> Option<usize> {
        let ticket = self.selected.as_ref()?;
        self.listed()
            .iter()
            .position(|shown| shown.run.ticket == *ticket)
    }

    /// Keeps the same run chosen. If it is gone, chooses the row that took
    /// its place.
    fn arrange(&mut self, row: Option<usize>) {
        if self.chosen().is_some() {
            return;
        }
        let listed = self.listed();
        let row = row.unwrap_or(0).min(listed.len().saturating_sub(1));
        self.selected = listed.get(row).map(|shown| shown.run.ticket.clone());
    }

    pub fn step(&mut self, by: isize) {
        let listed = self.listed();
        let last = listed.len().saturating_sub(1);
        let row = self.row().unwrap_or(0).saturating_add_signed(by).min(last);
        self.selected = listed.get(row).map(|shown| shown.run.ticket.clone());
    }

    pub fn next_sort(&mut self) {
        self.sort = self.sort.next();
    }

    /// Asks before it ends the chosen run, or takes it off the waitlist.
    pub fn dialog(&self, unicode: bool) -> Option<Dialog> {
        let shown = self.chosen()?;
        let run = &shown.run;
        let what = text::clean(&format!("{} ({})", label(run), run.program), unicode);
        Some(Dialog::EndRun {
            ticket: run.ticket.clone(),
            what,
            ending: match shown.status {
                Status::Running | Status::Orphaned => Ending::Run,
                Status::Ended => Ending::Gone,
                Status::Waiting(_) | Status::Stopped | Status::Kept => Ending::Waitlist,
            },
        })
    }

    /// Cores and memory in use, and the number waiting, such as `cpu 12/14 ·
    /// mem 18/48 GB · 3 waiting`. None until the runs are read, so that a
    /// busy `runs.lock` on the first reads does not show nothing in use.
    pub fn summary(&self, unicode: bool) -> Option<String> {
        self.runs.as_ref()?;
        let now = crate::scan::now();
        let held = self.all().iter().filter(|shown| holds(shown.status));
        let (cpu, memory) = held.fold((0u32, 0u64), |(cpu, memory), shown| {
            let run = &shown.run;
            // As admission counts them. Only a live `sublet` says it is idle.
            let cores = match shown.status {
                Status::Running => run.cores(now),
                _ => run.granted.unwrap_or(run.cpu),
            };
            (
                cpu.saturating_add(cores),
                memory.saturating_add(run.memory.max(run.live.unwrap_or(0))),
            )
        });
        let budget = self.host.map(|host| host.budget);
        let cpu = match budget.and_then(|budget| budget.cpu) {
            Some(total) => format!("cpu {cpu}/{total}"),
            None => format!("cpu {cpu}"),
        };
        let memory = match budget.and_then(|budget| budget.memory) {
            Some(total) => format!("mem {}/{} GB", gb(memory), gb(total)),
            None => format!("mem {} GB", gb(memory)),
        };
        let gap = if unicode { " \u{b7} " } else { ", " };
        Some(format!("{cpu}{gap}{memory}{gap}{} waiting", self.waiting()))
    }

    fn waiting(&self) -> usize {
        let waiting = |shown: &&Shown| matches!(shown.status, Status::Waiting(_) | Status::Stopped);
        self.all().iter().filter(waiting).count()
    }

    /// The table's title, such as ` runs · 2 running, 3 waiting `.
    fn title(&self, unicode: bool) -> String {
        let running = self.all().iter().filter(|s| holds(s.status)).count();
        let gap = if unicode { " \u{b7}" } else { "," };
        format!(" runs{gap} {running} running, {} waiting ", self.waiting())
    }

    /// The line about memory pressure, when it is high.
    pub fn pressure(&self, theme: Theme) -> Option<Line<'static>> {
        let host = self.host?;
        let (text, color) = match host.pressure {
            Pressure::Normal => return None,
            Pressure::Warn => (
                format!(
                    "Memory pressure is high. Runs wait for {} free, twice the floor.",
                    host::memory(host.floor())
                ),
                Color::Yellow,
            ),
            Pressure::Critical => (
                "Memory pressure is critical. No run starts until it drops.".into(),
                Color::Red,
            ),
        };
        Some(Line::from(Span::styled(text, theme.fg(color))))
    }

    /// The line below the table: what went wrong, then the chosen run.
    pub fn note(&self, now: u64, unicode: bool) -> String {
        let mut note = self
            .chosen()
            .map_or(String::new(), |shown| self.describe(shown, now, unicode));
        if self.bad > 0 {
            note = format!(
                "{} unreadable run records. Run `sublet runs`.  {note}",
                self.bad
            );
        }
        if let Some(error) = &self.error {
            note = format!("{error}  {note}");
        }
        if self.busy >= BUSY_READS || (self.busy > 0 && self.runs.is_none()) {
            note = format!("{:#}  {note}", crate::runs::busy());
        }
        note
    }

    /// What a run asked for and got, how long it waited and its pid, after
    /// a sentence on why it is in its state, if it needs one. Only what its
    /// record holds.
    fn describe(&self, shown: &Shown, now: u64, unicode: bool) -> String {
        let run = &shown.run;
        // Once it starts, its record holds the memory it was granted, which
        // may be less than it asked for, and no longer what it asked for.
        let mut parts = match run.granted {
            Some(granted) => vec![
                format!("asked {}", cores_text(run.cpu)),
                format!(
                    "granted {}, {}",
                    cores_text(granted),
                    host::memory(run.memory)
                ),
            ],
            None => vec![format!(
                "asked {}, {}",
                cores_text(run.cpu),
                host::memory(run.memory)
            )],
        };
        if let Some(live) = run.live {
            parts.push(format!("{} in use", host::memory(live)));
        }
        if shown.status == Status::Running && run.is_idle(now) {
            parts.push("idle, counts as 1 core".into());
        }
        let waited = match run.started {
            Some(started) => started.saturating_sub(run.joined),
            None => now.saturating_sub(run.joined),
        };
        parts.push(format!("waited {}", runview::ago(waited)));
        let pid = run.command.unwrap_or(run.sublet).pid;
        parts.push(format!("pid {pid}"));
        // A long path may be cut off, so it comes last.
        parts.push(run.project.display().to_string());
        let gap = if unicode { " \u{b7} " } else { "  " };
        let details = parts.join(gap);
        let why = match shown.status {
            Status::Running if time(shown, now).0 > LONG => {
                "Held over 2h. If it is a server or a watcher, end it with r.".into()
            }
            Status::Running => String::new(),
            Status::Orphaned => "Its sublet process stopped, and its command still runs.".into(),
            Status::Waiting(place) => self.why_waiting(run, place, now),
            Status::Stopped => "Its sublet process is paused, so other runs go ahead of it.".into(),
            Status::Kept => "Its sublet process stopped waiting. The same command run again \
                             within 2 minutes takes this place back."
                .into(),
            Status::Ended => {
                "Its sublet process and command are gone. The next check takes it back.".into()
            }
        };
        match why.is_empty() {
            true => details,
            false => format!("{why}  {details}"),
        }
    }

    /// Why a waiting run waits, worked out as its own pass would from the
    /// records and host numbers read last. A pass tidies first and skips
    /// paused runs, so runs that are gone count as such, and paused ones do
    /// not hold up the line.
    fn why_waiting(&self, run: &Run, place: usize, now: u64) -> String {
        let Some(host) = self.host else {
            return String::new();
        };
        let runs: Vec<Run> = self
            .all()
            .iter()
            .filter_map(|shown| match shown.status {
                Status::Ended => None,
                Status::Stopped if shown.run.ticket != run.ticket => None,
                Status::Kept => {
                    let mut run = shown.run.clone();
                    run.state = State::Kept;
                    Some(run)
                }
                _ => Some(shown.run.clone()),
            })
            .collect();
        let decision = admit::decide(run, &runs, self.held_bad, &host, now);
        match decision {
            Decision::Start { .. } => "It has room, and starts at its next check.".into(),
            Decision::Wait(_) => {
                let message = decision
                    .message(run, &host.budget, place)
                    .unwrap_or_default();
                let mut chars = message.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().chain(chars).collect(),
                    None => message,
                }
            }
        }
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, theme: Theme, now: u64) {
        let block = theme.block().title(self.title(theme.unicode));
        let listed = self.listed();
        if listed.is_empty() {
            // Two short lines, so that the 60-column minimum does not wrap
            // them against the border.
            let text: &[&str] = match self.runs {
                None => &["  Loading"],
                Some(_) => &[
                    "  No runs. Put sublet run in front of a build",
                    "  to lease it CPU and memory.",
                ],
            };
            let mut lines = vec![Line::raw("")];
            lines.extend(text.iter().map(|line| Line::raw(*line)));
            let paragraph = Paragraph::new(lines)
                .wrap(ratatui::widgets::Wrap { trim: false })
                .block(block);
            frame.render_widget(paragraph, area);
            return;
        }
        let agents = area.width >= super::AGENT_WIDTH;
        let row = |shown: &&Shown| -> Row<'static> {
            let run = &shown.run;
            let (seconds, held) = time(shown, now);
            let long = held && seconds > LONG && shown.status != Status::Ended;
            let time = Span::styled(
                runview::ago(seconds),
                match long {
                    true => theme.fg(Color::Yellow),
                    false => Style::new(),
                },
            );
            let (label_text, color) = status(shown);
            let mut cells = vec![
                Cell::new(text::clean(&label(run), theme.unicode)),
                Cell::new(cores(shown).to_string()),
                Cell::new(memory(shown)),
                Cell::new(time),
                Cell::new(Span::styled(label_text, theme.fg(color))),
            ];
            if agents {
                let agent = run.agent.clone().unwrap_or_else(|| "-".into());
                cells.insert(1, Cell::new(text::clean(&agent, theme.unicode)));
            }
            Row::new(cells)
        };
        let rows: Vec<_> = listed.iter().map(row).collect();
        // Sized to fit the longest, such as `100.5/128 GB` on a large Mac or
        // `waiting #100`, within limits that keep the name readable.
        let longest = |text: fn(&Shown) -> String, least: usize, most: usize| {
            let longest = listed.iter().map(|s| text(s).chars().count()).max();
            longest.unwrap_or(0).clamp(least, most) as u16
        };
        let mut widths = vec![
            Constraint::Min(14),
            Constraint::Length(4),
            Constraint::Length(longest(memory, 9, 14)),
            Constraint::Length(7),
            Constraint::Length(longest(|s| status(s).0, 6, 12)),
        ];
        let mut titles = vec!["PROJECT / NAME", "CPU", "MEM", "TIME", "STATUS"];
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
        let selected = self
            .selected
            .as_ref()
            .and_then(|ticket| listed.iter().position(|shown| shown.run.ticket == *ticket));
        let mut state = TableState::new().with_selected(selected);
        frame.render_stateful_widget(table, area, &mut state);
    }

    /// Sets what the table shows, for tests.
    #[cfg(test)]
    pub fn set(&mut self, runs: Vec<Shown>, host: Option<Host>) {
        self.update(Snapshot {
            runs: Some((runs, 0, 0)),
            host,
            error: None,
            busy: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::{self, Runs};

    #[test]
    fn reading_skips_a_busy_lock_and_keeps_the_last_runs() {
        let dir = tempfile::tempdir().unwrap();
        // Looking creates no runs folder.
        let snapshot = read(dir.path());
        assert_eq!(
            snapshot.runs.map(|(runs, bad, _)| (runs.len(), bad)),
            Some((0, 0))
        );
        assert!(!snapshot.busy);
        assert!(!dir.path().join(runs::DIR).exists());
        let runs = Runs::open(dir.path()).unwrap();
        let held = runs.lock().unwrap();
        // Only the tries on the lock count here, not reading the host.
        let start = std::time::Instant::now();
        let busy = runview::read_now(dir.path()).unwrap();
        assert!(busy.is_none());
        // Far longer than a try takes, with room for a busy Mac.
        assert!(start.elapsed() < Duration::from_secs(3));
        let snapshot = read(dir.path());
        assert!(snapshot.runs.is_none() && snapshot.busy);
        // The table keeps the runs read last, and says the lock is busy only
        // once it stays busy.
        let mut board = Board::new();
        let mut run = Run::new(
            runs::Ask {
                project: "/x/a".into(),
                name: "cargo".into(),
                program: "cargo".into(),
                args: runs::hash_args(&["cargo"]),
                agent: None,
                cpu: 2,
                memory: GB,
                source: runs::Source::BuiltIn,
            },
            1,
            0,
        )
        .unwrap();
        run.ticket = "aaaaaaaaaaaaaaaa".into();
        let shown = Shown {
            run,
            status: Status::Waiting(1),
        };
        board.set(vec![shown], None);
        for reads in 1..=BUSY_READS {
            board.update(read(dir.path()));
            assert_eq!(board.all().len(), 1);
            let note = board.note(0, true);
            assert_eq!(note.contains("runs.lock stayed busy"), reads == BUSY_READS);
            assert!(note.contains("asked 2 cores, 1 GB"), "{note}");
        }
        drop(held);
        let snapshot = read(dir.path());
        assert!(snapshot.runs.is_some() && !snapshot.busy);
        board.update(snapshot);
        assert!(board.all().is_empty());
        assert!(!board.note(0, true).contains("stayed busy"));
    }

    #[test]
    fn host_numbers_come_from_the_settings_and_the_mac() {
        let dir = tempfile::tempdir().unwrap();
        // The settings in this sublet folder, not in the home folder.
        std::fs::write(dir.path().join("host.json"), r#"{"cpu":5}"#).unwrap();
        let snapshot = read(dir.path());
        let host = snapshot.host.expect("host numbers");
        assert_eq!(host.budget.cpu, Some(5), "{:?}", snapshot.error);
    }

    #[test]
    fn reading_never_waits_on_the_store_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::at(&dir.path().join("home")).unwrap();
        Runs::open(store.root()).unwrap();
        // What `sublet release` and cleanup hold while they work.
        let held = store.lock().unwrap();
        let root = store.root().to_path_buf();
        let (send, done) = std::sync::mpsc::channel();
        thread::spawn(move || send.send(read(&root)).unwrap());
        let snapshot = done
            .recv_timeout(Duration::from_secs(10))
            .expect("reading waited on the store's lock");
        assert!(snapshot.runs.is_some() && !snapshot.busy);
        assert!(snapshot.host.is_some(), "{:?}", snapshot.error);
        drop(held);
    }

    #[test]
    fn the_summary_waits_for_the_runs() {
        let mut board = Board::new();
        let dir = tempfile::tempdir().unwrap();
        let held = Runs::open(dir.path()).unwrap();
        let held = held.lock().unwrap();
        let snapshot = read(dir.path());
        assert!(snapshot.runs.is_none() && snapshot.host.is_some());
        board.update(snapshot);
        assert_eq!(board.summary(true), None);
        drop(held);
        board.update(read(dir.path()));
        assert!(board.summary(true).unwrap().contains("0 waiting"));
    }

    #[test]
    fn memory_reads_in_gb() {
        assert_eq!(gb(9 * GB), "9");
        assert_eq!(gb(GB / 2), "0.5");
        assert_eq!(gb(GB * 94 / 10), "9.4");
    }
}
