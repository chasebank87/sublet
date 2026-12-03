//! The dashboard.

use crate::{
    brand, duration, procs, scan,
    store::{Lease, Store},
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
    collections::HashMap,
    env,
    io::{self, IsTerminal},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::Duration,
};

const REFRESH: Duration = Duration::from_secs(5);
const MIN_WIDTH: u16 = 60;
const MIN_HEIGHT: u16 = 15;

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

#[derive(Clone)]
struct Item {
    lease: Lease,
    bytes: Option<u64>,
    last_used: Option<u64>,
    status: Status,
}

impl Item {
    fn left(&self, now: u64) -> Option<u64> {
        let used = now.saturating_sub(self.last_used?);
        Some(self.lease.idle.saturating_sub(used))
    }
}

enum Update {
    /// The leases that exist, before their folders are measured.
    Leases(Vec<Lease>, usize),
    Measured(Item),
    Free(u64),
    Message(String),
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
        what: String,
    },
    Lifespan {
        id: String,
        what: String,
        input: String,
        error: bool,
    },
}

#[derive(PartialEq, Debug)]
enum Action {
    None,
    Quit,
    Release(String),
    SetIdle(String, u64),
}

struct App {
    theme: Theme,
    items: Vec<Item>,
    loaded: bool,
    bad: usize,
    free: Option<u64>,
    sort: Sort,
    selected: Option<String>,
    dialog: Option<Dialog>,
    message: String,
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
            free: None,
            sort: Sort::Due,
            selected: None,
            dialog: None,
            message: String::new(),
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
                    .map(|item| (item.lease.id.clone(), item))
                    .collect();
                self.items = leases
                    .into_iter()
                    .map(|lease| match old.remove(&lease.id) {
                        Some(item) => Item { lease, ..item },
                        None => Item {
                            lease,
                            bytes: None,
                            last_used: None,
                            status: Status::Checking,
                        },
                    })
                    .collect();
                self.bad = bad;
                self.loaded = true;
                self.arrange(index);
            }
            Update::Measured(item) => {
                let index = self.index();
                if let Some(slot) = self.items.iter_mut().find(|i| i.lease.id == item.lease.id) {
                    // The listed record is newer than the measured one.
                    let lease = slot.lease.clone();
                    *slot = Item { lease, ..item };
                }
                self.arrange(index);
            }
            Update::Free(bytes) => self.free = Some(bytes),
            Update::Message(message) => self.message = message,
        }
    }

    fn index(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.items.iter().position(|item| item.lease.id == *id)
    }

    /// Sorts, and keeps the same lease selected. If it is gone, selects the row
    /// that took its place.
    fn arrange(&mut self, index: Option<usize>) {
        let now = self.now;
        match self.sort {
            Sort::Due => self.items.sort_by_key(|i| i.left(now).unwrap_or(u64::MAX)),
            Sort::Size => self.items.sort_by_key(|i| std::cmp::Reverse(i.bytes)),
            Sort::Used => self.items.sort_by_key(|i| std::cmp::Reverse(i.last_used)),
            Sort::Project => self.items.sort_by(|a, b| {
                (&a.lease.project, &a.lease.name).cmp(&(&b.lease.project, &b.lease.name))
            }),
        }
        if self.index().is_none() {
            let index = index.unwrap_or(0).min(self.items.len().saturating_sub(1));
            self.selected = self.items.get(index).map(|item| item.lease.id.clone());
        }
    }

    fn step(&mut self, by: isize) {
        let last = self.items.len().saturating_sub(1);
        let index = self
            .index()
            .unwrap_or(0)
            .saturating_add_signed(by)
            .min(last);
        self.selected = self.items.get(index).map(|item| item.lease.id.clone());
    }

    /// The whole project path, or its end when it is too long for a dialog.
    fn locate(&self, lease: &Lease) -> String {
        let path = text::clean(&lease.project.display().to_string(), self.theme.unicode);
        let count = path.chars().count();
        if count <= 50 {
            return path;
        }
        format!("...{}", path.chars().skip(count - 47).collect::<String>())
    }

    fn describe(&self, lease: &Lease) -> String {
        let project = lease
            .project
            .file_name()
            .unwrap_or(lease.project.as_os_str());
        let text = format!("{} / {}", project.to_string_lossy(), lease.name);
        text::clean(&text, self.theme.unicode)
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
        match self.dialog.take() {
            Some(Dialog::Release { id, what }) => match key.code {
                KeyCode::Char('y' | 'Y') => return Action::Release(id),
                KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc => {}
                _ => self.dialog = Some(Dialog::Release { id, what }),
            },
            Some(Dialog::Lifespan {
                id,
                what,
                mut input,
                mut error,
            }) => {
                match key.code {
                    KeyCode::Esc => return Action::None,
                    KeyCode::Enter => match duration::parse(&input) {
                        Ok(idle) => return Action::SetIdle(id, idle),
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
                    what,
                    input,
                    error,
                });
            }
            None => {
                let chosen = self.index().map(|i| &self.items[i].lease);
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
                        self.dialog = chosen.map(|lease| Dialog::Release {
                            id: lease.id.clone(),
                            what: self.locate(lease),
                        });
                    }
                    KeyCode::Char('e') => {
                        self.dialog = chosen.map(|lease| Dialog::Lifespan {
                            id: lease.id.clone(),
                            what: self.locate(lease),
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
        let note = match (self.message.is_empty(), self.bad) {
            (false, _) => self.message.clone(),
            (true, 0) => self
                .index()
                .map(|i| self.items[i].lease.project.display().to_string())
                .unwrap_or_default(),
            (true, n) => format!("{n} unreadable records. Run `sublet list`."),
        };
        let note = text::clean(&note, self.theme.unicode);
        let width = Line::raw(note.as_str()).width();
        let note = Paragraph::new(note).wrap(Wrap { trim: true });
        let height = width.div_ceil(usize::from(area.width)).clamp(1, 3) as u16;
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
        let total: u64 = self.items.iter().filter_map(|item| item.bytes).sum();
        let pending = self
            .items
            .iter()
            .any(|item| item.status == Status::Checking);
        let leases = match self.items.len() {
            1 => "1 lease".to_string(),
            n => format!("{n} leases"),
        };
        let free = self.free.map_or("-".to_string(), text::bytes);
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
        let rows = self.items.iter().map(|item| {
            let ago = item.last_used.map_or("-".into(), |used| {
                duration::format(self.now.saturating_sub(used))
            });
            let left = item.left(self.now).map_or("-".into(), duration::format);
            let style = self.theme.fg(item.status.color());
            Row::new([
                Cell::new(self.describe(&item.lease)),
                Cell::new(item.bytes.map_or("-".into(), text::bytes)),
                Cell::new(ago),
                Cell::new(left),
                Cell::new(Span::styled(item.status.label(), style)),
            ])
        });
        let widths = [
            Constraint::Min(14),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(8),
        ];
        let header = Row::new(["PROJECT / NAME", "SIZE", "USED", "EXPIRES", "STATUS"])
            .style(Style::new().add_modifier(Modifier::BOLD));
        let table = Table::new(rows, widths)
            .header(header)
            .block(self.theme.block())
            .highlight_symbol("> ")
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = TableState::new().with_selected(self.index());
        frame.render_stateful_widget(table, area, &mut state);
    }

    fn render_dialog(&self, frame: &mut Frame, area: Rect, dialog: &Dialog) {
        let (title, lines) = match dialog {
            Dialog::Release { what, id } => (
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
                input,
                error,
                id,
            } => (
                " Lifespan ",
                vec![
                    Line::raw(what.clone()),
                    Line::raw(id.clone()),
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
    match store.list() {
        Ok((leases, bad)) => updates.send(Update::Leases(leases, bad.len()))?,
        Err(e) => updates.send(Update::Message(format!("{e:#}")))?,
    }
    if let Ok(stat) = rustix::fs::statvfs(store.root()) {
        updates.send(Update::Free(stat.f_bavail.saturating_mul(stat.f_frsize)))?;
    }
    Ok(())
}

fn measure(store: &Store, updates: &Sender<Update>) -> Result<(), Closed> {
    let Ok((leases, _)) = store.list() else {
        return Ok(());
    };
    if leases.is_empty() {
        return Ok(());
    }
    let busy = procs::in_use(&store.leases());
    for lease in leases {
        let now = scan::now();
        let item = match store.scan(&lease, now) {
            Ok(scan) => {
                let last_used = lease.last_used(&scan, now);
                let status = match &busy {
                    Err(_) => Status::Unreadable,
                    Ok(busy) if busy.contains_key(&lease.id) => Status::Active,
                    Ok(_) if lease.is_due(last_used, now) => Status::Due,
                    Ok(_) => Status::Idle,
                };
                Item {
                    lease,
                    bytes: Some(scan.bytes),
                    last_used: Some(last_used),
                    status,
                }
            }
            Err(_) => Item {
                lease,
                bytes: None,
                last_used: None,
                status: Status::Unreadable,
            },
        };
        updates.send(Update::Measured(item))?;
    }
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
    {
        let (store, updates) = (store.clone(), updates.clone());
        thread::spawn(move || repeat(&woken, || list(&store, &updates)));
    }
    {
        let (store, updates) = (store.clone(), updates.clone());
        thread::spawn(move || repeat(&woken_measure, || measure(&store, &updates)));
    }
    let mut app = App::new(Theme::from_env());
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
            Action::Release(id) => Box::new(move |store| match store.release(&id) {
                Ok(bytes) => format!("Released {id} ({})", text::bytes(bytes)),
                Err(e) => format!("{e:#}"),
            }),
            Action::SetIdle(id, idle) => Box::new(move |store| match store.set_idle(&id, idle) {
                Ok(()) => format!("{id} now lasts {}", duration::format(idle)),
                Err(e) => format!("{e:#}"),
            }),
        };
        app.message = "Working".into();
        let (store, updates) = (store.clone(), updates.clone());
        let wakes = [wake.clone(), wake_measure.clone()];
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

    fn app(unicode: bool, color: bool) -> App {
        let mut app = App::new(Theme { unicode, color });
        app.now = 1_000_000;
        app.update(Update::Leases(
            vec![lease("a", "/x/my-app"), lease("b", "/x/api")],
            0,
        ));
        for (id, bytes, used) in [("a", 84_200_000_000, 999_000), ("b", 5_000, 800_000)] {
            app.update(Update::Measured(Item {
                lease: lease(id, if id == "a" { "/x/my-app" } else { "/x/api" }),
                bytes: Some(bytes),
                last_used: Some(used),
                status: if id == "a" {
                    Status::Active
                } else {
                    Status::Due
                },
            }));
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
        app.update(Update::Leases(vec![lease("c", "/x/caf\u{e9}\u{202e}")], 0));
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
        app.update(Update::Leases(vec![lease("c", "/x/a\x1b[31m\u{9b}")], 0));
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
        app.update(Update::Leases(vec![lease("b", "/x/api")], 0));
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Action::Release("a".into())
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
            Action::SetIdle("a".into(), 259_200)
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
            vec![lease("c", "/x/c"), lease("a", "/x/my-app")],
            0,
        ));
        assert_eq!(app.selected.as_deref(), Some("a"));
        app.update(Update::Leases(vec![lease("c", "/x/c")], 0));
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
}
