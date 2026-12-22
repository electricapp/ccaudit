use crate::keymap::{Action as Act, Key, Keymap, Name};
use crate::parse::{self, Message, MessageKind, Project, Session};
use crate::report::fmt::{format_cost, format_datetime, format_datetime_short, format_number};
use crate::search::Searcher;
use crate::source::Source;
use crate::style::{self, fg};
use crate::tz::Zone;
use crate::usage::Usage;
use chrono::{DateTime, Utc};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::collections::BTreeMap;
use unicode_width::UnicodeWidthStr;

/// Rows or lines moved by `PgUp` / `PgDn`.
const PAGE: isize = 20;
/// Lines a pane scrolls per j / k.
const SCROLL: isize = 3;
/// Lines of a message shown below its first.
const BODY_LINES: usize = 20;
/// Sessions listed in the dashboard.
const TOP_SESSIONS: usize = 20;
/// Columns of a table's name cell.
const NAME_W: usize = 24;

/// crossterm event -> the keymap's key type.
const fn to_key(k: event::KeyEvent) -> Option<Key> {
    let name = match k.code {
        KeyCode::Char(c) => Name::Char(c),
        KeyCode::Tab => Name::Tab,
        KeyCode::Enter => Name::Enter,
        KeyCode::Esc => Name::Esc,
        KeyCode::Up => Name::Up,
        KeyCode::Down => Name::Down,
        KeyCode::Left => Name::Left,
        KeyCode::Right => Name::Right,
        KeyCode::PageUp => Name::PageUp,
        KeyCode::PageDown => Name::PageDown,
        KeyCode::Home => Name::Home,
        KeyCode::End => Name::End,
        KeyCode::Backspace => Name::Backspace,
        _ => return None,
    };
    Some(Key {
        name,
        ctrl: k.modifiers.contains(KeyModifiers::CONTROL),
    })
}

/// Hand-off request from the TUI to another program.
///
/// Set when the user asks the TUI to launch something else (e.g. `c` →
/// resume a session, `o` → launch the web view). The TUI quits cleanly
/// and `main.rs` runs the action after terminal teardown, so the new
/// process inherits a clean stdio.
pub enum PostAction {
    /// Run `argv`, which reopens a session, in the directory the session
    /// ran in: `claude -r` only finds conversations of the project there.
    Resume {
        argv: Vec<String>,
        cwd: Option<String>,
    },
    OpenWeb,
}

/// A list, the query narrowing it, and the cursor in what's left.
/// [`FilterList::filter`] is the only way to change the query, so `hits`
/// is always its result.
struct FilterList {
    query: String,
    /// Indices of the matching items, ascending.
    hits: Vec<usize>,
    /// Position in `hits`; 0 when there are none.
    cursor: usize,
    /// Position in `hits` of the first row on screen.
    offset: usize,
}

impl FilterList {
    fn new(len: usize) -> Self {
        Self {
            query: String::new(),
            hits: (0..len).collect(),
            cursor: 0,
            offset: 0,
        }
    }

    fn selected(&self) -> Option<usize> {
        self.hits.get(self.cursor).copied()
    }

    fn step(&mut self, by: isize) {
        let last = self.hits.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(by).min(last);
    }

    /// Edit the query and re-run it over `titles`, which are the whole
    /// list. The cursor stays on its item if that is still listed.
    fn filter<'a>(
        &mut self,
        searcher: &mut Searcher,
        titles: impl Iterator<Item = &'a str>,
        edit: impl FnOnce(&mut String),
    ) {
        let selected = self.selected();
        edit(&mut self.query);
        self.hits = titles
            .enumerate()
            .filter(|(_, title)| searcher.matches(&self.query, title))
            .map(|(i, _)| i)
            .collect();
        self.cursor = selected
            .and_then(|i| self.hits.binary_search(&i).ok())
            .unwrap_or(0);
    }

    /// Status-bar segment for an active filter: ` | filter "auth" 3/91`.
    fn note(&self, total: usize) -> String {
        if self.query.is_empty() {
            return String::new();
        }
        format!(" | filter {:?} {}/{total}", self.query, self.hits.len())
    }

    /// Draws the rows in view; `row` is only called for those.
    fn render(&mut self, f: &mut Frame, area: Rect, row: impl Fn(usize) -> Line<'static>) {
        let height = area.height as usize;
        // Scroll just far enough to keep the cursor in view.
        self.offset = self
            .offset
            .max((self.cursor + 1).saturating_sub(height))
            .min(self.cursor);
        let visible = self.hits.iter().skip(self.offset).take(height);
        let lines: Vec<Line> = visible.map(|&i| row(i)).collect();
        let empty = lines.is_empty();
        f.render_widget(Paragraph::new(lines), area);
        if !empty {
            let cursor = Rect {
                y: area.y + (self.cursor - self.offset) as u16,
                height: 1,
                ..area
            };
            let highlight = fg(style::ACCENT)
                .bg(style::tui(style::ROW_SEL_BG))
                .add_modifier(Modifier::BOLD);
            f.buffer_mut().set_style(cursor, highlight);
        }
    }
}

/// Prerendered lines behind a scrollbar: a transcript or the dashboard.
#[derive(Default)]
struct Pane {
    lines: Vec<Line<'static>>,
    /// First visible line. Clamped to the content when drawn, since only
    /// then is the height known.
    scroll: usize,
}

impl Pane {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        let height = area.height as usize;
        let max = self.lines.len().saturating_sub(height);
        self.scroll = self.scroll.min(max);
        let end = self.lines.len().min(self.scroll + height);
        let window = self.lines[self.scroll..end].to_vec();
        f.render_widget(Paragraph::new(window), area);
        if max > 0 {
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None),
                area,
                &mut ScrollbarState::new(max).position(self.scroll),
            );
        }
    }
}

/// The messages of the open session. Owned by the view, so leaving the
/// session frees them.
enum Transcript {
    /// Reading a big log can block, so `run` draws this before it does.
    Loading,
    Unreadable,
    Ready {
        messages: Vec<Message>,
        /// The width `pane` was rendered for.
        width: u16,
        pane: Pane,
    },
}

impl Transcript {
    fn render(&mut self, f: &mut Frame, area: Rect, session: &Session) {
        let note = match self {
            Self::Loading => " loading session…".to_string(),
            Self::Unreadable => format!(" can't read {}", session.file_path.display()),
            Self::Ready {
                messages,
                width,
                pane,
            } => {
                let [title, body] =
                    Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
                let name = format!(" {}", truncate(session.display_name(), 60));
                f.render_widget(Line::styled(name, fg(style::FG3)), title);
                if *width != area.width {
                    pane.lines = transcript_lines(messages, area.width as usize);
                    *width = area.width;
                }
                return pane.render(f, body);
            }
        };
        f.render_widget(Line::styled(note, fg(style::FG3)), area);
    }
}

/// What's on screen, by index into `App::projects`, which never changes.
enum View {
    Projects,
    Sessions {
        pi: usize,
    },
    Messages {
        pi: usize,
        si: usize,
        transcript: Transcript,
    },
}

