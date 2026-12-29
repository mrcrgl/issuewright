//! `issuewright watch`: a screen to keep open beside the daemon. It shows the
//! work in one list (what runs in which slot, what is in CI or review, what
//! waits for a slot), and everything that needs you: the questions, the
//! reviews that are yours, and the ends of chains of blockers that won't move
//! until you act, those that free the most work first. Below are the epics
//! with their progress.
//!
//! Its Stats tab (`4`) shows throughput and efficiency per day, from the
//! daemon's log and the slots' transcripts (see [`crate::stats`]).
//!
//! Its Triage tab (`5`) lists the open issues nobody has decided on, to read
//! them and release, park or close each (see [`crate::triage`]).
//!
//! The rest comes from what the daemon writes (`status.json`, the slot locks,
//! the log), the transcripts, and tmux, which knows the windows alive. GitHub
//! is called on threads of their own: every few minutes to load the Triage
//! list, and for the overlays that `Enter` opens. Those write to GitHub, but
//! only what you decide there: what you pick on an issue
//! (see [`crate::overlay`]), and the label or the closing of an issue in
//! Triage (see [`crate::triage_overlay`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use jiff::{SignedDuration, Timestamp};
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Bar, BarChart, BarGroup, Block, Paragraph, Row, Table, Wrap};

use crate::config::Config;
use crate::graph::{self, End, Stall};
use crate::model::*;
use crate::overlay::{self, Outcome, Overlay};
use crate::panel::{clean, wrap};
use crate::scheduler::Verdict;
use crate::slot_health::{self, UnhealthySlot};
use crate::state::{Kind, SlotLock, State, Status, Waiting};
use crate::stats::{self, Day, Tokens};
use crate::time;
use crate::tmux;
use crate::triage::{self, Decision, Undecided};
use crate::triage_overlay;

/// Sessions waiting for an answer, by lowercase repository and slot.
type WaitingBySlot = BTreeMap<(String, usize), Waiting>;

/// Tokens per local day, once the background thread has read the
/// transcripts.
type SharedTokens = Arc<Mutex<Option<BTreeMap<jiff::civil::Date, Tokens>>>>;

const REFRESH: Duration = Duration::from_secs(2);
/// Lines of the events pane.
const EVENTS: usize = 8;
/// How much of the end of issuewright's log the screen reads.
const LOG_TAIL: u64 = 1 << 20;

struct View {
    status: Status,
    locks: Vec<SlotLock>,
    unhealthy: Vec<UnhealthySlot>,
    windows: Option<BTreeSet<String>>,
    stalls: Vec<Stall>,
    error: Option<String>,
    waiting: WaitingBySlot,
    question_timeout: u64,
    /// issuewright's log lines, oldest first, each with its time.
    log: Vec<(Timestamp, String)>,
    /// What all configured repository names start with, up to a `-`, left
    /// out when naming issues: `acme-api#12` reads `api#12`.
    prefix: String,
}

impl View {
    fn load(cfg: &Config) -> Self {
        let read = || -> Result<(Status, Vec<SlotLock>, WaitingBySlot)> {
            let state = State::open(cfg.state_dir())?;
            let locks = state.locks()?;
            let waiting = locks
                .iter()
                .filter_map(|l| {
                    let w = state.waiting(&l.repo, l.slot)?;
                    (w.since >= l.started_at).then(|| ((l.repo.to_lowercase(), l.slot), w))
                })
                .collect();
            Ok((state.status()?, locks, waiting))
        };
        let (status, locks, waiting, error) = match read() {
            Ok((s, l, w)) => (s, l, w, None),
            Err(e) => (
                Status::default(),
                vec![],
                BTreeMap::new(),
                Some(format!("{e:#}")),
            ),
        };
        let unhealthy = State::open(cfg.state_dir())
            .and_then(|s| s.unhealthy_slots())
            .unwrap_or_default();
        let stalls = graph::analyze(&status.graph, &status.plan);
        Self {
            status,
            locks,
            unhealthy,
            windows: tmux::window_ids(),
            stalls,
            error,
            waiting,
            question_timeout: cfg.question_timeout_secs,
            log: read_log(&cfg.logs_dir().join("issuewright.log")),
            prefix: common_prefix(cfg.repos.iter().map(|r| r.short())),
        }
    }

    fn repo<'a>(&self, name: &'a str) -> &'a str {
        let name = name.rsplit('/').next().unwrap_or(name);
        match name.strip_prefix(&self.prefix) {
            Some(rest) if !rest.is_empty() => rest,
            _ => name,
        }
    }

    fn name(&self, r: &IssueRef) -> String {
        format!("{}#{}", self.repo(&r.repo), r.number)
    }

    /// `#12` within `to`'s repository, `repo#12` across.
    fn rel(&self, r: &IssueRef, to: &IssueRef) -> String {
        if r.repo.eq_ignore_ascii_case(&to.repo) {
            format!("#{}", r.number)
        } else {
            self.name(r)
        }
    }

    /// The newest log line about `r` that `want` accepts, with its time.
    fn last_event_of(&self, r: &IssueRef, want: impl Fn(stats::Kind) -> bool) -> Option<Timestamp> {
        let key = format!(
            "{}#{}",
            r.repo.rsplit('/').next().unwrap_or(&r.repo),
            r.number
        );
        self.log.iter().rev().find_map(|(t, l)| {
            let (k, kind) = stats::classify(l)?;
            (k.eq_ignore_ascii_case(&key) && want(kind)).then_some(*t)
        })
    }

    /// When the log last said something about `r`.
    fn last_event(&self, r: &IssueRef) -> Option<Timestamp> {
        self.last_event_of(r, |_| true)
    }

    fn waiting_of(&self, l: &SlotLock) -> Option<&Waiting> {
        self.waiting.get(&(l.repo.to_lowercase(), l.slot))
    }

    /// Log lines from today, local time.
    fn today(&self) -> impl Iterator<Item = &str> {
        let today = time::today();
        self.log
            .iter()
            .filter(move |(t, _)| time::local_date(*t) == today)
            .map(|(_, l)| l.as_str())
    }

    /// A log line with the repositories' owners and common prefix left out.
    fn shorten(&self, line: &str) -> String {
        let mut s = line.to_string();
        let owners: BTreeSet<&str> = self
            .locks
            .iter()
            .map(|l| l.repo.as_str())
            .chain(self.status.graph.iter().map(|n| n.issue.repo.as_str()))
            .filter_map(|r| r.split_once('/').map(|(o, _)| o))
            .collect();
        for o in owners {
            s = s.replace(&format!("{o}/"), "");
        }
        if !self.prefix.is_empty() {
            s = s.replace(&self.prefix, "");
        }
        s
    }

    /// How many ready issues wait on an issue, directly or through others, for
    /// those that hold any up.
    fn frees(&self) -> BTreeMap<(String, u64), usize> {
        self.stalls
            .iter()
            .filter(|s| !matches!(s.end, End::Rollout(..)))
            .map(|s| (s.at.key(), s.held))
            .collect()
    }

    fn names(&self, rs: &[IssueRef], to: &IssueRef) -> String {
        rs.iter()
            .map(|r| self.rel(r, to))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Widest a repository's or issue's name gets in a column; longer ones are
/// cut short in the repository part, keeping the number.
const NAME_MAX: usize = 22;

/// `name` cut to `max` characters with `…`, keeping a `#number` suffix.
fn clip(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        return name.to_string();
    }
    let (repo, num) = match name.rfind('#') {
        Some(i) => name.split_at(i),
        None => (name, ""),
    };
    let keep = max.saturating_sub(num.chars().count() + 1);
    format!("{}…{num}", repo.chars().take(keep).collect::<String>())
}

/// The log's last lines with their time, skipping lines without one (the
/// continuation of a multi-line message).
fn read_log(path: &std::path::Path) -> Vec<(Timestamp, String)> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return vec![];
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    parse_log(&String::from_utf8_lossy(&buf))
}

fn parse_log(text: &str) -> Vec<(Timestamp, String)> {
    stats::parse_log(text)
}

fn common_prefix<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.collect();
    let Some(first) = names.first() else {
        return String::new();
    };
    let mut p = first.len();
    for n in &names[1..] {
        p = p.min(
            first
                .bytes()
                .zip(n.bytes())
                .take_while(|(a, b)| a == b)
                .count(),
        );
    }
    match first[..p].rfind('-') {
        Some(i) if names.len() > 1 => first[..=i].to_string(),
        _ => String::new(),
    }
}

pub fn run(cfg: &Config) -> Result<()> {
    let mut term = ratatui::init();
    let res = run_loop(cfg, &mut term);
    ratatui::restore();
    res
}

/// Something a line points at.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    issue: IssueRef,
}

/// A pane's lines, and what each one points at.
#[derive(Default)]
struct Rows {
    lines: Vec<Line<'static>>,
    targets: Vec<Option<Target>>,
}

impl Rows {
    fn push(&mut self, line: Line<'static>, target: Option<Target>) {
        self.lines.push(line);
        self.targets.push(target);
    }

    fn index_of(&self, t: &IssueRef) -> Option<usize> {
        self.targets
            .iter()
            .position(|x| x.as_ref().is_some_and(|x| x.issue.key() == t.key()))
    }

    fn first(&self) -> Option<usize> {
        self.targets.iter().position(Option::is_some)
    }

    /// The line with a target `by` such lines away from line `from`
    /// (negative: up), stopping at the first and the last.
    fn step(&self, from: usize, by: isize) -> Option<usize> {
        let picks: Vec<usize> = (0..self.targets.len())
            .filter(|i| self.targets[*i].is_some())
            .collect();
        let at = picks.iter().position(|i| *i == from)? as isize;
        let to = (at + by).clamp(0, picks.len() as isize - 1);
        picks.get(to as usize).copied()
    }
}

const PANES: [&str; 3] = ["Work", "Needs you", "Epics"];
/// The Triage tab's list, after the live panes.
const TRIAGE: usize = PANES.len();
const LISTS: usize = PANES.len() + 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Live,
    Stats,
    Triage,
}

#[derive(Default)]
struct App {
    tab: Tab,
    /// The live pane with the focus.
    focus: usize,
    /// The selected issue of each list.
    sel: [Option<IssueRef>; LISTS],
    scroll: [u16; LISTS],
    /// Visible lines of each list at the last draw.
    height: [u16; LISTS],
    message: Option<(String, Instant)>,
    /// The issues being looked at, over the live panes: the last one on
    /// top, the one below it shown again when it closes.
    overlays: Vec<Overlay>,
    /// The undecided issue being read, over the Triage tab.
    reading: Option<triage_overlay::Overlay>,
}

impl App {
    fn selected(&self, rows: &Rows, pane: usize) -> Option<usize> {
        self.sel[pane]
            .as_ref()
            .and_then(|r| rows.index_of(r))
            .or_else(|| rows.first())
    }

    fn select(&mut self, rows: &Rows, pane: usize, by: isize) {
        let Some(at) = self.selected(rows, pane) else {
            return;
        };
        if let Some(i) = rows.step(at, by) {
            self.sel[pane] = rows.targets[i].as_ref().map(|t| t.issue.clone());
        }
    }

