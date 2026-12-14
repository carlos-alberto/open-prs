use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use jiff::{Timestamp, ZonedDateTime};
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Clear, Padding, Paragraph, Row, Table, TableState};
use ratatui::{DefaultTerminal, Frame};

use crate::config::{self, Change, Origin, Source};
use crate::desktop;
use crate::manage::{self, Form, FormAction, List, ListRow};
use crate::notify::{self, Notice};
use crate::palette::{self, Palette};
use crate::pr::{Filter, Group, Note, Pr, Status, age, pick, shared_owner};
use crate::preview::{self, Preview};
use crate::reviewers::{self, Picker, Reviewers};
use crate::seen::Seen;
use crate::sources;
use crate::token::{self, Keychain};

const TITLE: &str = "Open PRs";
const COPIED_TIMEOUT: Duration = Duration::from_secs(5);
const ERROR_TIMEOUT: Duration = Duration::from_secs(15);
/// The toast about gh's and tea's logins stays longer, as it asks for a change
const DEPRECATED_TIMEOUT: Duration = Duration::from_secs(30);

/// The keys in the footer, most useful first; it shows as many as fit.
const FOOTER: [(&str, &str); 22] = [
    ("o", "Open"),
    ("p", "Preview"),
    ("/", "Filter"),
    (":", "Actions"),
    ("t", "View"),
    ("X", "Reset filters"),
    ("←→", "Columns"),
    ("c", "Checks"),
    ("u", "New"),
    ("v", "Reviewers"),
    ("w", "For you"),
    ("f", "Failing CI"),
    ("m", "Mine"),
    ("s", "Sources"),
    ("a", "Approved"),
    ("n", "Needs review"),
    ("d", "Drafts"),
    ("g", "Group"),
    ("space", "Seen"),
    ("b", "Notify"),
    ("y", "Copy URL"),
    ("r", "Reload"),
];

/// The keys the footer always shows, at its end.
const FOOTER_END: [(&str, &str); 2] = [("?", "Help"), ("q", "Quit")];

/// The fewest columns the title gets before the table saves space.
const TITLE_MIN: usize = 25;

/// How the table saves space: none of it hides anything, as ← and → scroll to what doesn't fit.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fit {
    host: bool,
    spacing: u16,
    /// "changes" for "changes requested"
    short_status: bool,
}

impl Default for Fit {
    fn default() -> Self {
        Fit {
            host: true,
            spacing: 2,
            short_status: false,
        }
    }
}

/// The table takes these in order while the title has less than `TITLE_MIN` columns.
const FIT_STEPS: [fn(&mut Fit); 2] = [|f| f.spacing = 1, |f| f.short_status = true];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    /// The repo, or the author when grouped by user
    Group,
    Host,
    Number,
    Status,
    Ci,
    Notes,
    Author,
    Comments,
    Lines,
    Updated,
    Title,
}

impl Col {
    fn header(self, by_repo: bool) -> &'static str {
        match self {
            Col::Group if by_repo => "Repo",
            Col::Group => "Author",
            Col::Host => "Host",
            Col::Number if by_repo => "#",
            Col::Number => "PR",
            Col::Status => "Status",
            Col::Ci => "CI",
            Col::Notes => "Notes",
            Col::Author => "Author",
            Col::Comments => "Comments",
            Col::Lines => "+/-",
            Col::Updated => "Updated",
            Col::Title => "Title",
        }
    }
}

/// The columns that always show, on the left: they say which PR a row is.
const FROZEN: [Col; 2] = [Col::Group, Col::Number];

impl Fit {
    /// The columns that scroll, in order; the title is last and always shows.
    fn scrolling(&self, by_repo: bool) -> Vec<Col> {
        [
            (self.host, Col::Host),
            (true, Col::Status),
            (true, Col::Ci),
            (true, Col::Notes),
            // Grouped by user, the author is the group
            (by_repo, Col::Author),
            (true, Col::Comments),
            (true, Col::Lines),
            (true, Col::Updated),
            (true, Col::Title),
        ]
        .into_iter()
        .filter_map(|(show, col)| show.then_some(col))
        .collect()
    }
}

/// The table's cells, and the width of each column but the title.
struct TableLayout {
    headers: Vec<String>,
    cells: Vec<Vec<Line<'static>>>,
    widths: Vec<usize>,
    spacing: u16,
}

impl TableLayout {
    /// The columns left for the title in `width`.
    fn title_room(&self, width: u16) -> usize {
        let used =
            self.widths.iter().sum::<usize>() + usize::from(self.spacing) * self.widths.len();
        usize::from(width).saturating_sub(used)
    }
}

/// Every key, for the help panel.
const HELP: [(&str, &str); 29] = [
    (
        "enter, o",
        "Open the PR in the browser, and mark it as seen",
    ),
    (
        "p",
        "Preview the PR's description, checks, files and comments, and mark it as seen",
    ),
    (
        "/",
        "Filter by words or attributes; -author:renovate or -draft:true excludes matches",
    ),
    ("esc", "Clear the words"),
    (":", "Search and run an action"),
    ("t", "Switch compact / full table (automatic until changed)"),
    ("X", "Reset all filters, including search words"),
    ("R", "Retry failed sources, including while others load"),
    ("tab", "In a split preview, focus the list or details"),
    (
        "F",
        "In a preview, switch full screen / split on wide terminals",
    ),
    ("c", "Open the PR's CI runs"),
    (
        "v",
        "Show who reviews the PR; with writes on, ask people or stop asking them",
    ),
    ("y", "Copy the PR's URL"),
    ("r", "Reload now"),
    ("m", "Only PRs you opened"),
    ("a", "Only approved PRs"),
    ("n", "Only PRs that need review"),
    ("w", "Only PRs that ask for your review"),
    ("u", "Only PRs that changed since you last saw them"),
    ("f", "Only PRs with failing CI"),
    ("d", "Hide drafts"),
    ("g", "Group by repo or by author"),
    ("s", "Add, edit and delete sources"),
    ("space", "Mark the PR as seen, or as new again"),
    (
        "b",
        "Turn desktop notifications on or off, in the config file too",
    ),
    ("↑ ↓ PgUp PgDn Home End", "Move the cursor"),
    ("← →", "Scroll the columns; the first two stay"),
    ("?", "Show this help"),
    ("q, ctrl+c", "Quit; with confirm_quit on, q asks first"),
];

const NOTES_HELP: &str = "Notes: new, the PR changed since you last saw it; for you, it asks \
    for your review; draft, it isn't ready; \
    conflict, it can't merge; on #N, it is stacked on PR N, which merges first. Grouped by repo, \
    a stacked PR shows under the PR it is on.";

enum Msg {
    Input(io::Result<Event>),
    /// The PRs from the feed with this id
    Loaded(u64, Result<Vec<Pr>, String>),
    /// The preview of the PR with this URL
    Previewed(String, Result<Preview, String>),
    /// Who reviews the PR with this URL, and who can
    ReviewersLoaded(String, Result<Reviewers, String>),
    /// The change to the reviewers of the PR with this URL is made, or failed
    ReviewersSaved(String, Result<(), String>),
}

/// A source and what it found.
struct Feed {
    /// Changes when the source does, so a load that started before the change is dropped
    id: u64,
    source: Source,
    prs: Vec<Pr>,
    state: State,
    /// Its next load is its first, which puts its PRs down as seen
    start: bool,
    /// It loaded since the source last changed, so a load can say what changed
    loaded: bool,
    last_success: Option<Timestamp>,
    /// Kept during retries until a refresh succeeds.
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Loading,
    Loaded,
    /// It keeps the PRs from the last load that worked
    Failed(String),
}

enum Mode {
    Table,
    Palette(Palette),
    /// Typing the words of the filter
    Search,
    Help(usize),
    Sources(List),
    Form(Form),
    Preview(Box<View>),
    Reviewers(Box<Picker>),
    /// Asking whether to quit, as `confirm_quit` is on
    ConfirmQuit,
}

/// The preview of a PR, as it shows.
struct View {
    /// The PR as it was in the table
    pr: Pr,
    /// None while it loads the first time
    content: Option<Result<Preview, String>>,
    /// It shows an earlier preview while it loads again
    loading: bool,
    /// The first line that shows
    scroll: usize,
    /// The most `scroll` can be, from the last draw
    max_scroll: usize,
    /// The lines in a page, from the last draw
    page: usize,
    list_focus: bool,
}

struct Toast {
    title: String,
    message: String,
    error: bool,
    until: Instant,
}

pub struct App {
    filter: Filter,
    group: Group,
    interval: Duration,
    feeds: Vec<Feed>,
    next_id: u64,
    origin: Origin,
    mode: Mode,
    updated: Option<ZonedDateTime>,
    /// False until every source first loads; see `show`
    follow: bool,
    /// The PRs on screen, in order
    rows: Vec<Pr>,
    /// The owner every PR has, which the table leaves out
    owner: Option<String>,
    /// How many of the columns that scroll are hidden on the left
    scroll: usize,
    table: TableState,
    /// Where the table was last drawn, to map mouse clicks to rows
    table_area: Rect,
    /// None chooses compact automatically below 120 columns.
    compact: Option<bool>,
    split_preview: bool,
    preview_fullscreen: bool,
    preview_area: Rect,
    toasts: Vec<Toast>,
    /// The last preview of each PR, to show while it loads again
    previews: HashMap<String, Preview>,
    seen: Seen,
    /// It said it could not save what you saw, so it doesn't say so on each change
    seen_failed: bool,
    tx: Sender<Msg>,
    quit: bool,
    /// Loads a source; the tests replace it, so they don't run gh or tea
    load: fn(&Source) -> Result<Vec<Pr>>,
    /// Loads the preview of a PR that this source found; the tests replace it too
    load_preview: fn(&Source, &Pr) -> Result<Preview>,
    /// Loads who reviews a PR and who can, with the people in the source's PRs
    load_reviewers: fn(&Source, &Pr, &[String]) -> Result<Reviewers>,
    /// Changes who a PR asks for a review
    save_reviewers: fn(&Source, &Pr, &reviewers::Change) -> Result<()>,
    /// Send desktop notifications; b turns them on and off
    notifications: bool,
    /// Sends a desktop notification; the tests replace it
    notifier: fn(&Notice),
    /// The tea logins for the form's hint
    logins: fn() -> Vec<String>,
    /// Allow changes on the hosts. Only the config file and --writes turn it on, so a key
    /// pressed by mistake can't
    writes: bool,
    /// Ask before q quits
    confirm_quit: bool,
    /// Where the form puts tokens; the tests use one in memory
    keychain: Arc<dyn Keychain>,
    /// Opens a page in the browser; the tests replace it, so they don't start one
    browse: fn(&str) -> Result<(), String>,
}

pub struct Options {
    pub filter: Filter,
    pub group: Group,
    pub interval: Duration,
    /// Send desktop notifications
    pub notify: bool,
    /// Allow changes on the hosts, such as review requests
    pub writes: bool,
    /// Ask before q quits
    pub confirm_quit: bool,
}

pub fn run(options: Options, sources: Vec<Source>, origin: Origin, seen: Seen) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(options, sources, origin, seen, tx.clone());
    app.warn_deprecated();

    let mut terminal = ratatui::init();
    let result = execute!(io::stdout(), EnableMouseCapture)
        .map_err(anyhow::Error::from)
        .and_then(|()| {
            read_input(tx);
            app.run(&mut terminal, rx)
        });
    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

/// Sends each key and mouse event to the main loop, so it can wait on input and loads together.
fn read_input(tx: Sender<Msg>) {
    thread::spawn(move || {
        loop {
            let event = event::read();
            let failed = event.is_err();
            if tx.send(Msg::Input(event)).is_err() || failed {
                break;
            }
        }
    });
}

impl App {
    fn new(
        options: Options,
        sources: Vec<Source>,
        origin: Origin,
        seen: Seen,
        tx: Sender<Msg>,
    ) -> Self {
        // Once it knows the PRs, the ones that opened since it last ran are new
        let start = !seen.exists();
        let feeds = sources
            .into_iter()
            .zip(0..)
            .map(|(source, id)| Feed {
                id,
                source,
                prs: Vec::new(),
                state: State::Loaded,
                start,
                loaded: false,
                last_success: None,
                error: None,
            })
            .collect::<Vec<_>>();
        App {
            filter: options.filter,
            group: options.group,
            interval: options.interval,
            next_id: feeds.len() as u64,
            feeds,
            origin,
            mode: Mode::Table,
            updated: None,
            follow: false,
            rows: Vec::new(),
            owner: None,
            scroll: 0,
            table: TableState::new(),
            table_area: Rect::default(),
            compact: None,
            split_preview: false,
            preview_fullscreen: false,
            preview_area: Rect::default(),
            toasts: Vec::new(),
            previews: HashMap::new(),
            seen,
            seen_failed: false,
            tx,
            quit: false,
            load: sources::fetch,
            load_preview: sources::preview,
            load_reviewers: sources::reviewers,
            save_reviewers: sources::request_reviews,
            notifications: options.notify,
            notifier: notify::send,
            // Without tea, the form shows no hint
            logins: || sources::tea_logins().unwrap_or_default(),
            writes: options.writes,
            confirm_quit: options.confirm_quit,
            keychain: Arc::new(token::Os),
            browse: desktop::browse,
        }
    }

    fn run(&mut self, terminal: &mut DefaultTerminal, rx: Receiver<Msg>) -> Result<()> {
        self.reload();
        let mut next_reload = Instant::now() + self.interval;
        while !self.quit {
            terminal.draw(|frame| self.draw(frame))?;

            // Wake for the next reload, the next toast to expire, or each second to update the ages
            let now = Instant::now();
            let wake = self
                .toasts
                .iter()
                .map(|t| t.until)
                .fold(next_reload.min(now + Duration::from_secs(1)), Instant::min);
            match rx.recv_timeout(wake.saturating_duration_since(now)) {
                Ok(Msg::Input(event)) => self.on_event(event?),
                Ok(Msg::Loaded(id, result)) => self.loaded(id, result),
                Ok(Msg::Previewed(url, result)) => self.previewed(url, result),
                Ok(Msg::ReviewersLoaded(url, result)) => self.reviewers_loaded(url, result),
                Ok(Msg::ReviewersSaved(url, result)) => self.reviewers_saved(url, result),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }

            let now = Instant::now();
            if now >= next_reload {
                self.reload();
                while next_reload <= now {
                    next_reload += self.interval;
                }
            }
            self.toasts.retain(|t| t.until > now);
        }
        Ok(())
    }

    fn loading(&self) -> bool {
        self.feeds.iter().any(|f| f.state == State::Loading)
    }

    fn reload(&mut self) {
        // A slow source must not stack up behind the timer
        if self.loading() {
            return;
        }
        for i in 0..self.feeds.len() {
            self.fetch(i);
        }
        self.show();
    }