/// The sessions a dashboard sums.
#[derive(Clone, Copy)]
enum Scope {
    All,
    Project(usize),
    Session(usize, usize),
}

impl View {
    const fn scope(&self) -> Scope {
        match *self {
            Self::Projects => Scope::All,
            Self::Sessions { pi } => Scope::Project(pi),
            Self::Messages { pi, si, .. } => Scope::Session(pi, si),
        }
    }
}

struct Dashboard {
    scope: String,
    cost: f64,
    pane: Pane,
}

impl Dashboard {
    fn new(projects: &[Project], scope: Scope, zone: &Zone) -> Self {
        let (name, mut rows): (&str, Vec<(&Project, &Session)>) = match scope {
            Scope::All => (
                "all projects",
                projects
                    .iter()
                    .flat_map(|p| p.sessions.iter().map(move |s| (p, s)))
                    .collect(),
            ),
            Scope::Project(pi) => {
                let p = &projects[pi];
                (&p.name, p.sessions.iter().map(|s| (p, s)).collect())
            }
            Scope::Session(pi, si) => {
                let p = &projects[pi];
                let s = &p.sessions[si];
                (s.display_name(), vec![(p, s)])
            }
        };
        let mut total = Usage::default();
        let mut messages = 0;
        let mut by_model: FxHashMap<&str, (u64, Usage)> = FxHashMap::default();
        for (_, s) in &rows {
            total += s.usage;
            messages += u64::from(s.msg_count);
            for m in &s.by_model {
                let (sessions, usage) = by_model.entry(&m.model).or_default();
                *sessions += 1;
                *usage += m.usage;
            }
        }
        let cost = total.cost.total();
        let project_count = match scope {
            Scope::All => projects.len(),
            Scope::Project(_) | Scope::Session(..) => 1,
        };

        let mut lines = vec![
            Line::styled(" OVERVIEW", fg(style::DASH_HEADER)),
            Line::default(),
            stat_line([
                ("Sessions", format_number(rows.len() as u64)),
                ("Messages", format_number(messages)),
                ("Projects", format_number(project_count as u64)),
                ("Cost", format_cost(cost)),
            ]),
            Line::default(),
            stat_line([
                ("Input", format_number(total.tokens.input)),
                ("Output", format_number(total.tokens.output)),
                ("Cache-W", format_number(total.tokens.cache_write)),
                ("Cache-R", format_number(total.tokens.cache_read)),
            ]),
        ];

        if matches!(scope, Scope::All) {
            let mut by_cost: Vec<&Project> = projects.iter().collect();
            by_cost.sort_by(|a, b| b.total_cost.total_cmp(&a.total_cost));
            push_section(&mut lines, "BY PROJECT", header_line("project"));
            lines.extend(by_cost.into_iter().map(|p| Row::from(p).line(zone)));
        }

        let mut by_model: Vec<Row> = by_model
            .into_iter()
            .map(|(model, (sessions, usage))| Row {
                name: Cow::Borrowed(model_name(model)),
                date: DateTime::from_timestamp(usage.last_ts, 0),
                sessions: Some(sessions),
                count: usage.calls,
                tokens: usage.tokens.total(),
                cost: usage.cost.total(),
                dur_ms: 0,
            })
            .collect();
        by_model.sort_by(|a, b| b.cost.total_cmp(&a.cost));
        push_section(&mut lines, "BY MODEL", model_header_line());
        lines.extend(by_model.iter().map(|row| row.line(zone)));

        if !matches!(scope, Scope::Session(..)) {
            rows.sort_by(|a, b| b.1.usage.cost.total().total_cmp(&a.1.usage.cost.total()));
            push_section(
                &mut lines,
                "BY SESSION (top by cost)",
                header_line("session"),
            );
            lines.extend(rows.iter().take(TOP_SESSIONS).map(|(p, s)| {
                let mut row = Row::from(*s);
                if matches!(scope, Scope::All) {
                    row.name = Cow::Owned(format!("{} / {}", p.name, row.name));
                }
                row.line(zone)
            }));
        }

        Self {
            scope: truncate(name, 40).into_owned(),
            cost,
            pane: Pane { lines, scroll: 0 },
        }
    }
}

/// What the keyboard is driving.
enum Mode {
    Browse,
    /// Typing into the visible list's query.
    Search,
    /// The `?` overlay.
    Keys,
    Palette(Palette),
}

/// Every action by name, for a key you don't know or rebound.
#[derive(Default)]
struct Palette {
    query: String,
    cursor: usize,
}

impl Palette {
    fn rows(&self, keys: &Keymap) -> Vec<(Key, &'static str, Act)> {
        let query = self.query.to_lowercase();
        keys.palette_entries()
            .filter(|(_, what, _)| what.to_lowercase().contains(&query))
            .collect()
    }
}

pub struct App {
    projects: Vec<Project>,
    /// Provider whose logs are on screen, so a session opened from the
    /// list is read by the same parser that built the list.
    source: &'static dyn Source,
    /// The clock dates are shown on.
    zone: Zone,
    /// Resolved bindings, config `[keys]` applied over the defaults.
    keys: Keymap,
    /// `[keys]` entries that can't take effect; the first is shown in the
    /// status bar, because the alternate screen hides stderr.
    warnings: Vec<String>,
    searcher: Searcher,
    view: View,
    project_list: FilterList,
    /// Sessions of the project open in `view`.
    session_list: FilterList,
    detail_open: bool,
    /// Drawn over `view`, which is intact when it closes.
    dashboard: Option<Dashboard>,
    mode: Mode,
    pub post_action: Option<PostAction>,
    quit: bool,
}

impl App {
    pub fn new(
        mut projects: Vec<Project>,
        source: &'static dyn Source,
        key_overrides: &BTreeMap<String, String>,
        zone: Zone,
    ) -> Self {
        // Titles are drawn on every frame, so they are cleaned once here.
        for p in &mut projects {
            clean(&mut p.name);
            for s in &mut p.sessions {
                s.summary.iter_mut().for_each(clean);
                s.first_user_msg.iter_mut().for_each(clean);
            }
        }
        let (keys, warnings) = Keymap::new(key_overrides);
        Self {
            source,
            zone,
            keys,
            warnings,
            searcher: Searcher::new(),
            view: View::Projects,
            project_list: FilterList::new(projects.len()),
            session_list: FilterList::new(0),
            detail_open: false,
            dashboard: None,
            mode: Mode::Browse,
            post_action: None,
            quit: false,
            projects,
        }
    }

    pub fn run(
        &mut self,
        terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    ) -> std::io::Result<()> {
        // Nothing on screen depends on time, so the loop blocks on input
        // and draws once per event.
        while !self.quit {
            let _ = terminal.draw(|f| self.render(f))?;
            if !self.load_transcript() {
                self.handle_event(event::read()?);
            }
        }
        Ok(())
    }