    /// Moves the selection of list `i`, if `code` is a key for it.
    fn move_by(&mut self, rows: &Rows, i: usize, code: KeyCode) {
        let page = self.height[i].max(2) as isize - 1;
        let by = match code {
            KeyCode::Down | KeyCode::Char('j') => 1,
            KeyCode::Up | KeyCode::Char('k') => -1,
            KeyCode::PageDown | KeyCode::Char(' ') => page,
            KeyCode::PageUp => -page,
            KeyCode::Home | KeyCode::Char('g') => -10_000,
            KeyCode::End | KeyCode::Char('G') => 10_000,
            _ => return,
        };
        self.select(rows, i, by);
    }

    /// Goes to the tab or pane of a digit; the digit of the tab shown goes back
    /// to the live panes. False when `code` is another key.
    fn switch_tab(&mut self, code: KeyCode) -> bool {
        let to = match code {
            KeyCode::Char(c @ '1'..='3') => {
                self.focus = c as usize - '1' as usize;
                Tab::Live
            }
            KeyCode::Char('4') => Tab::Stats,
            KeyCode::Char('5') => Tab::Triage,
            KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab if self.tab != Tab::Live => Tab::Live,
            _ => return false,
        };
        self.tab = if to == self.tab { Tab::Live } else { to };
        true
    }

    /// Opens an undecided issue to read it.
    fn read(&mut self, cfg: &Config, issue: &Undecided, frees: &BTreeMap<(String, u64), usize>) {
        let held = frees.get(&issue.r.key()).copied().unwrap_or(0);
        self.sel[TRIAGE] = Some(issue.r.clone());
        self.reading = Some(triage_overlay::Overlay::open(cfg, issue, held));
    }

    /// Acts on what the overlay over the Triage tab came to: after a decision
    /// or a skip, the next issue in `shown` opens. Returns the issue decided
    /// on.
    fn settle_triage(
        &mut self,
        cfg: &Config,
        view: &View,
        shown: &[&Undecided],
        frees: &BTreeMap<(String, u64), usize>,
        outcome: triage_overlay::Outcome,
    ) -> Option<IssueRef> {
        use triage_overlay::Outcome;
        if outcome == Outcome::Stay {
            return None;
        }
        let done = self.reading.take()?;
        let did = match outcome {
            Outcome::Stay | Outcome::Close => return None,
            Outcome::Skip => None,
            Outcome::Decided(d) => Some(format!(
                "{} {}",
                match d {
                    Decision::Release => "released",
                    Decision::Park => "parked",
                    Decision::Close => "closed",
                },
                view.name(&done.issue)
            )),
        };
        let next = done.next(shown);
        if let Some(next) = next {
            self.read(cfg, next, frees);
        }
        let end = next
            .is_none()
            .then(|| "that was the last issue in the list".to_string());
        let message: Vec<String> = did.iter().cloned().chain(end).collect();
        if !message.is_empty() {
            self.say(message.join("; "));
        }
        did.map(|_| done.issue)
    }

    /// Shows `r` over the panes and any overlay open already.
    fn show(&mut self, cfg: &Config, v: &View, work: &[Item], asks: &[Ask], r: IssueRef) {
        let ctx = context(cfg, v, work, asks, &r);
        let title = title_of(v, &r);
        self.overlays.push(Overlay::open(cfg, r, title, ctx));
    }

    /// Acts on what the top overlay came to.
    fn settle(&mut self, cfg: &Config, v: &View, work: &[Item], asks: &[Ask], outcome: Outcome) {
        match outcome {
            Outcome::Stay => {}
            Outcome::Close => {
                self.overlays.pop();
            }
            Outcome::Open(r) => self.show(cfg, v, work, asks, r),
            Outcome::Done(said) => {
                // What it did may change every overlay below it, too.
                self.overlays.clear();
                self.say(format!(
                    "{said}; the lists follow at issuewright's next poll"
                ));
            }
        }
    }

    fn open_on_github(&mut self, r: &IssueRef) {
        let url = format!("https://github.com/{}/issues/{}", r.repo, r.number);
        match open_url(&url) {
            Ok(()) => self.say(format!("opened {url}")),
            Err(e) => self.say(format!("{e:#}: {url}")),
        }
    }

    fn say(&mut self, m: impl Into<String>) {
        self.message = Some((m.into(), Instant::now()));
    }
}

fn run_loop(cfg: &Config, term: &mut DefaultTerminal) -> Result<()> {
    let mut view = View::load(cfg);
    let mut loaded = Instant::now();
    let mut app = App::default();
    let mut stats = StatsTab::default();
    let mut list = triage::List::start(cfg);
    loop {
        if loaded.elapsed() >= REFRESH {
            view = View::load(cfg);
            loaded = Instant::now();
        }
        list.poll();
        if app.tab == Tab::Triage {
            if triage_step(cfg, term, &view, &mut list, &mut app)? {
                return Ok(());
            }
            continue;
        }
        let undecided = undecided_count(&list);
        if app.tab == Tab::Stats {
            stats.refresh(cfg);
            term.draw(|f| draw_stats(f, &stats, &app, undecided))?;
            let Some(k) = next_key()? else { continue };
            match k.code {
                _ if quits(&k) => return Ok(()),
                KeyCode::Char('r') => stats.loaded = None,
                code => {
                    app.switch_tab(code);
                }
            }
            continue;
        }
        let work = work_items(cfg, &view);
        let asks = asks(cfg, &view);
        if let Some(outcome) = app.overlays.last_mut().map(Overlay::poll) {
            app.settle(cfg, &view, &work, &asks, outcome);
        }
        let panes = [
            work_rows(cfg, &view, &work),
            needs_you_rows(&view, &asks),
            epic_rows(&view, &asks),
        ];
        term.draw(|f| draw(f, cfg, &view, &work, &panes, &mut app, undecided))?;
        let Some(k) = next_key()? else { continue };
        if let Some(o) = app.overlays.last_mut() {
            match k.code {
                _ if interrupts(&k) => return Ok(()),
                KeyCode::Char('o') if !o.typing() => {
                    let issue = o.issue.clone();
                    app.open_on_github(&issue);
                }
                _ => {
                    let outcome = o.key(cfg, k);
                    app.settle(cfg, &view, &work, &asks, outcome);
                }
            }
            continue;
        }
        let p = app.focus;
        let target = |app: &App| {
            app.selected(&panes[p], p)
                .and_then(|i| panes[p].targets[i].clone())
        };
        match k.code {
            _ if quits(&k) || k.code == KeyCode::Esc => return Ok(()),
            KeyCode::Tab => app.focus = (p + 1) % PANES.len(),
            KeyCode::BackTab => app.focus = (p + PANES.len() - 1) % PANES.len(),
            KeyCode::Enter => {
                if let Some(t) = target(&app) {
                    app.show(cfg, &view, &work, &asks, t.issue);
                }
            }
            KeyCode::Char('o') => {
                if let Some(t) = target(&app) {
                    app.open_on_github(&t.issue);
                }
            }
            KeyCode::Char('r') => {
                view = View::load(cfg);
                loaded = Instant::now();
            }
            code => {
                if !app.switch_tab(code) {
                    app.move_by(&panes[p], p, code);
                }
            }
        }
    }
}

/// Draws the Triage tab and handles a key on it. True to quit.
fn triage_step(
    cfg: &Config,
    term: &mut DefaultTerminal,
    view: &View,
    list: &mut triage::List,
    app: &mut App,
) -> Result<bool> {
    let frees = view.frees();
    let mut shown = list.issues();
    triage::sort(&mut shown, &frees);
    if let Some(o) = &mut app.reading {
        o.follow(&shown);
        let outcome = o.poll();
        if let Some(r) = app.settle_triage(cfg, view, &shown, &frees, outcome) {
            // Draw again without it.
            list.decided(r);
            return Ok(false);
        }
    }
    let rows = triage_rows(view, list, &shown, &frees);
    term.draw(|f| draw_triage(f, view, list, &rows, app))?;
    let Some(k) = next_key()? else {
        return Ok(false);
    };
    if let Some(o) = &mut app.reading {
        match k.code {
            _ if interrupts(&k) => return Ok(true),
            KeyCode::Char('o') => {
                let issue = o.issue.clone();
                app.open_on_github(&issue);
            }
            _ => {
                let outcome = o.key(cfg, k);
                app.settle_triage(cfg, view, &shown, &frees, outcome);
            }
        }
        return Ok(false);
    }
    let selected = app
        .selected(&rows, TRIAGE)
        .and_then(|i| shown.get(i).copied());
    match k.code {
        _ if quits(&k) => return Ok(true),
        KeyCode::Enter => {
            if let Some(i) = selected {
                app.read(cfg, i, &frees);
            }
        }
        KeyCode::Char('o') => {
            if let Some(i) = selected {
                app.open_on_github(&i.r);
            }
        }
        KeyCode::Char('r') => list.reload(),
        code => {
            if !app.switch_tab(code) {
                app.move_by(&rows, TRIAGE, code);
            }
        }
    }
    Ok(false)
}

/// The key pressed within a quarter of a second, if any.
fn next_key() -> Result<Option<KeyEvent>> {
    if event::poll(Duration::from_millis(250))?
        && let Event::Key(k) = event::read()?
        && k.kind == KeyEventKind::Press
    {
        return Ok(Some(k));
    }
    Ok(None)
}

fn interrupts(k: &KeyEvent) -> bool {
    k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL)
}

fn quits(k: &KeyEvent) -> bool {
    k.code == KeyCode::Char('q') || interrupts(k)
}

fn open_url(url: &str) -> Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("running {opener}"))?;
    Ok(())
}

fn draw(
    f: &mut Frame,
    cfg: &Config,
    v: &View,
    work: &[Item],
    panes: &[Rows; PANES.len()],
    app: &mut App,
    undecided: Option<usize>,
) {
    let slots: usize = cfg.repos.iter().map(|r| r.slots).sum();
    let most = (f.area().height / 3).max(16);
    let top = (panes[0].lines.len() as u16 + 2).min(most);
    let header = header_lines(cfg, v, slots, undecided);
    let epics = (panes[2].lines.len().max(1) as u16 + 2).min(8);
    let [head, work_area, deps, epics, events, footer] = Layout::vertical([
        Constraint::Length(header.len() as u16),
        Constraint::Length(top),
        Constraint::Min(5),
        Constraint::Length(epics),
        Constraint::Length(EVENTS as u16 + 2),
        Constraint::Length(1),
    ])
    .areas(f.area());

    f.render_widget(Paragraph::new(header), head);
    let asks = panes[1].targets.iter().filter(|t| t.is_some()).count();
    let needs_title = if asks > 0 {
        vec![
            " 2 Needs you ".into(),
            Span::styled(format!(" {asks} "), Style::new().black().on_yellow().bold()),
            " ".into(),
        ]
    } else {
        vec![" 2 Needs you ".into()]
    };
    let slots_title = vec![format!(" 1 Work  {}/{slots} slots ", v.locks.len()).into()];
    pane(f, work_area, slots_title, legend(work), &panes[0], app, 0);
    pane(f, deps, needs_title, vec![], &panes[1], app, 1);
    let epics_title = vec![format!(" 3 Epics  {} ", v.status.epics.len()).into()];
    pane(f, epics, epics_title, vec![], &panes[2], app, 2);
    f.render_widget(
        Paragraph::new(event_lines(v))
            .block(Block::bordered().title(" Events ").border_style(dim())),
        events,
    );
    message_or(
        f,
        footer,
        app,
        "q quit · Tab/1-3 pane · 4 Stats tab · 5 Triage tab · ↑↓ jk PgUp PgDn g G select · Enter details and actions · o open on GitHub · r reload",
    );
    if let Some(o) = app.overlays.last_mut() {
        let name = v.name(&o.issue);
        o.draw(f, &name);
    }
}