    /// Loads one source in the background; each shows as soon as it answers.
    fn fetch(&mut self, i: usize) {
        let feed = &mut self.feeds[i];
        feed.state = State::Loading;
        let (id, source, tx, load) = (feed.id, feed.source.clone(), self.tx.clone(), self.load);
        thread::spawn(move || {
            let result = load(&source).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Loaded(id, result));
        });
    }

    fn loaded(&mut self, id: u64, result: Result<Vec<Pr>, String>) {
        // The source changed or went away while it loaded
        let Some(feed) = self.feeds.iter_mut().find(|f| f.id == id) else {
            return;
        };
        let mut started = false;
        let mut notices = Vec::new();
        match result {
            Ok(prs) => {
                if feed.start {
                    self.seen.start(&prs);
                    feed.start = false;
                    started = true;
                }
                if feed.loaded {
                    notices = notify::changes(&feed.prs, &prs);
                }
                feed.prs = prs;
                feed.state = State::Loaded;
                feed.loaded = true;
                feed.last_success = Some(Timestamp::now());
                feed.error = None;
            }
            Err(error) => {
                feed.state = State::Failed(error.clone());
                feed.error = Some(error.clone());
                let title = format!("{} failed", feed.source.name());
                self.notify(title, error, true, ERROR_TIMEOUT);
            }
        }
        let done = !self.loading();
        if done {
            self.updated = Some(ZonedDateTime::now());
        }
        if started {
            self.save_seen();
        }
        self.announce(id, notices);
        self.show();
        if done {
            self.follow = true;
        }
    }

    /// Sends each notice, but not for a PR that an earlier source found too, as that source
    /// sends it.
    fn announce(&self, id: u64, notices: Vec<Notice>) {
        if !self.notifications {
            return;
        }
        let earlier: HashSet<&str> = self
            .feeds
            .iter()
            .take_while(|f| f.id != id)
            .flat_map(|f| &f.prs)
            .map(|p| p.url.as_str())
            .collect();
        for notice in notices.iter().filter(|n| !earlier.contains(n.url.as_str())) {
            (self.notifier)(notice);
        }
    }

    /// Turns notifications on or off, and saves that when the sources came from the config
    /// file. Turning them on sends one, to show that they work.
    fn toggle_notify(&mut self) {
        self.notifications = !self.notifications;
        let title = if self.notifications {
            "Notifications on"
        } else {
            "Notifications off"
        };
        let saved = match &self.origin {
            Origin::File(path) => {
                let current: Vec<Source> = self.feeds.iter().map(|f| f.source.clone()).collect();
                config::save_notify(path, &current, self.notifications)
                    .map(|()| format!("Saved in {}", tilde(&path.display().to_string())))
                    .map_err(|e| format!("{e:#}"))
            }
            Origin::Flags => Ok("Until you quit, as the sources come from the flags".into()),
            Origin::Nowhere => Ok("Until you quit, as there is no home folder".into()),
        };
        match saved {
            Ok(message) => self.notify(title.into(), message, false, COPIED_TIMEOUT),
            Err(error) => {
                let message = format!("Until you quit, as it could not save: {error}");
                self.notify(title.into(), message, true, ERROR_TIMEOUT);
            }
        }
        if self.notifications {
            (self.notifier)(&Notice {
                title: "open_prs".into(),
                body: "Notifications are on".into(),
                url: String::new(),
            });
        }
    }

    /// Picks the rows to show, and puts the cursor back.
    fn show(&mut self) {
        let current = self.selected().map(|p| p.url.clone());
        let row = self.table.selected().unwrap_or(0);
        for p in self.feeds.iter_mut().flat_map(|f| &mut f.prs) {
            p.new = self.seen.is_new(p);
        }
        let all = || self.feeds.iter().flat_map(|f| &f.prs);
        self.owner = shared_owner(all());
        self.rows = pick(all(), &self.filter, self.group);
        if self.rows.is_empty() {
            self.table.select(None);
            return;
        }
        // Follow the PR under the cursor once every source has loaded. Before that, keep the
        // row, so the cursor doesn't follow one source's first PR down when another's arrive above it
        let mut index = row.min(self.rows.len() - 1);
        if self.follow
            && let Some(i) = current.and_then(|url| self.rows.iter().position(|p| p.url == url))
        {
            index = i;
        }
        self.table.select(Some(index));
    }

    fn selected(&self) -> Option<&Pr> {
        self.table.selected().and_then(|i| self.rows.get(i))
    }

    /// Marks the PR under the cursor as seen, or as new again with `toggle` when it is seen.
    fn see(&mut self, toggle: bool) {
        if let Some(p) = self.selected().cloned() {
            self.see_pr(&p, toggle);
        }
    }

    fn see_pr(&mut self, p: &Pr, toggle: bool) {
        if toggle && !p.new {
            self.seen.unmark(p);
        } else {
            self.seen.mark(p);
        }
        self.save_seen();
        self.show();
    }

    fn save_seen(&mut self) {
        // A source that didn't load is missing its PRs, which must not count as closed
        let all_loaded = self.feeds.iter().all(|f| f.state == State::Loaded);
        let open: HashSet<&str> = self
            .feeds
            .iter()
            .flat_map(|f| &f.prs)
            .map(|p| p.url.as_str())
            .collect();
        let result = self
            .seen
            .save(all_loaded.then_some(&open), Timestamp::now());
        match result {
            Ok(()) => self.seen_failed = false,
            Err(e) if !self.seen_failed => {
                self.seen_failed = true;
                let message = format!("{e:#}");
                self.notify(
                    "Could not save what you saw".into(),
                    message,
                    true,
                    ERROR_TIMEOUT,
                );
            }
            Err(_) => {}
        }
    }

    /// Says which sources use the login of gh or tea, and how to give them a token.
    fn warn_deprecated(&mut self) {
        let sources: Vec<Source> = self.feeds.iter().map(|f| f.source.clone()).collect();
        if let Some(message) = config::deprecated(&sources) {
            self.notify(
                "gh and tea logins are deprecated".into(),
                format!("{message} To give a source a token: s, then e, and pick token for Auth."),
                true,
                DEPRECATED_TIMEOUT,
            );
        }
    }

    fn notify(&mut self, title: String, message: String, error: bool, timeout: Duration) {
        self.toasts.push(Toast {
            title,
            message: clean(&message),
            error,
            until: Instant::now() + timeout,
        });
    }

    /// Makes a change to the sources, and saves it when they came from the config file.
    fn change(&mut self, change: Change) -> Result<(), String> {
        if let Change::Add(source) | Change::Update(_, source) = &change {
            token::note_vars([source]);
        }
        if let Origin::File(path) = &self.origin {
            let current: Vec<Source> = self.feeds.iter().map(|f| f.source.clone()).collect();
            config::save(path, &current, &change).map_err(|e| format!("{e:#}"))?;
        }
        match change {
            Change::Add(source) => {
                self.feeds.push(Feed {
                    id: self.next_id,
                    source,
                    prs: Vec::new(),
                    state: State::Loaded,
                    start: true,
                    loaded: false,
                    last_success: None,
                    error: None,
                });
                self.next_id += 1;
                self.fetch(self.feeds.len() - 1);
            }
            Change::Update(i, source) => {
                // The old PRs came from the old settings
                self.feeds[i] = Feed {
                    id: self.next_id,
                    source,
                    prs: Vec::new(),
                    state: State::Loaded,
                    start: true,
                    loaded: false,
                    last_success: None,
                    error: None,
                };
                self.next_id += 1;
                self.fetch(i);
            }
            Change::Remove(i) => {
                self.feeds.remove(i);
            }
        }
        self.show();
        Ok(())
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => self.on_key(key),
            Event::Mouse(mouse) if matches!(self.mode, Mode::Table) => self.on_mouse(mouse),
            Event::Mouse(mouse)
                if self.split_preview
                    && matches!(self.mode, Mode::Preview(_))
                    && self.table_area.contains((mouse.column, mouse.row).into()) =>
            {
                let previous = self.selected().map(|p| p.url.clone());
                if let Mode::Preview(view) = &mut self.mode {
                    view.list_focus = true;
                }
                self.on_mouse(mouse);
                let different_preview = matches!(&self.mode, Mode::Preview(v) if self.selected().is_some_and(|p| p.url != v.pr.url));
                if self.selected().map(|p| p.url.clone()) != previous || different_preview {
                    self.preview();
                }
            }
            Event::Mouse(mouse) => {
                if let Mode::Preview(view) = &mut self.mode {
                    if self.split_preview
                        && self.preview_area.contains((mouse.column, mouse.row).into())
                    {
                        view.list_focus = false;
                    }
                    match mouse.kind {
                        MouseEventKind::ScrollDown => view.scroll_by(3),
                        MouseEventKind::ScrollUp => view.scroll_by(-3),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        match std::mem::replace(&mut self.mode, Mode::Table) {
            Mode::Table => self.on_table_key(key),
            Mode::Palette(palette) => self.on_palette_key(palette, key),
            Mode::Sources(list) => self.on_sources_key(list, key),
            Mode::Form(form) => self.on_form_key(form, key),
            Mode::Search => self.on_search_key(key),
            Mode::Preview(view) => self.on_preview_key(view, key),
            Mode::Reviewers(picker) => self.on_reviewers_key(picker, key),
            Mode::Help(scroll) => self.on_help_key(scroll, key),
            Mode::ConfirmQuit => self.on_confirm_quit_key(key),
        }
    }

    fn on_help_key(&mut self, scroll: usize, key: KeyEvent) {
        let page = usize::from(self.table_area.height.saturating_sub(2)).max(1);
        let scroll = match key.code {
            KeyCode::Down => scroll.saturating_add(1),
            KeyCode::Up => scroll.saturating_sub(1),
            KeyCode::PageDown => scroll.saturating_add(page),
            KeyCode::PageUp => scroll.saturating_sub(page),
            KeyCode::Home => 0,
            KeyCode::End => usize::MAX,
            _ => return,
        };
        self.mode = Mode::Help(scroll);
    }

    /// A second q does nothing, so holding q can't accidentally quit.
    fn on_confirm_quit_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') => self.quit = true,
            KeyCode::Esc | KeyCode::Char('n') => {}
            _ => self.mode = Mode::ConfirmQuit,
        }
    }

    fn on_table_key(&mut self, key: KeyEvent) {
        let page = usize::from(self.table_area.height.saturating_sub(1)).max(1);
        match key.code {
            KeyCode::Char('q') if self.confirm_quit => self.mode = Mode::ConfirmQuit,
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Enter | KeyCode::Char('o') => self.open_pr(),
            KeyCode::Char('p') => self.preview(),
            KeyCode::Char('v') => self.pick_reviewers(),
            KeyCode::Char('c') => self.open(|p| &p.checks_url),
            KeyCode::Char('y') => self.copy_url(),
            KeyCode::Char('r') => self.reload(),
            KeyCode::Char('R') => self.retry_failed(),
            KeyCode::Char(':') => self.mode = Mode::Palette(Palette::default()),
            KeyCode::Char('X') => self.reset_filters(),
            KeyCode::Char('t') => {
                self.compact = Some(!self.is_compact(self.table_area.width));
                self.scroll = 0;
            }
            KeyCode::Char('m') => self.toggle(|f| &mut f.mine),
            KeyCode::Char('a') => self.toggle_status(Status::Approved),
            KeyCode::Char('n') => self.toggle_status(Status::Needs),
            KeyCode::Char('w') => self.toggle(|f| &mut f.for_you),
            KeyCode::Char('u') => self.toggle(|f| &mut f.new),
            KeyCode::Char(' ') => self.see(true),
            KeyCode::Char('b') => self.toggle_notify(),
            KeyCode::Char('f') => self.toggle(|f| &mut f.failing),
            KeyCode::Char('d') => self.toggle(|f| &mut f.hide_drafts),
            KeyCode::Char('g') => {
                self.group = self.group.toggled();
                self.show();
            }
            KeyCode::Char('s') => self.mode = Mode::Sources(List::default()),
            KeyCode::Char('?') => self.mode = Mode::Help(0),
            KeyCode::Char('/') => self.mode = Mode::Search,
            KeyCode::Esc if !self.filter.text.is_empty() => {
                self.filter.text.clear();
                self.show();
            }
            KeyCode::Down => self.move_cursor(1),
            KeyCode::Up => self.move_cursor(-1),
            KeyCode::Right => self.scroll_columns(1),
            KeyCode::Left => self.scroll_columns(-1),
            KeyCode::PageDown => self.move_cursor(page as isize),
            KeyCode::PageUp => self.move_cursor(-(page as isize)),
            KeyCode::Home => self.move_cursor(isize::MIN),
            KeyCode::End => self.move_cursor(isize::MAX),
            _ => {}
        }
    }

    fn on_palette_key(&mut self, mut palette: Palette, key: KeyEvent) {
        match palette.on_key(key) {
            palette::Outcome::Keep => self.mode = Mode::Palette(palette),
            palette::Outcome::Close => {}
            palette::Outcome::Run(action) => match action {
                palette::Action::Key(c) => {
                    self.on_table_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                }
                palette::Action::Compact => {
                    self.compact = Some(true);
                    self.scroll = 0;
                }
                palette::Action::Full => {
                    self.compact = Some(false);
                    self.scroll = 0;
                }
                palette::Action::GroupRepo => {
                    self.group = Group::Repo;
                    self.show();
                }
                palette::Action::GroupUser => {
                    self.group = Group::User;
                    self.show();
                }
            },
        }
    }

    fn reset_filters(&mut self) {
        self.filter = Filter::default();
        self.show();
    }

    fn retry_failed(&mut self) {
        for i in 0..self.feeds.len() {
            if self.feeds[i].error.is_some() && self.feeds[i].state != State::Loading {
                self.fetch(i);
            }
        }
    }

    fn is_compact(&self, width: u16) -> bool {
        self.compact.unwrap_or(width < 120)
    }

    /// Shows the preview of the PR under the cursor, which counts as seeing it, and loads it
    /// again in the background.
    fn preview(&mut self) {
        let Some(p) = self.selected().cloned() else {
            return;
        };
        let Some((_, source)) = self.source_of(&p) else {
            return;
        };
        let (tx, load, pr) = (self.tx.clone(), self.load_preview, p.clone());
        thread::spawn(move || {
            let result = load(&source, &pr).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Previewed(pr.url, result));
        });
        self.see(false);
        self.mode = Mode::Preview(Box::new(View {
            content: self.previews.get(&p.url).cloned().map(Ok),
            loading: true,
            pr: p,
            scroll: 0,
            max_scroll: 0,
            page: 1,
            list_focus: true,
        }));
    }

    /// The first source that found `p`, as in the table, and where it is in the feeds.
    fn source_of(&self, p: &Pr) -> Option<(usize, Source)> {
        self.feeds
            .iter()
            .position(|f| f.prs.iter().any(|q| q.url == p.url))
            .map(|i| (i, self.feeds[i].source.clone()))
    }

    /// Shows who reviews the PR under the cursor, and loads who can.
    fn pick_reviewers(&mut self) {
        let Some(p) = self.selected().cloned() else {
            return;
        };
        let Some((i, source)) = self.source_of(&p) else {
            return;
        };
        let mut known: Vec<String> = self.feeds[i].prs.iter().map(|q| q.author.clone()).collect();
        known.sort();
        known.dedup();
        let (tx, load, pr) = (self.tx.clone(), self.load_reviewers, p.clone());
        thread::spawn(move || {
            let result = load(&source, &pr, &known).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::ReviewersLoaded(pr.url, result));
        });
        self.mode = Mode::Reviewers(Box::new(Picker::new(p, self.writes)));
    }

    fn on_reviewers_key(&mut self, mut picker: Box<Picker>, key: KeyEvent) {
        match picker.on_key(key) {
            reviewers::Action::None => {}
            reviewers::Action::Close => return,
            // The panel doesn't save with writes off; this makes sure
            reviewers::Action::Save(_) if !self.writes => {}
            reviewers::Action::Save(change) => {
                let Some((_, source)) = self.source_of(&picker.pr) else {
                    picker.error = Some("The PR is gone from the table".into());
                    self.mode = Mode::Reviewers(picker);
                    return;
                };
                picker.saving = true;
                let (tx, save, pr) = (self.tx.clone(), self.save_reviewers, picker.pr.clone());
                thread::spawn(move || {
                    let result = save(&source, &pr, &change).map_err(|e| format!("{e:#}"));
                    let _ = tx.send(Msg::ReviewersSaved(pr.url, result));
                });
            }
        }
        self.mode = Mode::Reviewers(picker);
    }

    fn reviewers_loaded(&mut self, url: String, result: Result<Reviewers, String>) {
        if let Mode::Reviewers(picker) = &mut self.mode
            && picker.pr.url == url
        {
            picker.loaded(result);
        }
    }

    fn reviewers_saved(&mut self, url: String, result: Result<(), String>) {
        let Mode::Reviewers(picker) = &mut self.mode else {
            return;
        };
        if picker.pr.url != url {
            return;
        }
        picker.saving = false;
        if let Err(error) = result {
            picker.error = Some(error);
            return;
        }
        let done = picker.change().describe(true);
        let title = format!("Reviewers of {} #{}", picker.pr.repo, picker.pr.number);
        let pr = picker.pr.clone();
        self.mode = Mode::Table;
        // Capitalized, as it starts the message
        let mut message = done;
        if let Some(first) = message.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        self.notify(title, message, false, COPIED_TIMEOUT);
        // Load its source again, so the table shows the change
        if let Some((i, _)) = self.source_of(&pr)
            && self.feeds[i].state != State::Loading
        {
            self.fetch(i);
        }
    }

    fn previewed(&mut self, url: String, result: Result<Preview, String>) {
        if let Ok(preview) = &result {
            self.previews.insert(url.clone(), preview.clone());
        }
        let Mode::Preview(view) = &mut self.mode else {
            return;
        };
        if view.pr.url != url {
            return;
        }
        view.loading = false;
        match result {
            // Keep showing the last preview that loaded, and say why it is old
            Err(error) if matches!(view.content, Some(Ok(_))) => {
                self.notify(
                    "Could not load the preview".into(),
                    error,
                    true,
                    ERROR_TIMEOUT,
                );
            }
            result => view.content = Some(result),
        }
    }

    fn on_preview_key(&mut self, mut view: Box<View>, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('p' | 'q') => return,
            KeyCode::Char('F') => self.preview_fullscreen = !self.preview_fullscreen,
            KeyCode::Char('t') => {
                self.compact = Some(!self.is_compact(self.table_area.width));
                self.scroll = 0;
            }
            KeyCode::Tab if self.split_preview => view.list_focus = !view.list_focus,
            KeyCode::Down
            | KeyCode::Up
            | KeyCode::PageDown
            | KeyCode::PageUp
            | KeyCode::Home
            | KeyCode::End
                if self.split_preview && view.list_focus =>
            {
                let by = match key.code {
                    KeyCode::Down => 1,
                    KeyCode::Up => -1,
                    KeyCode::PageDown => {
                        isize::try_from(self.table_area.height.saturating_sub(1)).unwrap_or(1)
                    }
                    KeyCode::PageUp => {
                        -isize::try_from(self.table_area.height.saturating_sub(1)).unwrap_or(1)
                    }
                    KeyCode::Home => isize::MIN,
                    _ => isize::MAX,
                };
                // Opening a new PR may remove it from the unread filter. In that case
                // the next row is already selected, so Down must not skip over it.
                if key.code != KeyCode::Down || self.rows.iter().any(|p| p.url == view.pr.url) {
                    self.move_cursor(by);
                }
                if self.selected().is_some_and(|p| p.url != view.pr.url) {
                    self.preview();
                    return;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => view.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => view.scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => view.scroll_by(view.page as isize),
            KeyCode::PageUp => view.scroll_by(-(view.page as isize)),
            KeyCode::Home => view.scroll = 0,
            KeyCode::End => view.scroll = view.max_scroll,
            // These act on the PR in the preview, which can be gone from the table, as with u
            KeyCode::Enter | KeyCode::Char('o') => {
                self.open_url(&view.pr.url, &view.pr.url);
                self.see_pr(&view.pr, false);
            }
            KeyCode::Char('c') => self.open_url(&view.pr.checks_url, &view.pr.url),
            KeyCode::Char('y') => self.copy(view.pr.url.clone()),
            // The next or previous PR in the table
            KeyCode::Right | KeyCode::Left => {
                let here = self.rows.iter().position(|p| p.url == view.pr.url);
                let next = match (here, key.code == KeyCode::Right) {
                    (Some(row), true) => Some(row + 1),
                    (Some(row), false) => row.checked_sub(1),
                    // It left the table, so the next PR is on the row it was on
                    (None, true) => self.table.selected(),
                    (None, false) => self.table.selected().and_then(|r| r.checked_sub(1)),
                };
                if let Some(next) = next.filter(|n| *n < self.rows.len()) {
                    self.table.select(Some(next));
                    self.preview();
                    if let Mode::Preview(next_view) = &mut self.mode {
                        next_view.list_focus = view.list_focus;
                    }
                    return;
                }
            }
            _ => {}
        }
        self.mode = Mode::Preview(view);
    }

    /// The table follows each key, and enter keeps the words or esc clears them.
    fn on_search_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => return,
            KeyCode::Esc => {
                self.filter.text.clear();
                self.show();
                return;
            }
            KeyCode::Up => self.move_cursor(-1),
            KeyCode::Down => self.move_cursor(1),
            KeyCode::Backspace => {
                self.filter.text.pop();
                self.show();
            }
            KeyCode::Char('u') if control => {
                self.filter.text.clear();
                self.show();
            }
            KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.filter.text.push(c);
                self.show();
            }
            _ => {}
        }
        self.mode = Mode::Search;
    }

    fn on_sources_key(&mut self, mut list: List, key: KeyEvent) {
        list.message = None;
        if let Some(source) = list.forget.take() {
            list.message = Some(if key.code == KeyCode::Char('y') {
                match token::delete(&*self.keychain, &source) {
                    Ok(_) => format!("Deleted the token of {} from the keychain", source.name()),
                    Err(e) => format!("{e:#}"),
                }
            } else {
                format!("Kept the token of {} in the keychain", source.name())
            });
            self.mode = Mode::Sources(list);
            return;
        }
        if list.confirm {
            list.confirm = false;
            if key.code == KeyCode::Char('y') {
                let source = self.feeds[list.cursor].source.clone();
                if self.feeds.len() == 1 {
                    list.message = Some("Add another source before you delete the last one".into());
                } else if let Err(error) = self.change(Change::Remove(list.cursor)) {
                    list.message = Some(error);
                } else if source.token().is_some() && token::saved(&*self.keychain, &source) {
                    // Another source can't use it, as each has its own account
                    list.forget = Some(source);
                }
                list.cursor = list.cursor.min(self.feeds.len() - 1);
            }
            self.mode = Mode::Sources(list);
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('s' | 'q') => return,
            KeyCode::Down => list.cursor = (list.cursor + 1).min(self.feeds.len() - 1),
            KeyCode::Up => list.cursor = list.cursor.saturating_sub(1),
            KeyCode::Char('a') => {
                self.mode = Mode::Form(Form::add((self.logins)()).with_writes(self.writes));
                return;
            }
            KeyCode::Char('e') | KeyCode::Enter => {
                let source = &self.feeds[list.cursor].source;
                let saved = source.token().is_some() && token::saved(&*self.keychain, source);
                let form = Form::edit(list.cursor, source, (self.logins)(), saved)
                    .with_writes(self.writes);
                self.mode = Mode::Form(form);
                return;
            }
            KeyCode::Char('d') => list.confirm = true,
            KeyCode::Char('r') if self.feeds[list.cursor].state != State::Loading => {
                self.fetch(list.cursor)
            }
            _ => {}
        }
        self.mode = Mode::Sources(list);
    }

    fn on_form_key(&mut self, mut form: Form, key: KeyEvent) {
        let back = |cursor| {
            Mode::Sources(List {
                cursor,
                ..List::default()
            })
        };
        match form.on_key(key) {
            FormAction::None => self.mode = Mode::Form(form),
            FormAction::Cancel => self.mode = back(form.editing.unwrap_or(0)),
            // The page to make a token, on the host the form names
            FormAction::Open(url) => {
                let opened = web_parts(&url, "It").and_then(|_| (self.browse)(&url));
                if let Err(error) = opened {
                    form.error = Some(format!("Could not open {url}: {error}"));
                }
                self.mode = Mode::Form(form);
            }
            FormAction::Save(source, new_token) => {
                let old = form.editing.map(|i| self.feeds[i].source.clone());
                if let Err(error) = self.keep_token(old.as_ref(), &source, new_token.as_deref()) {
                    form.error = Some(format!("{error:#}"));
                    self.mode = Mode::Form(form);
                    return;
                }
                let (change, cursor) = match form.editing {
                    Some(i) => (Change::Update(i, source), i),
                    None => (Change::Add(source), self.feeds.len()),
                };
                match self.change(change) {
                    Ok(()) => self.mode = back(cursor),
                    Err(error) => {
                        form.error = Some(error);
                        self.mode = Mode::Form(form);
                    }
                }
            }
        }
    }

    /// Puts a new token in the keychain, or moves the old one when the source's account
    /// changed. It runs before the config file saves, so a source never names a token that
    /// failed to save.
    fn keep_token(&self, old: Option<&Source>, new: &Source, token: Option<&str>) -> Result<()> {
        if new.token().is_none() {
            return Ok(());
        }
        match (token, old) {
            (Some(token), _) => token::save(&*self.keychain, new, token),
            (None, Some(old)) if old.token().is_some() => token::rename(&*self.keychain, old, new),
            _ => Ok(()),
        }
    }

    fn on_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollDown => self.move_cursor(1),
            MouseEventKind::ScrollUp => self.move_cursor(-1),
            MouseEventKind::ScrollRight => self.scroll_columns(1),
            MouseEventKind::ScrollLeft => self.scroll_columns(-1),
            MouseEventKind::Down(MouseButton::Left) => {
                let area = self.table_area;
                // The first line of the table is its header
                if mouse.column < area.x
                    || mouse.column >= area.right()
                    || mouse.row <= area.y
                    || mouse.row >= area.bottom()
                {
                    return;
                }
                let index = self.table.offset() + usize::from(mouse.row - area.y - 1);
                if index >= self.rows.len() {
                    return;
                }
                // Like Enter, a click on the row under the cursor opens it
                if self.table.selected() == Some(index) && !matches!(self.mode, Mode::Preview(_)) {
                    self.open_pr();
                } else {
                    self.table.select(Some(index));
                }
            }
            _ => {}
        }
    }

    fn move_cursor(&mut self, by: isize) {
        if self.rows.is_empty() {
            return;
        }
        let row = self.table.selected().unwrap_or(0);
        let last = self.rows.len() - 1;
        self.table
            .select(Some(row.saturating_add_signed(by).min(last)));
    }

    fn toggle(&mut self, part: fn(&mut Filter) -> &mut bool) {
        let on = part(&mut self.filter);
        *on = !*on;
        self.show();
    }

    fn toggle_status(&mut self, status: Status) {
        // A PR can't be both approved and need review, so each filter replaces the other
        self.filter.status = if self.filter.status == Some(status) {
            None
        } else {
            Some(status)
        };
        self.show();
    }

    /// Opens the PR under the cursor in the browser, which counts as seeing it.
    fn open_pr(&mut self) {
        self.open(|p| &p.url);
        self.see(false);
    }

    /// Opens a page of the PR under the cursor in the browser.
    fn open(&mut self, page: fn(&Pr) -> &String) {
        if let Some(p) = self.selected().cloned() {
            self.open_url(page(&p), &p.url);
        }
    }

    /// Opens `url`, a page of the PR at `pr_url`, in the browser, if `safe_url` allows it.
    fn open_url(&mut self, url: &str, pr_url: &str) {
        if let Err(why) = safe_url(url, pr_url) {
            self.notify(
                format!("Did not open {}", clean(url)),
                why,
                true,
                ERROR_TIMEOUT,
            );
            return;
        }
        if let Err(error) = (self.browse)(url) {
            self.notify(format!("Could not open {url}"), error, true, ERROR_TIMEOUT);
        }
    }

    fn copy_url(&mut self) {
        if let Some(url) = self.selected().map(|p| p.url.clone()) {
            self.copy(url);
        }
    }

    fn copy(&mut self, url: String) {
        let pbcopy = desktop::command("pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match pbcopy {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(url.as_bytes());
                }
                let _ = child.wait();
            }
            // Without pbcopy, ask the terminal to copy it (OSC 52)
            Err(_) => {
                let mut out = io::stdout();
                let _ = write!(out, "\x1b]52;c;{}\x07", base64(url.as_bytes()));
                let _ = out.flush();
            }
        }
        self.notify("Copied".into(), url, false, COPIED_TIMEOUT);
    }

    fn subtitle(&self) -> String {
        let new = self.rows.iter().filter(|p| p.new).count();
        let count = if self.filter.describe().is_empty() {
            format!("{} PRs", self.rows.len())
        } else {
            format!("{} of {} PRs", self.rows.len(), self.total_prs())
        };
        let count = if new == 0 {
            count
        } else {
            format!("{count}, {new} new")
        };
        let mut parts = vec![count, format!("by {}", self.group.name())];
        let failed = self.feeds.iter().filter(|f| f.error.is_some()).count();
        if failed > 0 {
            parts.push(format!(
                "{failed} {} failed",
                if failed == 1 { "source" } else { "sources" }
            ));
        }
        if self.notifications {
            parts.push("notifications on".into());
        }
        if self.writes {
            parts.push("writes on".into());
        }
        let mut loading: Vec<_> = self
            .feeds
            .iter()
            .filter(|f| f.state == State::Loading)
            .map(|f| f.source.name())
            .collect();
        if !loading.is_empty() {
            loading.sort();
            parts.push(format!("loading {}…", loading.join(" and ")));
        } else if let Some(updated) = &self.updated {
            parts.push(format!(
                "updated {}, every {}s",
                updated.strftime("%H:%M:%S"),
                self.interval.as_secs()
            ));
        }
        parts.join(" · ")
    }

    fn total_prs(&self) -> usize {
        self.feeds
            .iter()
            .flat_map(|f| &f.prs)
            .map(|p| p.url.as_str())
            .collect::<HashSet<_>>()
            .len()
    }

    fn filter_lines(&self, width: u16) -> Vec<Line<'static>> {
        let filters = self.filter.describe();
        if filters.is_empty() {
            return Vec::new();
        }
        let text = format!(
            "Filters: {}  ·  X reset all",
            filters
                .iter()
                .map(|f| format!("[{f}]"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        wrap(&text, width.max(1))
            .into_iter()
            .map(|line| Line::raw(line).cyan())
            .collect()
    }

    fn health_lines(&self, width: u16) -> Vec<Line<'static>> {
        self.feeds
            .iter()
            .filter(|f| f.error.is_some())
            .flat_map(|f| {
                let state = if f.state == State::Loading {
                    "retrying"
                } else {
                    "refresh failed"
                };
                let success = f.last_success.map_or_else(
                    || "never loaded".into(),
                    |t| format!("last success {}", since(t, Timestamp::now())),
                );
                let text = format!(
                    "{}: {state} · {success} · R retry · s details",
                    clean(f.source.name())
                );
                wrap(&text, width.max(1))
                    .into_iter()
                    .map(|line| Line::raw(line).yellow())
            })
            .collect()
    }

    fn empty_message(&self) -> (&'static str, &'static str) {
        if self.feeds.is_empty() {
            ("No sources configured", "Press s to add a source.")
        } else if self
            .feeds
            .iter()
            .all(|f| matches!(f.state, State::Failed(_)))
        {
            (
                "All sources failed",
                "Press R to retry or s to inspect sources and credentials.",
            )
        } else if self.total_prs() > 0 {
            (
                "Filters hide every PR",
                "Press X to reset all filters, or / to change the search.",
            )
        } else if self
            .feeds
            .iter()
            .any(|f| f.state == State::Loading || (!f.loaded && f.error.is_none()))
        {
            (
                "Loading pull requests…",
                "Sources appear as soon as they answer. Press s for source status.",
            )
        } else if self.feeds.iter().any(|f| f.error.is_some()) {
            (
                "No PRs from available sources",
                "Some sources failed. Press R to retry or s for details.",
            )
        } else {
            (
                "No open pull requests",
                "Press r to refresh or s to check which sources are searched.",
            )
        }
    }

    fn draw_table(&mut self, frame: &mut Frame, area: Rect) {
        let compact = self.is_compact(area.width);
        let area = if compact && !self.rows.is_empty() && area.height >= 5 {
            let [table, context] = area.layout(&Layout::vertical([
                Constraint::Min(0),
                Constraint::Length(1),
            ]));
            frame.render_widget(Paragraph::new(self.selection_line()), context);
            table
        } else {
            area
        };
        self.table_area = area;
        if self.rows.is_empty() {
            let (title, hint) = self.empty_message();
            let mut lines = vec![Line::raw(title).bold(), Line::default()];
            lines.extend(
                wrap(hint, area.width.saturating_sub(4).max(1))
                    .into_iter()
                    .map(|s| Line::raw(s).dim()),
            );
            let height = lines.len() as u16;
            let top = area.y + area.height.saturating_sub(height) / 2;
            frame.render_widget(
                Paragraph::new(lines).centered(),
                Rect::new(
                    area.x,
                    top,
                    area.width,
                    area.height.saturating_sub(top - area.y),
                ),
            );
        } else {
            let table = if self.is_compact(area.width) {
                self.compact_table(area.width)
            } else {
                self.table_widget(Timestamp::now(), area.width)
            };
            frame.render_stateful_widget(table, area, &mut self.table);
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let filters = self.filter_lines(area.width);
        let health = self.health_lines(area.width);
        // Leave room for the list and footer even if many sources fail in a tiny terminal.
        let status_height =
            (filters.len() + health.len()).min(usize::from(area.height.saturating_sub(4)));
        let [header, status, body, footer] = area.layout(&Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(status_height as u16),
            Constraint::Fill(1),
            Constraint::Length(1),
        ]));
        self.split_preview =
            matches!(self.mode, Mode::Preview(_)) && body.width >= 150 && !self.preview_fullscreen;
        let table_width = if self.split_preview {
            body.width / 2
        } else {
            body.width
        };
        let view_name = if self.is_compact(table_width) {
            "compact"
        } else {
            "full"
        };
        let subtitle = self.subtitle();
        let (summary, rest) = subtitle.split_once(" · ").unwrap_or((&subtitle, ""));
        frame.render_widget(
            Paragraph::new(format!("{TITLE} — {summary} · {view_name} · {rest}"))
                .centered()
                .reversed(),
            header,
        );
        frame.render_widget(
            Paragraph::new(filters.into_iter().chain(health).collect::<Vec<_>>()),
            status,
        );

        self.preview_area = body;
        let list_area = if self.split_preview {
            let [list, details] = body.layout(&Layout::horizontal([
                Constraint::Percentage(50),
                Constraint::Percentage(50),
            ]));
            self.preview_area = details;
            list
        } else {
            body
        };
        self.draw_table(frame, list_area);
        let footer_line = match &self.mode {
            Mode::Search => {
                let mut spans = vec![
                    Span::styled(" / ", Style::new().bold().reversed()),
                    Span::raw(format!(" {}", self.filter.text)),
                    Span::raw("█   "),
                ];
                spans.extend(manage::keys(&[("enter", "Keep"), ("esc", "Clear")]).spans);
                Line::from(spans)
            }
            Mode::Preview(view) if self.split_preview => manage::keys(&[
                (
                    "tab",
                    if view.list_focus {
                        "Focus details"
                    } else {
                        "Focus list"
                    },
                ),
                (
                    "↑↓",
                    if view.list_focus {
                        "Select PR"
                    } else {
                        "Scroll"
                    },
                ),
                ("F", "Full screen"),
                ("o", "Open"),
                ("esc", "Close"),
            ]),
            Mode::Preview(_) if area.width >= 150 => manage::keys(&[
                ("↑↓", "Scroll"),
                ("←→", "Other PRs"),
                ("F", "Split"),
                ("o", "Open"),
                ("esc", "Close"),
            ]),
            Mode::Preview(_) => manage::keys(&[
                ("↑↓", "Scroll"),
                ("←→", "Other PRs"),
                ("o", "Open"),
                ("c", "Checks"),
                ("y", "Copy URL"),
                ("esc", "Close"),
            ]),
            _ => footer_keys(footer.width),
        };
        frame.render_widget(footer_line, footer);
        match &mut self.mode {
            Mode::Table | Mode::Search => {}
            Mode::Palette(palette) => palette.draw(frame, body),
            Mode::Sources(_) => {
                let rows = self.source_rows();
                let note = self.save_note();
                if let Mode::Sources(list) = &self.mode {
                    manage::draw_list(frame, body, list, &rows, &note);
                }
            }
            Mode::Form(form) => form.draw(frame, body),
            Mode::Help(scroll) => draw_help(frame, body, scroll),
            Mode::Preview(_) => self.draw_preview(frame, self.preview_area),
            Mode::Reviewers(picker) => picker.draw(frame, body),
            Mode::ConfirmQuit => draw_confirm_quit(frame, body),
        }
        self.draw_toasts(frame, body);
    }

    fn draw_preview(&mut self, frame: &mut Frame, area: Rect) {
        let Mode::Preview(view) = &mut self.mode else {
            return;
        };
        // All of it, as a description needs the room
        let rect = area;
        // Inside the borders and the padding
        let width = rect.width.saturating_sub(4).max(1);
        let height = usize::from(rect.height.saturating_sub(2));
        let lines = preview::lines(&view.pr, view.content.as_ref(), width, Timestamp::now());
        view.max_scroll = lines.len().saturating_sub(height);
        view.page = height.max(1);
        view.scroll = view.scroll.min(view.max_scroll);
        let mut title = vec![Span::styled(
            format!(" {} #{} ", view.pr.repo, view.pr.number),
            Style::new().bold(),
        )];
        if view.loading && view.content.is_some() {
            title.push(Span::styled("loading… ", Style::new().dim()));
        }
        if self.split_preview {
            title.push(Span::raw(if view.list_focus {
                "· list focused "
            } else {
                "· details focused "
            }));
        }
        // ↓ says there is more below
        let more = if view.scroll < view.max_scroll {
            Line::raw(" ↓ more ").right_aligned()
        } else {
            Line::default()
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(
            Paragraph::new(lines)
                .scroll((view.scroll.min(usize::from(u16::MAX)) as u16, 0))
                .block(
                    Block::bordered()
                        .border_style(if self.split_preview && !view.list_focus {
                            Style::new().cyan()
                        } else {
                            Style::new()
                        })
                        .title(Line::from(title))
                        .title_bottom(more)
                        .padding(Padding::horizontal(1)),
                ),
            rect,
        );
    }

    fn source_rows(&self) -> Vec<ListRow> {
        self.feeds
            .iter()
            .map(|f| {
                let (state, style) = match &f.state {
                    State::Loading if f.error.is_some() => {
                        ("retrying…".into(), Style::new().yellow())
                    }
                    State::Loading => ("loading…".into(), Style::new().dim()),
                    State::Loaded => (format!("{} PRs", f.prs.len()), Style::new().green()),
                    State::Failed(_) => (
                        f.last_success.map_or_else(
                            || "failed · never loaded".into(),
                            |t| format!("stale · last success {}", since(t, Timestamp::now())),
                        ),
                        Style::new().red(),
                    ),
                };
                ListRow {
                    name: f.source.name().into(),
                    what: f.source.describe(),
                    state,
                    state_style: style,
                    error: f
                        .error
                        .as_ref()
                        .map(|e| clean(e))
                        .or_else(|| match &f.state {
                            State::Failed(error) => Some(clean(error)),
                            _ => None,
                        }),
                    cli: f.source.cli(),
                }
            })
            .collect()
    }

    /// Where changes to the sources go.
    fn save_note(&self) -> String {
        match &self.origin {
            Origin::File(path) => format!("Changes save to {}", tilde(&path.display().to_string())),
            Origin::Flags => {
                "These come from --github, --forgejo or --gt, so changes last until you quit".into()
            }
            Origin::Nowhere => {
                "There is no home folder to save to, so changes last until you quit".into()
            }
        }
    }

    fn compact_table(&self, width: u16) -> Table<'static> {
        let by_repo = self.group == Group::Repo;
        let tiny = width < 65;
        let group_header = if by_repo { "Repo" } else { "Author" };
        let group_width = self
            .rows
            .iter()
            .map(|p| {
                Span::raw(if by_repo {
                    p.repo_without(self.owner.as_deref())
                } else {
                    &p.author
                })
                .width()
            })
            .max()
            .unwrap_or(0)
            .max(group_header.len())
            .min(usize::from((width / 6).max(4)));
        let number_width = self
            .rows
            .iter()
            .map(|p| {
                if by_repo {
                    p.tree.chars().count() + digits(p.number) + 1
                } else {
                    Span::raw(p.repo_without(self.owner.as_deref())).width() + digits(p.number) + 1
                }
            })
            .max()
            .unwrap_or(3)
            .clamp(3, if tiny { 10 } else { 20 });
        let mut last_group = None;
        let rows = self.rows.iter().map(|p| {
            let group_key = if by_repo { p.repo_url() } else { &p.author };
            let group = if last_group == Some(group_key) {
                String::new()
            } else if by_repo {
                p.repo_without(self.owner.as_deref()).to_owned()
            } else {
                p.author.clone()
            };
            last_group = Some(group_key);
            let prefix = if by_repo {
                &p.tree
            } else {
                p.repo_without(self.owner.as_deref())
            };
            let number = reference(prefix, p.number, number_width);
            // Only exceptions carry emphasis. New PRs get a small marker rather than
            // bolding almost the entire list on a busy day.
            let marker = if p.conflict {
                Span::styled("! ", Style::new().red())
            } else if p.requested {
                Span::styled("> ", Style::new().magenta())
            } else if p.new {
                Span::styled("• ", Style::new().blue().dim())
            } else {
                Span::raw("  ")
            };
            let title = Line::from(vec![marker, Span::raw(p.title.clone())]);
            let (status, style) = match p.status {
                Status::Approved => ("approved", Style::new().green().dim()),
                Status::Changes => ("changes", Style::new().red()),
                Status::Needs if p.requested => ("needs", Style::new().magenta()),
                Status::Needs => ("needs", Style::new().dim()),
            };
            let ci = p.ci.map_or_else(Line::default, |ci| {
                let style = if ci == crate::pr::Ci::Passed {
                    Style::new().dim()
                } else {
                    Style::new().fg(ci.color())
                };
                let label = if tiny {
                    match ci {
                        crate::pr::Ci::Passed => "pass",
                        crate::pr::Ci::Failing => "fail",
                        crate::pr::Ci::Pending => "wait",
                    }
                } else {
                    ci.label()
                };
                Line::styled(label, style)
            });
            let row = Row::new(vec![
                Cell::from(Line::raw(group).dim()),
                Cell::from(Line::raw(number).dim()),
                Cell::from(title),
                Cell::from(Line::styled(status, style)),
                Cell::from(ci),
            ]);
            if p.draft { row.dim() } else { row }
        });
        Table::new(
            rows,
            [
                Constraint::Length(group_width as u16),
                Constraint::Length(number_width as u16),
                Constraint::Fill(1),
                Constraint::Length(8),
                Constraint::Length(if tiny { 4 } else { 7 }),
            ],
        )
        .header(
            Row::new([
                group_header,
                if by_repo { "#" } else { "PR" },
                "  Title",
                "Review",
                "CI",
            ])
            .bold(),
        )
        .column_spacing(1)
        .row_highlight_style(Style::new().bg(Color::DarkGray).bold())
    }

    fn selection_line(&self) -> Line<'static> {
        let Some(p) = self.selected() else {
            return Line::default();
        };
        let mut parts = vec![
            format!("{}#{}", p.repo, p.number),
            p.host.clone(),
            p.author.clone(),
        ];
        parts.extend(p.notes().into_iter().map(Note::label));
        parts.push(format!("updated {}", since(p.updated, Timestamp::now())));
        if let Some(lines) = p.lines {
            parts.push(format!("+{} −{}", lines.added, lines.deleted));
        }
        Line::raw(clean(&parts.join(" · "))).dim()
    }

    /// The table, with as much as fits in `width`; see `FIT_STEPS`.
    fn table_widget(&self, now: Timestamp, width: u16) -> Table<'static> {
        let layout = self.fit(now, width);
        let widths: Vec<Constraint> = layout
            .widths
            .iter()
            .map(|w| Constraint::Length(*w as u16))
            .chain([Constraint::Fill(1)])
            .collect();
        let rows = layout.cells.into_iter().zip(&self.rows).map(|(row, p)| {
            let row = Row::new(row.into_iter().map(Cell::from));
            // A draft isn't ready for review yet
            if p.draft { row.dim() } else { row }
        });
        Table::new(rows, widths)
            .header(Row::new(layout.headers).bold())
            .column_spacing(layout.spacing)
            .row_highlight_style(
                Style::new()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )
    }

    /// Takes the steps in `FIT_STEPS` until the title has `TITLE_MIN` columns, or there are
    /// no more.
    fn fit(&self, now: Timestamp, width: u16) -> TableLayout {
        let mut fit = self.fit_start();
        let mut layout = self.layout(&fit, now);
        for step in FIT_STEPS {
            if layout.title_room(width) >= TITLE_MIN {
                break;
            }
            step(&mut fit);
            layout = self.layout(&fit, now);
        }
        layout
    }

    fn fit_start(&self) -> Fit {
        let hosts: HashSet<&str> = self.rows.iter().map(|p| p.host.as_str()).collect();
        Fit {
            // With one host, the column says nothing
            host: hosts.len() > 1,
            ..Fit::default()
        }
    }

    /// How many columns → can hide, as the title always shows.
    fn max_scroll(&self) -> usize {
        self.fit_start().scrolling(self.group == Group::Repo).len() - 1
    }

    fn scroll_columns(&mut self, by: isize) {
        if self.is_compact(self.table_area.width) {
            return;
        }
        self.scroll = self.scroll.saturating_add_signed(by).min(self.max_scroll());
    }

    fn layout(&self, fit: &Fit, now: Timestamp) -> TableLayout {
        let by_repo = self.group == Group::Repo;
        let owner = self.owner.as_deref();
        let scrolling = fit.scrolling(by_repo);
        let scroll = self.scroll.min(scrolling.len() - 1);
        let cols: Vec<Col> = FROZEN
            .into_iter()
            .chain(scrolling[scroll..].iter().copied())
            .collect();
        let signed_number_width = self
            .rows
            .iter()
            .filter_map(|p| p.lines)
            .map(|l| 1 + digits(l.added).max(digits(l.deleted)))
            .max()
            .unwrap_or(0);
        let mut lines_pad = (0, 0);
        let headers: Vec<String> = cols
            .iter()
            .enumerate()
            .map(|(i, c)| {
                // ‹ says columns are hidden to the left
                let header = if i == FROZEN.len() && scroll > 0 {
                    format!("‹ {}", c.header(by_repo))
                } else {
                    c.header(by_repo).to_owned()
                };
                if *c != Col::Lines {
                    return header;
                }
                // Where the / in the header is so we can put the space between the +/- numbers
                let slash = header.chars().count() - 2;
                let at = slash.max(signed_number_width);
                lines_pad = (at - slash, at - signed_number_width);
                format!("{}{header}", " ".repeat(lines_pad.0))
            })
            .collect();

        let mut cells: Vec<Vec<Line<'static>>> = Vec::with_capacity(self.rows.len());
        let mut last: Option<(&str, Option<&str>)> = None;
        for p in &self.rows {
            // Name each group once, so the blank cells under it show where it ends
            let group = if by_repo {
                (p.repo.as_str(), Some(p.host.as_str()))
            } else {
                (p.author.as_str(), None)
            };
            let label = if Some(group) == last {
                String::new()
            } else if by_repo {
                p.repo_without(owner).to_owned()
            } else {
                p.author.clone()
            };
            last = Some(group);

            let row = cols
                .iter()
                .map(|col| match col {
                    Col::Group => Line::raw(label.clone()),
                    Col::Host => Line::raw(p.host.clone()).dim(),
                    Col::Number if by_repo => Line::from(vec![
                        Span::styled(p.tree.clone(), Style::new().dim()),
                        Span::raw(format!("#{}", p.number)),
                    ]),
                    Col::Number => Line::raw(format!("{}#{}", p.repo_without(owner), p.number)),
                    Col::Status => {
                        let label = if fit.short_status {
                            p.status.short_label()
                        } else {
                            p.status.label()
                        };
                        Line::styled(label, Style::new().fg(p.status.color()))
                    }
                    // Blank when the last commit has no checks
                    Col::Ci => p.ci.map_or_else(Line::default, |ci| {
                        Line::styled(ci.label(), Style::new().fg(ci.color()))
                    }),
                    // The tree shows what the PR is stacked on, when it can
                    Col::Notes => Line::from(
                        p.notes()
                            .into_iter()
                            .filter(|note| !matches!(note, Note::On(_)) || p.tree.is_empty())
                            .enumerate()
                            .flat_map(|(i, note)| {
                                let gap = Span::raw(if i == 0 { "" } else { " " });
                                [gap, Span::styled(note.label(), note.style())]
                            })
                            .collect::<Vec<_>>(),
                    ),
                    Col::Author => Line::raw(p.author.clone()),
                    // Blank for none, so the PRs with comments stand out
                    Col::Comments => match p.comments {
                        0 => Line::default(),
                        n => Line::raw(n.to_string()).right_aligned(),
                    },
                    // Blank when the host doesn't say, as with tea
                    Col::Lines => p.lines.map_or_else(Line::default, |l| {
                        let added = format!("{:>signed_number_width$}", format!("+{}", l.added));
                        let deleted =
                            format!("{:<signed_number_width$}", format!("-{}", l.deleted));
                        Line::from(vec![
                            Span::raw(" ".repeat(lines_pad.1)),
                            Span::styled(added, Style::new().fg(Color::Green)),
                            Span::raw(" "),
                            Span::styled(deleted, Style::new().fg(Color::Red)),
                        ])
                    }),
                    Col::Updated => Line::raw(age(p.updated, now)),
                    // Like an unread email
                    Col::Title if p.new => Line::raw(p.title.clone()).bold(),
                    Col::Title => Line::raw(p.title.clone()),
                })
                .collect();
            cells.push(row);
        }

        // Each column but the title is as wide as its widest cell or header
        let widths = (0..cols.len() - 1)
            .map(|i| {
                let widest = cells.iter().map(|row| row[i].width()).max().unwrap_or(0);
                widest.max(Span::raw(headers[i].as_str()).width())
            })
            .collect();
        TableLayout {
            headers,
            cells,
            widths,
            spacing: fit.spacing,
        }
    }

    fn draw_toasts(&self, frame: &mut Frame, area: Rect) {
        // Newest at the bottom, stacked up from the bottom right corner
        let width = area.width.min(60);
        let inner = width.saturating_sub(4).max(1);
        let mut bottom = area.bottom();
        for toast in self.toasts.iter().rev() {
            let lines = wrap(&toast.message, inner);
            let height = (lines.len() as u16).min(10) + 2;
            if bottom < area.y + height {
                break;
            }
            let rect = Rect::new(area.right() - width, bottom - height, width, height);
            bottom -= height;
            let color = if toast.error {
                Color::Red
            } else {
                Color::Green
            };
            let block = Block::bordered()
                .border_style(Style::new().fg(color))
                .title(Span::styled(
                    format!(" {} ", toast.title),
                    Style::new().fg(color).bold(),
                ));
            frame.render_widget(Clear, rect);
            let text: Vec<Line> = lines.into_iter().map(Line::from).collect();
            frame.render_widget(
                Paragraph::new(text).block(block.padding(Padding::horizontal(1))),
                rect,
            );
        }
    }
}