    /// Read the open session's messages if they are still to be read, and
    /// say whether they were.
    fn load_transcript(&mut self) -> bool {
        let View::Messages {
            pi,
            si,
            transcript: transcript @ Transcript::Loading,
        } = &mut self.view
        else {
            return false;
        };
        let session = &mut self.projects[*pi].sessions[*si];
        let path = session.file_path.clone();
        *transcript = if parse::ensure_messages_loaded(self.source, session, &path) {
            Transcript::Ready {
                messages: std::mem::take(&mut session.messages),
                width: 0,
                pane: Pane::default(),
            }
        } else {
            Transcript::Unreadable
        };
        true
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            // Windows also reports releases.
            Event::Key(k) if k.kind == KeyEventKind::Press => {
                if let Some(key) = to_key(k) {
                    self.handle_key(key);
                }
            }
            // Outside a search a paste is dropped, so pasted text never
            // runs as commands.
            Event::Paste(text) if matches!(self.mode, Mode::Search) => {
                self.filter(|query| query.push_str(&printable(&text)));
            }
            _ => {}
        }
    }

    fn handle_key(&mut self, key: Key) {
        if key == Key::EXIT {
            self.quit = true;
            return;
        }
        match &mut self.mode {
            Mode::Browse => {
                if let Some(action) = self.keys.action(key) {
                    self.run_action(action);
                }
            }
            Mode::Search => match key.name {
                Name::Enter => self.mode = Mode::Browse,
                Name::Esc => {
                    self.mode = Mode::Browse;
                    self.filter(String::clear);
                }
                Name::Backspace => self.filter(|query| {
                    let _ = query.pop();
                }),
                Name::Char(c) if !key.ctrl => self.filter(|query| query.push(c)),
                _ => {}
            },
            // Any key closes the overlay, and does nothing else.
            Mode::Keys => self.mode = Mode::Browse,
            Mode::Palette(p) => match key.name {
                Name::Esc => self.mode = Mode::Browse,
                Name::Enter => {
                    let picked = p.rows(&self.keys).get(p.cursor).map(|row| row.2);
                    self.mode = Mode::Browse;
                    if let Some(action) = picked {
                        self.run_action(action);
                    }
                }
                Name::Up => p.cursor = p.cursor.saturating_sub(1),
                Name::Down => {
                    let last = p.rows(&self.keys).len().saturating_sub(1);
                    p.cursor = last.min(p.cursor + 1);
                }
                Name::Backspace => {
                    let _ = p.query.pop();
                    p.cursor = 0;
                }
                Name::Char(c) if !key.ctrl => {
                    p.query.push(c);
                    p.cursor = 0;
                }
                _ => {}
            },
        }
    }

    fn run_action(&mut self, action: Act) {
        match action {
            Act::Down => self.step(1, SCROLL),
            Act::Up => self.step(-1, -SCROLL),
            Act::PageDown => self.step(PAGE, PAGE),
            Act::PageUp => self.step(-PAGE, -PAGE),
            Act::Top => self.step(isize::MIN, isize::MIN),
            Act::Bottom => self.step(isize::MAX, isize::MAX),
            Act::Open => self.open(),
            Act::Back => self.back(),
            // An active filter goes first, then the view, then the app.
            Act::Quit => {
                if self.list().is_some_and(|list| !list.query.is_empty()) {
                    self.filter(String::clear);
                } else if self.dashboard.is_none() && matches!(self.view, View::Projects) {
                    self.quit = true;
                } else {
                    self.back();
                }
            }
            Act::Search => {
                if self.list().is_some() {
                    self.mode = Mode::Search;
                    self.filter(String::clear);
                }
            }
            Act::Reset => self.reset(),
            Act::Dashboard => {
                self.dashboard = match self.dashboard {
                    Some(_) => None,
                    None => Some(Dashboard::new(
                        &self.projects,
                        self.view.scope(),
                        &self.zone,
                    )),
                }
            }
            Act::Detail => {
                if self.dashboard.is_none() && matches!(self.view, View::Sessions { .. }) {
                    self.detail_open = !self.detail_open;
                }
            }
            Act::Resume => {
                self.post_action = self.resume();
                self.quit = self.post_action.is_some();
            }
            Act::Web => {
                self.post_action = Some(PostAction::OpenWeb);
                self.quit = true;
            }
            Act::Help => self.mode = Mode::Keys,
            Act::Palette => self.mode = Mode::Palette(Palette::default()),
        }
    }

    /// The list on screen, if one is.
    const fn list(&mut self) -> Option<&mut FilterList> {
        match self.view {
            _ if self.dashboard.is_some() => None,
            View::Projects => Some(&mut self.project_list),
            View::Sessions { .. } => Some(&mut self.session_list),
            View::Messages { .. } => None,
        }
    }

    /// Move the list's cursor by `rows`, or scroll the pane by `lines`.
    fn step(&mut self, rows: isize, lines: isize) {
        if let Some(list) = self.list() {
            return list.step(rows);
        }
        let pane = match (&mut self.dashboard, &mut self.view) {
            (Some(dashboard), _) => &mut dashboard.pane,
            (
                None,
                View::Messages {
                    transcript: Transcript::Ready { pane, .. },
                    ..
                },
            ) => pane,
            _ => return,
        };
        pane.scroll = pane.scroll.saturating_add_signed(lines);
    }

    fn open(&mut self) {
        if self.dashboard.is_some() {
            return;
        }
        match self.view {
            View::Projects => {
                if let Some(pi) = self.project_list.selected() {
                    self.session_list = FilterList::new(self.projects[pi].sessions.len());
                    self.view = View::Sessions { pi };
                }
            }
            View::Sessions { pi } => {
                if let Some(si) = self.session_list.selected() {
                    self.view = View::Messages {
                        pi,
                        si,
                        transcript: Transcript::Loading,
                    };
                }
            }
            View::Messages { .. } => {}
        }
    }

    fn back(&mut self) {
        if self.dashboard.take().is_some() {
            return;
        }
        match self.view {
            View::Projects => {}
            View::Sessions { .. } => self.view = View::Projects,
            View::Messages { pi, .. } => self.view = View::Sessions { pi },
        }
    }

    /// Edit the query of the list `view` belongs to.
    fn filter(&mut self, edit: impl FnOnce(&mut String)) {
        match self.view {
            View::Projects => {
                let names = self.projects.iter().map(|p| p.name.as_str());
                self.project_list.filter(&mut self.searcher, names, edit);
            }
            View::Sessions { pi } | View::Messages { pi, .. } => {
                let titles = self.projects[pi].sessions.iter().map(Session::display_name);
                self.session_list.filter(&mut self.searcher, titles, edit);
            }
        }
    }

    /// Clear both filters and widen an open dashboard to every project.
    fn reset(&mut self) {
        self.filter(String::clear);
        let names = self.projects.iter().map(|p| p.name.as_str());
        self.project_list
            .filter(&mut self.searcher, names, String::clear);
        if self.dashboard.is_some() {
            self.dashboard = Some(Dashboard::new(&self.projects, Scope::All, &self.zone));
        }
    }

    /// The open session, or the one under the cursor.
    fn current_session(&self) -> Option<&Session> {
        let (pi, si) = match self.view {
            _ if self.dashboard.is_some() => return None,
            View::Projects => return None,
            View::Sessions { pi } => (pi, self.session_list.selected()?),
            View::Messages { pi, si, .. } => (pi, si),
        };
        Some(&self.projects[pi].sessions[si])
    }

    /// How to reopen the current session, if its provider can.
    fn resume(&self) -> Option<PostAction> {
        let session = self.current_session()?;
        Some(PostAction::Resume {
            argv: self.source.resume_command(session)?,
            cwd: session.cwd.clone(),
        })
    }

    fn render(&mut self, f: &mut Frame) {
        let [main, bar] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(f.area());
        match (&mut self.dashboard, &mut self.view) {
            (Some(dashboard), _) => dashboard.pane.render(f, main),
            (None, View::Messages { pi, si, transcript }) => {
                transcript.render(f, main, &self.projects[*pi].sessions[*si]);
            }
            (None, View::Projects | View::Sessions { .. }) => self.render_list(f, main),
        }
        self.render_statusbar(f, bar);
        match &self.mode {
            Mode::Browse | Mode::Search => {}
            Mode::Keys => render_key_help(f, &self.keys),
            Mode::Palette(p) => render_palette(f, p, &p.rows(&self.keys)),
        }
    }

    /// `[search?] [header] [rows] [detail?]`, for either list.
    fn render_list(&mut self, f: &mut Frame, area: Rect) {
        let sessions = match self.view {
            View::Sessions { pi } => Some(&self.projects[pi].sessions),
            View::Projects | View::Messages { .. } => None,
        };
        let searching = matches!(self.mode, Mode::Search);
        let detail_open = self.detail_open && sessions.is_some();
        let [search, header, rows, detail] = Layout::vertical([
            Constraint::Length(if searching { 3 } else { 0 }),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(if detail_open { 7 } else { 0 }),
        ])
        .areas(area);

        let list = if let Some(sessions) = sessions {
            f.render_widget(header_line("session"), header);
            self.session_list
                .render(f, rows, |i| Row::from(&sessions[i]).line(&self.zone));
            &self.session_list
        } else {
            f.render_widget(header_line("project"), header);
            self.project_list
                .render(f, rows, |i| Row::from(&self.projects[i]).line(&self.zone));
            &self.project_list
        };
        if searching {
            let input = Paragraph::new(format!(" {}", list.query))
                .block(Block::default().borders(Borders::ALL).title(" search "));
            f.render_widget(input, search);
        }
        if detail_open {
            self.render_detail(f, detail);
        }
    }

    fn render_detail(&self, f: &mut Frame, area: Rect) {
        let Some(s) = self.current_session() else {
            return;
        };
        let dim = fg(style::FG3);
        let label = |text: &'static str| Span::styled(text, dim);
        let value = |text: String| Span::styled(text, fg(style::FG));
        let date = |at: Option<DateTime<Utc>>| {
            let at = at.map_or_else(|| "?".to_string(), |at| format_datetime(at, &self.zone));
            value(format!("{at:<18}"))
        };
        let count = |n: u64| value(format!("{:<10}", format_number(n)));
        let first = s
            .first_user_msg
            .as_deref()
            .unwrap_or_else(|| s.display_name());

        let lines = vec![
            Line::styled(format!(" session {}", s.id), fg(style::DASH_HEADER)),
            Line::from(vec![
                label("  started "),
                date(s.started_at),
                label("ended "),
                date(s.ended_at),
                label("model "),
                value(model_names(s)),
            ]),
            Line::from(vec![
                label("  in "),
                count(s.usage.tokens.input),
                label("out "),
                count(s.usage.tokens.output),
                label("cache-w "),
                count(s.usage.tokens.cache_write),
                label("cache-r "),
                count(s.usage.tokens.cache_read),
                label("cost "),
                Span::styled(format_cost(s.usage.cost.total()), fg(style::GREEN)),
            ]),
            Line::from(vec![
                label("  first "),
                value(truncate(first, area.width.saturating_sub(10) as usize).into_owned()),
            ]),
        ];
        let title = format!(" details ({} to close) ", self.keys.key_for(Act::Detail));
        let block = Block::default()
            .borders(Borders::TOP)
            .border_style(dim)
            .title(title)
            .title_style(dim);
        f.render_widget(Paragraph::new(lines).block(block), area);
    }

    /// Totals on the left; on the right the keys that act here, from the
    /// live keymap so a rebind shows the key the user has.
    fn render_statusbar(&self, f: &mut Frame, area: Rect) {
        let k = |action: Act| self.keys.key_for(action);
        let hint = |action: Act, what: &str| format!("{} {what}", k(action));
        let mut hints = vec![
            format!("{}/{} nav", k(Act::Down), k(Act::Up)),
            format!("{}/{} ends", k(Act::Top), k(Act::Bottom)),
        ];

        let mut left = match (&self.dashboard, &self.view) {
            (Some(d), _) => {
                hints.extend([
                    hint(Act::Dashboard, "close"),
                    hint(Act::Reset, "all projects"),
                    hint(Act::Palette, "run"),
                ]);
                format!(" dashboard | {} | {}", d.scope, format_cost(d.cost))
            }
            (None, View::Projects) => {
                hints.extend([
                    hint(Act::Search, "search"),
                    "enter select".to_string(),
                    hint(Act::Web, "web"),
                    hint(Act::Dashboard, "dash"),
                    hint(Act::Quit, "quit"),
                ]);
                let sessions: usize = self.projects.iter().map(|p| p.sessions.len()).sum();
                let cost = self.projects.iter().map(|p| p.total_cost).sum();
                format!(
                    " {} projects | {} sessions | {}{}",
                    self.projects.len(),
                    format_number(sessions as u64),
                    format_cost(cost),
                    self.project_list.note(self.projects.len()),
                )
            }
            (None, View::Sessions { pi }) => {
                hints.extend([
                    hint(Act::Search, "search"),
                    "enter view".to_string(),
                    hint(Act::Detail, "detail"),
                    "esc back".to_string(),
                ]);
                let p = &self.projects[*pi];
                format!(
                    " {} | {} sessions | {}{}",
                    p.name,
                    format_number(p.sessions.len() as u64),
                    format_cost(p.total_cost),
                    self.session_list.note(p.sessions.len()),
                )
            }
            (None, View::Messages { pi, si, .. }) => {
                hints.extend(["PgDn/PgUp page".to_string(), "esc back".to_string()]);
                let s = &self.projects[*pi].sessions[*si];
                format!(
                    " {} msgs | {} | {}",
                    format_number(u64::from(s.msg_count)),
                    model_names(s),
                    format_cost(s.usage.cost.total()),
                )
            }
        };
        if let Some(warning) = self.warnings.first() {
            left = format!("{left} | config: {warning}");
        }
        if self.resume().is_some() {
            hints.push(hint(Act::Resume, "resume"));
        }
        hints.push(hint(Act::Help, "keys "));
        let right = hints.join(" | ");

        let gap = (area.width as usize).saturating_sub(left.width() + right.width());
        let bar = Line::from(vec![
            Span::styled(left, fg(style::FG)),
            Span::raw(" ".repeat(gap.max(1))),
            Span::styled(right, fg(style::FG2)),
        ]);
        let bar_style = Style::default().bg(style::tui(style::BG2));
        f.render_widget(Paragraph::new(bar).style(bar_style), area);
    }
}