/// Draws one selectable pane, keeping its selected line in view.
fn pane(
    f: &mut Frame,
    area: Rect,
    title: Vec<Span<'static>>,
    bottom: Vec<Span<'static>>,
    rows: &Rows,
    app: &mut App,
    i: usize,
) {
    let focused = app.focus == i || i == TRIAGE;
    let inner = area.height.saturating_sub(2);
    app.height[i] = inner;
    let sel = app.selected(rows, i);
    if let Some(at) = sel {
        let at = at as u16;
        if at < app.scroll[i] {
            app.scroll[i] = at;
        } else if inner > 0 && at >= app.scroll[i] + inner {
            app.scroll[i] = at + 1 - inner;
        }
    }
    let max = (rows.lines.len() as u16).saturating_sub(inner);
    app.scroll[i] = app.scroll[i].min(max);
    let width = area.width.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = rows.lines.iter().map(|l| fit(l, width)).collect();
    if focused && let Some(at) = sel {
        lines[at] = lines[at].clone().patch_style(
            Style::new()
                .bg(Color::Indexed(237))
                .add_modifier(Modifier::BOLD),
        );
    }
    let border = if focused { Style::new().cyan() } else { dim() };
    f.render_widget(
        Paragraph::new(lines).scroll((app.scroll[i], 0)).block(
            Block::bordered()
                .title(Line::from(title))
                .title_bottom(Line::from(bottom))
                .border_style(border),
        ),
        area,
    );
}

/// `line` cut to `width` columns, ending in `…` when something is left out.
fn fit(line: &Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line.clone();
    }
    let mut left = width.saturating_sub(1);
    let mut out = Line::default().style(line.style);
    for s in &line.spans {
        if s.width() <= left {
            left -= s.width();
            out.push_span(s.clone());
            continue;
        }
        let mut text = String::new();
        for c in s.content.chars() {
            let w = Span::raw(c.to_string()).width();
            if w > left {
                break;
            }
            left -= w;
            text.push(c);
        }
        text.push('…');
        out.push_span(Span::styled(text, s.style));
        break;
    }
    out
}

pub(crate) fn ago(t: Timestamp) -> String {
    let s = (Timestamp::now() - t).as_secs().max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d", s / 86400),
    }
}

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

fn header_lines(
    cfg: &Config,
    v: &View,
    slots: usize,
    undecided: Option<usize>,
) -> Vec<Line<'static>> {
    let mut spans = vec![
        Span::styled("issuewright", Style::new().bold()),
        "  ".into(),
    ];
    spans.extend(tabs(Tab::Live, undecided));
    match v.status.last_poll {
        Some(t) => {
            let late = (Timestamp::now() - t).as_secs() > (cfg.poll_interval_secs * 3 + 30) as i64;
            let style = if late {
                Style::new().red().bold()
            } else {
                Style::new()
            };
            spans.push(Span::styled(format!("last poll {} ago", ago(t)), style));
            if late {
                spans.push(Span::styled(
                    " (is issuewright running?)",
                    Style::new().red(),
                ));
            }
            if let Some(m) = v.status.mode {
                spans.push(Span::styled(format!(" · {m}"), dim()));
            }
        }
        None => spans.push(Span::styled("never polled", Style::new().red())),
    }
    let asking = v.waiting.len();
    spans.push(format!("  ·  {}/{slots} slots", v.locks.len()).into());
    if asking > 0 {
        spans.push("  ·  ".into());
        spans.push(Span::styled(
            format!("{asking} asking you"),
            Style::new().yellow().bold(),
        ));
    }
    let mut out = vec![
        Line::from(spans),
        backlog_line(v),
        today_line(v, cfg.max_sessions.min(slots)),
    ];
    if let Some(e) = v.error.as_ref().or(v.status.last_error.as_ref()) {
        out.push(Line::styled(format!("error: {e}"), Style::new().red()));
    }
    if let Some(h) = &v.status.hold {
        out.push(Line::styled(h.clone(), Style::new().yellow().bold()));
    }
    for a in v.status.alarms.iter().take(3) {
        out.push(Line::styled(
            format!("alarm: {}", a.summary(Timestamp::now())),
            Style::new().red().bold(),
        ));
    }
    out
}

/// The ready work by what it waits on: how much gets done without you.
fn backlog_line(v: &View) -> Line<'static> {
    let b = graph::backlog(&v.status.graph, &v.status.plan);
    let stuck = v.stalls.iter().filter(|s| !s.end.flows()).count();
    let n = |k: usize, what: String, style: Style| -> Vec<Span<'static>> {
        vec![
            Span::styled(k.to_string(), if k > 0 { style } else { dim() }),
            Span::styled(format!(" {what}  "), dim()),
        ]
    };
    let mut spans = vec![Span::styled("ready  ", dim())];
    spans.extend(n(
        b.qualified,
        "qualified".into(),
        Style::new().green().bold(),
    ));
    spans.extend(n(
        b.behind_moving,
        "behind work in flight".into(),
        Style::new().green(),
    ));
    spans.push(Span::styled("= ", dim()));
    spans.extend(n(
        b.unattended(),
        "without you".into(),
        Style::new().green().bold(),
    ));
    spans.push(Span::styled("·  ", dim()));
    let held = if stuck > 0 {
        format!("held by {stuck} stuck")
    } else {
        "held".into()
    };
    spans.extend(n(b.held, held, Style::new().red().bold()));
    spans.extend(n(b.needs_input, "need you".into(), Style::new().yellow()));
    spans.extend(n(b.parked, "parked".into(), Style::new().yellow()));
    spans.extend(n(b.in_flight, "in flight".into(), Style::new().cyan()));
    Line::from(spans)
}

/// What happened today, counted from issuewright's log.
#[derive(Debug, Default, PartialEq, Eq)]
struct Today {
    claimed: usize,
    to_ci: usize,
    ci_red: usize,
    approved: usize,
    closed: usize,
    to_you: usize,
}

fn count_today<'a>(lines: impl Iterator<Item = &'a str>) -> Today {
    let mut t = Today::default();
    for l in lines {
        match stats::classify(l).map(|(_, k)| k) {
            Some(stats::Kind::Claimed) => t.claimed += 1,
            Some(stats::Kind::ToCi) => t.to_ci += 1,
            Some(stats::Kind::CiRed) => t.ci_red += 1,
            Some(stats::Kind::Approved) => t.approved += 1,
            Some(stats::Kind::Closed) => t.closed += 1,
            Some(stats::Kind::ToYou | stats::Kind::ChangesRequested) => t.to_you += 1,
            _ => {}
        }
    }
    t
}

/// Today's numbers, and a sparkline of the last day's busy slots.
fn today_line(v: &View, cap: usize) -> Line<'static> {
    let t = count_today(v.today());
    let n = |k: usize, what: &str, style: Style| -> Vec<Span<'static>> {
        vec![
            Span::styled(k.to_string(), if k > 0 { style } else { dim() }),
            Span::styled(format!(" {what}  "), dim()),
        ]
    };
    let mut spans = vec![Span::styled("today  ", dim())];
    spans.extend(n(t.claimed, "started", Style::new().cyan()));
    spans.extend(n(t.to_ci, "to CI", Style::new().blue()));
    spans.extend(n(t.ci_red, "CI red", Style::new().yellow()));
    spans.extend(n(t.approved, "approved", Style::new().green()));
    spans.extend(n(t.closed, "closed", Style::new().green()));
    spans.extend(n(t.to_you, "to you", Style::new().yellow()));
    let spark = sparkline(&v.status.usage, cap, Timestamp::now(), 48);
    if !spark.is_empty() {
        spans.push(Span::styled("   slots, 24h ", dim()));
        spans.push(Span::styled(spark, Style::new().cyan()));
    }
    Line::from(spans)
}

/// The peak of busy slots per half hour over the last day, as block
/// characters scaled to `cap`; `width` characters, oldest first. Empty without
/// samples.
fn sparkline(usage: &[crate::state::Usage], cap: usize, now: Timestamp, width: usize) -> String {
    const BARS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if usage.is_empty() {
        return String::new();
    }
    let span = SignedDuration::from_hours(24).as_secs();
    let mut peaks = vec![None::<usize>; width];
    for u in usage {
        let age = (now - u.at).as_secs();
        if !(0..span).contains(&age) {
            continue;
        }
        let i = width - 1 - (age * width as i64 / span) as usize;
        peaks[i] = Some(peaks[i].unwrap_or(0).max(u.busy));
    }
    let cap = cap.max(1);
    peaks
        .into_iter()
        .map(|p| match p {
            None => '·',
            Some(b) => BARS[(b.min(cap) * 8).div_ceil(cap)],
        })
        .collect()
}

/// Where an issue stands. The order is the list's: what asks you, then the
/// work closest to merged, then what waits for a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    /// Its session waits for your answer.
    Asks,
    /// Its session's window is gone.
    Ended,
    Merging,
    Approved,
    Changes,
    /// Its PR waits for your review: a repository without `auto_merge`.
    YourReview,
    Review,
    Ci,
    EpicCheck,
    Running,
    /// Its session is done and about to be closed.
    Done,
    /// Ready with nothing in its way: starts at the next free slot.
    Ready,
    /// Merged, and ready issues wait to see it released or deployed.
    Rollout,
}

impl Phase {
    /// The icon, what the legend calls it, and its color.
    fn look(self) -> (&'static str, &'static str, Style) {
        let s = Style::new();
        match self {
            Phase::Asks => ("?", "asks you", s.black().on_yellow().bold()),
            Phase::Ended => ("✗", "ended", s.yellow()),
            Phase::Merging => ("»", "merging", s.green()),
            Phase::Approved => ("✓", "approved", s.green()),
            Phase::Changes => ("↺", "changes", s.yellow()),
            Phase::YourReview => ("◆", "your review", s.magenta().bold()),
            Phase::Review => ("◇", "review", s.magenta()),
            Phase::Ci => ("◐", "CI", s.blue()),
            Phase::EpicCheck => ("◎", "epic check", s.blue()),
            Phase::Running => ("●", "running", s.cyan()),
            Phase::Done => ("·", "done", s.green()),
            Phase::Ready => ("○", "ready", dim()),
            Phase::Rollout => ("◔", "to roll out", s.blue()),
        }
    }
}

/// One issue in the Work pane.
struct Item {
    issue: IssueRef,
    phase: Phase,
    /// The slots its sessions hold: mostly none or one, two while a finished
    /// session is still open beside the next one.
    slots: Vec<usize>,
    since: Option<Timestamp>,
    /// What a rollout still lacks, shown before the title.
    note: Option<String>,
    title: String,
}

