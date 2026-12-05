//! The dashboard.

use crate::{
    brand, duration, procs, scan,
    space::{self, LOCAL},
    store::{Folder, Lease, Shown, Store},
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
    Unreadable,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Checking => "checking",
            Self::Active => "in use",
            Self::Idle => "idle",
            Self::Due => "due",
            Self::Unreadable => "error",
        }
    }

    fn color(self) -> Color {
        match self {
            Self::Checking => Color::DarkGray,
            Self::Active => Color::Green,
            Self::Idle => Color::Reset,
            Self::Due => Color::Yellow,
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
}

#[derive(Clone)]
struct Item {
    shown: Shown,
    /// `None` until the folder is measured.
    measure: Option<Result<Measure, String>>,
}

impl Item {
    fn lease(&self) -> &Lease {
        &self.shown.lease
    }

    fn found(&self) -> Option<&Measure> {
        self.measure.as_ref()?.as_ref().ok()
    }

    fn bytes(&self) -> Option<u64> {
        Some(self.found()?.bytes)
    }

    fn last_used(&self, now: u64) -> Option<u64> {
        let found = self.found()?;
        let scan = scan::Scan {
            newest: found.newest,
            bytes: found.bytes,
        };
        Some(self.lease().last_used(&scan, now))
    }

    fn left(&self, now: u64) -> Option<u64> {
        let due = self.lease().due_at(self.last_used(now)?);
        Some(due.saturating_sub(now))
    }

    fn status(&self, now: u64) -> Status {
        match &self.measure {
            None => Status::Checking,
            Some(Err(_) | Ok(Measure { busy: None, .. })) => Status::Unreadable,
            Some(Ok(Measure {
                busy: Some(true), ..
            })) => Status::Active,
            Some(Ok(_)) => match self.last_used(now) {
                Some(used) if self.lease().is_due(used, now) => Status::Due,
                _ => Status::Idle,
            },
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
    /// The spaces in the order they are tried, the sublet folder last.
    Places(Vec<Place>),
    /// The result of a change.
    Message(String),
    /// Why records or processes cannot be read, if they cannot.
    ListError(Option<String>),
    ProcessError(Option<String>),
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
}

#[derive(PartialEq, Debug)]
enum Action {
    None,
    Quit,
    Release(String, Folder),
    SetIdle(String, Folder, u64),
}

struct App {
    theme: Theme,
    items: Vec<Item>,
    loaded: bool,
    bad: usize,
    /// `None` until the spaces are checked.
    places: Option<Vec<Place>>,
    sort: Sort,
    selected: Option<String>,
    dialog: Option<Dialog>,
    message: String,
    /// When the message goes away, unless a change is running.
    message_end: Option<Instant>,
    list_error: Option<String>,
    process_error: Option<String>,
    now: u64,
    /// Only the resize message is visible.
    small: bool,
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
            selected: None,
            dialog: None,
            message: String::new(),
            message_end: None,
            list_error: None,
            process_error: None,
            now: scan::now(),
            small: false,
        }
    }

    fn update(&mut self, update: Update) {
        match update {
            Update::Leases(leases, bad) => {
                let index = self.index();
                let mut old: HashMap<_, _> = self
                    .items
                    .drain(..)
                    .map(|item| (item.lease().id.clone(), item))
                    .collect();
                self.items = leases
                    .into_iter()
                    .map(|shown| {
                        // A new folder has not been measured.
                        let measure = old
                            .remove(&shown.lease.id)
                            .filter(|item| item.shown.folder == shown.folder)
                            .and_then(|item| item.measure);
                        Item { shown, measure }
                    })
                    .collect();
                self.bad = bad;
                self.loaded = true;
                self.arrange(index);
            }
            Update::Measured(id, folder, measure) => {
                let index = self.index();
                let same = |i: &&mut Item| i.lease().id == id && i.shown.folder == folder;
                // A folder that was replaced meanwhile is measured next time.
                if let Some(item) = self.items.iter_mut().find(same) {
                    item.measure = Some(measure);
                }
                self.arrange(index);
            }
            Update::Places(places) => {
                let index = self.index();
                self.places = Some(places);
                self.arrange(index);
            }
            Update::Message(message) => {
                self.message = message;
                self.message_end = Some(Instant::now() + MESSAGE_TIME);
            }
            Update::ListError(error) => self.list_error = error,
            Update::ProcessError(error) => self.process_error = error,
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
        if let Some(error) = &self.list_error {
            return error.clone();
        }
        let selected = self.index().map(|i| &self.items[i]);
        let mut note = match selected {
            None => String::new(),
            Some(item) => {
                let lease = item.lease();
                let mut note = String::new();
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
                if let Some(Err(error)) = &item.measure {
                    note = format!("{error}  {note}");
                }
                note
            }
        };
        if let Some(error) = &self.process_error {
            note = format!("{error}  {note}");
        }
        if self.bad > 0 {
            note = format!(
                "{} unreadable records. Run `sublet list`.  {note}",
                self.bad
            );
        }
        note
    }

    fn index(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.items.iter().position(|item| item.lease().id == *id)
    }

    /// Sorts, and keeps the same lease selected. If it is gone, selects the row
    /// that took its place.
    fn arrange(&mut self, index: Option<usize>) {
        let now = self.now;
        let groups: HashMap<_, _> = self
            .groups()
            .into_iter()
            .enumerate()
            .map(|(rank, id)| (id, rank))
            .collect();
        let group = |item: &Item| groups.get(&item.lease().space).copied();
        // Breaks ties the same way each time.
        let place = |item: &Item| {
            let lease = item.lease();
            (lease.project.clone(), lease.name.clone())
        };
        match self.sort {
            Sort::Due => self
                .items
                .sort_by_cached_key(|i| (group(i), i.left(now).unwrap_or(u64::MAX), place(i))),
            Sort::Size => self
                .items
                .sort_by_cached_key(|i| (group(i), std::cmp::Reverse(i.bytes()), place(i))),
            Sort::Used => self
                .items
                .sort_by_cached_key(|i| (group(i), std::cmp::Reverse(i.last_used(now)), place(i))),
            Sort::Project => self.items.sort_by_cached_key(|i| (group(i), place(i))),
        }
        if self.index().is_none() {
            let index = index.unwrap_or(0).min(self.items.len().saturating_sub(1));
            self.selected = self.items.get(index).map(|item| item.lease().id.clone());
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
        let last = self.items.len().saturating_sub(1);
        let index = self
            .index()
            .unwrap_or(0)
            .saturating_add_signed(by)
            .min(last);
        self.selected = self.items.get(index).map(|item| item.lease().id.clone());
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
                        self.arrange(self.index());
                    }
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
        let width = Line::raw(note.as_str()).width();
        let note = Paragraph::new(note).wrap(Wrap { trim: true });
        // Wrapping at words leaves gaps, so allow for one more line.
        let lines = width.div_ceil(usize::from(area.width));
        let height = (lines + usize::from(lines > 1)).clamp(1, 4) as u16;
        let [header, body, message, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(height),
            Constraint::Length(1),
        ])
        .areas(area);
        self.render_header(frame, header);
        if self.items.is_empty() {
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
        let help = format!(
            " {arrows} select  r release  e lifespan  s sort:{}  q quit",
            self.sort.label()
        );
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
        let total: u64 = self.items.iter().filter_map(Item::bytes).sum();
        let pending = self.items.iter().any(|item| item.measure.is_none());
        let leases = match self.items.len() {
            1 => "1 lease".to_string(),
            n => format!("{n} leases"),
        };
        // A space that is not available says so in its own row.
        let free = self.free().map_or("-".to_string(), text::bytes);
        let summary = format!(
            "{leases}  {}{} leased  {free} free ",
            text::bytes(total),
            if pending { "+" } else { "" },
        );
        let title = format!(" {} sublet", brand::icon(self.theme.unicode));
        let [left, right] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(summary.len() as u16)])
                .areas(area);
        frame.render_widget(Paragraph::new(Span::styled(title, bold)), left);
        frame.render_widget(Paragraph::new(summary), right);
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
            lines.push(Line::raw("  sublet lease --idle 2d"));
        } else {
            lines.push(Line::raw("  Loading"));
        }
        frame.render_widget(Paragraph::new(lines).block(self.theme.block()), area);
    }

    fn render_table(&self, frame: &mut Frame, area: Rect) {
        let agents = area.width >= AGENT_WIDTH;
        let row = |item: &Item| -> Row<'static> {
            let lease = item.lease();
            let ago = item.last_used(self.now).map_or("-".into(), |used| {
                duration::format(self.now.saturating_sub(used))
            });
            let left = item.left(self.now).map_or("-".into(), duration::format);
            let status = item.status(self.now);
            let mut cells = vec![
                Cell::new(self.describe(lease)),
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
        let groups = self.groups();
        let selected = self.index();
        // The first column: the inside of the border, less the selection mark,
        // the other columns and the gaps between them.
        let others: u16 = if agents { 11 + 33 + 5 } else { 33 + 4 };
        let first = usize::from(area.width.saturating_sub(2 + 2 + others).max(14));
        let (rows, selected) = if groups.len() > 1 {
            let mut rows = Vec::new();
            let mut at = None;
            for id in &groups {
                let items: Vec<_> = self
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| item.lease().space == *id)
                    .collect();
                let group = self.group_row(id, items.iter().map(|(_, item)| *item), agents, first);
                rows.push(group);
                for (index, item) in items {
                    if Some(index) == selected {
                        at = Some(rows.len());
                    }
                    rows.push(row(item));
                }
            }
            (rows, at)
        } else {
            (self.items.iter().map(row).collect(), selected)
        };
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
            .block(self.theme.block())
            .highlight_symbol("> ")
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = TableState::new().with_selected(selected);
        frame.render_stateful_widget(table, area, &mut state);
    }

    /// The row above a space's leases: its name, free space and what they use.
    fn group_row<'a>(
        &self,
        id: &Option<String>,
        items: impl Iterator<Item = &'a Item>,
        agents: bool,
        width: usize,
    ) -> Row<'static> {
        let place = self.place(id);
        let name = match (place, id) {
            (Some(place), _) => place.name.clone(),
            (None, None) => LOCAL.into(),
            (None, Some(_)) if self.places.is_none() => "space".into(),
            (None, Some(_)) => "unknown space".into(),
        };
        // The longest first. A short one is used when the long one does not fit.
        let details = match place.map(|place| (&place.disk, place.limit)) {
            None if self.places.is_none() => vec!["checking".into()],
            None => vec!["not listed".into()],
            Some((Err(_), _)) => vec!["unavailable".into()],
            Some((Ok((free, _)), limit)) => {
                let free = format!("{} free", text::bytes(*free));
                match limit {
                    Some(limit) => vec![format!("{free}, limit {}", text::bytes(limit)), free],
                    None => vec![free],
                }
            }
        };
        let name = text::clean(&name, self.theme.unicode);
        let (mut total, mut pending) = (0u64, false);
        for item in items {
            match item.bytes() {
                Some(bytes) => total = total.saturating_add(bytes),
                None => pending = true,
            }
        }
        let style = self.theme.fg(Color::Cyan).add_modifier(Modifier::BOLD);
        let mut cells = vec![
            Cell::new(Span::styled(
                fit(&name, &details, width, self.theme.unicode),
                style,
            )),
            Cell::new(format!(
                "{}{}",
                text::bytes(total),
                if pending { "+" } else { "" }
            )),
        ];
        if agents {
            cells.insert(1, Cell::new(""));
        }
        Row::new(cells)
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