/// `messages` as lines of at most `width` columns: the first line of each
/// carries its tag on the right edge, and long ones are cut short.
fn transcript_lines(messages: &[Message], width: usize) -> Vec<Line<'static>> {
    let rule = "─".repeat(width);
    let mut lines = Vec::new();
    for msg in messages {
        // A tool call with no printable input still happened. Anything
        // else empty only carries token usage.
        if msg.content.is_empty() && msg.kind != MessageKind::ToolUse {
            continue;
        }
        let (tag, color) = match msg.kind {
            MessageKind::User => ("USR", style::K_USER),
            MessageKind::Assistant => ("AI ", style::K_ASSISTANT),
            MessageKind::ToolUse => (msg.tool_name.as_deref().unwrap_or("tool"), style::K_TOOLUSE),
            MessageKind::ToolResult => ("<<<", style::K_TOOLRESULT),
            MessageKind::Thinking => ("...", style::K_THINKING),
            MessageKind::System => ("SYS", style::K_SYSTEM),
        };
        let body = match msg.kind {
            MessageKind::ToolResult => fg(style::FG3),
            _ => fg(style::FG),
        };
        if msg.kind == MessageKind::User {
            lines.push(Line::styled(rule.clone(), fg(style::SEPARATOR)));
        }

        let mut content = msg.content.lines().map(printable);
        let first = content.next().unwrap_or_default();
        let tag = format!(" {tag} ");
        let first_w = width.saturating_sub(tag.width() + 2);
        lines.push(Line::from(vec![
            Span::styled(format!(" {}", fit(&first, first_w)), body),
            Span::styled(tag, fg(color)),
        ]));
        for line in content.by_ref().take(BODY_LINES) {
            let line = truncate(&line, width.saturating_sub(1));
            lines.push(Line::styled(format!(" {line}"), body));
        }
        let extra = content.count();
        if extra > 0 {
            let more = format!(" ... ({extra} more lines)");
            lines.push(Line::styled(more, fg(style::FG3)));
        }
    }
    lines
}