impl View {
    fn scroll_by(&mut self, by: isize) {
        self.scroll = self.scroll.saturating_add_signed(by).min(self.max_scroll);
    }
}

/// Shorten a repository/tree prefix while always preserving the trailing PR number.
fn reference(prefix: &str, number: u64, width: usize) -> String {
    let suffix = format!("#{number}");
    let room = width.saturating_sub(suffix.len());
    if Span::raw(prefix).width() <= room {
        return format!("{prefix}{suffix}");
    }
    let mut short = String::new();
    for c in prefix.chars() {
        if Span::raw(format!("{short}{c}")).width() >= room {
            break;
        }
        short.push(c);
    }
    if room > 0 {
        short.push('…');
    }
    format!("{short}{suffix}")
}

fn since(t: Timestamp, now: Timestamp) -> String {
    let value = age(t, now);
    if value == "now" {
        "just now".into()
    } else {
        format!("{value} ago")
    }
}

/// As many footer keys as fit in `width`, then the ones it always shows.
fn footer_keys(width: u16) -> Line<'static> {
    // manage::keys draws each as " key " then " label  "
    let size =
        |(key, label): &(&str, &str)| Span::raw(*key).width() + Span::raw(*label).width() + 5;
    let mut room = usize::from(width).saturating_sub(FOOTER_END.iter().map(size).sum());
    let mut shown: Vec<(&str, &str)> = FOOTER
        .iter()
        .take_while(|k| {
            let fits = size(k) <= room;
            room = room.saturating_sub(size(k));
            fits
        })
        .copied()
        .collect();
    shown.extend(FOOTER_END);
    manage::keys(&shown)
}

