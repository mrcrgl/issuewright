//! The overlay of the Triage tab: an undecided issue to read, with a button for
//! each decision about it (see [`crate::triage`]).

use std::sync::mpsc::Receiver;

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::config::Config;
use crate::github::{Detail, Linked};
use crate::model::*;
use crate::panel::{Panel, ask, button, clean, dim, reply, wrap};
use crate::triage::{Decision, Undecided};
use crate::watch::ago;

pub struct Overlay {
    pub issue: IssueRef,
    title: String,
    /// Ready issues that wait on it.
    frees: usize,
    loading: Option<Receiver<Result<Detail>>>,
    /// The issue, once loaded. Nothing can be decided before.
    detail: Option<Detail>,
    /// The decision on its way.
    sending: Option<(Decision, Receiver<Result<()>>)>,
    /// Closing waits for a yes.
    confirming: bool,
    /// What went wrong last.
    error: Option<String>,
    /// The picked button. None at first, so that a second Enter can't decide
    /// about an issue nobody has read.
    pick: Option<usize>,
    panel: Panel,
    /// The issues listed below this one when it was last in the list.
    rest: Vec<IssueRef>,
}

/// What the screen does after a key or a reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Stay,
    Close,
    /// Open the next issue.
    Skip,
    /// GitHub has the decision: say so and open the next issue.
    Decided(Decision),
}

/// What a button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    Decide(Decision),
    AskToClose,
    KeepOpen,
    Skip,
}

struct Button {
    key: char,
    text: &'static str,
    press: Press,
}

const fn a_button(key: char, text: &'static str, press: Press) -> Button {
    Button { key, text, press }
}

const DECIDE: [Button; 4] = [
    a_button('R', "Release", Press::Decide(Decision::Release)),
    a_button('P', "Park", Press::Decide(Decision::Park)),
    a_button('C', "Close", Press::AskToClose),
    a_button('S', "Skip", Press::Skip),
];
const CONFIRM: [Button; 2] = [
    a_button('Y', "Close it", Press::Decide(Decision::Close)),
    a_button('N', "Keep it open", Press::KeepOpen),
];

impl Overlay {
    pub fn open(cfg: &Config, issue: &Undecided, frees: usize) -> Self {
        let r = issue.r.clone();
        Self::new(issue, frees, ask(cfg, move |gh| gh.issue_detail(&r)))
    }

    fn new(issue: &Undecided, frees: usize, loading: Receiver<Result<Detail>>) -> Self {
        Self {
            issue: issue.r.clone(),
            title: issue.title.clone(),
            frees,
            loading: Some(loading),
            detail: None,
            sending: None,
            confirming: false,
            error: None,
            pick: None,
            panel: Panel::new(),
            rest: vec![],
        }
    }

    /// Notes what `list` has below this issue. A reload may drop the issue
    /// itself while it is being read; the next one is still known then.
    pub fn follow(&mut self, list: &[&Undecided]) {
        if let Some(at) = list.iter().position(|i| i.r.key() == self.issue.key()) {
            self.rest = list[at + 1..].iter().map(|i| i.r.clone()).collect();
        }
    }