/// A space's name and what is known about it, in `width` cells. The name is
/// cut rather than the detail, so that a space that is away always says so.
fn fit(name: &str, details: &[String], width: usize, unicode: bool) -> String {
    let cells = |text: &str| Line::raw(text).width();
    let ellipsis = if unicode { "\u{2026}" } else { ".." };
    for detail in details {
        let Some(room) = width.checked_sub(cells(detail) + 2) else {
            continue;
        };
        if cells(name) <= room {
            return format!("{name}  {detail}");
        }
        if room >= 4 {
            let mut cut = String::new();
            for c in name.chars() {
                if cells(&cut) + cells(&c.to_string()) + cells(ellipsis) > room {
                    break;
                }
                cut.push(c);
            }
            return format!("{cut}{ellipsis}  {detail}");
        }
    }
    details.last().cloned().unwrap_or_default()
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
fn repeat(wake: &Receiver<()>, mut work: impl FnMut() -> Result<(), Closed>) {
    while work().is_ok() {
        match wake.recv_timeout(REFRESH) {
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
        limit: None,
        disk: disk(store.root()),
    });
    updates.send(Update::Places(places))?;
    Ok(())
}

fn measure(store: &Store, updates: &Sender<Update>) -> Result<(), Closed> {
    let Ok((mut leases, _)) = store.list() else {
        return Ok(());
    };
    // A disk that is slow comes after the sublet folder, and is waited for once.
    leases.sort_by_key(|lease| lease.space.is_some());
    let mut checked: HashMap<_, Result<Option<procs::InUse>, String>> = HashMap::new();
    let mut error = None;
    for lease in leases {
        let busy = checked.entry(lease.space.clone()).or_insert_with(|| {
            store.verify(&lease).map_err(|e| format!("{e:#}"))?;
            let busy = store.leases_of(&lease).and_then(|dir| procs::in_use(&dir));
            if busy.is_err() {
                store.verify(&lease).map_err(|e| format!("{e:#}"))?;
            }
            error = error
                .take()
                .or(busy.as_ref().err().map(|e| format!("{e:#}")));
            Ok(busy.ok())
        });
        let mut folder = None;
        let measure = match &busy {
            Err(e) => Err(e.clone()),
            Ok(busy) => store
                .folder(&lease)
                .and_then(|before| {
                    folder = before;
                    let scan = store.scan(&lease, scan::now())?;
                    Ok((scan, store.folder(&lease)? == before))
                })
                .map_err(|e| format!("{e:#}"))
                .map(|(scan, same)| {
                    let measure = Measure {
                        bytes: scan.bytes,
                        newest: scan.newest,
                        busy: busy.as_ref().map(|busy| busy.contains_key(&lease.id)),
                    };
                    (measure, same)
                }),
        };
        if let (Ok(_), Err(_)) = (&busy, &measure)
            && let Err(e) = store.verify(&lease)
        {
            *busy = Err(format!("{e:#}"));
        }
        let measure = match measure {
            // Replaced meanwhile, so it is measured next time.
            Ok((_, false)) => continue,
            Ok((measure, true)) => Ok(measure),
            Err(e) => Err(e),
        };
        updates.send(Update::ProcessError(error.clone()))?;
        updates.send(Update::Measured(lease.id, folder, measure))?;
    }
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

fn drive(
    mut terminal: ratatui::DefaultTerminal,
    store: Arc<Store>,
    stop: &AtomicBool,
) -> Result<()> {
    let (updates, inbox) = mpsc::channel();
    let (wake, woken) = mpsc::channel();
    let (wake_measure, woken_measure) = mpsc::channel();
    let (wake_places, woken_places) = mpsc::channel();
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
        thread::spawn(move || repeat(&woken_measure, || measure(&store, &updates)));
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
        let job: Box<dyn FnOnce(&Store) -> String + Send> = match action {
            Action::None => continue,
            Action::Quit => break,
            Action::Release(id, folder) => {
                Box::new(move |store| match store.release_shown(&id, folder) {
                    Ok(released) => released.describe(&id),
                    Err(e) => format!("{e:#}"),
                })
            }
            Action::SetIdle(id, folder, idle) => {
                Box::new(move |store| match store.set_idle(&id, folder, idle) {
                    Ok(()) => format!("{id} now lasts {}", duration::format(idle)),
                    Err(e) => format!("{e:#}"),
                })
            }
        };
        app.working();
        let (store, updates) = (store.clone(), updates.clone());
        let wakes = [wake.clone(), wake_measure.clone(), wake_places.clone()];
        work.push(thread::spawn(move || {
            let _ = updates.send(Update::Message(job(&store)));
            for wake in wakes {
                let _ = wake.send(());
            }
        }));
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
            ] {
                assert!(text.contains(part), "{part} at {width}x{height}");
            }
        }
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
        assert!(text.is_ascii() && text.contains("sublet lease --idle 2d"));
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
        for part in ["lsof broke", "cannot read f", "/x/my-app", "error"] {
            assert!(text.contains(part), "{part}");
        }
        app.update(Update::ProcessError(None));
        assert!(!draw(&mut app, 100, 20).0.contains("lsof broke"));
        app.update(Update::ListError(Some("no records".into())));
        assert!(draw(&mut app, 100, 20).0.contains("no records"));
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
        assert!(measure(store, &send).is_ok());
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
    fn grouped() -> App {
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

    #[test]
    fn free_space_is_shown_for_each_space_and_in_total() {
        let mut app = grouped();
        for (width, height) in [(100, 30), (60, 15)] {
            let (text, _) = draw(&mut app, width, height);
            for part in ["150.0 GB free", "ssd  100.0 GB free", "local  50.0 GB free"] {
                assert!(text.contains(part), "{part} at {width}x{height}");
            }
        }
        let text = draw(&mut app, 100, 30).0;
        assert!(text.contains("limit 200.0 GB"));
        // Each group comes before its leases, in the order spaces are tried.
        let at = |part: &str| text.find(part).unwrap();
        assert!(at("ssd  ") < at("my-app / build"));
        assert!(at("my-app / build") < at("local  "));
        assert!(at("local  ") < at("api / build"));
    }

    #[test]
    fn sorting_stays_within_a_space_and_selection_follows_the_lease() {
        let mut app = grouped();
        for _ in 0..4 {
            assert_eq!(app.items[0].lease().id, "a");
            press(&mut app, KeyCode::Char('s'));
        }
        app.selected = Some("b".into());
        let (text, _) = draw(&mut app, 100, 30);
        let chars: Vec<char> = text.chars().collect();
        let selected = chars
            .chunks(100)
            .map(|line| line.iter().collect::<String>())
            .find(|line| line.contains("> "))
            .unwrap();
        assert!(selected.contains("api / build"), "{selected}");
        press(&mut app, KeyCode::Home);
        assert_eq!(app.selected.as_deref(), Some("a"));
    }

    #[test]
    fn a_disk_is_counted_once_and_one_that_is_away_is_shown() {
        let mut app = grouped();
        app.update(Update::Places(vec![
            place(Some("0123456789abcdef"), "ssd", Err("not connected".into())),
            place(
                Some("fedcba9876543210"),
                "other",
                Ok((7_000_000_000, "/dev/disk3".into())),
            ),
            place(None, LOCAL, Ok((7_000_000_000, "/dev/disk3".into()))),
        ]));
        let text = draw(&mut app, 100, 30).0;
        for part in ["7.0 GB free", "ssd  unavailable", "other  7.0 GB"] {
            assert!(text.contains(part), "{part}");
        }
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
    fn a_long_name_is_cut_so_that_its_state_shows() {
        let mut app = grouped();
        let long = "samsung-t7-shield-with-a-long-nam";
        app.update(Update::Places(vec![
            place(Some("0123456789abcdef"), &long[..32], Err("away".into())),
            place(None, LOCAL, Ok((7_000_000_000, "/dev/disk3".into()))),
        ]));
        let narrow = draw(&mut app, 60, 15).0;
        assert!(
            narrow.contains("unavailable") && narrow.contains("sams"),
            "{narrow}"
        );
        let mut app = grouped();
        let narrow = draw(&mut app, 60, 15).0;
        assert!(narrow.contains("ssd  100.0 GB free") && !narrow.contains("limit"));
        assert!(
            draw(&mut app, 100, 30)
                .0
                .contains("ssd  100.0 GB free, limit 200.0 GB")
        );
        let mut app = grouped();
        app.theme.unicode = false;
        app.update(Update::Places(vec![
            place(Some("0123456789abcdef"), &long[..32], Err("away".into())),
            place(None, LOCAL, Ok((7_000_000_000, "/dev/disk3".into()))),
        ]));
        let text = draw(&mut app, 60, 15).0;
        assert!(
            text.is_ascii() && text.contains("..  unavailable"),
            "{text}"
        );
    }

    #[test]
    fn only_the_sublet_folder_is_not_grouped() {
        let mut app = app(true, true);
        app.update(Update::Places(vec![place(
            None,
            LOCAL,
            Ok((1_000, "/dev/disk3".into())),
        )]));
        let text = draw(&mut app, 100, 30).0;
        assert!(text.contains("1.0 KB free") && !text.contains("local  "));
    }

    #[test]
    fn a_space_that_is_not_listed_still_groups_its_leases() {
        let mut app = grouped();
        app.places = None;
        let text = draw(&mut app, 100, 30).0;
        assert!(text.contains("space  checking") && text.contains("- free"));
        app.update(Update::Places(vec![place(
            None,
            LOCAL,
            Ok((1, "/dev/disk3".into())),
        )]));
        assert!(
            draw(&mut app, 100, 30)
                .0
                .contains("unknown space  not listed")
        );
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
        };
        let other = Some((1, 9, 9, 9));
        app.update(Update::Measured("a".into(), other, Ok(measure)));
        let item = app.items.iter().find(|i| i.lease().id == "a").unwrap();
        assert_eq!(item.bytes(), Some(84_200_000_000));
    }
}