/// The question `confirm_quit` asks before q quits.
fn draw_confirm_quit(frame: &mut Frame, area: Rect) {
    let lines = vec![
        Line::raw("Are you sure you want to quit?"),
        Line::raw(""),
        manage::keys(&[("enter", "Quit"), ("esc", "Cancel")]),
    ];
    let width = lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 4;
    let rect = manage::popup(area, width, lines.len() as u16 + 2);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).centered().block(
            Block::bordered()
                .title(" Quit ".bold())
                .padding(Padding::horizontal(1)),
        ),
        rect,
    );
}

fn draw_help(frame: &mut Frame, area: Rect, scroll: &mut usize) {
    let key_width = HELP
        .iter()
        .map(|(k, _)| Span::raw(*k).width())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<Line> = HELP
        .iter()
        .map(|(key, what)| {
            Line::from(vec![
                Span::styled(format!("{key:<key_width$}  "), Style::new().bold()),
                Span::raw(*what),
            ])
        })
        .collect();
    lines.push(Line::raw(""));
    // Inside the borders and the padding
    let width = 100.min(area.width);
    let notes = wrap(NOTES_HELP, width.saturating_sub(4).max(1));
    lines.extend(notes.into_iter().map(|line| Line::from(line).dim()));
    lines.push(Line::from("Any other key closes this.").dim());
    let rect = manage::popup(area, width, lines.len() as u16 + 2);
    *scroll = (*scroll).min(
        lines
            .len()
            .saturating_sub(usize::from(rect.height.saturating_sub(2))),
    );
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .scroll(((*scroll).min(usize::from(u16::MAX)) as u16, 0))
            .block(
                Block::bordered()
                    .title(" Keys ".bold())
                    .title_bottom(" ↑↓ / PgUp PgDn scroll · any other key closes ")
                    .padding(Padding::horizontal(1)),
            ),
        rect,
    );
}