/// The phase the issue's `dispatch:*` label stands for, if it is in flight.
/// Epics have a pane of their own.
fn phase_of_label(n: &graph::Node, by_you: bool) -> Option<Phase> {
    if n.state != IssueState::Open || n.has(NEEDS_INPUT) || n.progress.is_some() {
        return None;
    }
    let review = if by_you {
        Phase::YourReview
    } else {
        Phase::Review
    };
    [
        (MERGING, Phase::Merging),
        (APPROVED, Phase::Approved),
        (CHANGES, Phase::Changes),
        (REVIEW, review),
        (CI, Phase::Ci),
        (RUNNING, Phase::Running),
    ]
    .into_iter()
    .find_map(|(label, p)| n.has(label).then_some(p))
}

/// Every issue that holds a slot, is in flight or waits for a slot, once.
/// Within a phase the oldest comes first, the ready ones in the order they
/// start.
fn work_items(cfg: &Config, v: &View) -> Vec<Item> {
    let by_you = reviewed_by_you(cfg);
    let done = |l: &SlotLock| {
        l.done_since.is_some()
            || v.status
                .done_waiting_to_close
                .iter()
                .any(|d| d.key() == l.issue.key())
    };
    let ended = |l: &SlotLock| match (&l.tmux_window, &v.windows) {
        (Some(w), Some(ws)) => !ws.contains(w),
        _ => false,
    };
    let mut locks: BTreeMap<_, Vec<&SlotLock>> = BTreeMap::new();
    for l in &v.locks {
        locks.entry(l.issue.key()).or_default().push(l);
    }
    let labeled: BTreeMap<_, Phase> = v
        .status
        .graph
        .iter()
        .filter_map(|n| Some((n.issue.key(), phase_of_label(n, by_you(&n.issue))?)))
        .collect();

    let mut out = Vec::new();
    for (key, mut ls) in locks.clone() {
        // The session to go to: the one asking you, else one still working.
        ls.sort_by_key(|l| {
            (
                v.waiting_of(l).is_none(),
                done(l),
                l.kind != Kind::Implement,
            )
        });
        let l = ls[0];
        // A session is ahead of the labels, which are as old as the last poll.
        let (phase, since) = if ended(l) {
            (Phase::Ended, Some(l.started_at))
        } else if let Some(w) = v.waiting_of(l) {
            (Phase::Asks, Some(w.since))
        } else if done(l) {
            let phase = labeled.get(&key).copied().unwrap_or(Phase::Done);
            (phase, v.last_event(&l.issue))
        } else {
            let phase = match l.kind {
                Kind::Implement => Phase::Running,
                Kind::Review => Phase::Review,
                Kind::EpicCheck => Phase::EpicCheck,
            };
            (phase, Some(l.started_at))
        };
        out.push(Item {
            issue: l.issue.clone(),
            phase,
            slots: ls.iter().map(|l| l.slot).collect(),
            since,
            note: None,
            title: title_of(v, &l.issue),
        });
    }
    let without_slot = |issue: &IssueRef, phase, since| Item {
        issue: issue.clone(),
        phase,
        slots: vec![],
        since,
        note: None,
        title: title_of(v, issue),
    };
    for n in &v.status.graph {
        let key = n.issue.key();
        if let Some(phase) = labeled.get(&key)
            && !locks.contains_key(&key)
        {
            out.push(without_slot(&n.issue, *phase, v.last_event(&n.issue)));
        }
    }
    out.sort_by_key(|i| (i.phase, i.since));
    for e in &v.status.plan.entries {
        let key = e.issue.key();
        if !matches!(e.verdict, Verdict::Skipped(_))
            && !graph::waits(&v.status.graph, &e.issue)
            && !locks.contains_key(&key)
            && !labeled.contains_key(&key)
        {
            out.push(without_slot(&e.issue, Phase::Ready, None));
        }
    }
    for s in &v.stalls {
        if let End::Rollout(stage, state) = &s.end {
            out.push(Item {
                note: Some(rollout_note(*stage, state, s.held)),
                title: s.title.clone(),
                ..without_slot(&s.at, Phase::Rollout, None)
            });
        }
    }
    out
}

/// What a merged blocker still waits for, short enough for half a screen.
fn rollout_note(stage: Stage, state: &StageState, held: usize) -> String {
    let what = match (stage, state) {
        (Stage::Released, _) => "to release".to_string(),
        (Stage::Deployed, StageState::NotDeployed { lacking, running }) => {
            format!("to deploy, {lacking} of {running} lack it")
        }
        (Stage::Deployed, _) => "to deploy".to_string(),
    };
    format!("{what}, holds {held}")
}

/// The icons in use, with their meaning and how many issues have each.
fn legend(work: &[Item]) -> Vec<Span<'static>> {
    let mut counts: BTreeMap<Phase, usize> = BTreeMap::new();
    for i in work {
        *counts.entry(i.phase).or_default() += 1;
    }
    let mut out = Vec::new();
    for (phase, n) in counts {
        let (icon, name, style) = phase.look();
        out.push(" ".into());
        out.push(Span::styled(icon, style));
        out.push(Span::styled(format!(" {n} {name} "), dim()));
    }
    out
}

/// One line per issue: icon, slot, issue, age, title. The slots set aside
/// because preparing them failed, and the free ones in one line, come before
/// the issues that wait for a slot and the rollouts others wait for.
fn work_rows(cfg: &Config, v: &View, work: &[Item]) -> Rows {
    let mut out = Rows::default();
    if v.status.graph.is_empty() && !v.status.plan.entries.is_empty() {
        out.push(
            Line::styled("restart issuewright to record the work in flight", dim()),
            None,
        );
    }
    let slots = |i: &Item| {
        let s: Vec<String> = i.slots.iter().map(usize::to_string).collect();
        s.join("+")
    };
    let widest = |ws: &mut dyn Iterator<Item = usize>| ws.max().unwrap_or(0);
    let slot_w = widest(&mut work.iter().map(|i| slots(i).len()));
    let name_w = widest(
        &mut work
            .iter()
            .map(|i| v.name(&i.issue).chars().count().min(NAME_MAX)),
    );
    let row = |i: &Item| {
        let (icon, _, style) = i.phase.look();
        let since = i.since.map(ago).unwrap_or_default();
        let line = Line::from(vec![
            Span::styled(icon, style),
            Span::raw(format!(" {:<slot_w$} ", slots(i))),
            Span::styled(
                format!("{:<name_w$} ", clip(&v.name(&i.issue), NAME_MAX)),
                Style::new().bold(),
            ),
            Span::styled(format!("{since:>6}  "), dim()),
            Span::styled(
                i.note.iter().map(|n| format!("{n}  ")).collect::<String>(),
                Style::new().blue(),
            ),
            Span::raw(i.title.clone()),
        ]);
        let target = Target {
            issue: i.issue.clone(),
        };
        (line, Some(target))
    };
    let (later, busy): (Vec<&Item>, Vec<&Item>) =
        work.iter().partition(|i| i.phase >= Phase::Ready);
    for i in busy {
        let (line, target) = row(i);
        out.push(line, target);
    }
    for r in &cfg.repos {
        for u in slot_health::set_aside(r, &v.locks, &v.unhealthy) {
            let red = Style::new().red().bold();
            out.push(
                Line::from(vec![
                    Span::styled("!", red),
                    Span::raw(format!(" {:<slot_w$} ", u.slot)),
                    Span::raw(format!("{:<name_w$} ", v.repo(r.short()))),
                    Span::styled(format!("{:>6}  ", ago(u.since)), dim()),
                    Span::styled("unhealthy ", red),
                    Span::styled(u.error.clone(), dim()),
                ]),
                None,
            );
        }
    }
    if let Some(line) = free_slots(cfg, v) {
        out.push(line, None);
    }
    for i in later {
        let (line, target) = row(i);
        out.push(line, target);
    }
    if out.lines.is_empty() {
        out.push(Line::styled("nothing in flight", dim()), None);
    }
    out
}

/// The free slots by repository, or none if all are taken.
fn free_slots(cfg: &Config, v: &View) -> Option<Line<'static>> {
    let mut total = 0;
    let mut free = Vec::new();
    for r in &cfg.repos {
        let used = v
            .locks
            .iter()
            .filter(|l| l.repo.eq_ignore_ascii_case(&r.name))
            .count()
            + slot_health::set_aside(r, &v.locks, &v.unhealthy).len();
        let n = r.slots.saturating_sub(used);
        total += n;
        let name = v.repo(r.short());
        match n {
            0 => {}
            1 => free.push(name.to_string()),
            _ => free.push(format!("{name} ×{n}")),
        }
    }
    (total > 0).then(|| {
        Line::from(vec![
            Span::styled(format!("{total} free  "), dim().bold()),
            Span::styled(free.join(", "), dim()),
        ])
    })
}

fn title_of(v: &View, r: &IssueRef) -> String {
    v.status
        .graph
        .iter()
        .map(|n| (&n.issue, &n.title))
        .chain(v.status.epics.iter().map(|e| (&e.issue, &e.title)))
        .find(|(i, _)| i.key() == r.key())
        .map(|(_, t)| t.clone())
        .unwrap_or_default()
}

/// The repositories whose PRs a person reviews: no `auto_merge`.
fn reviewed_by_you<'a>(cfg: &'a Config) -> impl Fn(&IssueRef) -> bool + 'a {
    move |r: &IssueRef| {
        cfg.repos
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&r.repo) && !c.auto_merge)
    }
}

/// Something only you can move, with what to do about it.
struct Ask {
    tag: &'static str,
    style: Style,
    issue: IssueRef,
    /// Ready issues that wait on it, directly or through others.
    frees: usize,
    since: Option<Timestamp>,
    what: String,
}