    /// The first issue below this one that `list` still has.
    pub fn next<'a>(&self, list: &[&'a Undecided]) -> Option<&'a Undecided> {
        self.rest
            .iter()
            .find_map(|r| list.iter().find(|i| i.r.key() == r.key()).copied())
    }

    /// Takes in what GitHub answered since the last call.
    pub fn poll(&mut self) -> Outcome {
        if let Some(result) = self.loading.as_ref().and_then(reply) {
            self.loading = None;
            match result {
                Ok(d) => self.detail = Some(d),
                Err(e) => self.error = Some(format!("{e:#}")),
            }
        }
        if let Some((decision, rx)) = &self.sending
            && let Some(result) = reply(rx)
        {
            let decision = *decision;
            self.sending = None;
            match result {
                Ok(()) => return Outcome::Decided(decision),
                Err(e) => self.error = Some(format!("{e:#}")),
            }
        }
        Outcome::Stay
    }

    fn buttons(&self) -> &'static [Button] {
        if self.sending.is_some() {
            &[]
        } else if self.confirming {
            &CONFIRM
        } else if self.detail.is_some() {
            &DECIDE
        } else {
            &DECIDE[3..]
        }
    }

    pub fn key(&mut self, cfg: &Config, k: KeyEvent) -> Outcome {
        let issue = self.issue.clone();
        self.key_with(k, |decision| {
            ask(cfg, move |gh| gh.decide(&issue, decision))
        })
    }

    /// `send` makes a decision on GitHub.
    fn key_with(
        &mut self,
        k: KeyEvent,
        send: impl FnOnce(Decision) -> Receiver<Result<()>>,
    ) -> Outcome {
        if k.modifiers.contains(KeyModifiers::CONTROL) || k.modifiers.contains(KeyModifiers::ALT) {
            return Outcome::Stay;
        }
        let buttons = self.buttons();
        let pressed = match k.code {
            KeyCode::Right | KeyCode::Tab if !buttons.is_empty() => {
                let last = buttons.len() - 1;
                self.pick = Some(self.pick.map_or(0, |p| (p + 1).min(last)));
                None
            }
            KeyCode::Left | KeyCode::BackTab if !buttons.is_empty() => {
                self.pick = Some(self.pick.map_or(0, |p| p.saturating_sub(1)));
                None
            }
            KeyCode::Enter => self.pick.and_then(|p| buttons.get(p)),
            KeyCode::Char(c) => buttons.iter().find(|b| b.key == c.to_ascii_uppercase()),
            _ => None,
        };
        if let Some(b) = pressed {
            self.pick = None;
            self.confirming = b.press == Press::AskToClose;
            match b.press {
                Press::Skip => return Outcome::Skip,
                Press::Decide(d) => {
                    self.error = None;
                    self.sending = Some((d, send(d)));
                }
                Press::AskToClose | Press::KeepOpen => {}
            }
            return Outcome::Stay;
        }
        match k.code {
            // A decision on its way is waited for: its outcome has to be seen.
            KeyCode::Esc | KeyCode::Char('q') if self.sending.is_none() => {
                if !self.confirming {
                    return Outcome::Close;
                }
                self.confirming = false;
                self.pick = None;
            }
            code => self.panel.key(code),
        }
        Outcome::Stay
    }

    /// Draws the issue; `name` gives an issue's short name.
    pub fn draw(&mut self, f: &mut Frame, name: impl Fn(&IssueRef) -> String) {
        let width = Panel::width(f.area());
        let text = self.text(width, &name);
        let below = self.button_lines(width);
        let hint = match (&self.sending, self.confirming) {
            (Some((Decision::Release, _)), _) => "releasing it…",
            (Some((Decision::Park, _)), _) => "parking it…",
            (Some((Decision::Close, _)), _) => "closing it…",
            (None, true) => "Y close it · N or Esc keep it open",
            (None, false) => "letter, or ←→ and Enter · ↑↓ PgUp PgDn scroll · o GitHub · Esc close",
        };
        let title = Line::styled(format!(" {} ", name(&self.issue)), Style::new().bold());
        self.panel.draw(f, title, text, below, hint);
    }

    fn text(&self, width: usize, name: &dyn Fn(&IssueRef) -> String) -> Vec<Line<'static>> {
        let mut out: Vec<Line> = Vec::new();
        let mut add = |text: &str, style: Style| {
            let lines = wrap(text, width);
            out.extend(lines.into_iter().map(|l| Line::styled(l, style)));
        };
        let title = self.detail.as_ref().map_or(&self.title, |d| &d.title);
        add(title, Style::new().bold());
        let Some(d) = &self.detail else {
            if self.loading.is_some() {
                add("asking GitHub…", dim());
            }
            return out;
        };
        let mut facts = format!("{} · opened {} ago", d.author, ago(d.created_at));
        if self.frees > 0 {
            facts.push_str(&format!(" · frees {}", self.frees));
        }
        add(&facts, dim());
        if !d.labels.is_empty() {
            add(&format!("labels: {}", d.labels.join(", ")), dim());
        }
        if let Some(p) = &d.parent {
            add(&format!("epic: {}", linked(p, name)), Style::new().cyan());
        }
        for b in &d.blockers {
            let open = !matches!(&b.status, Ok(s) if s.state == IssueState::ClosedCompleted);
            let style = if open { Style::new().yellow() } else { dim() };
            add(&format!("blocked by {}", linked(b, name)), style);
        }
        add("\n", Style::new());
        // As written, hidden HTML comments included: a session reads them too.
        let body = match d.body.trim() {
            "" => "(no description)",
            b => b,
        };
        add(body, Style::new());
        if !d.comments.is_empty() {
            let count = match d.comments.len() as u64 {
                n if n < d.comment_count => format!("latest {n} of {} comments", d.comment_count),
                1 => "1 comment".into(),
                n => format!("{n} comments"),
            };
            add(&format!("\n── {count} ──"), dim());
        }
        for c in &d.comments {
            let head = format!("\n{} · {} ago", c.author, ago(c.created_at));
            add(&head, Style::new().cyan());
            add(c.body.trim(), Style::new());
        }
        out
    }

    /// The last error and the buttons, as many in a line as fit.
    fn button_lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut out = vec![Line::default()];
        if let Some(e) = &self.error {
            let red = Style::new().red();
            out.extend(wrap(e, width).into_iter().map(|l| Line::styled(l, red)));
        }
        if self.confirming {
            out.push(Line::styled(
                "Close it as not planned?",
                Style::new().bold(),
            ));
        }
        let mut line = Line::default();
        for (i, b) in self.buttons().iter().enumerate() {
            let on = self.pick == Some(i);
            let spans = [
                Span::styled(format!("[ {} ]", b.key), button(on)),
                Span::raw(format!(" {}   ", b.text)),
            ];
            let wide: usize = spans.iter().map(Span::width).sum();
            if line.width() > 0 && line.width() + wide > width {
                out.push(std::mem::take(&mut line));
            }
            line.extend(spans);
        }
        out.push(line);
        out
    }
}