/// Says why the browser must not open `url`, a page of the PR at `pr_url`. Only web pages on the
/// PR's own host open: https, or http when the PR's URL is http too, as a local Gitea's can be.
/// Any other link, such as `file:`, `javascript:` or an app's link, could start a program.
fn safe_url(url: &str, pr_url: &str) -> Result<(), String> {
    let (scheme, host) = web_parts(url, "It")?;
    let (pr_scheme, pr_host) = web_parts(pr_url, "The PR's URL")?;
    if scheme == "http" && pr_scheme != "http" {
        return Err("It uses http, but the PR uses https".into());
    }
    if host != pr_host {
        return Err(format!("It is on {host}, not on the PR's host {pr_host}"));
    }
    Ok(())
}

/// The scheme and the host of a web link, with any port, in lower case. `what` names the link
/// in the error.
fn web_parts(url: &str, what: &str) -> Result<(String, String), String> {
    // A browser reads these in ways that can hide the real host
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return Err(format!(
            "{what} has a space, a control character or a backslash"
        ));
    }
    let Some((scheme, rest)) = url.split_once(':') else {
        return Err(format!("{what} has no scheme, such as https:"));
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err(format!(
            "{what} is a {scheme}: link, and only https and http links open"
        ));
    }
    let host = rest
        .strip_prefix("//")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .unwrap_or_default();
    if host.is_empty() {
        return Err(format!("{what} has no host"));
    }
    if host.contains('@') {
        return Err(format!("{what} has a user name before its host"));
    }
    Ok((scheme, host.to_ascii_lowercase()))
}

/// How many digits `n` has.
fn digits(n: u64) -> usize {
    n.checked_ilog10().map_or(1, |d| d as usize + 1)
}