/// Everything waiting on you, most work freed first, then the oldest: a
/// session asking you, a question on GitHub, a PR to review, a blocker that
/// won't move on its own.
fn asks(cfg: &Config, v: &View) -> Vec<Ask> {
    let mut out: Vec<Ask> = Vec::new();
    let held = v.frees();
    let frees = |r: &IssueRef| held.get(&r.key()).copied().unwrap_or(0);
    for l in &v.locks {
        if let Some(w) = v.waiting_of(l) {
            out.push(Ask {
                tag: "reply",
                style: Style::new().black().on_yellow().bold(),
                issue: l.issue.clone(),
                frees: frees(&l.issue),
                since: Some(w.since),
                what: reply_hint(w, v.question_timeout),
            });
        }
    }
    let asking: BTreeSet<_> = out.iter().map(|a| a.issue.key()).collect();
    let by_you = reviewed_by_you(cfg);
    for n in v
        .status
        .graph
        .iter()
        .filter(|n| n.state == IssueState::Open)
    {
        if asking.contains(&n.issue.key()) {
            continue;
        }
        let since = || v.last_event(&n.issue);
        if n.has(NEEDS_INPUT) {
            let since = v
                .last_event_of(&n.issue, |k| k == stats::Kind::ToYou)
                .or_else(since);
            out.push(Ask {
                tag: "answer",
                style: Style::new().yellow().bold(),
                issue: n.issue.clone(),
                frees: frees(&n.issue),
                since,
                what: "it waits for your answer".into(),
            });
        } else if n.has(REVIEW) && by_you(&n.issue) {
            out.push(Ask {
                tag: "review",
                style: Style::new().magenta().bold(),
                issue: n.issue.clone(),
                frees: frees(&n.issue),
                since: since(),
                what: "CI is green: review and merge its PR".into(),
            });
        }
    }
    for s in v.stalls.iter().filter(|s| !s.end.flows()) {
        if matches!(s.end, End::NeedsInput) {
            continue;
        }
        let held: Vec<IssueRef> = s
            .tree
            .iter()
            .filter(|l| !l.guide.starts_with(' ') && !l.guide.starts_with('│'))
            .map(|l| l.issue.clone())
            .collect();
        let held = v.names(&held, &s.at);
        let what = match &s.end {
            End::Unowned => {
                "open without a dispatch label: label it dispatch:ready, or close it".into()
            }
            End::Dead => format!("closed as not planned: drop it from the blockers of {held}"),
            End::Parked => "status:blocked: remove the label once it can go".into(),
            End::Epic(p) => format!(
                "epic {}/{} done, nothing in it moves: release or answer its sub-issues",
                p.closed, p.total
            ),
            End::Skipped(r) => format!("skipped ({r})"),
            End::Unresolvable(w) => {
                format!("can't be looked up ({w}): fix the reference in {held}")
            }
            End::NoDesign => "epic without a design: add a type:design sub-issue".into(),
            End::Undetermined(..) => format!("{}; holds {held}", s.end.describe()),
            End::Cycle(m) => format!(
                "deadlock: {} wait on each other; drop one dependency",
                v.names(m, &s.at)
            ),
            End::NeedsInput | End::Moving(_) | End::Queued(_) | End::Rollout(..) => continue,
        };
        out.push(Ask {
            tag: "unblock",
            style: Style::new().red().bold(),
            issue: s.at.clone(),
            frees: s.held,
            since: None,
            what,
        });
    }
    // An epic that stands still only because of something listed anyway
    // needs no line of its own.
    let covered: BTreeSet<_> = v
        .stalls
        .iter()
        .filter(|s| matches!(s.end, End::Epic(_)))
        .filter(|s| {
            out.iter()
                .any(|a| a.issue.key() != s.at.key() && within(v, &a.issue, &s.at))
        })
        .map(|s| s.at.key())
        .collect();
    out.retain(|a| a.tag != "unblock" || !covered.contains(&a.issue.key()));
    // Without an epic check, closing a finished epic is up to you.
    let checked = |r: &IssueRef| cfg.check_epics && cfg.repo(&r.repo).is_some();
    for e in &v.status.epics {
        let known = out.iter().any(|a| a.issue.key() == e.issue.key());
        if e.progress.all_closed() && !checked(&e.issue) && !known {
            out.push(Ask {
                tag: "close",
                style: Style::new().yellow().bold(),
                issue: e.issue.clone(),
                frees: frees(&e.issue),
                since: None,
                what: "all its sub-issues are closed: check the epic and close it".into(),
            });
        }
    }
    out.sort_by(|a, b| {
        b.frees
            .cmp(&a.frees)
            .then(a.since.is_none().cmp(&b.since.is_none()))
            .then(a.since.cmp(&b.since))
            .then(a.issue.key().cmp(&b.issue.key()))
    });
    out
}

/// What to do about a session asking you, and until when it does so in its
/// window.
fn reply_hint(w: &Waiting, timeout: u64) -> String {
    let until = if w.nudged_at.is_some() {
        "; it's moving to GitHub".to_string()
    } else if timeout > 0 {
        let moves = w.since + SignedDuration::from_secs(timeout as i64);
        let left = (moves - Timestamp::now()).max(SignedDuration::ZERO);
        format!("; on GitHub in {}", ago(Timestamp::now() - left))
    } else {
        String::new()
    };
    format!("the session asks you in its window{until}")
}

/// Whether `r` is the epic `e`, or below it in the tree of sub-issues.
fn within(v: &View, r: &IssueRef, e: &IssueRef) -> bool {
    let mut seen = BTreeSet::new();
    let mut at = Some(r.clone());
    while let Some(r) = at {
        if r.key() == e.key() {
            return true;
        }
        if !seen.insert(r.key()) {
            return false;
        }
        let epic = v.status.epics.iter().find(|x| x.issue.key() == r.key());
        let node = v.status.graph.iter().find(|x| x.issue.key() == r.key());
        at = epic
            .and_then(|x| x.parent.clone())
            .or_else(|| node.and_then(|x| x.epic.clone()));
    }
    false
}

/// `style` without its background, for text on the overlay's.
fn fg_only(style: Style) -> Style {
    match style.bg {
        Some(bg) => Style::new().fg(bg).add_modifier(style.add_modifier),
        None => style,
    }
}

/// What the overlay on `r` shows beside what GitHub says: what it does, why
/// it waits, and the issues to look at instead: the ends it waits on that
/// need you, or for an epic what in it waits on you.
fn context(cfg: &Config, v: &View, work: &[Item], asks: &[Ask], r: &IssueRef) -> overlay::Context {
    let mut why: Vec<(Style, String)> = Vec::new();
    let mut related: Vec<(IssueRef, String)> = Vec::new();
    let mut relate = |to: &IssueRef, what: String| {
        if to.key() != r.key() && !related.iter().any(|(x, _)| x.key() == to.key()) {
            related.push((to.clone(), what));
        }
    };
    let end_style = |e: &End| {
        if e.flows() {
            Style::new().blue()
        } else {
            Style::new().red()
        }
    };
    if let Some(i) = work.iter().find(|i| i.issue.key() == r.key()) {
        let (icon, name, style) = i.phase.look();
        let slots: Vec<String> = i.slots.iter().map(usize::to_string).collect();
        let slots = match slots.len() {
            0 => String::new(),
            1 => format!(" in slot {}", slots[0]),
            _ => format!(" in slots {}", slots.join("+")),
        };
        let since = i
            .since
            .map(|t| format!(" for {}", ago(t)))
            .unwrap_or_default();
        let note = i
            .note
            .as_ref()
            .map(|n| format!(": {n}"))
            .unwrap_or_default();
        why.push((fg_only(style), format!("{icon} {name}{slots}{since}{note}")));
    }
    for a in asks.iter().filter(|a| a.issue.key() == r.key()) {
        why.push((fg_only(a.style), format!("{}: {}", a.tag, a.what)));
    }
    for s in v.stalls.iter().filter(|s| s.at.key() == r.key()) {
        let held: Vec<IssueRef> = s.tree.iter().map(|l| l.issue.clone()).collect();
        let more = held.len().saturating_sub(8);
        let mut names = v.names(&held[..held.len().min(8)], r);
        if more > 0 {
            names.push_str(&format!(" and {more} more"));
        }
        why.push((
            end_style(&s.end),
            format!("{}; holds back {}: {names}", s.end.describe(), s.held),
        ));
    }
    for s in v
        .stalls
        .iter()
        .filter(|s| s.at.key() != r.key() && s.tree.iter().any(|l| l.issue.key() == r.key()))
    {
        why.push((
            end_style(&s.end),
            format!("waits on {}: {}", v.rel(&s.at, r), s.end.describe()),
        ));
        if !s.end.flows() {
            relate(&s.at, format!("{}: {}", v.name(&s.at), s.end.describe()));
        }
    }
    if v.status.epics.iter().any(|e| e.issue.key() == r.key()) {
        for a in asks
            .iter()
            .filter(|a| a.issue.key() != r.key() && within(v, &a.issue, r))
        {
            why.push((
                fg_only(a.style),
                format!("{} {}: {}", a.tag, v.rel(&a.issue, r), a.what),
            ));
            relate(
                &a.issue,
                format!("{} {}: {}", a.tag, v.name(&a.issue), title_of(v, &a.issue)),
            );
        }
    }
    let repo = cfg.repo(&r.repo);
    overlay::Context {
        why,
        related,
        watched: repo.is_some(),
        merge: repo.filter(|c| !c.auto_merge).map(|c| c.merge_method),
    }
}

fn target(r: &IssueRef) -> Option<Target> {
    Some(Target { issue: r.clone() })
}

/// `width` characters, filled by the share of sub-issues done.
fn progress_bar(p: &graph::Progress, width: usize) -> String {
    let full = (p.closed as usize * width) / (p.total.max(1) as usize);
    let full = full.min(width);
    format!("{}{}", "█".repeat(full), "░".repeat(width - full))
}

/// The open epics with their progress, those that wait on you first and in
/// red: `asks` names the epic or something in it.
fn epic_rows(v: &View, asks: &[Ask]) -> Rows {
    let mut out = Rows::default();
    let mut epics: Vec<(&graph::EpicNode, Vec<&Ask>)> = v
        .status
        .epics
        .iter()
        .map(|e| {
            let mine = asks
                .iter()
                .filter(|a| within(v, &a.issue, &e.issue))
                .collect();
            (e, mine)
        })
        .collect();
    epics.sort_by_key(|(e, mine)| (mine.is_empty(), e.issue.key()));
    let w = epics
        .iter()
        .map(|(e, _)| v.name(&e.issue).chars().count().min(NAME_MAX))
        .max()
        .unwrap_or(0);
    for (e, mine) in epics {
        let p = &e.progress;
        let subs = |want: &dyn Fn(&graph::Node) -> bool| {
            v.status
                .graph
                .iter()
                .filter(|n| n.epic.as_ref().is_some_and(|x| x.key() == e.issue.key()) && want(n))
                .count()
        };
        let flying = subs(&|n| phase_of_label(n, false).is_some());
        let ready = subs(&|n| n.state == IssueState::Open && n.has(READY));
        let checking = v
            .locks
            .iter()
            .any(|l| l.kind == Kind::EpicCheck && l.issue.key() == e.issue.key());
        let mut now = Vec::new();
        if checking {
            now.push("being checked".to_string());
        }
        for (n, what) in [(flying, "in flight"), (ready, "ready")] {
            if n > 0 {
                now.push(format!("{n} {what}"));
            }
        }
        let red = Style::new().red().bold();
        let mut spans = vec![
            Span::styled(
                format!("{:<w$} ", clip(&v.name(&e.issue), NAME_MAX)),
                if mine.is_empty() {
                    Style::new().bold()
                } else {
                    red
                },
            ),
            Span::styled(progress_bar(p, 10), Style::new().green()),
            Span::raw(format!(
                " {:<26}",
                format!("{}/{} sub-issues done", p.closed, p.total)
            )),
        ];
        if !mine.is_empty() {
            let what: Vec<String> = mine
                .iter()
                .map(|a| format!("{} {}", a.tag, v.rel(&a.issue, &e.issue)))
                .collect();
            spans.push(Span::styled(
                format!("waits on you: {}  ", what.join(", ")),
                red,
            ));
        }
        if !now.is_empty() {
            spans.push(Span::styled(
                format!("{}  ", now.join(" · ")),
                Style::new().cyan(),
            ));
        }
        spans.push(Span::styled(e.title.clone(), dim()));
        out.push(Line::from(spans), target(&e.issue));
    }
    if out.lines.is_empty() {
        out.push(Line::styled("no open epics", dim()), None);
    }
    out
}