/// An issue's name, title and state in one line.
fn linked(l: &Linked, name: &dyn Fn(&IssueRef) -> String) -> String {
    let r = name(&l.r);
    let s = match &l.status {
        Ok(s) => s,
        Err(why) => return format!("{r} (can't be looked up: {why})"),
    };
    let state = match s.state {
        IssueState::Open => {
            let label = s.labels.iter().find(|l| {
                l.to_lowercase().starts_with("dispatch:") || l.eq_ignore_ascii_case(STATUS_BLOCKED)
            });
            label.map_or("open".into(), |l| format!("open, {l}"))
        }
        IssueState::ClosedCompleted => "done".into(),
        IssueState::ClosedOther => "closed as not planned".into(),
    };
    format!("{r} {} ({state})", clean(&s.title))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::Comment;
    use ratatui::layout::Rect;
    use std::sync::mpsc;

    fn undecided(number: u64) -> Undecided {
        Undecided {
            r: IssueRef::new("o/a", number),
            title: format!("t{number}"),
            priority: 3,
            created_at: jiff::Timestamp::now(),
        }
    }

    fn status(number: u64, state: IssueState, label: &str) -> Linked {
        let r = IssueRef::new("o/a", number);
        Linked {
            status: Ok(IssueStatus {
                r: r.clone(),
                title: format!("title of {number}"),
                state,
                labels: vec![label.into()],
                created_at: jiff::Timestamp::now(),
                closed_at: None,
                merged_pr: None,
                merges: vec![],
            }),
            r,
        }
    }

    fn detail(body: &str) -> Detail {
        Detail {
            title: "A \x1b[31mlong title that says what the issue is about, in more words than fit one line".into(),
            body: body.into(),
            author: "someone".into(),
            created_at: jiff::Timestamp::now(),
            labels: vec!["bug".into(), "priority:P3".into()],
            parent: Some(status(1, IssueState::Open, "")),
            blockers: vec![
                status(2, IssueState::Open, RUNNING),
                status(3, IssueState::ClosedCompleted, ""),
                Linked {
                    r: IssueRef::new("o/a", 4),
                    status: Err("no such issue or pull request".into()),
                },
            ],
            comments: vec![Comment {
                id: "c".into(),
                author: "me".into(),
                body: "the last word".into(),
                created_at: jiff::Timestamp::now(),
            }],
            comment_count: 7,
        }
    }

    fn overlay(result: Result<Detail>) -> Overlay {
        let (tx, rx) = mpsc::channel();
        tx.send(result).unwrap();
        let mut o = Overlay::new(&undecided(9), 2, rx);
        assert_eq!(o.poll(), Outcome::Stay);
        o
    }

    fn screen(o: &mut Overlay) -> String {
        let backend = ratatui::backend::TestBackend::new(80, 30);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| o.draw(f, |r| format!("a#{}", r.number)))
            .unwrap();
        term.backend().to_string()
    }

    /// Presses a key; returns what was decided, if anything.
    fn press(o: &mut Overlay, code: KeyCode, result: Result<()>) -> (Outcome, Option<Decision>) {
        let mut sent = None;
        let out = o.key_with(KeyEvent::new(code, KeyModifiers::NONE), |d| {
            sent = Some(d);
            let (tx, rx) = mpsc::channel();
            tx.send(result).unwrap();
            rx
        });
        (out, sent)
    }

    #[test]
    fn half_a_screen_shows_the_whole_issue() {
        let mut o = overlay(Ok(detail("What's wrong.\n\n- a list")));
        let s = screen(&mut o);
        for want in [
            " a#9 ",
            "A long title that says",
            "in more words than fit one",
            "someone · opened 0s ago · frees 2",
            "labels: bug, priority:P3",
            "epic: a#1 title of 1 (open",
            "blocked by a#2 title of 2 (open, dispatch:running)",
            "blocked by a#3 title of 3 (done)",
            "blocked by a#4 (can't be looked up",
            "- a list",
            "latest 1 of 7 comments",
            "the last word",
            "[ R ] Release   [ P ] Park   [ C ] Close   [ S ] Skip",
            "Esc close",
        ] {
            assert!(s.contains(want), "{want} not in\n{s}");
        }
    }

    #[test]
    fn long_text_scrolls_and_keeps_the_buttons() {
        let mut o = overlay(Ok(detail(&"a line\n".repeat(200))));
        assert!(!screen(&mut o).contains("the last word"));
        for _ in 0..30 {
            press(&mut o, KeyCode::PageDown, Ok(()));
        }
        let s = screen(&mut o);
        assert!(s.contains("the last word") && s.contains("[ R ]"), "{s}");
    }

    #[test]
    fn each_decision_has_a_key_and_a_button() {
        for (key, right, want) in [('r', 1, Decision::Release), ('p', 2, Decision::Park)] {
            let mut o = overlay(Ok(detail("")));
            let sent = press(&mut o, KeyCode::Char(key), Ok(()));
            assert_eq!(sent, (Outcome::Stay, Some(want)));
            // Neither a second decision nor a closed overlay meanwhile.
            assert_eq!(
                press(&mut o, KeyCode::Char('p'), Ok(())),
                (Outcome::Stay, None)
            );
            assert_eq!(press(&mut o, KeyCode::Esc, Ok(())).0, Outcome::Stay);
            assert_eq!(o.poll(), Outcome::Decided(want));

            let mut o = overlay(Ok(detail("")));
            assert_eq!(press(&mut o, KeyCode::Enter, Ok(())).1, None);
            for _ in 0..right {
                press(&mut o, KeyCode::Right, Ok(()));
            }
            assert_eq!(press(&mut o, KeyCode::Enter, Ok(())).1, Some(want));
        }
        let mut o = overlay(Ok(detail("")));
        assert_eq!(
            press(&mut o, KeyCode::Char('s'), Ok(())),
            (Outcome::Skip, None)
        );
    }

    #[test]
    fn closing_asks_first() {
        let mut o = overlay(Ok(detail("")));
        assert_eq!(press(&mut o, KeyCode::Char('c'), Ok(())).1, None);
        let s = screen(&mut o);
        assert!(s.contains("Close it as not planned?"), "{s}");
        for no in [KeyCode::Char('n'), KeyCode::Esc] {
            assert_eq!(press(&mut o, KeyCode::Enter, Ok(())).1, None);
            assert_eq!(press(&mut o, no, Ok(())), (Outcome::Stay, None));
            assert!(screen(&mut o).contains("[ R ]"));
            press(&mut o, KeyCode::Char('c'), Ok(()));
        }
        let sent = press(&mut o, KeyCode::Char('y'), Ok(()));
        assert_eq!(sent.1, Some(Decision::Close));
        assert_eq!(o.poll(), Outcome::Decided(Decision::Close));
    }

    #[test]
    fn a_failed_decision_keeps_the_issue_open_with_the_error() {
        let mut o = overlay(Ok(detail("the body")));
        press(
            &mut o,
            KeyCode::Char('r'),
            Err(anyhow::anyhow!("it has dispatch:running")),
        );
        assert_eq!(o.poll(), Outcome::Stay);
        let s = screen(&mut o);
        for want in ["it has dispatch:running", "the body", "[ R ]"] {
            assert!(s.contains(want), "{want} not in\n{s}");
        }
    }

    #[test]
    fn an_issue_that_cant_be_read_can_only_be_skipped() {
        let mut o = overlay(Err(anyhow::anyhow!("HTTP 502")));
        assert!(screen(&mut o).contains("HTTP 502"));
        assert_eq!(press(&mut o, KeyCode::Char('r'), Ok(())).1, None);
        assert_eq!(press(&mut o, KeyCode::Char('s'), Ok(())).0, Outcome::Skip);
    }

    #[test]
    fn the_next_issue_is_the_one_below_even_after_a_reload() {
        let all: Vec<Undecided> = [8, 9, 10, 11].map(undecided).into();
        let list: Vec<&Undecided> = all.iter().collect();
        let mut o = overlay(Ok(detail("")));
        o.follow(&list);
        assert_eq!(o.next(&list).unwrap().r.number, 10);
        // Reloaded without the open issue and the one below it.
        let list = [&all[0], &all[3]];
        o.follow(&list);
        assert_eq!(o.next(&list).unwrap().r.number, 11);
        assert!(o.next(&list[..1]).is_none());
    }

    #[test]
    fn buttons_wrap_on_a_narrow_screen() {
        let o = overlay(Ok(detail("")));
        let screen = Rect::new(0, 0, 40, 20);
        let lines = o.button_lines(Panel::width(screen));
        assert!(lines.iter().all(|l| l.to_string().trim_end().len() <= 34));
        assert_eq!(lines.len(), 3);
    }
}