/// `path` with the home folder as `~`.
fn tilde(path: &str) -> String {
    match std::env::home_dir().map(|h| h.display().to_string()) {
        Some(home) if !home.is_empty() && path.starts_with(&home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_owned(),
    }
}

/// Word-wraps `text` to `width` columns, and splits words that are too long.
pub(crate) fn wrap(text: &str, width: u16) -> Vec<String> {
    let width = usize::from(width);
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            let mut word = word.to_owned();
            loop {
                let used = Span::raw(line.as_str()).width();
                let needed = Span::raw(word.as_str()).width() + usize::from(used > 0);
                if used + needed <= width {
                    if used > 0 {
                        line.push(' ');
                    }
                    line.push_str(&word);
                    break;
                }
                if used > 0 {
                    lines.push(std::mem::take(&mut line));
                    continue;
                }
                // The word alone is wider than the line
                let split = word
                    .char_indices()
                    .nth(width)
                    .map_or(word.len(), |(i, _)| i);
                lines.push(word[..split].to_owned());
                word = word[split..].to_owned();
                if word.is_empty() {
                    break;
                }
            }
        }
        lines.push(line);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Removes terminal escape codes and other control characters, which would break the layout.
pub(crate) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // A CSI sequence ends at its first byte in @..~
                if chars.next_if_eq(&'[').is_some() {
                    while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
                }
            }
            '\n' => out.push('\n'),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr::tests::pr;
    use crate::pr::{Ci, Lines};

    fn github() -> Source {
        Source::github("org:acme", None, None)
    }

    fn forgejo() -> Source {
        Source::forgejo("Forgejo", None, None)
    }

    /// An app with these sources, whose changes last until the test ends.
    fn app(group: Group, sources: Vec<Source>) -> (App, Receiver<Msg>) {
        let (tx, rx) = mpsc::channel();
        let options = Options {
            filter: Filter::default(),
            group,
            interval: Duration::from_secs(60),
            notify: false,
            writes: false,
            confirm_quit: false,
        };
        let mut app = App::new(options, sources, Origin::Flags, Seen::memory(), tx);
        app.load = |_| Ok(Vec::new());
        app.logins = || vec!["home".into()];
        // Never the real keychain
        app.keychain = Arc::new(token::tests::Fake::default());
        app.browse = |_| panic!("a test opened the browser");
        (app, rx)
    }

    fn selected_number(app: &App) -> Option<u64> {
        app.selected().map(|p| p.number)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn help_can_scroll_to_the_last_shortcuts_on_a_short_terminal() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.on_key(key(KeyCode::Char('?')));
        screen(&mut app, 80, 16);
        app.on_key(key(KeyCode::End));
        assert!(screen(&mut app, 80, 16).join("\n").contains("Notes: new"));
        app.on_key(key(KeyCode::Home));
        assert!(
            screen(&mut app, 80, 16)
                .join("\n")
                .contains("Search and run an action")
        );
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Table));
    }

    #[test]
    fn compact_rows_group_labels_and_keep_routine_states_quiet() {
        let (mut app, _rx) = app(Group::User, vec![github()]);
        let mut prs: Vec<_> = (1..=2)
            .map(|n| pr("GitHub", "collaboration-engine", n, "amy", Status::Approved))
            .collect();
        for p in &mut prs {
            p.ci = Some(Ci::Passed);
            p.title = format!("Title {}", p.number);
        }
        app.loaded(0, Ok(prs.clone()));
        for p in &prs {
            app.seen.unmark(p);
        }
        app.show();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 10)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..100).map(|x| buffer[(x, 3)].symbol()).collect();
        assert!(row.starts_with("    "), "{row}"); // author is only on the first row
        assert!(row.contains("#2"), "{row}");
        assert!(!row.contains("[new]"));
        let title = row[..row.find("Title 2").unwrap()].chars().count() as u16;
        assert!(!buffer[(title, 3)].modifier.contains(Modifier::BOLD));
        let approved = row[..row.find("approved").unwrap()].chars().count() as u16;
        assert_eq!(buffer[(approved, 3)].fg, Color::Green);
        assert!(buffer[(approved, 3)].modifier.contains(Modifier::DIM));
        let passed = row[..row.find("passed").unwrap()].chars().count() as u16;
        assert_eq!(buffer[(passed, 3)].fg, Color::Reset);
        assert!(buffer[(passed, 3)].modifier.contains(Modifier::DIM));
        for prefix in ["collaboration-engine", "工程平台工程平台"] {
            let label = reference(prefix, 12345, 14);
            assert!(label.ends_with("#12345"));
            assert!(Span::raw(label).width() <= 14);
        }
        assert_eq!(reference("app", 7, 10), "app#7");
    }

    #[test]
    fn compact_view_prioritises_titles_and_full_view_is_still_available() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        let mut p = pr("GitHub", "billing", 42, "amy", Status::Changes);
        p.title = "Fix the login page".into();
        app.loaded(0, Ok(vec![p]));
        assert_eq!(app.compact, None);
        let compact = screen(&mut app, 80, 8).join("\n");
        assert!(compact.contains("Fix the login page"));
        assert!(compact.contains("Review"));
        assert!(!compact.contains("Comments"));
        app.on_key(key(KeyCode::Char('t')));
        let full = screen(&mut app, 80, 8).join("\n");
        assert!(full.contains("Comments"));
        app.on_key(key(KeyCode::Right));
        assert_eq!(app.scroll, 1);
        screen(&mut app, 160, 8);
        assert!(!app.is_compact(80)); // explicit choice survives a resize
        app.on_key(key(KeyCode::Char('t')));
        assert_eq!(app.scroll, 0);
        assert!(app.is_compact(160));
    }

    #[test]
    fn filters_show_unique_totals_and_reset_together() {
        let (mut app, _rx) = app(Group::Repo, vec![github(), forgejo()]);
        let mut p = pr("GitHub", "app", 1, "amy", Status::Needs);
        p.requested = true;
        p.mine = true;
        app.loaded(
            0,
            Ok(vec![
                p.clone(),
                pr("GitHub", "app", 2, "bao", Status::Approved),
            ]),
        );
        app.loaded(1, Ok(vec![p])); // same PR in two sources counts once
        app.filter.mine = true;
        app.filter.for_you = true;
        app.filter.text = "app".into();
        app.show();
        let text = screen(&mut app, 100, 10).join("\n");
        assert!(text.contains("1 of 2 PRs"), "{text}");
        assert!(text.contains("[mine] [for you]"));
        assert!(text.contains("X reset all"));
        app.on_key(key(KeyCode::Char('X')));
        assert_eq!(app.filter, Filter::default());
        assert_eq!(app.rows.len(), 2);
        assert!(app.filter_lines(80).is_empty());
    }

    #[test]
    fn palette_runs_the_same_actions_as_shortcuts_and_can_be_cancelled() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        let run = |app: &mut App, query: &str| {
            app.on_key(key(KeyCode::Char(':')));
            for c in query.chars() {
                app.on_key(key(KeyCode::Char(c)));
            }
            app.on_key(key(KeyCode::Enter));
        };
        run(&mut app, "full table");
        assert_eq!(app.compact, Some(false));
        run(&mut app, "failing CI filter");
        assert!(app.filter.failing);
        run(&mut app, "group author");
        assert_eq!(app.group, Group::User);
        run(&mut app, "reset filters");
        assert_eq!(app.filter, Filter::default());
        app.on_key(key(KeyCode::Char(':')));
        app.on_key(key(KeyCode::Char('q')));
        assert!(!app.quit);
        assert!(screen(&mut app, 80, 12).join("\n").contains("Actions"));
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Table));
    }

    #[test]
    fn failed_sources_stay_visible_during_retries_and_recover_independently() {
        let (mut app, rx) = app(Group::Repo, vec![github(), forgejo()]);
        app.loaded(0, Ok(vec![pr("GitHub", "app", 1, "amy", Status::Needs)]));
        app.feeds[0].last_success = Some(Timestamp::now() - jiff::SignedDuration::from_mins(8));
        app.loaded(0, Err("HTTP 401: bad credentials".into()));
        app.toasts.clear(); // warning must survive after a toast disappears
        let text = screen(&mut app, 110, 12).join("\n");
        assert!(
            text.contains("GitHub: refresh failed · last success 8m ago"),
            "{text}"
        );
        assert_eq!(app.rows.len(), 1); // stale PRs remain usable
        app.feeds[1].state = State::Loading;
        app.on_key(key(KeyCode::Char('R'))); // works even with another source in flight
        assert_eq!(app.feeds[0].state, State::Loading);
        assert!(
            screen(&mut app, 110, 12)
                .join("\n")
                .contains("GitHub: retrying")
        );
        assert!(
            app.source_rows()[0]
                .error
                .as_deref()
                .unwrap()
                .contains("401")
        );
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Msg::Loaded(id, result) => app.loaded(id, result),
            _ => panic!("expected the retried source"),
        }
        assert!(app.feeds[0].error.is_none());
        assert!(app.feeds[0].last_success.is_some());
        assert!(app.health_lines(110).is_empty());
        assert_eq!(app.feeds[1].state, State::Loading);
    }

    #[test]
    fn empty_states_explain_loading_filtering_success_and_failure() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        assert_eq!(app.empty_message().0, "Loading pull requests…");
        app.loaded(0, Ok(vec![]));
        assert_eq!(app.empty_message().0, "No open pull requests");
        app.loaded(0, Ok(vec![pr("GitHub", "app", 1, "amy", Status::Needs)]));
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.empty_message().0, "Filters hide every PR");
        assert!(
            screen(&mut app, 80, 10)
                .join("\n")
                .contains("Press X to reset")
        );
        app.loaded(0, Err("offline".into()));
        app.toasts.clear();
        assert_eq!(app.empty_message().0, "All sources failed");
        assert!(
            screen(&mut app, 80, 10)
                .join("\n")
                .contains("Press R to retry")
        );
    }

    #[test]
    fn split_preview_tracks_selection_focus_and_terminal_size() {
        let (mut app, rx) = app(Group::Repo, vec![github()]);
        app.load_preview = |_, p| {
            Ok(Preview {
                body: format!("About #{}\n{}", p.number, "Long description.\n".repeat(40)),
                ..Preview::default()
            })
        };
        app.loaded(
            0,
            Ok(vec![
                pr("GitHub", "app", 1, "amy", Status::Needs),
                pr("GitHub", "app", 2, "amy", Status::Needs),
            ]),
        );
        let answer = |app: &mut App| match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Msg::Previewed(url, result) => app.previewed(url, result),
            _ => panic!("expected preview"),
        };
        app.on_key(key(KeyCode::Char('p')));
        answer(&mut app);
        let text = screen(&mut app, 160, 20).join("\n");
        assert!(app.split_preview);
        assert!(text.contains("About #1"));
        assert!(text.contains("list focused"));
        assert_eq!(app.table_area.width, 80);
        app.on_key(key(KeyCode::Down));
        answer(&mut app);
        assert_eq!(selected_number(&app), Some(2));
        assert!(screen(&mut app, 160, 20).join("\n").contains("About #2"));
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Down));
        assert!(matches!(&app.mode, Mode::Preview(v) if !v.list_focus && v.scroll == 1));
        app.on_key(key(KeyCode::Left)); // browse from details without stealing focus
        answer(&mut app);
        assert!(matches!(&app.mode, Mode::Preview(v) if !v.list_focus && v.pr.number == 1));
        app.on_key(key(KeyCode::Char('F')));
        screen(&mut app, 160, 20);
        assert!(!app.split_preview);
        app.on_key(key(KeyCode::Char('F')));
        screen(&mut app, 80, 20);
        assert!(!app.split_preview);
        screen(&mut app, 160, 20);
        assert!(app.split_preview);
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: app.table_area.y + 2,
            modifiers: KeyModifiers::NONE,
        };
        app.on_event(Event::Mouse(click));
        answer(&mut app);
        assert!(matches!(&app.mode, Mode::Preview(v) if v.pr.number == 2 && v.list_focus));
        app.on_event(Event::Mouse(click)); // selecting the same row must not open a browser
        screen(&mut app, 160, 20);
        app.on_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: app.preview_area.x + 2,
            row: app.preview_area.y + 3,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(&app.mode, Mode::Preview(v) if !v.list_focus && v.scroll > 0));
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Table));
    }

    #[test]
    fn split_preview_can_scan_unread_prs_without_skipping_the_next_one() {
        let (mut app, rx) = app(Group::Repo, vec![github()]);
        app.load_preview = |_, _| Ok(Preview::default());
        app.loaded(
            0,
            Ok((1..=3)
                .map(|n| pr("GitHub", "app", n, "amy", Status::Needs))
                .collect()),
        );
        let prs = app.rows.clone();
        for p in prs {
            app.seen.unmark(&p);
        }
        app.filter.new = true;
        app.show();
        app.on_key(key(KeyCode::Char('p'))); // #1 leaves the unread list
        screen(&mut app, 160, 20);
        assert_eq!(selected_number(&app), Some(2));
        app.on_key(key(KeyCode::Down));
        assert!(matches!(&app.mode, Mode::Preview(v) if v.pr.number == 2));
        // Replies for both PRs may arrive in either order; neither can replace the other.
        for _ in 0..2 {
            if let Msg::Previewed(url, result) = rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                app.previewed(url, result);
            }
        }
        assert!(matches!(&app.mode, Mode::Preview(v) if v.pr.number == 2 && !v.loading));
    }

    #[test]
    fn new_panels_fit_small_terminals_without_panicking() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.loaded(0, Ok(vec![]));
        app.on_key(key(KeyCode::Char(':')));
        for (width, height) in [(1, 1), (20, 5), (40, 8), (80, 24)] {
            screen(&mut app, width, height);
        }
        app.on_key(key(KeyCode::Esc));
        app.filter.mine = true;
        app.filter.text = "a long query that wraps on narrow terminals".into();
        app.loaded(0, Err("offline".into()));
        app.toasts.clear();
        for (width, height) in [(1, 1), (20, 5), (40, 8)] {
            screen(&mut app, width, height);
        }
    }

    #[test]
    fn cursor_keeps_its_row_until_every_source_loads_then_follows_the_pr() {
        let (mut app, _rx) = app(Group::Repo, vec![github(), forgejo()]);
        app.feeds.iter_mut().for_each(|f| f.state = State::Loading);
        app.loaded(
            0,
            Ok(vec![
                pr("GitHub", "b", 1, "x", Status::Needs),
                pr("GitHub", "b", 2, "x", Status::Needs),
            ]),
        );
        app.move_cursor(1);
        assert_eq!(selected_number(&app), Some(2));

        // Forgejo's PR sorts above, so the row stays and the PR under it changes
        app.loaded(1, Ok(vec![pr("Forgejo", "a", 7, "x", Status::Needs)]));
        assert_eq!(app.table.selected(), Some(1));
        assert!(app.follow);

        // Now the cursor follows the PR when a filter moves the rows
        app.toggle_status(Status::Needs);
        app.feeds[1]
            .prs
            .push(pr("Forgejo", "a", 3, "x", Status::Needs));
        app.show();
        assert_eq!(selected_number(&app), Some(1));
        assert_eq!(app.table.selected(), Some(2));
    }

    #[test]
    fn a_pr_is_new_after_the_first_load_until_you_see_it() {
        let (mut app, _rx) = app(Group::Repo, vec![github(), forgejo()]);
        let first = pr("GitHub", "a", 1, "x", Status::Needs);
        app.loaded(0, Ok(vec![first.clone()]));
        app.loaded(1, Ok(vec![pr("Forgejo", "b", 9, "x", Status::Needs)]));
        assert!(app.rows.iter().all(|p| !p.new), "the first loads are seen");

        // A PR that opened since, and one that changed since
        let mut changed = first.clone();
        changed.updated += jiff::SignedDuration::from_mins(5);
        let opened = pr("GitHub", "a", 2, "x", Status::Needs);
        app.loaded(0, Ok(vec![changed, opened]));
        let new: Vec<u64> = app
            .rows
            .iter()
            .filter(|p| p.new)
            .map(|p| p.number)
            .collect();
        assert_eq!(new, [1, 2]);
        assert!(app.subtitle().starts_with("3 PRs, 2 new · "));
        assert_eq!(app.rows[0].notes()[0], Note::New);

        // u shows only those, and seeing one takes it out
        app.on_key(key(KeyCode::Char('u')));
        assert_eq!(app.rows.len(), 2);
        app.see(false);
        assert_eq!(app.rows.len(), 1);
        assert_eq!(selected_number(&app), Some(2));

        // space marks it as seen, and as new again
        app.on_key(key(KeyCode::Char('u')));
        app.on_key(key(KeyCode::Char(' ')));
        assert!(!app.rows.iter().any(|p| p.number == 2 && p.new));
        app.on_key(key(KeyCode::Char(' ')));
        assert!(app.rows.iter().any(|p| p.number == 2 && p.new));
    }

    #[test]
    fn a_new_source_starts_with_its_prs_seen() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.loaded(0, Ok(vec![pr("GitHub", "a", 1, "x", Status::Needs)]));
        app.change(Change::Add(forgejo())).unwrap();
        app.loaded(1, Ok(vec![pr("Forgejo", "b", 9, "x", Status::Needs)]));
        assert!(app.rows.iter().all(|p| !p.new));
        app.loaded(1, Ok(vec![pr("Forgejo", "b", 10, "x", Status::Needs)]));
        assert!(app.rows.iter().any(|p| p.number == 10 && p.new));
    }

    #[test]
    fn p_previews_the_pr_and_the_arrows_move_to_the_next() {
        let (mut app, rx) = app(Group::Repo, vec![github()]);
        app.load_preview = |_, p| {
            Ok(Preview {
                body: format!("About #{}", p.number),
                ..Preview::default()
            })
        };
        app.loaded(
            0,
            Ok(vec![
                pr("GitHub", "a", 1, "x", Status::Needs),
                pr("GitHub", "a", 2, "x", Status::Needs),
            ]),
        );
        let answer = |app: &mut App| match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Msg::Previewed(url, result) => app.previewed(url, result),
            _ => panic!("expected a preview"),
        };
        let text = |app: &mut App| screen(app, 80, 20).join("\n");

        app.on_key(key(KeyCode::Char('p')));
        assert!(text(&mut app).contains("Loading…"));
        answer(&mut app);
        let shown = text(&mut app);
        assert!(shown.contains(" acme/a #1 "), "{shown}");
        assert!(shown.contains("About #1"), "{shown}");
        assert!(shown.contains(" esc  Close"), "{shown}");

        app.on_key(key(KeyCode::Right));
        answer(&mut app);
        assert!(text(&mut app).contains("About #2"));
        assert_eq!(selected_number(&app), Some(2));

        // esc closes it, and p shows the last preview at once while it loads again
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Table));
        app.move_cursor(-1);
        app.on_key(key(KeyCode::Char('p')));
        let shown = text(&mut app);
        assert!(
            shown.contains("About #1") && shown.contains("loading…"),
            "{shown}"
        );
        answer(&mut app);
        assert!(!text(&mut app).contains("loading…"));
    }

    /// Handles the next message from a background load or save.
    fn answer(app: &mut App, rx: &Receiver<Msg>) {
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Msg::Loaded(id, result) => app.loaded(id, result),
            Msg::Previewed(url, result) => app.previewed(url, result),
            Msg::ReviewersLoaded(url, result) => app.reviewers_loaded(url, result),
            Msg::ReviewersSaved(url, result) => app.reviewers_saved(url, result),
            Msg::Input(_) => panic!("no input in tests"),
        }
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    }

    fn reviewers_app() -> (App, Receiver<Msg>) {
        let (mut app, rx) = app(Group::Repo, vec![github()]);
        app.writes = true;
        app.load_reviewers = |_, _, known| {
            Ok(Reviewers {
                requested: vec!["chidi".into()],
                people: known.to_vec(),
                verdicts: HashMap::new(),
            })
        };
        app.loaded(
            0,
            Ok(vec![
                pr("GitHub", "a", 1, "amy", Status::Needs),
                pr("GitHub", "a", 2, "bao", Status::Needs),
            ]),
        );
        (app, rx)
    }

    #[test]
    fn v_asks_for_a_review_and_loads_the_source_again() {
        let (mut app, rx) = reviewers_app();
        app.save_reviewers = |_, _, change| {
            assert_eq!(change.add, ["bao"]);
            Ok(())
        };
        app.on_key(key(KeyCode::Char('v')));
        assert!(screen(&mut app, 80, 24).join("\n").contains("Loading…"));
        answer(&mut app, &rx);
        let shown = screen(&mut app, 80, 24).join("\n");
        assert!(shown.contains(" Reviewers of acme/a #1 "), "{shown}");
        assert!(shown.contains("│ ✓ chidi  asked"), "{shown}");

        type_text(&mut app, "ba");
        app.on_key(key(KeyCode::Enter));
        assert!(screen(&mut app, 80, 24).join("\n").contains("Saving…"));
        answer(&mut app, &rx);
        assert!(matches!(app.mode, Mode::Table));
        assert_eq!(app.toasts[0].title, "Reviewers of acme/a #1");
        assert_eq!(app.toasts[0].message, "Asked bao");
        assert_eq!(app.feeds[0].state, State::Loading);
    }

    #[test]
    fn a_failed_save_shows_why_and_keeps_the_panel() {
        let (mut app, rx) = reviewers_app();
        app.save_reviewers =
            |_, _, _| anyhow::bail!("Reviews may only be requested from collaborators");
        app.on_key(key(KeyCode::Char('v')));
        answer(&mut app, &rx);
        type_text(&mut app, "zed");
        let shown = screen(&mut app, 80, 24).join("\n");
        assert!(shown.contains("  zed (as typed)"), "{shown}");
        app.on_key(key(KeyCode::Enter));
        answer(&mut app, &rx);
        let shown = screen(&mut app, 80, 24).join("\n");
        assert!(matches!(app.mode, Mode::Reviewers(_)));
        assert!(
            shown.contains("Reviews may only be requested from"),
            "{shown}"
        );
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Table));
    }

    #[test]
    fn v_with_writes_off_shows_who_reviews_but_saves_nothing() {
        let (mut app, rx) = reviewers_app();
        app.writes = false;
        app.save_reviewers = |_, _, _| panic!("writes are off");
        assert!(!app.subtitle().contains("writes on"));
        app.on_key(key(KeyCode::Char('v')));
        answer(&mut app, &rx);
        let shown = screen(&mut app, 80, 24).join("\n");
        assert!(shown.contains("│ ✓ chidi  asked"), "{shown}");
        assert!(shown.contains("Writes are off"), "{shown}");
        type_text(&mut app, "ba");
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.mode, Mode::Reviewers(_)));
        assert!(rx.try_recv().is_err(), "nothing saves");

        app.writes = true;
        assert!(app.subtitle().contains(" · writes on"));
    }

    thread_local! {
        static SENT: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    #[test]
    fn a_reload_notifies_what_changed_once_per_pr() {
        let (mut app, _rx) = app(Group::Repo, vec![github(), forgejo()]);
        app.notifications = true;
        app.notifier = |n| SENT.with(|s| s.borrow_mut().push(n.title.clone()));
        // The first loads say nothing, and the second source finds the same PR
        let mine = pr("GitHub", "a", 1, "me", Status::Needs);
        app.loaded(0, Ok(vec![mine.clone()]));
        app.loaded(1, Ok(vec![mine.clone()]));
        let mut approved = mine.clone();
        approved.status = Status::Approved;
        app.loaded(0, Ok(vec![approved.clone()]));
        app.loaded(1, Ok(vec![approved]));
        SENT.with(|s| assert_eq!(*s.borrow(), ["Approved"]));
    }

    #[test]
    fn b_turns_notifications_on_and_off() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.notifier = |n| SENT.with(|s| s.borrow_mut().push(n.body.clone()));
        assert!(!app.notifications, "off unless something turns them on");
        app.on_key(key(KeyCode::Char('b')));
        assert!(app.notifications);
        assert!(app.subtitle().contains(" · notifications on"));
        assert_eq!(app.toasts[0].title, "Notifications on");
        assert_eq!(
            app.toasts[0].message,
            "Until you quit, as the sources come from the flags"
        );
        // Turning them on sends one, to show they work
        SENT.with(|s| assert_eq!(*s.borrow(), ["Notifications are on"]));

        app.on_key(key(KeyCode::Char('b')));
        assert!(!app.notifications);
        assert!(!app.subtitle().contains("notifications"));
        assert_eq!(app.toasts[1].title, "Notifications off");
        SENT.with(|s| assert_eq!(s.borrow().len(), 1));
    }

    #[test]
    fn a_failed_source_keeps_its_last_list() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.feeds[0].prs = vec![pr("GitHub", "a", 1, "x", Status::Needs)];
        app.feeds[0].state = State::Loading;
        app.loaded(0, Err("HTTP 502".into()));
        assert_eq!(app.rows.len(), 1);
        assert_eq!(app.toasts.len(), 1);
        assert_eq!(app.toasts[0].title, "GitHub failed");
        assert_eq!(app.feeds[0].state, State::Failed("HTTP 502".into()));
        assert!(app.updated.is_some());
    }

    #[test]
    fn a_load_for_a_source_that_changed_is_dropped() {
        let (mut app, _rx) = app(Group::Repo, vec![github(), forgejo()]);
        app.change(Change::Update(0, Source::github("org:other", None, None)))
            .unwrap();
        // 0 was the id before the change
        app.loaded(0, Ok(vec![pr("GitHub", "a", 1, "x", Status::Needs)]));
        assert!(app.rows.is_empty());
        assert_eq!(app.feeds[0].state, State::Loading);
    }

    #[test]
    fn subtitle_lists_the_filters_and_the_load_state() {
        let (mut app, _rx) = app(Group::User, vec![github(), forgejo()]);
        app.filter.mine = true;
        app.filter.status = Some(Status::Approved);
        app.feeds.iter_mut().for_each(|f| f.state = State::Loading);
        assert_eq!(
            app.subtitle(),
            "0 of 0 PRs · by user · loading Forgejo and GitHub…"
        );
    }

    #[test]
    fn group_labels_show_once_per_group_and_leave_out_a_shared_owner() {
        let (mut app, _rx) = app(Group::Repo, vec![github(), forgejo()]);
        app.feeds[0].prs = vec![
            pr("GitHub", "a", 1, "x", Status::Needs),
            pr("GitHub", "a", 2, "x", Status::Needs),
            pr("GitHub", "b", 1, "x", Status::Needs),
        ];
        app.feeds[1].prs = vec![pr("Forgejo", "a", 1, "x", Status::Needs)];
        app.show();
        let first_column = |lines: &[String]| -> Vec<String> {
            lines[2..6]
                .iter()
                .map(|l| l.split("  ").next().unwrap().trim().to_owned())
                .collect()
        };
        // Forgejo's a and GitHub's a are separate groups
        let lines = screen(&mut app, 120, 8);
        assert_eq!(first_column(&lines), ["a", "a", "", "b"]);
        // Two hosts, so the Host column shows
        assert!(lines[1].starts_with("Repo  #   Host     Status"));

        // With a second owner, every repo shows its owner
        app.feeds[1].prs[0].repo = "other/a".into();
        app.show();
        assert_eq!(
            first_column(&screen(&mut app, 120, 8)),
            ["acme/a", "", "acme/b", "other/a"]
        );
    }

    #[test]
    fn a_source_that_uses_gh_or_tea_gets_a_toast_at_the_start() {
        let (mut with_gh, _rx) = app(Group::Repo, vec![github()]);
        with_gh.warn_deprecated();
        let toast = &with_gh.toasts[0];
        assert_eq!(toast.title, "gh and tea logins are deprecated");
        assert_eq!(
            toast.message,
            "GitHub uses gh's login. That is deprecated, and a later version will remove it. To \
             give a source a token: s, then e, and pick token for Auth."
        );
        assert!(toast.until > Instant::now() + ERROR_TIMEOUT);

        let token = github().with_token(crate::config::Token::default());
        let (mut with_token, _rx) = app(Group::Repo, vec![token]);
        with_token.warn_deprecated();
        assert!(with_token.toasts.is_empty());
    }

    #[test]
    fn the_sources_panel_adds_edits_and_deletes() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.feeds[0].state = State::Failed("HTTP 401: Bad credentials\nTry gh auth login".into());
        app.on_key(key(KeyCode::Char('s')));
        let lines = screen(&mut app, 100, 16);
        let shows = |text: &str| lines.iter().any(|l| l.contains(text));
        assert!(shows("github.com: org:acme"));
        assert!(shows("changes last until you quit"));
        // Only the first line of the error fits
        assert!(shows("GitHub failed: HTTP 401: Bad credentials "));

        // gh's login has all its rights, and the panel says so, and that it is deprecated
        assert!(shows("GitHub uses gh's login, with all its rights"));
        assert!(shows(
            "This is deprecated. To give it a token, press e and pick token for Auth."
        ));

        // Add a Forgejo source with a token, which goes in the keychain
        let keychain = Arc::new(token::tests::Fake::default());
        app.keychain = keychain.clone();
        let stored = || keychain.0.lock().unwrap().clone();
        app.on_key(key(KeyCode::Char('a')));
        app.on_key(key(KeyCode::Right));
        for _ in 0..3 {
            app.on_key(key(KeyCode::Tab));
        }
        type_text(&mut app, "https://git.example.com");
        for _ in 0..2 {
            app.on_key(key(KeyCode::Tab));
        }
        type_text(&mut app, "tok");
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(&app.mode, Mode::Sources(list) if list.cursor == 1));
        let added = Source::forgejo_api("https://git.example.com", None, None);
        assert_eq!(app.feeds[1].source, added);
        assert_eq!(app.feeds[1].state, State::Loading);
        let account = |name: &str| format!("forgejo:git.example.com:{name}");
        assert_eq!(
            stored(),
            HashMap::from([(account("git.example.com"), "tok".to_owned())])
        );
        let lines = screen(&mut app, 100, 16);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("git.example.com") && l.contains(" token  loading…")),
            "{lines:?}"
        );

        // Rename it, and its token moves with it
        app.on_key(key(KeyCode::Char('e')));
        type_text(&mut app, "Home");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.feeds[1].source.name(), "Home");
        assert_eq!(
            stored(),
            HashMap::from([(account("Home"), "tok".to_owned())])
        );

        // Delete the first one; d asks first, and another key keeps it
        app.on_key(key(KeyCode::Up));
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('n')));
        assert_eq!(app.feeds.len(), 2);
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.feeds.len(), 1);
        assert_eq!(app.feeds[0].source.name(), "Home");

        // The last one stays
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.feeds.len(), 1);
        assert!(matches!(&app.mode, Mode::Sources(list) if list.message.is_some()));

        // Deleting a source with a token asks about the token too
        app.change(Change::Add(github())).unwrap();
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.feeds.len(), 1);
        let lines = screen(&mut app, 100, 16);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Delete the token of Home from the keychain too?")),
            "{lines:?}"
        );
        app.on_key(key(KeyCode::Char('y')));
        assert!(stored().is_empty());
        assert!(matches!(&app.mode, Mode::Sources(list)
            if list.message.as_deref() == Some("Deleted the token of Home from the keychain")));

        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Table));
    }

    thread_local! {
        static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    #[test]
    fn ctrl_o_in_the_form_opens_the_token_page_and_keeps_the_form() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.browse = |url| {
            OPENED.with(|o| o.borrow_mut().push(url.into()));
            Ok(())
        };
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Char('a')));
        app.on_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::Form(_)));
        OPENED.with(|o| {
            let opened = o.borrow();
            assert_eq!(opened.len(), 1);
            assert!(
                opened[0].starts_with("https://github.com/settings/personal-access-tokens/new?")
            );
        });

        // A browser that fails says so in the form
        app.browse = |_| Err("open: not found".into());
        app.on_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        let Mode::Form(form) = &app.mode else {
            panic!("expected the form");
        };
        assert!(
            form.error
                .as_deref()
                .unwrap()
                .ends_with(": open: not found")
        );
    }

    #[test]
    fn wrap_breaks_on_words_and_splits_long_ones() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("a\nb", 10), ["a", "b"]);
        assert_eq!(wrap("", 10), [""]);
    }

    #[test]
    fn clean_removes_escape_codes() {
        assert_eq!(clean("\x1b[1mbold\x1b[0m\tx\r\ny"), "bold x\ny");
    }

    #[test]
    fn base64_matches_the_rfc_examples() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn only_web_pages_on_the_prs_host_open() {
        let pr_url = "https://git.example.com/acme/app/pulls/1";
        let check = |url| safe_url(url, pr_url);
        assert_eq!(check(pr_url), Ok(()));
        assert_eq!(check("HTTPS://Git.Example.com/acme/app/pulls/1"), Ok(()));
        let only_web =
            |scheme| format!("It is a {scheme}: link, and only https and http links open");
        for (url, why) in [
            ("file:///etc/passwd", only_web("file")),
            ("javascript:alert(1)", only_web("javascript")),
            ("vscode://file/etc/passwd", only_web("vscode")),
            (
                "https://ci.example.org/acme/app",
                "It is on ci.example.org, not on the PR's host git.example.com".into(),
            ),
            (
                "http://git.example.com/acme/app/pulls/1",
                "It uses http, but the PR uses https".into(),
            ),
            (
                "https://git.example.com@ci.example.org/",
                "It has a user name before its host".into(),
            ),
            // A browser reads the backslash as a slash, so the host is ci.example.org
            (
                "https://ci.example.org\\@git.example.com/",
                "It has a space, a control character or a backslash".into(),
            ),
            ("https:git.example.com/acme", "It has no host".into()),
            (
                "git.example.com/acme",
                "It has no scheme, such as https:".into(),
            ),
        ] {
            assert_eq!(check(url), Err(why), "{url}");
        }

        // A local Gitea can use http, but only on its own host and port
        let local = "http://localhost:3000/acme/app/pulls/1";
        assert_eq!(safe_url(local, local), Ok(()));
        assert_eq!(
            safe_url("http://localhost:3000/acme/app/actions", local),
            Ok(())
        );
        assert!(safe_url("http://localhost:8080/", local).is_err());
        // The PR's own URL must be a web page too
        assert_eq!(
            safe_url("https://git.example.com/", "file:///etc/passwd"),
            Err("The PR's URL is a file: link, and only https and http links open".into())
        );
    }

    #[test]
    fn o_and_c_show_why_they_do_not_open_an_unsafe_link() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        let mut p = pr("GitHub", "a", 1, "x", Status::Needs);
        p.checks_url = "https://ci.example.org/acme/a".into();
        app.loaded(0, Ok(vec![p]));
        app.on_key(key(KeyCode::Char('c')));
        assert_eq!(
            app.toasts[0].title,
            "Did not open https://ci.example.org/acme/a"
        );
        assert_eq!(
            app.toasts[0].message,
            "It is on ci.example.org, not on the PR's host github.example.com"
        );

        let mut p = pr("GitHub", "a", 2, "x", Status::Needs);
        p.url = "vscode://file/etc/passwd".into();
        app.loaded(0, Ok(vec![p]));
        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(app.toasts[1].title, "Did not open vscode://file/etc/passwd");
        assert!(app.toasts[1].error);
    }

    #[test]
    fn draw_shows_the_header_table_footer_and_toasts() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.feeds[0].prs = vec![
            pr("GitHub", "billing", 4012, "amy", Status::Needs),
            pr("GitHub", "billing", 4018, "me", Status::Approved),
            pr("GitHub", "web", 1207, "zed", Status::Changes),
        ];
        app.feeds[0].prs[0].ci = Some(Ci::Failing);
        app.feeds[0].prs[0].requested = true;
        app.feeds[0].prs[0].conflict = true;
        app.feeds[0].prs[1].ci = Some(Ci::Passed);
        app.feeds[0].prs[2].draft = true;
        app.feeds[0].prs[0].comments = 12;
        app.feeds[0].prs[0].lines = Some(Lines {
            added: 120,
            deleted: 34,
        });
        app.feeds[0].prs[1].lines = Some(Lines {
            added: 5,
            deleted: 0,
        });
        app.show();
        app.notify(
            "GitHub failed".into(),
            "HTTP 502 from https://api.github.com/graphql, try again later".into(),
            true,
            ERROR_TIMEOUT,
        );
        let lines = screen(&mut app, 130, 12);
        assert!(lines[0].contains("Open PRs — 3 PRs · full · by repo"));
        // Every PR is from one host, so there is no Host column
        assert!(
            lines[1].starts_with(
                "Repo     #      Status             CI       Notes             Author"
            )
        );
        assert!(
            lines[2]
                .starts_with("billing  #4012  needs review       failing  for you conflict  amy")
        );
        assert!(
            lines[3]
                .starts_with("         #4018  approved           passed                     me")
        );
        // No checks leaves the CI cell blank
        assert!(
            lines[4]
                .starts_with("web      #1207  changes requested           draft             zed")
        );
        // Comments are right-aligned under their 8-wide header, and blank for none. The lines
        // have the space between them under the /, and are blank when the host doesn't say
        assert!(lines[1].contains("Author  Comments     +/-     Updated"));
        // The PRs are from 1970, so their age grows each week
        let weeks = age(Timestamp::UNIX_EPOCH, Timestamp::now());
        assert!(lines[2].contains(&format!("amy{}12  +120 -34   {weeks}", " ".repeat(11))));
        assert!(lines[3].contains(&format!("me{}  +5 -0    {weeks}", " ".repeat(16))));
        assert!(lines[4].contains(&format!("zed{}{weeks}", " ".repeat(26))));
        let slash = lines[1].find("+/-").unwrap() + 1;
        assert_eq!(lines[2].find("+120 ").unwrap() + 4, slash);
        assert_eq!(lines[3].find("+5 ").unwrap() + 2, slash);
        assert!(lines.iter().any(|l| l.contains(" GitHub failed ")));
        assert!(lines[11].starts_with(" o  Open"));
        assert!(lines[11].contains(" p  Preview"));
        assert!(lines[11].trim_end().ends_with(" ?  Help   q  Quit"));
    }

    #[test]
    fn the_footer_drops_keys_that_dont_fit_but_keeps_help_and_quit() {
        let text = |width| -> String {
            footer_keys(width)
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect()
        };
        // p Preview needs 13 columns, and 10 are left
        assert_eq!(text(42), " o  Open   ?  Help   q  Quit  ");
        assert_eq!(text(43), " o  Open   p  Preview   ?  Help   q  Quit  ");
        assert!(text(500).contains(" r  Reload  "));
        assert_eq!(text(5), " ?  Help   q  Quit  ");
    }

    #[test]
    fn question_mark_shows_every_key_until_any_key() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.on_key(key(KeyCode::Char('?')));
        let lines = screen(&mut app, 110, 30);
        assert!(lines.iter().any(|l| l.contains("Only PRs with failing CI")));
        app.on_key(key(KeyCode::Char('x')));
        assert!(matches!(app.mode, Mode::Table));
    }

    #[test]
    fn the_notes_in_the_help_wrap_to_its_width() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.on_key(key(KeyCode::Char('?')));
        let text = screen(&mut app, 80, 40).join("\n");
        assert!(text.contains("│ Notes: new, the PR changed"), "{text}");
        assert!(text.contains("│ under the PR it is on."), "{text}");
    }

    #[test]
    fn a_stack_shows_as_a_tree_by_repo_and_as_notes_by_user() {
        use crate::pr::tests::on;
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.compact = Some(false);
        let pr = |n, author| pr("GitHub", "app", n, author, Status::Needs);
        app.feeds[0].prs = vec![
            pr(1, "amy"),
            on(pr(2, "amy"), 1),
            on(pr(3, "zed"), 2),
            on(pr(4, "amy"), 1),
        ];
        app.show();
        let lines = screen(&mut app, 110, 8);
        // Repo is 4 wide, with 2 before the next column, so # starts at character 6
        let numbers: Vec<String> = lines[2..6]
            .iter()
            .map(|l| {
                l.chars()
                    .skip(6)
                    .take(8)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        assert_eq!(numbers, ["#1", "├─ #2", "│  └─ #3", "└─ #4"]);
        assert!(!lines[2..6].iter().any(|l| l.contains("on #")));

        app.on_key(key(KeyCode::Char('g')));
        let lines = screen(&mut app, 110, 8);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("app#2") && l.contains("on #1"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("app#3") && l.contains("on #2"))
        );
    }

    #[test]
    fn a_narrow_table_saves_space_then_scrolls_with_the_arrows() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.compact = Some(false);
        let mut p = pr("GitHub", "billing", 4012, "AlexandraNoble", Status::Changes);
        p.title = "Show the new invoice page to the beta testers".into();
        p.ci = Some(Ci::Passed);
        app.feeds[0].prs = vec![p];
        app.show();

        // Wide: two spaces between columns, and the whole status
        let wide = screen(&mut app, 140, 6);
        assert!(wide[1].starts_with("Repo     #      Status             CI      Notes  Author"));
        assert!(wide[2].contains("changes requested"));

        // Narrow: one space between columns, and the short status, but every column stays
        let narrow = screen(&mut app, 80, 6);
        assert!(narrow[1].starts_with(
            "Repo    #     Status  CI     Notes Author         Comments +/- Updated Title"
        ));
        assert!(narrow[2].contains("changes "));
        assert!(!narrow[2].contains("changes requested"));
        assert!(!narrow[2].contains("Show the new invoice page to"));

        // → hides Status, and the frozen Repo and # stay
        app.on_key(key(KeyCode::Right));
        let lines = screen(&mut app, 80, 6);
        assert!(lines[1].starts_with("Repo    #     ‹ CI   Notes Author"));
        assert!(!lines[2].contains("changes"));

        // As far as it goes, only the title is left, with all its room
        for _ in 0..20 {
            app.on_key(key(KeyCode::Right));
        }
        assert_eq!(app.scroll, 7);
        let lines = screen(&mut app, 80, 6);
        assert!(lines[1].starts_with("Repo     #      ‹ Title"));
        assert!(lines[2].contains("Show the new invoice page to the beta testers"));

        // ← brings the columns back
        for _ in 0..20 {
            app.on_key(key(KeyCode::Left));
        }
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn scrolled_to_the_lines_their_space_stays_under_the_slash() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.compact = Some(false);
        let mut p = pr("GitHub", "billing", 4012, "amy", Status::Needs);
        p.lines = Some(Lines {
            added: 7,
            deleted: 1500,
        });
        app.feeds[0].prs = vec![p];
        app.show();
        // Status, CI, Notes, Author and Comments hide, so the header is ‹ +/-
        for _ in 0..5 {
            app.on_key(key(KeyCode::Right));
        }
        let lines = screen(&mut app, 100, 6);
        // In columns, as ‹ is more than one byte
        let col = |line: &str, text| line[..line.find(text).unwrap()].chars().count();
        assert_eq!(col(&lines[2], " -1500"), col(&lines[1], "‹ +/-") + 3);
        assert!(lines[2].contains("   +7 -1500"));
    }

    #[test]
    fn digits_counts_zero_as_one() {
        assert_eq!([0, 9, 10, 99_999, 100_000].map(digits), [1, 1, 2, 5, 6]);
    }

    #[test]
    fn grouped_by_user_there_is_no_author_column_to_scroll() {
        let (mut app, _rx) = app(Group::User, vec![github(), forgejo()]);
        app.feeds[0].prs = vec![pr("GitHub", "a", 1, "x", Status::Needs)];
        app.feeds[1].prs = vec![pr("Forgejo", "a", 1, "x", Status::Needs)];
        app.show();
        // Host, Status, CI, Notes, Comments, +/-, Updated hide; the title stays
        assert_eq!(app.max_scroll(), 7);
        app.group = Group::Repo;
        app.show();
        assert_eq!(app.max_scroll(), 8);
    }

    #[test]
    fn confirm_quit_asks_before_q_quits() {
        let confirming = |on| {
            let (mut app, rx) = app(Group::Repo, vec![github()]);
            app.confirm_quit = on;
            app.on_key(key(KeyCode::Char('q')));
            (app, rx)
        };
        // Off, q quits at once
        assert!(confirming(false).0.quit);

        let (mut app, _rx) = confirming(true);
        assert!(!app.quit);
        let lines = screen(&mut app, 100, 12);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Are you sure you want to quit?"))
        );
        // Another q, as from a held key, and other keys do nothing
        for c in "qqqx".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        assert!(!app.quit);
        assert!(matches!(app.mode, Mode::ConfirmQuit));
        // esc and n cancel
        for code in [KeyCode::Esc, KeyCode::Char('n')] {
            app.on_key(key(code));
            assert!(matches!(app.mode, Mode::Table), "{code:?} didn't cancel");
            app.on_key(key(KeyCode::Char('q')));
        }
        // enter and y quit
        app.on_key(key(KeyCode::Enter));
        assert!(app.quit);
        let (mut app, _rx) = confirming(true);
        app.on_key(key(KeyCode::Char('y')));
        assert!(app.quit);
    }

    #[test]
    fn slash_filters_as_you_type_and_esc_clears() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        app.feeds[0].prs = [1, 2, 3]
            .map(|n| pr("GitHub", "a", n, "x", Status::Needs))
            .into();
        app.feeds[0].prs[1].title = "Fix the login page".into();
        app.show();
        app.on_key(key(KeyCode::Char('/')));
        // q types, and doesn't quit
        for c in "login q".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        assert!(!app.quit);
        assert!(app.rows.is_empty());
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.rows.len(), 1);
        let lines = screen(&mut app, 100, 8);
        assert!(lines[7].starts_with(" /  login █"));

        // enter keeps the words
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.mode, Mode::Table));
        assert_eq!(app.filter.text, "login ");
        assert!(
            app.filter_lines(100)
                .iter()
                .any(|l| l.to_string().contains("matching \"login\""))
        );

        // esc in the table clears them
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.rows.len(), 3);

        app.on_key(key(KeyCode::Char('/')));
        app.on_key(key(KeyCode::Char('x')));
        app.on_key(key(KeyCode::Esc));
        assert!(app.filter.text.is_empty());
        assert!(matches!(app.mode, Mode::Table));
    }

    #[test]
    fn w_f_and_d_toggle_their_filters() {
        let (mut app, _rx) = app(Group::Repo, vec![github()]);
        for c in ['w', 'f', 'd'] {
            app.on_key(key(KeyCode::Char(c)));
        }
        assert!(app.filter.for_you && app.filter.failing && app.filter.hide_drafts);
        let filters = app
            .filter_lines(120)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(filters.contains("[for you] [failing CI] [no drafts]"));
        app.on_key(key(KeyCode::Char('f')));
        assert!(!app.filter.failing);
    }
}

#[cfg(test)]
#[path = "screenshots.rs"]
mod screenshots;