fn needs_you_rows(v: &View, asks: &[Ask]) -> Rows {
    let mut out = Rows::default();
    let w = asks
        .iter()
        .map(|a| v.name(&a.issue).chars().count().min(NAME_MAX))
        .max()
        .unwrap_or(0);
    for a in asks {
        let frees = match a.frees {
            0 => String::new(),
            n => format!("frees {n}"),
        };
        let since = a.since.map(ago).unwrap_or_else(|| "–".into());
        let mut spans = vec![
            Span::styled(format!("{:<8}", a.tag), a.style),
            Span::styled(
                format!("{:<w$} ", clip(&v.name(&a.issue), NAME_MAX)),
                Style::new().bold(),
            ),
            Span::styled(format!("{frees:<9}"), Style::new().green().bold()),
            Span::styled(format!("{since:>5}  "), dim()),
        ];
        if !a.what.is_empty() {
            spans.push(Span::styled(format!("{}  ", a.what), Style::new().white()));
        }
        spans.push(Span::styled(title_of(v, &a.issue), dim()));
        out.push(
            Line::from(spans),
            Some(Target {
                issue: a.issue.clone(),
            }),
        );
    }
    if out.lines.is_empty() {
        out.push(
            Line::styled(
                "Nothing waits on you. Blocker trees: issuewright status --tree",
                dim(),
            ),
            None,
        );
    }
    out
}

/// The last log lines, newest at the bottom, colored by what happened.
fn event_lines(v: &View) -> Vec<Line<'static>> {
    let skip = v.log.len().saturating_sub(EVENTS);
    v.log[skip..]
        .iter()
        .map(|(t, l)| {
            Line::from(vec![
                Span::styled(format!("{} ", time::local_hm(*t)), dim()),
                Span::styled(v.shorten(l), event_style(l)),
            ])
        })
        .collect()
}

fn event_style(l: &str) -> Style {
    let has = |xs: &[&str]| xs.iter().any(|x| l.contains(x));
    if has(&["poll failed", "couldn't", "claim failed", "error"]) {
        Style::new().red()
    } else if has(&[
        "needs-input",
        "needs input",
        "handed the PR back",
        "CI failed",
        "question",
    ]) {
        Style::new().yellow()
    } else if has(&["approved", "CI is green", "is closed"]) {
        Style::new().green()
    } else if has(&["claimed", "reviewing", "resumed", "checking the epic"]) {
        Style::new().cyan()
    } else {
        Style::new()
    }
}

/// How often the Stats tab rereads the log, and the background thread the
/// transcripts.
const STATS_REFRESH: Duration = Duration::from_secs(30);
const TOKENS_REFRESH: Duration = Duration::from_secs(60);

/// The Stats tab's data. The log is small and read on refresh; the
/// transcripts are large, so a thread started on the first visit reads them,
/// then only what was appended.
#[derive(Default)]
struct StatsTab {
    days: Vec<Day>,
    loaded: Option<Instant>,
    tokens: Option<SharedTokens>,
}

impl StatsTab {
    fn refresh(&mut self, cfg: &Config) {
        let shared = self.tokens.get_or_insert_with(|| {
            let shared = Arc::new(Mutex::new(None));
            let (out, cfg) = (Arc::clone(&shared), cfg.clone());
            std::thread::spawn(move || {
                let mut scan = stats::TokenScan::default();
                loop {
                    scan.update(&cfg);
                    if let Ok(mut o) = out.lock() {
                        *o = Some(scan.by_day.clone());
                    }
                    std::thread::sleep(TOKENS_REFRESH);
                }
            });
            shared
        });
        let tokens = shared.lock().ok().and_then(|t| t.clone());
        let fresh = self.loaded.is_some_and(|t| t.elapsed() < STATS_REFRESH);
        // Reread when tokens first arrive, too.
        let had_tokens = self.days.iter().any(|d| d.tokens.output > 0);
        if fresh && (had_tokens || tokens.is_none()) {
            return;
        }
        let mut days = stats::days(&stats::read_log(cfg), time::today());
        if let Ok(h) = crate::state::State::open(cfg.state_dir()).and_then(|s| s.backlog()) {
            stats::add_backlog(&mut days, &h);
        }
        if let Some(t) = &tokens {
            stats::add_tokens(&mut days, t);
        }
        self.days = days;
        self.loaded = Some(Instant::now());
    }

    fn counting_tokens(&self) -> bool {
        self.tokens
            .as_ref()
            .is_some_and(|t| t.lock().map(|t| t.is_none()).unwrap_or(false))
    }
}

fn stats_table(
    header: Vec<&'static str>,
    rows: Vec<Vec<String>>,
    title: &'static str,
) -> Table<'static> {
    let widths: Vec<Constraint> = header
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let w = rows
                .iter()
                .map(|r| r[i].chars().count())
                .chain([h.chars().count()])
                .max()
                .unwrap_or(1);
            Constraint::Length(w as u16)
        })
        .collect();
    let right = |i: usize, c: String| {
        if i == 0 {
            Line::from(c)
        } else {
            Line::from(c).right_aligned()
        }
    };
    let row =
        |cells: Vec<String>| Row::new(cells.into_iter().enumerate().map(|(i, c)| right(i, c)));
    Table::new(rows.into_iter().map(row).collect::<Vec<_>>(), widths)
        .header(row(header.iter().map(|h| h.to_string()).collect()).style(Style::new().bold()))
        .column_spacing(2)
        .block(Block::bordered().title(title).border_style(dim()))
}

/// The tab bar, with the number of undecided issues once it's known.
fn tabs(at: Tab, undecided: Option<usize>) -> Vec<Span<'static>> {
    let tab = |name: String, this: Tab| {
        let style = if at == this {
            Style::new().black().on_cyan().bold()
        } else {
            dim()
        };
        Span::styled(name, style)
    };
    let count = undecided.map(|n| format!("({n}) ")).unwrap_or_default();
    vec![
        tab(" Live 1-3 ".into(), Tab::Live),
        " ".into(),
        tab(" Stats 4 ".into(), Tab::Stats),
        " ".into(),
        tab(format!(" Triage 5 {count}"), Tab::Triage),
        "  ".into(),
    ]
}

/// How many issues nobody has decided on, unknown until the first load is over.
fn undecided_count(list: &triage::List) -> Option<usize> {
    list.loaded_at.map(|_| list.issues().len())
}

/// One line per undecided issue: name, priority, age, what it frees, title.
fn triage_rows(
    v: &View,
    list: &triage::List,
    shown: &[&Undecided],
    frees: &BTreeMap<(String, u64), usize>,
) -> Rows {
    let mut out = Rows::default();
    let w = shown
        .iter()
        .map(|i| v.name(&i.r).chars().count().min(NAME_MAX))
        .max()
        .unwrap_or(0);
    for i in shown {
        let priority = match i.priority {
            p @ 0..=4 => format!("P{p}"),
            _ => "–".into(),
        };
        let style = match i.priority {
            0 | 1 => Style::new().red().bold(),
            2 => Style::new().yellow(),
            _ => dim(),
        };
        let held = match frees.get(&i.r.key()) {
            Some(n) if *n > 0 => format!("frees {n}  "),
            _ => String::new(),
        };
        let line = Line::from(vec![
            Span::styled(
                format!("{:<w$} ", clip(&v.name(&i.r), NAME_MAX)),
                Style::new().bold(),
            ),
            Span::styled(format!("{priority:<2} "), style),
            Span::styled(format!("{:>6}  ", ago(i.created_at)), dim()),
            Span::styled(held, Style::new().green().bold()),
            Span::raw(clean(&i.title)),
        ]);
        out.push(line, target(&i.r));
    }
    if out.lines.is_empty() {
        let why = match (list.loaded_at, list.loading) {
            (_, Some(_)) => "loading…",
            (Some(_), None) if list.errors().is_empty() => "Nothing to decide.",
            (Some(_), None) => "Nothing to decide in the repositories that could be read.",
            (None, None) => "Not loaded; r tries again.",
        };
        out.push(Line::styled(why, dim()), None);
    }
    out
}

/// When the list was last loaded, how far a running load is, and what couldn't
/// be read.
fn triage_status(list: &triage::List, width: usize) -> Vec<Line<'static>> {
    /// Errors shown, and lines of each; the rest of the errors are counted.
    const MOST: usize = 3;
    const LINES: usize = 2;
    let mut state = match list.loaded_at {
        Some(t) => format!("loaded {} ago", ago(t)),
        None => "not loaded yet".into(),
    };
    match list.loading {
        Some((_, 0)) => state.push_str(" · loading…"),
        Some((read, all)) => state.push_str(&format!(" · loading, {read} of {all} repositories")),
        None => {}
    }
    let mut out = vec![Line::styled(state, dim())];
    let errors = list.errors();
    let red = Style::new().red();
    for e in errors.iter().take(MOST) {
        let e = e.split_whitespace().collect::<Vec<_>>().join(" ");
        let lines = wrap(&format!("couldn't read {e}"), width);
        out.extend(lines.into_iter().take(LINES).map(|l| Line::styled(l, red)));
    }
    if errors.len() > MOST {
        let more = format!("and {} more", errors.len() - MOST);
        out.push(Line::styled(more, red));
    }
    out
}