/// `s` as a terminal can draw it on one line: escape sequences removed,
/// tabs expanded, other control characters blanked. ratatui measures
/// control characters but doesn't draw them, so any left in would
/// misalign the rest of the row.
fn printable(s: &str) -> Cow<'_, str> {
    if !s.contains(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\t' => out.push_str("    "),
            // `ESC [ parameters final-byte`: color and cursor movement.
            '\x1b' if chars.next_if_eq(&'[').is_some() => {
                let _ = chars.find(|c| matches!(c, '@'..='~'));
            }
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

fn clean(s: &mut String) {
    if let Cow::Owned(cleaned) = printable(s) {
        *s = cleaned;
    }
}

/// `s` cut to `width` columns, ending in `…` when cut. Walks graphemes as
/// ratatui does, so a string is never drawn wider than it measured.
fn truncate(s: &str, width: usize) -> Cow<'_, str> {
    // No character is wider than its UTF-8 encoding is long.
    if s.len() <= width {
        return Cow::Borrowed(s);
    }
    // Most long lines are ASCII: one byte, one column.
    if s.get(..=width).is_some_and(str::is_ascii) {
        return Cow::Owned(format!("{}…", &s[..width.saturating_sub(1)]));
    }
    let mut out = String::with_capacity(width);
    let (mut used, mut keep) = (0, 0);
    for g in Span::raw(s).styled_graphemes(Style::default()) {
        used += g.symbol.width();
        if used > width {
            out.truncate(keep);
            out.push('…');
            return Cow::Owned(out);
        }
        out.push_str(g.symbol);
        // The longest prefix that leaves a column for the `…`.
        if used < width {
            keep = out.len();
        }
    }
    Cow::Borrowed(s)
}

/// `s` cut or padded to exactly `width` columns.
fn fit(s: &str, width: usize) -> String {
    let cut = truncate(s, width);
    let pad = width.saturating_sub(cut.width());
    format!("{cut}{:pad$}", "")
}

fn duration_ms(s: &Session) -> u64 {
    match (s.started_at, s.ended_at) {
        (Some(a), Some(b)) => (b - a).num_milliseconds().max(0) as u64,
        _ => 0,
    }
}

fn format_duration(ms: u64) -> String {
    match ms / 1000 {
        _ if ms == 0 => String::new(),
        s @ 0..60 => format!("{s}s"),
        s @ 60..3600 => format!("{}m {}s", s / 60, s % 60),
        s @ 3600..86400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        s => format!("{}d {}h", s / 86400, s % 86400 / 3600),
    }
}

const fn model_name(display_name: &str) -> &str {
    if display_name.is_empty() {
        "unknown"
    } else {
        display_name
    }
}

/// The models a session called, largest cost first.
fn model_names(s: &Session) -> String {
    let names: Vec<&str> = s.by_model.iter().map(|m| model_name(&m.model)).collect();
    names.join(", ")
}

/// A row of any table: the two lists and each dashboard section.
struct Row<'a> {
    name: Cow<'a, str>,
    date: Option<DateTime<Utc>>,
    /// `None` where the row is itself a session.
    sessions: Option<u64>,
    /// Messages, or calls where the row is a model.
    count: u64,
    tokens: u64,
    cost: f64,
    /// 0 leaves the cell empty.
    dur_ms: u64,
}

impl<'a> From<&'a Project> for Row<'a> {
    fn from(p: &'a Project) -> Self {
        Self {
            name: Cow::Borrowed(&p.name),
            date: p.last_active,
            sessions: Some(p.sessions.len() as u64),
            count: p.total_msgs,
            tokens: p.total_tokens,
            cost: p.total_cost,
            dur_ms: p.total_dur_ms,
        }
    }
}

impl<'a> From<&'a Session> for Row<'a> {
    fn from(s: &'a Session) -> Self {
        Self {
            name: Cow::Borrowed(s.display_name()),
            date: s.started_at,
            sessions: None,
            count: u64::from(s.msg_count),
            tokens: s.usage.tokens.total(),
            cost: s.usage.cost.total(),
            dur_ms: duration_ms(s),
        }
    }
}

impl Row<'_> {
    fn line(&self, zone: &Zone) -> Line<'static> {
        let date = self.date.map(|at| format_datetime_short(at, zone));
        let cells = [
            date.as_deref().unwrap_or("?"),
            &*self.name,
            &self.sessions.map_or_else(|| "—".into(), format_number),
            &format_number(self.count),
            &format_number(self.tokens),
            &format_cost(self.cost),
            &format_duration(self.dur_ms),
        ];
        table_line(cells, fg(style::FG), fg(style::GREEN))
    }
}

fn header_line(name: &str) -> Line<'static> {
    let dim = fg(style::FG3);
    let cells = [
        "date", name, "sessions", "messages", "tokens", "cost", "duration",
    ];
    table_line(cells, dim, dim)
}

/// A session's messages and duration don't divide between its models.
fn model_header_line() -> Line<'static> {
    let dim = fg(style::FG3);
    let cells = ["date", "model", "sessions", "calls", "tokens", "cost", ""];
    table_line(cells, dim, dim)
}

/// The one table grid. Numeric cells are led by two spaces so adjacent
/// right-aligned numbers can't be read as one.
fn table_line(cells: [&str; 7], name_style: Style, cost_style: Style) -> Line<'static> {
    let [date, name, sessions, messages, tokens, cost, duration] = cells;
    let dim = fg(style::FG3);
    Line::from(vec![
        Span::styled(format!(" {date:<12} "), dim),
        Span::styled(fit(name, NAME_W), name_style),
        Span::styled(
            format!("   {sessions:>9}  {messages:>9}  {tokens:>13}"),
            dim,
        ),
        Span::styled(format!("  {cost:>12}"), cost_style),
        Span::styled(format!("  {duration:>10}"), dim),
    ])
}

/// Rule, title and column header above a dashboard table.
fn push_section(lines: &mut Vec<Line<'static>>, title: &str, header: Line<'static>) {
    lines.extend([
        Line::default(),
        Line::styled("─".repeat(header.width()), fg(style::FG3)),
        Line::styled(format!(" {title}"), fg(style::DASH_HEADER)),
        Line::default(),
        header,
    ]);
}

/// Four label/value cells. The widths are fixed so rows line up.
fn stat_line(cells: [(&str, String); 4]) -> Line<'static> {
    let value_style = |label| {
        let color = if label == "Cost" {
            style::GREEN
        } else {
            style::FG
        };
        fg(color).add_modifier(Modifier::BOLD)
    };
    let spans = cells.into_iter().flat_map(|(label, value)| {
        [
            Span::styled(format!("  {label:<10}"), fg(style::FG3)),
            Span::styled(format!("{value:<16}"), value_style(label)),
        ]
    });
    spans.collect()
}