fn draw_triage(f: &mut Frame, v: &View, list: &triage::List, rows: &Rows, app: &mut App) {
    let count = undecided_count(list);
    let mut head = vec![
        Span::styled("issuewright", Style::new().bold()),
        "  ".into(),
    ];
    head.extend(tabs(Tab::Triage, count));
    let mut header = vec![Line::from(head)];
    header.extend(triage_status(list, f.area().width as usize));
    let [top, body, footer] = Layout::vertical([
        Constraint::Length(header.len() as u16),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let width = top.width as usize;
    let header: Vec<Line> = header.iter().map(|l| fit(l, width)).collect();
    f.render_widget(Paragraph::new(header), top);
    let listed = rows.targets.iter().flatten().count();
    let title = vec![format!(" 5 Triage  {listed} undecided ").into()];
    pane(f, body, title, vec![], rows, app, TRIAGE);
    let hint = "Enter read and decide · o GitHub · r reload · ↑↓ select · Esc back · q quit";
    message_or(f, footer, app, hint);
    if let Some(o) = &mut app.reading {
        o.draw(f, |r| v.name(r));
    }
}

/// Days the chart shows: as many as fit, at most the last 30.
fn chart_days(width: u16) -> usize {
    // Three bars of 3, a gap of 1 between them, 2 between days.
    ((width.saturating_sub(2)) / 13).clamp(1, 30) as usize
}

fn draw_stats(f: &mut Frame, s: &StatsTab, app: &App, undecided: Option<usize>) {
    let [head, chart, table, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(12),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let week = &s.days[s.days.len().saturating_sub(7)..];
    let mut head_spans = vec![
        Span::styled("issuewright", Style::new().bold()),
        "  ".into(),
    ];
    head_spans.extend(tabs(Tab::Stats, undecided));
    let mut head_lines = vec![Line::from(
        [
            head_spans,
            vec![
                Span::styled("last 7 days  ", dim()),
                Span::styled(
                    if s.counting_tokens() {
                        "counting tokens in the transcripts…"
                    } else {
                        ""
                    },
                    Style::new().yellow(),
                ),
            ],
        ]
        .concat(),
    )];
    if week.is_empty() {
        head_lines.push(Line::styled("No events in issuewright's log yet.", dim()));
    } else {
        head_lines.push(Line::raw(stats::summary(week)));
    }
    f.render_widget(Paragraph::new(head_lines).wrap(Wrap { trim: true }), head);

    let n = chart_days(chart.width);
    let shown = &s.days[s.days.len().saturating_sub(n)..];
    let mut bars = BarChart::default()
        .block(
            Block::bordered()
                .title(Line::from(vec![
                    " per day: ".into(),
                    Span::styled("started ", Style::new().cyan()),
                    Span::styled("approved ", Style::new().green()),
                    Span::styled("CI red ", Style::new().yellow()),
                ]))
                .border_style(dim()),
        )
        .bar_width(3)
        .bar_gap(1)
        .group_gap(2);
    for d in shown {
        let bar = |v: usize, c: Color| {
            Bar::new(v as u64)
                .style(Style::new().fg(c))
                .value_style(Style::new().fg(Color::Black).bg(c))
        };
        bars = bars.data(
            BarGroup::new(vec![
                bar(d.claimed, Color::Cyan),
                bar(d.approved, Color::Green),
                bar(d.ci_red, Color::Yellow),
            ])
            .label(Line::from(d.date.strftime("%m-%d").to_string()).centered()),
        );
    }
    f.render_widget(bars, chart);

    let [work, flow] = stats::tables(&s.days);
    let [work_area, flow_area] =
        Layout::vertical([Constraint::Fill(1), Constraint::Fill(1)]).areas(table);
    for ((header, rows), area, title) in [
        (work, work_area, " what got done, per day "),
        (
            flow,
            flow_area,
            " how long, what it cost, and the backlog at the day's last poll ",
        ),
    ] {
        f.render_widget(stats_table(header, rows, title), area);
    }
    message_or(
        f,
        footer,
        app,
        "q quit · 1-3 or Esc back to the live panes · r reload · lead: first claim to approval · CI: to CI until green or red, queue included",
    );
}

/// The last message while it's fresh, else the keys.
fn message_or(f: &mut Frame, area: Rect, app: &App, keys: &'static str) {
    let line = match &app.message {
        Some((m, at)) if at.elapsed() < Duration::from_secs(6) => {
            Line::styled(m.clone(), Style::new().yellow())
        }
        _ => Line::styled(keys, dim()),
    };
    f.render_widget(Paragraph::new(line), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::{Entry, Plan};
    use crate::state::Mode;

    fn lock(slot: usize, number: u64, kind: Kind) -> SlotLock {
        SlotLock {
            repo: "o/a".into(),
            slot,
            issue: IssueRef::new("o/a", number),
            mode: Mode::Interactive,
            branch: String::new(),
            name: String::new(),
            tmux_window: Some(format!("@{slot}")),
            pid: None,
            started_at: Timestamp::now(),
            kind,
            review: None,
            done_since: None,
            session_id: None,
        }
    }

    /// A view of `graph`, its ready issues waiting for a slot.
    fn busy_view(graph: Vec<graph::Node>, locks: Vec<SlotLock>) -> View {
        let entries = graph
            .iter()
            .filter(|n| n.has(READY))
            .map(|n| Entry {
                issue: n.issue.clone(),
                title: n.title.clone(),
                epic: None,
                verdict: Verdict::Waiting("no free slot".into()),
                unlocks: 0,
            })
            .collect();
        let mut v = view(Status {
            graph,
            plan: Plan {
                entries,
                ..Plan::default()
            },
            ..Status::default()
        });
        v.locks = locks;
        v
    }

    fn slots(auto_merge: bool) -> Config {
        toml::from_str(&format!(
            "[[repo]]\nname = \"o/a\"\nslots = 4\nauto_merge = {auto_merge}\n"
        ))
        .unwrap()
    }

    fn phases(cfg: &Config, v: &View) -> Vec<(u64, Phase, Vec<usize>)> {
        work_items(cfg, v)
            .into_iter()
            .map(|i| (i.issue.number, i.phase, i.slots))
            .collect()
    }

    #[test]
    fn work_lists_each_issue_once_with_its_phase_and_slots() {
        let mut finished = lock(3, 4, Kind::Implement);
        finished.done_since = Some(Timestamp::now());
        let mut v = busy_view(
            vec![
                node(1, READY, None, &[]),
                node(2, RUNNING, None, &[]),
                node(3, CI, None, &[]),
                node(4, REVIEW, None, &[]),
                // Claimed since the last poll: the label is stale.
                node(5, READY, None, &[]),
                node(6, MERGING, None, &[]),
                node(7, READY, None, &[2]),
                node(8, NEEDS_INPUT, None, &[]),
            ],
            vec![
                lock(1, 2, Kind::Implement),
                lock(2, 5, Kind::Implement),
                finished,
                lock(4, 4, Kind::Review),
            ],
        );
        v.waiting.insert(
            ("o/a".into(), 1),
            Waiting {
                since: Timestamp::now(),
                nudged_at: None,
            },
        );
        assert_eq!(
            phases(&slots(true), &v),
            [
                (2, Phase::Asks, vec![1]),
                (6, Phase::Merging, vec![]),
                (4, Phase::Review, vec![4, 3]),
                (3, Phase::Ci, vec![]),
                (5, Phase::Running, vec![2]),
                (1, Phase::Ready, vec![]),
            ]
        );
    }

    #[test]
    fn a_review_without_auto_merge_is_yours() {
        let v = busy_view(vec![node(1, REVIEW, None, &[])], vec![]);
        assert_eq!(phases(&slots(false), &v)[0].1, Phase::YourReview);
        assert_eq!(phases(&slots(true), &v)[0].1, Phase::Review);
    }

    #[test]
    fn a_session_without_its_window_has_ended() {
        let mut v = busy_view(
            vec![node(1, RUNNING, None, &[])],
            vec![lock(1, 1, Kind::Implement)],
        );
        v.windows = Some(BTreeSet::new());
        assert_eq!(phases(&slots(true), &v)[0].1, Phase::Ended);
    }

    #[test]
    fn half_a_screen_shows_number_and_title() {
        let cfg = slots(true);
        let title = "Show the state of each issue as an icon, in one list";
        let mut running = node(41, RUNNING, None, &[]);
        running.title = title.into();
        let mut long = node(42, CI, None, &[]);
        long.title = "word ".repeat(40);
        let mut v = busy_view(
            vec![running, long, node(43, READY, None, &[])],
            vec![lock(1, 41, Kind::Implement)],
        );
        v.unhealthy = vec![UnhealthySlot {
            repo: "o/a".into(),
            slot: 2,
            error: "damaged worktree".into(),
            since: Timestamp::now(),
            failed_at: Timestamp::now(),
            failures: 1,
        }];
        let work = work_items(&cfg, &v);
        let asks = asks(&cfg, &v);
        let panes = [
            work_rows(&cfg, &v, &work),
            needs_you_rows(&v, &asks),
            epic_rows(&v, &asks),
        ];
        let backend = ratatui::backend::TestBackend::new(80, 36);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| draw(f, &cfg, &v, &work, &panes, &mut App::default(), Some(3)))
            .unwrap();
        let screen = term.backend().to_string();
        let line = |what: &str| {
            screen
                .lines()
                .find(|l| l.contains(what))
                .unwrap_or_else(|| panic!("{what} not in\n{screen}"))
        };
        assert!(line("a#41").contains("● 1 a#41"));
        assert!(line("a#41").contains(title));
        assert!(line("a#42").contains("…│"));
        assert!(line("a#43").contains("○"));
        line("1 Work  1/4 slots");
        line("◐ 1 CI  ● 1 running  ○ 1 ready");
        line("2 free  a ×2");
        assert!(line("damaged worktree").contains("! 2 a "));
    }

    #[test]
    fn fit_cuts_by_columns_and_marks_it() {
        let l = Line::from(vec![Span::raw("ab "), Span::raw("日本語")]);
        assert_eq!(fit(&l, 9).to_string(), "ab 日本語");
        assert_eq!(fit(&l, 8).to_string(), "ab 日本…");
        assert_eq!(fit(&l, 3).to_string(), "ab…");
    }

    #[test]
    fn counts_todays_events() {
        let log = "\
2026-11-22T08:00:00Z mono#1: claimed, slot 1, window @1, branch feat/1-x
2026-11-22T08:30:00Z mono#1: finished (its issue is dispatch:ci), the session exits
2026-11-22T08:40:00Z mono#1: CI failed on o/mono#2 at abc1234, resumed in slot 1, window @2
2026-11-22T09:00:00Z mono#1-review: finished (it handed the PR back), the session exits
2026-11-22T09:10:00Z mono#3: approved, auto-merge enabled on o/mono#4
hint: a continuation line
2026-11-22T09:20:00Z mono#3: its issue is closed, closed its window
";
        let parsed = parse_log(log);
        assert_eq!(parsed.len(), 6);
        let t = count_today(parsed.iter().map(|(_, l)| l.as_str()));
        assert_eq!(
            t,
            Today {
                claimed: 1,
                to_ci: 1,
                ci_red: 1,
                approved: 1,
                closed: 1,
                to_you: 1
            }
        );
    }

    #[test]
    fn sparkline_shows_half_hour_peaks_scaled_to_the_slots() {
        let now: Timestamp = "2026-11-22T12:00:00Z".parse().unwrap();
        let u = |mins: i64, busy| crate::state::Usage {
            at: now - SignedDuration::from_mins(mins),
            busy,
        };
        let s = sparkline(&[u(70, 1), u(40, 2), u(10, 4), u(5, 3)], 4, now, 48);
        assert_eq!(s.chars().count(), 48);
        assert!(s.ends_with("▄█"), "{s}");
        assert!(s.starts_with('·'));
        assert_eq!(sparkline(&[], 4, now, 48), "");
    }

    #[test]
    fn selection_steps_over_lines_without_a_target() {
        let r = |n| target(&IssueRef::new("o/a", n));
        let rows = Rows {
            lines: vec![Line::raw(""); 5],
            targets: vec![None, r(1), None, r(2), r(3)],
        };
        assert_eq!(rows.first(), Some(1));
        assert_eq!(rows.step(1, 1), Some(3));
        assert_eq!(rows.step(3, -1), Some(1));
        assert_eq!(rows.step(1, 99), Some(4));
        assert_eq!(rows.step(4, -99), Some(1));
    }

    #[test]
    fn clip_keeps_the_issue_number() {
        assert_eq!(clip("mono#12", 22), "mono#12");
        assert_eq!(
            clip("terraform-provider-origincloud#51", 22),
            "terraform-provider…#51"
        );
        assert_eq!(
            clip("terraform-provider-origincloud#51", 22)
                .chars()
                .count(),
            22
        );
        assert_eq!(
            clip("terraform-provider-origincloud", 16),
            "terraform-provi…"
        );
    }

    #[test]
    fn common_prefix_ends_at_a_dash() {
        let p = |xs: &[&str]| common_prefix(xs.iter().copied());
        assert_eq!(p(&["acme-api", "acme-web"]), "acme-");
        assert_eq!(p(&["app-one", "apple"]), "");
        assert_eq!(p(&["acme-api"]), "");
        assert_eq!(p(&[]), "");
    }

    fn view(status: Status) -> View {
        View {
            stalls: graph::analyze(&status.graph, &status.plan),
            status,
            locks: vec![],
            windows: None,
            error: None,
            waiting: BTreeMap::new(),
            unhealthy: vec![],
            question_timeout: 0,
            log: vec![],
            prefix: String::new(),
        }
    }

    fn config(extra: &str) -> Config {
        toml::from_str(&format!(
            "{extra}\n[[repo]]\nname = \"o/a\"\nauto_merge = true\n"
        ))
        .unwrap()
    }

    fn node(number: u64, label: &str, epic: Option<u64>, blockers: &[u64]) -> graph::Node {
        graph::Node {
            issue: IssueRef::new("o/a", number),
            title: format!("t{number}"),
            state: IssueState::Open,
            labels: vec![label.into()],
            done: false,
            epic: epic.map(|e| IssueRef::new("o/a", e)),
            blockers: blockers.iter().map(|b| IssueRef::new("o/a", *b)).collect(),
            unreached: vec![],
            unresolved: None,
            lacks_design: false,
            progress: None,
        }
    }

    fn epic(number: u64, closed: u64, total: u64, moving: bool) -> graph::EpicNode {
        graph::EpicNode {
            issue: IssueRef::new("o/a", number),
            title: format!("e{number}"),
            parent: None,
            progress: graph::Progress {
                total,
                closed,
                moving,
            },
        }
    }

    fn text(rows: &Rows) -> Vec<String> {
        rows.lines.iter().map(|l| l.to_string()).collect()
    }

    fn is_red(l: &Line) -> bool {
        l.spans.iter().any(|s| s.style.fg == Some(Color::Red))
    }

    #[test]
    fn an_epic_is_red_only_when_something_in_it_waits_on_you() {
        let cfg = config("");
        let mut blocker = node(1, "", None, &[]);
        blocker.labels.clear();
        blocker.progress = Some(epic(1, 3, 12, true).progress);
        let v = view(Status {
            graph: vec![
                blocker,
                node(11, RUNNING, Some(1), &[]),
                node(12, READY, Some(1), &[]),
                node(30, READY, None, &[1]),
                node(21, NEEDS_INPUT, Some(2), &[]),
            ],
            epics: vec![epic(1, 3, 12, true), epic(2, 0, 4, false)],
            ..Status::default()
        });
        let asks = asks(&cfg, &v);
        assert_eq!(asks.len(), 1);
        assert_eq!((asks[0].tag, asks[0].issue.number), ("answer", 21));

        let rows = epic_rows(&v, &asks);
        let t = text(&rows);
        assert!(t[0].starts_with("a#2 "), "{t:?}");
        assert!(t[0].contains("waits on you: answer #21"), "{t:?}");
        assert!(is_red(&rows.lines[0]));
        assert!(t[1].contains("3/12 sub-issues done"), "{t:?}");
        assert!(t[1].contains("1 in flight · 1 ready"), "{t:?}");
        assert!(!is_red(&rows.lines[1]));
    }

    #[test]
    fn the_overlay_says_why_an_issue_waits_and_points_at_the_blocker() {
        let cfg = config("");
        let v = view(Status {
            graph: vec![
                node(1, STATUS_BLOCKED, None, &[]),
                node(30, READY, None, &[1]),
            ],
            ..Status::default()
        });
        let asks = asks(&cfg, &v);
        let work = work_items(&cfg, &v);

        let waiting = context(&cfg, &v, &work, &asks, &IssueRef::new("o/a", 30));
        let why: Vec<&str> = waiting.why.iter().map(|(_, l)| l.as_str()).collect();
        assert!(
            why.iter()
                .any(|l| l.starts_with("waits on #1: status:blocked")),
            "{why:?}"
        );
        assert_eq!(waiting.related.len(), 1);
        assert_eq!(waiting.related[0].0.number, 1);
        assert!(waiting.watched);
        // The repository has auto_merge: issuewright merges, not you.
        assert_eq!(waiting.merge, None);

        let blocker = context(&cfg, &v, &work, &asks, &IssueRef::new("o/a", 1));
        let why: Vec<&str> = blocker.why.iter().map(|(_, l)| l.as_str()).collect();
        assert!(
            why.iter().any(|l| l.starts_with("unblock: status:blocked")),
            "{why:?}"
        );
        assert!(
            why.iter().any(|l| l.contains("holds back 1: #30")),
            "{why:?}"
        );
        assert!(blocker.related.is_empty());
    }

    #[test]
    fn the_overlay_on_an_epic_points_at_what_in_it_waits_on_you() {
        let cfg = config("");
        let v = view(Status {
            graph: vec![
                node(21, NEEDS_INPUT, Some(2), &[]),
                node(22, READY, Some(2), &[]),
            ],
            epics: vec![epic(2, 0, 2, false)],
            ..Status::default()
        });
        let asks = asks(&cfg, &v);
        let ctx = context(&cfg, &v, &[], &asks, &IssueRef::new("o/a", 2));
        let why: Vec<&str> = ctx.why.iter().map(|(_, l)| l.as_str()).collect();
        assert!(
            why.contains(&"answer #21: it waits for your answer"),
            "{why:?}"
        );
        assert_eq!(ctx.related.len(), 1);
        assert_eq!(ctx.related[0].0.number, 21);
        assert!(
            ctx.related[0].1.starts_with("answer a#21: t21"),
            "{:?}",
            ctx.related
        );
    }

    #[test]
    fn a_blocking_epic_asks_you_once_and_only_when_nothing_moves() {
        let cfg = config("");
        let status = |child: &str| {
            let mut blocker = node(1, "", None, &[]);
            blocker.progress = Some(epic(1, 0, 2, false).progress);
            Status {
                graph: vec![
                    blocker,
                    node(11, child, Some(1), &[]),
                    node(30, READY, None, &[1]),
                ],
                epics: vec![epic(1, 0, 2, false)],
                ..Status::default()
            }
        };
        let tags = |s: Status| -> Vec<(&str, u64)> {
            asks(&cfg, &view(s))
                .iter()
                .map(|a| (a.tag, a.issue.number))
                .collect()
        };
        assert_eq!(tags(status("")), [("unblock", 1)]);
        assert_eq!(tags(status(NEEDS_INPUT)), [("answer", 11)]);
    }

    #[test]
    fn a_rollout_is_yours_only_when_it_cant_be_determined() {
        let cfg = config("");
        let status = |state: StageState| {
            let mut waiting = node(2, READY, None, &[]);
            waiting.unreached = vec![graph::Unreached {
                issue: IssueRef::new("o/a", 1),
                title: "t1".into(),
                stage: Stage::Released,
                state,
            }];
            view(Status {
                graph: vec![waiting],
                ..Status::default()
            })
        };
        let v = status(StageState::NotReleased);
        assert!(asks(&cfg, &v).is_empty());
        let rows = |v: &View| text(&work_rows(&cfg, v, &work_items(&cfg, v)));
        let t = rows(&v);
        assert!(t.last().unwrap().starts_with("◔"), "{t:?}");
        assert!(
            t.last().unwrap().ends_with("to release, holds 1  t1"),
            "{t:?}"
        );

        let v = status(StageState::Unknown("HTTP 502".into()));
        let a = asks(&cfg, &v);
        assert_eq!((a[0].tag, a[0].issue.number, a[0].frees), ("unblock", 1, 1));
        assert!(a[0].what.contains("HTTP 502"), "{}", a[0].what);
        assert!(!rows(&v).iter().any(|l| l.contains("◔")));

        let lagging = StageState::NotDeployed {
            lacking: 1,
            running: 3,
        };
        assert_eq!(
            rollout_note(Stage::Deployed, &lagging, 2),
            "to deploy, 1 of 3 lack it, holds 2"
        );
    }

    #[test]
    fn a_finished_epic_is_yours_to_close_without_epic_checks() {
        let status = Status {
            epics: vec![epic(1, 2, 2, true)],
            ..Status::default()
        };
        let v = view(status);
        assert!(asks(&config(""), &v).is_empty());
        let a = asks(&config("check_epics = false"), &v);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].tag, "close");
        assert!(is_red(&epic_rows(&v, &a).lines[0]));
    }

    #[test]
    fn epics_are_not_listed_as_work() {
        let mut e = node(1, RUNNING, None, &[]);
        e.progress = Some(epic(1, 2, 2, true).progress);
        let v = view(Status {
            graph: vec![e, node(5, RUNNING, None, &[])],
            ..Status::default()
        });
        assert_eq!(phases(&config(""), &v), [(5, Phase::Running, vec![])]);
    }

    #[test]
    fn all_panes_are_drawn() {
        let cfg = config("");
        let v = view(Status {
            graph: vec![node(21, NEEDS_INPUT, Some(2), &[])],
            epics: vec![epic(2, 1, 4, false)],
            ..Status::default()
        });
        let work = work_items(&cfg, &v);
        let asks = asks(&cfg, &v);
        let panes = [
            work_rows(&cfg, &v, &work),
            needs_you_rows(&v, &asks),
            epic_rows(&v, &asks),
        ];
        let backend = ratatui::backend::TestBackend::new(120, 36);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| draw(f, &cfg, &v, &work, &panes, &mut App::default(), Some(3)))
            .unwrap();
        let screen = term.backend().to_string();
        for want in ["2 Needs you", "3 Epics  1", "1/4 sub-issues done", "Events"] {
            assert!(screen.contains(want), "{want} not in\n{screen}");
        }
    }

    #[test]
    fn half_a_screen_shows_the_triage_list() {
        let issue = |number, priority, title: &str| Undecided {
            r: IssueRef::new("o/a", number),
            title: title.into(),
            priority,
            created_at: Timestamp::now() - SignedDuration::from_hours(72),
        };
        let mut blocker = node(7, "", None, &[]);
        blocker.labels.clear();
        let v = view(Status {
            graph: vec![blocker, node(8, READY, None, &[7])],
            ..Status::default()
        });
        let mut list = triage::List::loaded(
            vec![
                issue(5, 1, "Urgent \x1b[31mred"),
                issue(6, 5, &"word ".repeat(40)),
                issue(7, 5, "Holds one up"),
            ],
            &[("o/b", "HTTP 502\ntry later")],
        );
        let frees = v.frees();
        let mut shown = list.issues();
        triage::sort(&mut shown, &frees);
        let rows = triage_rows(&v, &list, &shown, &frees);
        let backend = ratatui::backend::TestBackend::new(80, 20);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        let mut app = App::default();
        term.draw(|f| draw_triage(f, &v, &list, &rows, &mut app))
            .unwrap();
        let screen = term.backend().to_string();
        for want in [
            "Triage 5 (3)",
            "loaded 0s ago",
            "couldn't read o/b: HTTP 502 try later",
            "5 Triage  3 undecided",
            "a#7 –      3d  frees 1  Holds one up",
            "a#5 P1     3d  Urgent red",
            "…│",
        ] {
            assert!(screen.contains(want), "{want} not in\n{screen}");
        }
        assert!(screen.find("a#7") < screen.find("a#5"), "{screen}");

        list.reload();
        assert!(
            triage_status(&list, 80)[0]
                .to_string()
                .ends_with("loading…")
        );
    }

    #[test]
    fn digits_switch_tabs_and_back() {
        let mut app = App::default();
        for (key, tab) in [
            ('5', Tab::Triage),
            ('4', Tab::Stats),
            ('4', Tab::Live),
            ('5', Tab::Triage),
            ('2', Tab::Live),
        ] {
            assert!(app.switch_tab(KeyCode::Char(key)));
            assert_eq!(app.tab, tab);
        }
        assert_eq!(app.focus, 1);
        assert!(!app.switch_tab(KeyCode::Tab));
        app.tab = Tab::Triage;
        assert!(app.switch_tab(KeyCode::Esc));
        assert_eq!(app.tab, Tab::Live);
    }
}