/// A bordered box over the middle of the screen, sized to `lines` but at
/// least `min_width` wide.
fn render_popup(f: &mut Frame, title: &str, min_width: usize, lines: Vec<Line>) {
    let width = lines.iter().map(Line::width).max().unwrap_or(0);
    let width = width.max(min_width) as u16 + 2;
    let height = lines.len() as u16 + 2;
    let area = f
        .area()
        .centered(Constraint::Length(width), Constraint::Length(height));
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(fg(style::BORDER));
    // Or the view underneath bleeds through.
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// The `?` overlay, from the live keymap.
fn render_key_help(f: &mut Frame, keys: &Keymap) {
    let rows = keys.help();
    let group_w = rows.iter().map(|r| r.0.width()).max().unwrap_or(0);
    let key_w = rows.iter().map(|r| r.1.width()).max().unwrap_or(0);
    let lines = rows
        .iter()
        .map(|(group, keys, what, _)| {
            Line::from(vec![
                Span::styled(format!("{}  ", fit(group, group_w)), fg(style::FG3)),
                Span::styled(format!("{}  ", fit(keys, key_w)), fg(style::CYAN)),
                Span::styled(*what, fg(style::FG2)),
            ])
        })
        .collect();
    render_popup(f, " keys — any key closes ", 0, lines);
}

/// The actions left by the query, with the picked one marked.
fn render_palette(f: &mut Frame, palette: &Palette, rows: &[(Key, &'static str, Act)]) {
    let bold = fg(style::FG).add_modifier(Modifier::BOLD);
    let query = Line::from(vec![
        Span::styled("› ", fg(style::FG3)),
        Span::styled(palette.query.as_str(), bold),
    ]);
    let actions = rows.iter().enumerate().map(|(i, (key, what, _))| {
        let (marker, what_style) = if i == palette.cursor {
            ("▸", bold)
        } else {
            (" ", fg(style::FG2))
        };
        Line::from(vec![
            Span::styled(
                format!("{marker} {:<8}  ", key.to_string()),
                fg(style::CYAN),
            ),
            Span::styled(*what, what_style),
        ])
    });
    let lines = std::iter::once(query).chain(actions).collect();
    render_popup(f, " run — enter picks, esc closes ", 54, lines);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::source::SourceKind;
    use crate::usage::{Cost, ModelUsage};
    use chrono::TimeZone as _;
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    // The web app's copy of the keymap. Read as source text rather than
    // executed: the point is to catch one surface's bindings moving
    // without the other's, and the two are written in different
    // languages, so the string is the only shared artifact.
    const WEB_APP_JS: &str = include_str!("web/app.js");

    fn message(kind: MessageKind, content: &str, tool: Option<&str>) -> Message {
        Message {
            timestamp: None,
            kind,
            content: content.into(),
            tokens: None,
            tool_name: tool.map(Into::into),
            model: None,
            message_id: None,
        }
    }

    /// One call that cost `dollars`, all of it output.
    fn call(dollars: f64) -> Usage {
        Usage {
            cost: Cost {
                output: dollars,
                ..Cost::default()
            },
            calls: 1,
            ..Usage::default()
        }
    }

    /// A $1 session that opens without touching the disk.
    fn session(title: &str) -> Session {
        Session {
            id: title.into(),
            first_user_msg: Some(title.into()),
            msg_count: 1,
            messages: vec![message(MessageKind::User, "hello", None)],
            usage: call(1.0),
            ..Session::default()
        }
    }

    fn project(name: &str, sessions: Vec<Session>) -> Project {
        Project {
            name: name.into(),
            total_cost: sessions.iter().map(|s| s.usage.cost.total()).sum(),
            sessions,
            total_tokens: 0,
            last_active: None,
            total_msgs: 0,
            total_dur_ms: 0,
        }
    }

    fn app_with(projects: Vec<Project>, overrides: &[(&str, &str)]) -> App {
        let map = overrides
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        let source = crate::source::pick(SourceKind::default());
        App::new(projects, source, &map, Zone::default())
    }

    /// Projects `alpha` (sessions `auth bug`, `zebra`), `beta` and `gamma`.
    fn app(overrides: &[(&str, &str)]) -> App {
        let alpha = vec![session("auth bug"), session("zebra")];
        let projects = vec![
            project("alpha", alpha),
            project("beta", vec![session("one")]),
            project("gamma", vec![session("two")]),
        ];
        app_with(projects, overrides)
    }

    /// An app showing the transcript of a session holding `messages`.
    fn transcript(messages: Vec<Message>) -> App {
        let session = Session {
            messages,
            ..session("s")
        };
        let mut a = app_with(vec![project("p", vec![session])], &[]);
        press(&mut a, KeyCode::Enter);
        press(&mut a, KeyCode::Enter);
        a
    }

    /// One turn of the event loop: a key, then whatever it left to load.
    fn press(a: &mut App, code: KeyCode) {
        a.handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        let _ = a.load_transcript();
    }

    fn keys(a: &mut App, text: &str) {
        for c in text.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '\x1b' => KeyCode::Esc,
                c => KeyCode::Char(c),
            };
            press(a, code);
        }
    }

    /// The screen after a draw, one string per row.
    fn draw(a: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let _ = terminal.draw(|f| a.render(f)).unwrap();
        let cells = terminal.backend().buffer().content();
        cells
            .chunks(width as usize)
            .map(|row| row.iter().map(ratatui::buffer::Cell::symbol).collect())
            .collect()
    }

    fn shows(a: &mut App, text: &str) -> bool {
        draw(a, 160, 50).iter().any(|row| row.contains(text))
    }

    const fn at_projects(a: &App) -> bool {
        matches!(a.view, View::Projects) && a.dashboard.is_none()
    }

    #[test]
    fn quit_key_exits_from_the_landing_view() {
        let mut a = app(&[]);
        keys(&mut a, "q");
        assert!(a.quit);
    }

    #[test]
    fn ctrl_c_quits_from_every_mode() {
        for opener in ["", "/", "?", ":"] {
            let mut a = app(&[]);
            keys(&mut a, opener);
            let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
            a.handle_event(Event::Key(ctrl_c));
            assert!(a.quit, "after {opener:?}");
        }
    }

    #[test]
    fn a_filter_is_on_screen_for_as_long_as_it_narrows_the_list() {
        // Through a session and back.
        let mut a = app(&[]);
        keys(&mut a, "\n/auth\n\n\x1b");
        assert!(matches!(a.view, View::Sessions { .. }));
        assert_eq!(a.session_list.hits, [0]);
        assert!(shows(&mut a, "filter \"auth\" 1/2"));
        keys(&mut a, "\x1b");
        assert_eq!(a.session_list.hits, [0, 1]);

        // Through the dashboard and back.
        let mut a = app(&[]);
        keys(&mut a, "/beta\ndq");
        assert!(at_projects(&a));
        assert!(shows(&mut a, "filter \"beta\" 1/3"));
        keys(&mut a, "q");
        assert!(!a.quit, "the filter goes before the app does");
        assert_eq!(a.project_list.hits, [0, 1, 2]);
    }

    #[test]
    fn the_cursor_keeps_its_item() {
        let mut a = app(&[]);
        keys(&mut a, "jj\n\x1b");
        assert_eq!(a.project_list.selected(), Some(2), "after a visit");
        keys(&mut a, "/gam\n\x1b");
        assert_eq!(a.project_list.selected(), Some(2), "after a filter");
    }

    #[test]
    fn reset_clears_both_filters_and_the_dashboard_scope() {
        let mut a = app(&[]);
        keys(&mut a, "/alp\n\n/zeb\nd");
        assert!(shows(&mut a, "dashboard | alpha | $2.00"));
        keys(&mut a, "r");
        assert!(shows(&mut a, "dashboard | all projects | $4.00"));
        assert_eq!(a.session_list.hits, [0, 1]);
        assert_eq!(a.project_list.hits, [0, 1, 2]);
    }

    #[test]
    fn the_dashboard_covers_the_view_it_was_opened_from() {
        let mut a = app(&[]);
        for (open, scope, projects) in [
            ("d", "all projects | $4.00", true),
            ("d\nd", "alpha | $2.00", false),
            ("d\nd", "auth bug | $1.00", false),
        ] {
            keys(&mut a, open);
            assert!(shows(&mut a, &format!("dashboard | {scope}")));
            assert_eq!(shows(&mut a, "BY PROJECT"), projects);
        }
        keys(&mut a, "d");
        assert!(shows(&mut a, "hello"), "the transcript is still open");
    }

    #[test]
    fn keys_for_the_view_do_nothing_under_the_dashboard() {
        let mut a = app(&[]);
        keys(&mut a, "\nd/jc\n");
        press(&mut a, KeyCode::Tab);
        assert!(a.dashboard.is_some() && !a.quit && !a.detail_open);
        assert!(matches!(a.view, View::Sessions { .. }));
        assert_eq!(a.session_list.cursor, 0);
    }

    #[test]
    fn projects_have_the_same_row_in_the_list_and_the_dashboard() {
        let day = |d| Utc.with_ymd_and_hms(2026, 1, d, 9, 0, 0).unwrap();
        let mut p = project("alpha", vec![session("one")]);
        p.sessions[0].started_at = Some(day(1));
        p.last_active = Some(day(9));
        let mut a = app_with(vec![p], &[]);
        let row = |a: &mut App| {
            let rows = draw(a, 160, 50);
            rows.into_iter().find(|r| r.contains(" alpha ")).unwrap()
        };
        let listed = row(&mut a);
        assert!(listed.contains("01/09 09:00"), "{listed}");
        keys(&mut a, "d");
        assert_eq!(row(&mut a), listed);
    }

    #[test]
    fn headers_sit_over_their_columns() {
        let row = Row::from(&session("one")).line(&Zone::default());
        assert_eq!(header_line("session").width(), row.width());
        assert_eq!(model_header_line().width(), row.width());
    }

    #[test]
    fn each_model_is_charged_its_own_calls() {
        let share = |model: &str, dollars| ModelUsage {
            model: model.into(),
            usage: call(dollars),
        };
        let mixed = Session {
            by_model: vec![share("opus-4-5", 5.0), share("haiku-4-5", 0.25)],
            ..session("mixed")
        };
        let other = Session {
            by_model: vec![share("opus-4-5", 2.0)],
            ..session("other")
        };
        let mut a = app_with(vec![project("p", vec![mixed, other])], &[]);
        keys(&mut a, "d");
        let rows = draw(&mut a, 160, 50);
        let row = |name: &str| {
            let row = rows.iter().find(|r| r.contains(name)).unwrap();
            row.split_whitespace().map(String::from).collect::<Vec<_>>()
        };
        assert!(row("opus-4-5").ends_with(&["2", "2", "0", "$7.00"].map(String::from)));
        assert!(row("haiku-4-5").ends_with(&["1", "1", "0", "$0.25"].map(String::from)));
    }

    #[test]
    fn dates_are_on_the_users_clock() {
        let at = Utc.with_ymd_and_hms(2026, 1, 1, 3, 0, 0).unwrap();
        let mut s = session("s");
        s.started_at = Some(at);
        let mut a = app_with(vec![project("p", vec![s])], &[]);
        a.zone = Zone::fixed(-8 * 3600);
        keys(&mut a, "\n");
        assert!(shows(&mut a, "12/31 19:00"));
        press(&mut a, KeyCode::Tab);
        assert!(shows(&mut a, "started 2025-12-31 19:00"));
    }

    #[test]
    fn resume_runs_the_provider_s_own_command() {
        let mut a = app(&[]);
        a.source = crate::source::pick(SourceKind::Codex);
        assert!(!shows(&mut a, "c resume"), "no session is selected");
        keys(&mut a, "\n");
        assert!(shows(&mut a, "c resume"));
        keys(&mut a, "c");
        assert!(a.quit);
        assert!(matches!(
            &a.post_action,
            Some(PostAction::Resume { argv, .. }) if *argv == ["codex", "resume", "auth bug"]
        ));
    }

    #[test]
    fn a_tool_call_without_printable_input_is_listed() {
        let mut a = transcript(vec![
            message(MessageKind::ToolUse, "", Some("WebFetch")),
            message(MessageKind::ToolResult, "a page", None),
            message(MessageKind::Assistant, "", None),
        ]);
        let rows = draw(&mut a, 40, 6);
        assert!(rows[1].ends_with(" WebFetch  "), "{rows:?}");
        assert!(rows[2].contains("a page"), "{rows:?}");
        assert!(rows[3].trim().is_empty(), "usage-only messages are hidden");
    }

    #[test]
    fn the_end_of_a_huge_transcript_is_reachable() {
        let lines =
            (0..70_000).map(|i| message(MessageKind::Assistant, &format!("line {i}"), None));
        let mut a = transcript(lines.collect());
        keys(&mut a, "G");
        assert!(shows(&mut a, "line 69999"));
        keys(&mut a, "g");
        assert!(shows(&mut a, "line 0 "));
    }

    #[test]
    fn a_transcript_that_cannot_be_read_says_so() {
        let mut s = session("s");
        s.messages.clear();
        s.file_path = "/nonexistent/s.jsonl".into();
        let mut a = app_with(vec![project("p", vec![s])], &[]);
        keys(&mut a, "\n\n");
        assert!(shows(&mut a, "can't read /nonexistent/s.jsonl"));
    }

    #[test]
    fn printable_leaves_nothing_a_terminal_would_act_on() {
        assert_eq!(printable("  1\tuse x;"), "  1    use x;");
        assert_eq!(printable("fix\nthis"), "fix this");
        assert_eq!(printable("\x1b[1;31merror\x1b[0m: x"), "error: x");
        assert_eq!(printable("\x1b[31"), "");
    }

    #[test]
    fn cut_text_is_never_wider_than_asked() {
        let heart = "\u{2764}\u{fe0f}";
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        for s in ["plain ascii text", "日本語のテキスト", heart, family] {
            for width in 1..20 {
                assert!(truncate(&s.repeat(9), width).width() <= width);
                assert_eq!(fit(&s.repeat(9), width).width(), width);
            }
        }
        assert_eq!(truncate("abcdef", 6), "abcdef");
        assert_eq!(truncate("abcdef", 5), "abcd…");
    }

    #[test]
    fn a_rebound_key_drives_the_action_and_the_default_goes_quiet() {
        let mut a = app(&[("dashboard", "D")]);
        keys(&mut a, "d");
        assert!(at_projects(&a), "`d` was rebound away and must be inert");
        keys(&mut a, "D");
        assert!(a.dashboard.is_some());
    }

    #[test]
    fn a_bad_rebind_shows_a_warning() {
        let mut a = app(&[("down", "not-a-key")]);
        assert!(shows(&mut a, "config: keys.down"));
    }

    #[test]
    fn the_palette_opens_filters_and_runs_the_picked_action() {
        let mut a = app(&[("dashboard", "ctrl-d")]);
        keys(&mut a, ":toggle the dash");
        assert!(matches!(&a.mode, Mode::Palette(p) if p.rows(&a.keys).len() == 1));
        keys(&mut a, "\n");
        assert!(matches!(a.mode, Mode::Browse));
        assert!(a.dashboard.is_some());
    }

    #[test]
    fn esc_closes_the_palette_without_running_anything() {
        let mut a = app(&[]);
        keys(&mut a, ":\x1b");
        assert!(matches!(a.mode, Mode::Browse));
        assert!(at_projects(&a) && !a.quit);
    }

    #[test]
    fn the_help_overlay_swallows_exactly_one_key() {
        let mut a = app(&[]);
        keys(&mut a, "?q");
        assert!(matches!(a.mode, Mode::Browse));
        assert!(!a.quit, "the closing key must not also fire");
    }

    #[test]
    fn the_help_overlay_fits_its_text_in_80_columns() {
        let mut a = app(&[]);
        keys(&mut a, "?");
        let rows = draw(&mut a, 80, 24);
        for (.., what, _) in a.keys.help() {
            assert!(rows.iter().any(|r| r.contains(what)), "{what} is cut off");
        }
    }

    #[test]
    fn a_paste_only_ever_goes_into_a_search() {
        let mut a = app(&[]);
        a.handle_event(Event::Paste("q".into()));
        assert!(!a.quit);
        keys(&mut a, "/");
        a.handle_event(Event::Paste("bet\n".into()));
        assert_eq!(a.project_list.hits, [1]);
    }

    /// Every shared `?` row is spelled identically on both surfaces.
    #[test]
    fn the_whole_key_overlay_matches_the_web() {
        for (_, keys, _, in_web) in Keymap::default().help() {
            if !in_web {
                continue;
            }
            // Quoted, so the match is the whole cell rather than a
            // substring of a longer one: bare `contains("g / G")` is
            // still satisfied by `'gg / GG'`.
            assert!(
                WEB_APP_JS.contains(&format!("'{keys}'")),
                "src/web/app.js doesn't list `{keys}` — the two keymaps differ"
            );
        }
    }

    /// Keys the web `?` promises are keys the web actually handles.
    #[test]
    fn web_implements_the_keys_its_overlay_advertises() {
        for (key, what) in [
            ("PageDown", "page down"),
            ("PageUp", "page up"),
            ("Enter", "activate the focused control"),
        ] {
            assert!(
                WEB_APP_JS.contains(&format!("key === '{key}'")),
                "src/web/app.js advertises {what} but has no `{key}` handler"
            );
        }
    }

    /// `h` and `l` are motion in every web view; the dashboard's
    /// hour-histogram and log-scale toggles are `H` and `L`. A second
    /// handler for a letter means some view gives it another meaning.
    #[test]
    fn web_binds_h_and_l_only_as_motion() {
        for (key, what) in [
            ("'h'", "back"),
            ("'l'", "open the selected row"),
            ("'H'", "the dashboard's hour histogram"),
            ("'L'", "the dashboard's log-scale toggle"),
        ] {
            let n = WEB_APP_JS.matches(&format!("key === {key}")).count();
            assert_eq!(
                n, 1,
                "expected exactly one `key === {key}` handler ({what}), found {n}"
            );
        }
    }

    /// Click targets that aren't native controls keep a keyboard path:
    /// an `onclick` on a bare div/span/th is mouse-only unless it is in
    /// `ACTIVATABLE`.
    #[test]
    fn non_native_click_targets_stay_keyboard_reachable() {
        let activatable = WEB_APP_JS
            .lines()
            .skip_while(|l| !l.contains("const ACTIVATABLE"))
            .take(3)
            .collect::<String>();
        for sel in [
            "th.sortable",
            "[data-msg-sort]",
            ".crumb",
            ".drop-item",
            "tr.clickable",
            "[data-day]",
            "[data-model]",
        ] {
            assert!(
                activatable.contains(sel),
                "`{sel}` is clickable but not in ACTIVATABLE, so it is mouse-only"
            );
        }
    }

    /// Roving tabindex: a 371-cell heatmap as tab stops buries the page.
    #[test]
    fn big_groups_rove_instead_of_becoming_tab_stops() {
        for marker in ["ROVE_GROUPS", "'.heatmap'", "'.hist-wrap'", "'.pie-wrap'"] {
            assert!(
                WEB_APP_JS.contains(marker),
                "src/web/app.js lost `{marker}`"
            );
        }
        assert!(
            WEB_APP_JS.contains("tabindex=\"-1\""),
            "focusable cells must start at tabindex -1 and be promoted by retab()"
        );
    }
}
