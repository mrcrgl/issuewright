//! The overlay `issuewright watch` opens on an issue: a header with its state
//! and PR, why it waits, its latest comment, its text and sub-issues, and the
//! actions that move it on. A question in the form of [`crate::question`]
//! gets a button per option; at `dispatch:needs-input` a comment can be
//! written in your own words, and sent alone, with `status:blocked`, or as
//! the answer that releases the issue.
//!
//! What it waits on comes from the screen, which knows the graph; the rest
//! from GitHub, asked on a thread of its own so the screen never stalls.
//! An action is picked first and sent with `Enter`, so a single key never
//! changes anything on GitHub.

use std::sync::mpsc::Receiver;

use anyhow::{Context as _, Result};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};

use crate::config::{Config, MergeMethod};
use crate::github::{Gh, IssueDetails, Merged};
use crate::model::*;
use crate::panel::{ask, button, clean, dim, reply, wrap};
use crate::question::{self, Question};

/// What the screen knows about an issue that GitHub doesn't say.
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// Why it waits, or what it does: lines with their style.
    pub why: Vec<(Style, String)>,
    /// Issues to look at instead, as the screen names them: the ends it
    /// waits on, or for an epic what in it waits on you.
    pub related: Vec<(IssueRef, String)>,
    /// issuewright watches its repository, so releasing it starts it.
    pub watched: bool,
    /// You merge its PRs (no `auto_merge`), with this method.
    pub merge: Option<MergeMethod>,
}

pub struct Overlay {
    pub issue: IssueRef,
    title: String,
    ctx: Context,
    state: State,
    /// The picked button. None at first, so that a stray Enter changes
    /// nothing.
    pick: Option<usize>,
    /// Why the last action failed.
    error: Option<String>,
    draft: Draft,
    scroll: usize,
    /// Lines the text can scroll, and lines shown, at the last draw.
    max_scroll: usize,
    page: usize,
}

enum State {
    Loading(Receiver<Result<IssueDetails>>),
    Shown(Box<Shown>),
    /// An action is on its way; what it does.
    Working(Box<Shown>, String, Receiver<Result<String>>),
    Failed(String),
}

struct Shown {
    details: IssueDetails,
    /// The question it waits at `dispatch:needs-input` with.
    question: Option<Question>,
    buttons: Vec<Button>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Button {
    /// The key that picks it: an option's letter, or a digit.
    key: Option<char>,
    label: String,
    act: Act,
}

/// What a button does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Answer the question with this option, and release the issue.
    Answer(usize),
    /// Add `dispatch:ready`.
    Release,
    /// Remove `status:blocked`.
    Unpark,
    /// Swap `dispatch:needs-input` for this label.
    Resume(&'static str),
    /// Merge the open PR at the head shown.
    Merge,
    /// Close as `completed` or `not_planned`.
    Close(&'static str),
    /// Show another issue.
    Open(IssueRef),
    /// Write a comment, to send with one of [`sends`].
    Write,
    /// Comment this, then do what [`After`] says.
    Comment(String, After),
}

/// What a comment written in the overlay does besides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum After {
    /// Nothing: the issue stays where it is.
    Nothing,
    /// Add `status:blocked`, so that issuewright leaves it alone.
    Block,
    /// Swap `dispatch:needs-input` for `dispatch:ready`: the comment is the
    /// answer.
    Release,
}

/// The comment being written, and where the keys go.
#[derive(Debug, Default)]
struct Draft {
    /// The editor is open. Closing it keeps the text.
    open: bool,
    text: String,
    /// Where the next character goes, in bytes.
    cursor: usize,
    /// The picked send button; None while typing.
    send: Option<usize>,
}

/// What the screen does after a key or a reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Stay,
    Close,
    /// Close, and say this.
    Done(String),
    /// Show this issue over this one.
    Open(IssueRef),
}

/// The buttons for what `d` is now, with what the screen knows: the
/// question's options first, then the actions, then the issues to look at.
fn buttons(d: &IssueDetails, q: Option<&Question>, ctx: &Context) -> Vec<Button> {
    let mut acts: Vec<(String, Act)> = Vec::new();
    if d.open {
        let dispatched = ALL_LABELS.iter().any(|l| d.has_label(l));
        let epic = d.sub_total > 0;
        let blocked = d.has_label(STATUS_BLOCKED);
        if blocked {
            acts.push((format!("unpark: remove {STATUS_BLOCKED}"), Act::Unpark));
        }
        let write = (write_label(d, ctx), Act::Write);
        let waits = d.has_label(NEEDS_INPUT);
        if waits {
            // The way to answer in your own words.
            acts.push(write.clone());
        }
        if waits {
            if !d.is_pr && q.is_none() {
                acts.push((
                    format!("release: swap {NEEDS_INPUT} for {READY}, once you answered"),
                    Act::Resume(READY),
                ));
            }
            if d.pr.is_some() {
                acts.push((
                    format!("review again: swap {NEEDS_INPUT} for {REVIEW}"),
                    Act::Resume(REVIEW),
                ));
            }
        }
        if !dispatched && !epic && !blocked && !d.is_pr && ctx.watched {
            acts.push((
                format!("release: label it {READY}, issuewright starts it"),
                Act::Release,
            ));
        }
        if let (Some(m), Some(pr)) = (ctx.merge, &d.pr)
            && d.has_label(REVIEW)
            && !pr.draft
        {
            acts.push((
                format!(
                    "merge {} ({}) at {}",
                    pr.r.short(),
                    m.name(),
                    &pr.head_sha[..pr.head_sha.len().min(7)]
                ),
                Act::Merge,
            ));
        }
        if epic && d.sub_closed >= d.sub_total {
            acts.push((
                "close the epic as completed".into(),
                Act::Close("completed"),
            ));
        }
        if !dispatched && !epic && !d.is_pr {
            acts.push(("close as not planned".into(), Act::Close("not_planned")));
        }
        if !waits {
            acts.push(write);
        }
    }
    for (r, what) in &ctx.related {
        acts.push((format!("→ {what}"), Act::Open(r.clone())));
    }
    let mut out: Vec<Button> = q
        .iter()
        .flat_map(|q| q.choices.iter().enumerate())
        .map(|(i, c)| Button {
            key: Some(c.letter),
            label: match &c.note {
                Some(n) => format!("({n}) {}", c.text),
                None => c.text.clone(),
            },
            act: Act::Answer(i),
        })
        .collect();
    out.extend(
        acts.into_iter()
            .enumerate()
            .map(|(i, (label, act))| Button {
                key: char::from_digit(i as u32 + 1, 10).filter(|_| i < 9),
                label,
                act,
            }),
    );
    out
}

/// Does `act` on GitHub; answers what to say once it is done.
fn run(
    gh: &Gh,
    d: &IssueDetails,
    q: Option<&Question>,
    act: &Act,
    merge: Option<MergeMethod>,
) -> Result<String> {
    let r = &d.r;
    match act {
        Act::Answer(i) => {
            let c = q
                .and_then(|q| q.choices.get(*i))
                .context("no such option")?;
            let id = &d.last_comment().context("no comment to answer")?.id;
            gh.answer(r, id, &c.answer())?;
            Ok(format!(
                "answered {} with {} and released it",
                r.short(),
                c.letter
            ))
        }
        Act::Release => {
            gh.edit_labels(r, &[READY], &[])?;
            Ok(format!("released {}", r.short()))
        }
        Act::Unpark => {
            gh.remove_label(r, STATUS_BLOCKED)?;
            Ok(format!("removed {STATUS_BLOCKED} from {}", r.short()))
        }
        Act::Resume(to) => {
            gh.edit_labels(r, &[to], &[NEEDS_INPUT])?;
            Ok(format!("swapped {NEEDS_INPUT} for {to} on {}", r.short()))
        }
        Act::Merge => {
            let pr = d.pr.as_ref().context("no open PR")?;
            let m = merge.context("issuewright merges this repository's PRs")?;
            Ok(match gh.merge_pr(&pr.r, m, &pr.head_sha)? {
                Merged::Now => format!("merged {}", pr.r.short()),
                Merged::Auto => format!(
                    "auto-merge is on for {}: GitHub merges once its required checks pass",
                    pr.r.short()
                ),
            })
        }
        Act::Close(reason) => {
            gh.close_issue(r, reason)?;
            Ok(format!(
                "closed {} as {}",
                r.short(),
                reason.replace('_', " ")
            ))
        }
        Act::Comment(body, after) => {
            let n = r.short();
            match after {
                After::Nothing => {
                    gh.comment(r, body)?;
                    Ok(format!("commented on {n}"))
                }
                After::Block => {
                    gh.comment(r, body)?;
                    gh.edit_labels(r, &[STATUS_BLOCKED], &[]).with_context(|| {
                        format!("the comment is on {n}, but adding {STATUS_BLOCKED} failed")
                    })?;
                    Ok(format!("commented on {n} and blocked it"))
                }
                After::Release => {
                    match d.last_comment() {
                        // Refuses when the issue moved on since it was read.
                        Some(c) if d.has_label(NEEDS_INPUT) => gh.answer(r, &c.id, body)?,
                        _ => {
                            gh.comment(r, body)?;
                            gh.edit_labels(r, &[READY], &[NEEDS_INPUT])
                                .with_context(|| {
                                    format!("the comment is on {n}, but labeling it {READY} failed")
                                })?;
                        }
                    }
                    Ok(format!("commented on {n} and released it"))
                }
            }
        }
        Act::Open(_) | Act::Write => unreachable!("asks GitHub nothing"),
    }
}

/// The ways to send a comment on `d`: alone, and with what moves it on.
fn sends(d: &IssueDetails, ctx: &Context) -> Vec<(String, After)> {
    let mut out = vec![("comment".to_string(), After::Nothing)];
    let blocked = d.has_label(STATUS_BLOCKED);
    if !blocked {
        out.push((
            format!("comment + block: add {STATUS_BLOCKED}"),
            After::Block,
        ));
    }
    let dispatched = ALL_LABELS.iter().any(|l| d.has_label(l));
    if !d.is_pr && d.has_label(NEEDS_INPUT) {
        out.push((
            format!("comment + release: swap {NEEDS_INPUT} for {READY}"),
            After::Release,
        ));
    } else if !d.is_pr && !dispatched && !blocked && d.sub_total == 0 && ctx.watched {
        out.push((
            format!("comment + release: label it {READY}, issuewright starts it"),
            After::Release,
        ));
    }
    out
}

/// The button that opens the editor, saying what a comment can come with.
fn write_label(d: &IssueDetails, ctx: &Context) -> String {
    let with: Vec<&str> = sends(d, ctx)
        .iter()
        .filter_map(|(_, a)| match a {
            After::Nothing => None,
            After::Block => Some("block"),
            After::Release => Some("release"),
        })
        .collect();
    if with.is_empty() {
        "write a comment".into()
    } else {
        format!(
            "write a comment: send it alone, or {} with it",
            with.join(" or ")
        )
    }
}

impl Draft {
    fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    /// The editor's lines: a title, the text with the cursor while typing,
    /// and the send buttons. Answers them and the line to keep in view.
    fn lines(&self, sends: &[(String, After)], width: usize) -> (Vec<Line<'static>>, usize) {
        let mut out = vec![
            Line::default(),
            Line::styled("Your comment", Style::new().bold().underlined()),
        ];
        let bar = Span::styled("│ ", Style::new().yellow());
        const CURSOR: char = '▏';
        let typing = self.send.is_none();
        let shown = if typing {
            format!(
                "{}{CURSOR}{}",
                &self.text[..self.cursor],
                &self.text[self.cursor..]
            )
        } else if self.text.is_empty() {
            String::new()
        } else {
            self.text.clone()
        };
        let mut focus = out.len();
        let text = wrap(&shown, width.saturating_sub(2));
        for l in text {
            let spans = match l.split_once(CURSOR) {
                Some((a, b)) => {
                    focus = out.len();
                    vec![
                        bar.clone(),
                        Span::raw(a.to_string()),
                        Span::styled(CURSOR.to_string(), Style::new().yellow().bold()),
                        Span::raw(b.to_string()),
                    ]
                }
                None => vec![bar.clone(), Span::raw(l)],
            };
            out.push(Line::from(spans));
        }
        if self.text.is_empty() && !typing {
            out.push(Line::from(vec![bar, Span::styled("(empty)", dim())]));
        }
        let buttons: Vec<Button> = sends
            .iter()
            .enumerate()
            .map(|(i, (label, after))| Button {
                key: char::from_digit(i as u32 + 1, 10),
                label: label.clone(),
                act: Act::Comment(String::new(), *after),
            })
            .collect();
        let at = out.len();
        let lines = button_lines(&buttons, self.send, width);
        if let Some(p) = self.send {
            focus = at + button_row(&lines, p);
        }
        out.extend(lines);
        (out, focus)
    }
}

impl Overlay {
    pub fn open(cfg: &Config, issue: IssueRef, title: String, ctx: Context) -> Self {
        let r = issue.clone();
        let state = State::Loading(ask(cfg, move |gh| gh.issue_details(&r)));
        Self::new(issue, title, ctx, state)
    }

    fn new(issue: IssueRef, title: String, ctx: Context, state: State) -> Self {
        Self {
            issue,
            title,
            ctx,
            state,
            pick: None,
            error: None,
            draft: Draft::default(),
            scroll: 0,
            max_scroll: 0,
            page: 1,
        }
    }

    /// Takes in what GitHub answered since the last call.
    pub fn poll(&mut self) -> Outcome {
        match &self.state {
            State::Loading(rx) => match reply(rx) {
                None => {}
                Some(Ok(details)) => {
                    let question = details
                        .last_comment()
                        .filter(|_| details.open && details.has_label(NEEDS_INPUT))
                        .and_then(|c| question::parse(&c.body));
                    let buttons = buttons(&details, question.as_ref(), &self.ctx);
                    if !details.title.is_empty() {
                        self.title = details.title.clone();
                    }
                    self.state = State::Shown(Box::new(Shown {
                        details,
                        question,
                        buttons,
                    }));
                }
                Some(Err(e)) => self.state = State::Failed(format!("{e:#}")),
            },
            State::Working(_, _, rx) => match reply(rx) {
                None => {}
                Some(Ok(said)) => return Outcome::Done(said),
                Some(Err(e)) => {
                    self.error = Some(format!("{e:#}"));
                    let s = std::mem::replace(&mut self.state, State::Failed(String::new()));
                    if let State::Working(shown, ..) = s {
                        self.state = State::Shown(shown);
                    }
                }
            },
            State::Shown(_) | State::Failed(_) => {}
        }
        Outcome::Stay
    }

    pub fn key(&mut self, cfg: &Config, k: KeyEvent) -> Outcome {
        let merge = self.ctx.merge;
        self.key_with(k, |d, q, act| {
            let (d, q, act) = (d.clone(), q.cloned(), act.clone());
            ask(cfg, move |gh| run(gh, &d, q.as_ref(), &act, merge))
        })
    }

    /// The keys go to the comment being written, `o` and `q` included.
    pub fn typing(&self) -> bool {
        self.draft.open
    }

    /// `send` starts an action on GitHub.
    fn key_with(
        &mut self,
        k: KeyEvent,
        send: impl FnOnce(&IssueDetails, Option<&Question>, &Act) -> Receiver<Result<String>>,
    ) -> Outcome {
        if self.draft.open {
            self.key_draft(k, send);
            return Outcome::Stay;
        }
        // An action on its way is waited for: its outcome has to be seen.
        let working = matches!(self.state, State::Working(..));
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') if !working => return Outcome::Close,
            KeyCode::Down | KeyCode::Char('j') => self.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_by(self.page as isize),
            KeyCode::PageUp => self.scroll_by(-(self.page as isize)),
            _ => {}
        }
        let State::Shown(shown) = &self.state else {
            return Outcome::Stay;
        };
        if shown.buttons.is_empty() {
            return Outcome::Stay;
        }
        let last = shown.buttons.len() - 1;
        match k.code {
            KeyCode::Right | KeyCode::Tab => {
                self.pick = Some(self.pick.map_or(0, |p| (p + 1).min(last)))
            }
            KeyCode::Left | KeyCode::BackTab => {
                self.pick = Some(self.pick.map_or(0, |p| p.saturating_sub(1)))
            }
            KeyCode::Char(c) => {
                let c = c.to_ascii_uppercase();
                if let Some(i) = shown.buttons.iter().position(|b| b.key == Some(c)) {
                    self.pick = Some(i);
                }
            }
            KeyCode::Enter => {
                let Some(b) = self.pick.map(|p| shown.buttons[p].clone()) else {
                    return Outcome::Stay;
                };
                match b.act {
                    Act::Open(r) => return Outcome::Open(r),
                    Act::Write => {
                        self.error = None;
                        self.draft.open = true;
                        self.draft.send = None;
                    }
                    act => {
                        let rx = send(&shown.details, shown.question.as_ref(), &act);
                        self.start(b.label, rx);
                    }
                }
            }
            _ => {}
        }
        Outcome::Stay
    }

    /// Shows `doing` until `rx` answers.
    fn start(&mut self, doing: String, rx: Receiver<Result<String>>) {
        self.error = None;
        let s = std::mem::replace(&mut self.state, State::Failed(String::new()));
        if let State::Shown(shown) = s {
            self.state = State::Working(shown, doing, rx);
        }
    }

    /// A key while the comment editor is open: typing, or with Tab on the
    /// send buttons.
    fn key_draft(
        &mut self,
        k: KeyEvent,
        send: impl FnOnce(&IssueDetails, Option<&Question>, &Act) -> Receiver<Result<String>>,
    ) {
        let State::Shown(shown) = &self.state else {
            // A comment on its way is waited for.
            return;
        };
        match k.code {
            KeyCode::PageDown => return self.scroll_by(self.page as isize),
            KeyCode::PageUp => return self.scroll_by(-(self.page as isize)),
            _ => {}
        }
        let sends = sends(&shown.details, &self.ctx);
        let d = &mut self.draft;
        let Some(pick) = d.send else {
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            match k.code {
                KeyCode::Esc => d.open = false,
                KeyCode::Tab => d.send = Some(0),
                KeyCode::Enter => d.insert('\n'),
                KeyCode::Backspace => {
                    if let Some(c) = d.text[..d.cursor].chars().next_back() {
                        d.cursor -= c.len_utf8();
                        d.text.remove(d.cursor);
                    }
                }
                KeyCode::Delete if d.cursor < d.text.len() => {
                    d.text.remove(d.cursor);
                }
                KeyCode::Left => {
                    d.cursor -= d.text[..d.cursor]
                        .chars()
                        .next_back()
                        .map_or(0, char::len_utf8)
                }
                KeyCode::Right => {
                    d.cursor += d.text[d.cursor..].chars().next().map_or(0, char::len_utf8)
                }
                KeyCode::Home => d.cursor = d.text[..d.cursor].rfind('\n').map_or(0, |i| i + 1),
                KeyCode::End => {
                    d.cursor += d.text[d.cursor..]
                        .find('\n')
                        .unwrap_or(d.text.len() - d.cursor)
                }
                KeyCode::Char('u') if ctrl => {
                    d.text.clear();
                    d.cursor = 0;
                }
                KeyCode::Char(c) if !ctrl => d.insert(c),
                _ => {}
            }
            return;
        };
        let last = sends.len() - 1;
        match k.code {
            KeyCode::Esc | KeyCode::BackTab => d.send = None,
            KeyCode::Right | KeyCode::Tab => d.send = Some((pick + 1).min(last)),
            KeyCode::Left => d.send = Some(pick.saturating_sub(1)),
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i <= last {
                    d.send = Some(i);
                }
            }
            KeyCode::Enter => {
                let body = d.text.trim().to_string();
                if body.is_empty() {
                    self.error =
                        Some("write something first: Shift-Tab goes back to the text".into());
                    return;
                }
                let (label, after) = sends[pick].clone();
                let act = Act::Comment(body, after);
                let rx = send(&shown.details, shown.question.as_ref(), &act);
                self.start(label, rx);
            }
            _ => {}
        }
    }

    fn scroll_by(&mut self, by: isize) {
        self.scroll = self.scroll.saturating_add_signed(by).min(self.max_scroll);
    }

    pub fn draw(&mut self, f: &mut Frame, name: &str) {
        let area = centered(f.area());
        f.render_widget(Clear, area);
        let urgent = self.ctx.why.iter().any(|(s, _)| s.fg == Some(Color::Red));
        let block = Block::bordered()
            .title(Line::from(vec![
                Span::styled(format!(" {name} "), Style::new().bold()),
                Span::raw(format!("{} ", clean(&self.title))),
            ]))
            .border_style(if urgent {
                Style::new().red()
            } else {
                Style::new().yellow()
            });
        let inner = block.inner(area);
        f.render_widget(block, area);
        let width = inner.width as usize;
        let mut head: Vec<Line> = Vec::new();
        let mut text: Vec<Line> = Vec::new();
        let mut buttons: Vec<Line> = Vec::new();
        let mut focus_row = 0;
        let section = |text: &mut Vec<Line>, title: &str| {
            if !text.is_empty() {
                text.push(Line::default());
            }
            text.push(Line::styled(
                title.to_string(),
                Style::new().bold().underlined(),
            ));
        };
        if !self.ctx.why.is_empty() {
            section(&mut text, "Why it waits");
            for (style, l) in &self.ctx.why {
                text.extend(wrap(l, width).into_iter().map(|l| Line::styled(l, *style)));
            }
        }
        let hint = match &self.state {
            State::Loading(_) => {
                head.push(Line::styled("asking GitHub…", dim()));
                "o open on GitHub · Esc close".to_string()
            }
            State::Failed(e) => {
                head.extend(
                    wrap(e, width)
                        .into_iter()
                        .map(|l| Line::styled(l, Style::new().red())),
                );
                "o open on GitHub · Esc close".to_string()
            }
            State::Shown(s) | State::Working(s, ..) => {
                head.extend(header(&s.details, width));
                body(&mut text, s, width, section);
                let (lines, focus) = if self.draft.open {
                    self.draft.lines(&sends(&s.details, &self.ctx), width)
                } else {
                    let lines = button_lines(&s.buttons, self.pick, width);
                    let focus = self.pick.map_or(0, |p| button_row(&lines, p));
                    (lines, focus)
                };
                buttons = lines;
                focus_row = focus;
                match (&self.state, self.pick) {
                    (State::Working(_, doing, _), _) => format!("{doing}…"),
                    _ if self.draft.open && self.draft.send.is_none() => {
                        "type · Enter new line · Tab to the send buttons · Ctrl-U clear · Esc back, the text stays"
                            .into()
                    }
                    _ if self.draft.open => {
                        "Enter send it · key or ←→ pick another · Shift-Tab back to the text".into()
                    }
                    _ if s.buttons.is_empty() => {
                        "nothing to do here: o open on GitHub · ↑↓ PgUp PgDn scroll · Esc close"
                            .into()
                    }
                    (_, None) => {
                        "key or ←→ pick an action · ↑↓ PgUp PgDn scroll · o open on GitHub · Esc close"
                            .into()
                    }
                    (_, Some(p)) => match &s.buttons[p].act {
                        Act::Open(_) => "Enter show it · key or ←→ pick another · Esc close".into(),
                        _ => "Enter do it on GitHub · key or ←→ pick another · Esc close".into(),
                    },
                }
            }
        };
        if let Some(e) = &self.error {
            head.extend(
                wrap(e, width)
                    .into_iter()
                    .map(|l| Line::styled(l, Style::new().red().bold())),
            );
        }
        // The text keeps a few lines however many buttons there are.
        let room = (inner.height as usize).saturating_sub(head.len() + 5);
        let [top, body_area, options, footer] = Layout::vertical([
            Constraint::Length(head.len() as u16 + 1),
            Constraint::Min(0),
            Constraint::Length(buttons.len().min(room) as u16),
            Constraint::Length(1),
        ])
        .areas(inner);
        self.page = (body_area.height as usize).max(1);
        self.max_scroll = text.len().saturating_sub(body_area.height as usize);
        self.scroll = self.scroll.min(self.max_scroll);
        let shown: Vec<Line> = text.into_iter().skip(self.scroll).collect();
        f.render_widget(Paragraph::new(head), top);
        f.render_widget(Paragraph::new(shown), body_area);
        // The picked button, or the cursor, stays in view.
        let skip = focus_row.saturating_sub(options.height as usize / 2);
        let buttons: Vec<Line> = buttons.into_iter().skip(skip).collect();
        f.render_widget(Paragraph::new(buttons), options);
        f.render_widget(Paragraph::new(Line::styled(hint, dim())), footer);
    }
}

/// The issue's state, labels, PR and progress, in a line or two.
fn header(d: &IssueDetails, width: usize) -> Vec<Line<'static>> {
    let mut spans: Vec<Span> = Vec::new();
    let sep = || Span::styled(" · ", dim());
    let (state, style) = match (d.open, d.state_reason.as_deref()) {
        (true, _) => ("open", Style::new().black().on_green().bold()),
        (false, Some("NOT_PLANNED")) => ("closed, not planned", Style::new().black().on_gray()),
        (false, Some("DUPLICATE")) => ("closed, duplicate", Style::new().black().on_gray()),
        (false, _) if d.is_pr => ("closed or merged", Style::new().black().on_magenta()),
        (false, _) => ("closed", Style::new().black().on_magenta()),
    };
    spans.push(Span::styled(format!(" {state} "), style));
    let labels: Vec<&String> = d
        .labels
        .iter()
        .filter(|l| {
            l.starts_with("dispatch:") || l.starts_with("status:") || l.starts_with("type:")
        })
        .collect();
    for l in labels {
        spans.push(sep());
        let style = match l.as_str() {
            NEEDS_INPUT | STATUS_BLOCKED => Style::new().yellow().bold(),
            READY => Style::new().white(),
            _ => Style::new().cyan(),
        };
        spans.push(Span::styled(l.clone(), style));
    }
    if let Some(pr) = &d.pr {
        spans.push(sep());
        let mut what = vec![if d.is_pr {
            "PR".to_string()
        } else {
            format!("PR {}", pr.r.short())
        }];
        if pr.draft {
            what.push("draft".into());
        }
        let (ci, ci_style) = match pr.checks.as_deref() {
            Some("SUCCESS") => ("CI green", Style::new().green()),
            Some("FAILURE" | "ERROR") => ("CI red", Style::new().red().bold()),
            Some("PENDING" | "EXPECTED") => ("CI running", Style::new().blue()),
            _ => ("no checks", dim()),
        };
        spans.push(Span::styled(what.join(" "), Style::new().magenta().bold()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(ci, ci_style));
        match pr.review.as_deref() {
            Some("APPROVED") => spans.push(Span::styled(", approved", Style::new().green())),
            Some("CHANGES_REQUESTED") => {
                spans.push(Span::styled(", changes requested", Style::new().yellow()))
            }
            Some("REVIEW_REQUIRED") => spans.push(Span::styled(", review required", dim())),
            _ => {}
        }
        if pr.mergeable.as_deref() == Some("CONFLICTING") {
            spans.push(Span::styled(", conflicts", Style::new().red().bold()));
        }
    } else if d.open && !d.is_pr {
        spans.push(sep());
        spans.push(Span::styled("no open PR", dim()));
    }
    if d.sub_total > 0 {
        spans.push(sep());
        spans.push(Span::styled(
            format!("{}/{} sub-issues done", d.sub_closed, d.sub_total),
            Style::new().green(),
        ));
    }
    spans.push(sep());
    let since = d
        .created_at
        .map(|t| format!(", {} ago", crate::watch::ago(t)))
        .unwrap_or_default();
    spans.push(Span::styled(format!("by {}{since}", d.author), dim()));
    // Spans wrap as a whole, so that no label is cut in two.
    let mut out = vec![Line::default()];
    let mut at = 0;
    for s in spans {
        let w = s.width();
        if at + w > width && at > 0 {
            out.push(Line::default());
            at = 0;
        }
        at += w;
        out.last_mut().unwrap().push_span(s);
    }
    out
}

/// The question or latest comment, the text, and the sub-issues.
fn body(
    text: &mut Vec<Line<'static>>,
    s: &Shown,
    width: usize,
    section: impl Fn(&mut Vec<Line<'static>>, &str),
) {
    let d = &s.details;
    if let Some(c) = d.last_comment() {
        let title = if s.question.is_some() {
            "Question"
        } else if d.has_label(NEEDS_INPUT) {
            "What it needs"
        } else {
            "Latest comment"
        };
        section(text, title);
        text.push(Line::styled(
            format!("{} · {} ago", c.author, crate::watch::ago(c.created_at)),
            dim(),
        ));
        match &s.question {
            Some(q) => {
                text.extend(
                    wrap(&q.text, width)
                        .into_iter()
                        .map(|l| Line::styled(l, Style::new().bold())),
                );
                if !q.context.is_empty() {
                    text.push(Line::default());
                    text.extend(wrap(&q.context, width).into_iter().map(Line::from));
                }
            }
            None => text.extend(
                wrap(&question::plain(&c.body), width)
                    .into_iter()
                    .map(Line::from),
            ),
        }
    }
    section(text, "Description");
    let b = question::plain(&d.body);
    if b.is_empty() {
        text.push(Line::styled("no description", dim()));
    } else {
        text.extend(wrap(&b, width).into_iter().map(Line::from));
    }
    // The latest is shown above.
    let earlier = &d.comments[..d.comments.len().saturating_sub(1)];
    if !earlier.is_empty() {
        let older = d.comment_count.saturating_sub(d.comments.len() as u64);
        section(text, &format!("Earlier comments ({})", d.comment_count - 1));
        if older > 0 {
            text.push(Line::styled(
                format!("… {older} older on GitHub (o)"),
                dim(),
            ));
        }
        for c in earlier {
            text.push(Line::default());
            text.push(Line::styled(
                format!("{} · {} ago", c.author, crate::watch::ago(c.created_at)),
                Style::new().bold(),
            ));
            let b = question::plain(&c.body);
            text.extend(wrap(&b, width).into_iter().map(Line::from));
        }
    }
    if !d.sub_issues.is_empty() {
        section(
            text,
            &format!("Sub-issues {}/{}", d.sub_closed, d.sub_total),
        );
        for sub in &d.sub_issues {
            let label = sub
                .labels
                .iter()
                .find(|l| l.starts_with("dispatch:") || l.as_str() == STATUS_BLOCKED)
                .cloned()
                .unwrap_or_default();
            let name = if sub.r.repo.eq_ignore_ascii_case(&d.r.repo) {
                format!("#{}", sub.r.number)
            } else {
                sub.r.short()
            };
            let line = if sub.open {
                Line::from(vec![
                    Span::raw(format!("○ {name} ")),
                    Span::styled(format!("{label} "), Style::new().cyan()),
                    Span::raw(sub.title.clone()),
                ])
            } else {
                Line::styled(format!("✓ {name} {}", sub.title), dim())
            };
            text.push(line);
        }
        if d.sub_total as usize > d.sub_issues.len() {
            text.push(Line::styled(
                format!("… and {} more", d.sub_total as usize - d.sub_issues.len()),
                dim(),
            ));
        }
    }
}

/// The buttons, the picked one filled, with an empty line around.
fn button_lines(bs: &[Button], pick: Option<usize>, width: usize) -> Vec<Line<'static>> {
    let mut out = vec![Line::default()];
    for (i, b) in bs.iter().enumerate() {
        let on = pick == Some(i);
        let style = match (&b.act, on) {
            (Act::Open(_), false) => Style::new().cyan().bold().bg(Color::Indexed(237)),
            _ => button(on),
        };
        let key = b.key.unwrap_or(' ');
        for (j, l) in wrap(&b.label, width.saturating_sub(6))
            .into_iter()
            .enumerate()
        {
            let label = if j == 0 {
                Span::styled(format!("[ {key} ]"), style)
            } else {
                Span::raw("     ")
            };
            let text = if on {
                Style::new().bold()
            } else {
                Style::new()
            };
            out.push(Line::from(vec![label, " ".into(), Span::styled(l, text)]));
        }
    }
    out.push(Line::default());
    out
}

/// The line of `lines` the button `i` starts on.
fn button_row(lines: &[Line], i: usize) -> usize {
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.spans.first().is_some_and(|s| s.content.starts_with("[ ")))
        .nth(i)
        .map_or(0, |(at, _)| at)
}

fn centered(screen: Rect) -> Rect {
    let width = screen.width.saturating_sub(4).min(120);
    let height = screen.height.saturating_sub(2).min(48);
    Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Comment, PrDetails, SubIssue};
    use std::sync::mpsc;

    const QUESTION: &str = "**Question:** Drop the field?\n- **A (recommended):** Yes, old clients break.\n\
                        - **B:** No, it stays.\n\n<details>\n<summary>Context</summary>\n\nNobody reads it.\n\n</details>";

    fn details(labels: &[&str], comment: Option<&str>) -> IssueDetails {
        IssueDetails {
            r: IssueRef::new("o/a", 21),
            is_pr: false,
            title: "a title".into(),
            body: "The body.\n<!-- hidden -->".into(),
            open: true,
            state_reason: None,
            author: "me".into(),
            created_at: None,
            labels: labels.iter().map(|l| l.to_string()).collect(),
            comments: comment
                .map(|b| Comment {
                    id: "c1".into(),
                    author: "bot".into(),
                    body: b.into(),
                    created_at: jiff::Timestamp::now(),
                })
                .into_iter()
                .collect(),
            comment_count: comment.is_some() as u64,
            sub_issues: vec![],
            sub_total: 0,
            sub_closed: 0,
            pr: None,
        }
    }

    fn pr() -> PrDetails {
        PrDetails {
            r: IssueRef::new("o/a", 34),
            draft: false,
            head_sha: "abcdef1234".into(),
            checks: Some("SUCCESS".into()),
            review: Some("REVIEW_REQUIRED".into()),
            mergeable: Some("MERGEABLE".into()),
        }
    }

    fn overlay_with(d: IssueDetails, ctx: Context) -> Overlay {
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(d)).unwrap();
        let mut o = Overlay::new(
            IssueRef::new("o/a", 21),
            "a title".into(),
            ctx,
            State::Loading(rx),
        );
        assert_eq!(o.poll(), Outcome::Stay);
        o
    }

    fn overlay(body: &str) -> Overlay {
        overlay_with(details(&[NEEDS_INPUT], Some(body)), Context::default())
    }

    fn screen(o: &mut Overlay) -> String {
        let backend = ratatui::backend::TestBackend::new(110, 40);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| o.draw(f, "a#21")).unwrap();
        term.backend().to_string()
    }

    fn acts(o: &Overlay) -> Vec<Act> {
        match &o.state {
            State::Shown(s) => s.buttons.iter().map(|b| b.act.clone()).collect(),
            _ => panic!("not shown"),
        }
    }

    /// Presses a key; returns what was sent, if anything.
    fn press(o: &mut Overlay, code: KeyCode, result: Result<String>) -> (Outcome, Option<Act>) {
        let mut sent = None;
        let out = o.key_with(KeyEvent::new(code, KeyModifiers::NONE), |_, _, act| {
            sent = Some(act.clone());
            let (tx, rx) = mpsc::channel();
            tx.send(result).unwrap();
            rx
        });
        (out, sent)
    }

    #[test]
    fn shows_the_question_with_a_button_per_option() {
        let s = screen(&mut overlay(QUESTION));
        for want in [
            "a#21",
            "a title",
            "open",
            NEEDS_INPUT,
            "Drop the field?",
            "[ A ] (recommended) Yes, old clients break.",
            "[ B ] No, it stays.",
            "Nobody reads it.",
            "The body.",
        ] {
            assert!(s.contains(want), "{want} not in\n{s}");
        }
        assert!(!s.contains("hidden"), "{s}");
    }

    #[test]
    fn answers_only_after_a_pick() {
        let mut o = overlay(QUESTION);
        assert_eq!(
            press(&mut o, KeyCode::Enter, Ok("x".into())),
            (Outcome::Stay, None)
        );
        press(&mut o, KeyCode::Char('b'), Ok("x".into()));
        let (_, sent) = press(&mut o, KeyCode::Enter, Ok("answered".into()));
        assert_eq!(sent, Some(Act::Answer(1)));
        // Neither a second action nor a closed overlay before the outcome.
        assert_eq!(
            press(&mut o, KeyCode::Enter, Ok("x".into())),
            (Outcome::Stay, None)
        );
        assert_eq!(press(&mut o, KeyCode::Esc, Ok("x".into())).0, Outcome::Stay);
        assert_eq!(o.poll(), Outcome::Done("answered".into()));
    }

    #[test]
    fn a_failed_action_stays_on_screen_and_can_be_retried() {
        let mut o = overlay(QUESTION);
        press(&mut o, KeyCode::Right, Ok("x".into()));
        press(&mut o, KeyCode::Enter, Err(anyhow::anyhow!("HTTP 502")));
        assert_eq!(o.poll(), Outcome::Stay);
        let s = screen(&mut o);
        assert!(s.contains("HTTP 502") && s.contains("[ A ]"), "{s}");
        let (_, sent) = press(&mut o, KeyCode::Enter, Ok("x".into()));
        assert_eq!(sent, Some(Act::Answer(0)));
    }

    #[test]
    fn a_comment_without_options_offers_to_release() {
        let mut o = overlay("The merge failed: conflicts.");
        let s = screen(&mut o);
        assert!(s.contains("The merge failed: conflicts."), "{s}");
        assert!(s.contains("What it needs"), "{s}");
        assert_eq!(acts(&o), [Act::Write, Act::Resume(READY)]);
    }

    fn typed(o: &mut Overlay, text: &str) {
        for c in text.chars() {
            let code = if c == '\n' {
                KeyCode::Enter
            } else {
                KeyCode::Char(c)
            };
            press(o, code, Ok("x".into()));
        }
    }

    /// Opens the editor of an overlay on a question.
    fn writing() -> Overlay {
        let mut o = overlay(QUESTION);
        press(&mut o, KeyCode::Char('1'), Ok("x".into()));
        press(&mut o, KeyCode::Enter, Ok("x".into()));
        assert!(o.typing());
        o
    }

    #[test]
    fn writes_a_comment_with_any_key_and_sends_it_with_a_pick() {
        let mut o = writing();
        // Keys that act elsewhere are text here.
        typed(&mut o, "quit? no, b.\nsecond line");
        let s = screen(&mut o);
        assert!(s.contains("Your comment"), "{s}");
        assert!(
            s.contains("│ quit? no, b.") && s.contains("│ second line▏"),
            "{s}"
        );
        assert!(!s.contains("[ A ]"), "the answer buttons make way: {s}");
        press(&mut o, KeyCode::Tab, Ok("x".into()));
        let s = screen(&mut o);
        for want in [
            "[ 1 ] comment",
            "[ 2 ] comment + block: add status:blocked",
            "[ 3 ] comment + release: swap dispatch:needs-input for dispatch:ready",
        ] {
            assert!(s.contains(want), "{want} not in\n{s}");
        }
        press(&mut o, KeyCode::Char('2'), Ok("x".into()));
        let (out, sent) = press(&mut o, KeyCode::Enter, Ok("blocked".into()));
        assert_eq!(out, Outcome::Stay);
        assert_eq!(
            sent,
            Some(Act::Comment(
                "quit? no, b.\nsecond line".into(),
                After::Block
            ))
        );
        // Nothing more is typed or sent while it is on its way.
        assert_eq!(press(&mut o, KeyCode::Enter, Ok("x".into())).1, None);
        assert_eq!(o.poll(), Outcome::Done("blocked".into()));
    }

    #[test]
    fn edits_at_the_cursor_and_keeps_the_text_when_closed() {
        let mut o = writing();
        typed(&mut o, "helo");
        press(&mut o, KeyCode::Left, Ok("x".into()));
        typed(&mut o, "l");
        press(&mut o, KeyCode::End, Ok("x".into()));
        press(&mut o, KeyCode::Backspace, Ok("x".into()));
        typed(&mut o, "ö!");
        press(&mut o, KeyCode::Esc, Ok("x".into()));
        assert!(!o.typing());
        assert!(screen(&mut o).contains("[ A ]"));
        press(&mut o, KeyCode::Char('1'), Ok("x".into()));
        press(&mut o, KeyCode::Enter, Ok("x".into()));
        assert!(screen(&mut o).contains("│ hellö!▏"));
        press(&mut o, KeyCode::Tab, Ok("x".into()));
        let (_, sent) = press(&mut o, KeyCode::Enter, Ok("x".into()));
        assert_eq!(sent, Some(Act::Comment("hellö!".into(), After::Nothing)));
    }

    #[test]
    fn an_empty_comment_is_not_sent_and_a_failed_one_stays() {
        let mut o = writing();
        typed(&mut o, "  ");
        press(&mut o, KeyCode::Tab, Ok("x".into()));
        assert_eq!(press(&mut o, KeyCode::Enter, Ok("x".into())).1, None);
        assert!(screen(&mut o).contains("write something first"));
        press(&mut o, KeyCode::BackTab, Ok("x".into()));
        typed(&mut o, "yes");
        press(&mut o, KeyCode::Tab, Ok("x".into()));
        press(&mut o, KeyCode::Char('3'), Ok("x".into()));
        let (_, sent) = press(&mut o, KeyCode::Enter, Err(anyhow::anyhow!("HTTP 502")));
        assert_eq!(sent, Some(Act::Comment("yes".into(), After::Release)));
        o.poll();
        let s = screen(&mut o);
        assert!(s.contains("HTTP 502") && s.contains("│   yes"), "{s}");
        assert!(o.typing());
    }

    #[test]
    fn a_blocked_pr_is_neither_blocked_nor_released_again() {
        let mut d = details(&[NEEDS_INPUT, STATUS_BLOCKED], None);
        d.is_pr = true;
        assert_eq!(
            sends(&d, &Context::default())
                .into_iter()
                .map(|(_, a)| a)
                .collect::<Vec<_>>(),
            [After::Nothing]
        );
    }

    #[test]
    fn offers_what_unblocks_the_issue() {
        let watched = Context {
            watched: true,
            ..Context::default()
        };
        // Open without a dispatch label.
        let o = overlay_with(details(&[], None), watched.clone());
        assert_eq!(
            acts(&o),
            [Act::Release, Act::Close("not_planned"), Act::Write]
        );
        // Parked.
        let o = overlay_with(details(&[STATUS_BLOCKED, READY], None), watched.clone());
        assert_eq!(acts(&o), [Act::Unpark, Act::Write]);
        // In a repository issuewright doesn't watch, releasing starts nothing.
        let o = overlay_with(details(&[], None), Context::default());
        assert_eq!(acts(&o), [Act::Close("not_planned"), Act::Write]);
        // A closed issue.
        let mut d = details(&[], None);
        d.open = false;
        assert_eq!(acts(&overlay_with(d, watched)), []);
    }

    #[test]
    fn merges_a_pr_you_review_at_the_head_shown() {
        let mut d = details(&[REVIEW], None);
        d.pr = Some(pr());
        let ctx = Context {
            merge: Some(MergeMethod::Squash),
            ..Context::default()
        };
        let mut o = overlay_with(d.clone(), ctx);
        let s = screen(&mut o);
        assert!(s.contains("PR a#34 CI green, review required"), "{s}");
        assert!(s.contains("[ 1 ] merge a#34 (squash) at abcdef1"), "{s}");
        press(&mut o, KeyCode::Char('1'), Ok("x".into()));
        assert_eq!(
            press(&mut o, KeyCode::Enter, Ok("x".into())).1,
            Some(Act::Merge)
        );
        // With auto_merge, issuewright merges.
        assert_eq!(acts(&overlay_with(d, Context::default())), [Act::Write]);
    }

    #[test]
    fn a_finished_epic_can_be_closed_and_lists_its_sub_issues() {
        let mut d = details(&[], None);
        d.sub_total = 2;
        d.sub_closed = 2;
        d.sub_issues = vec![SubIssue {
            r: IssueRef::new("o/a", 5),
            title: "first part".into(),
            open: false,
            labels: vec![],
        }];
        let mut o = overlay_with(d, Context::default());
        assert_eq!(acts(&o), [Act::Close("completed"), Act::Write]);
        let s = screen(&mut o);
        assert!(
            s.contains("2/2 sub-issues done") && s.contains("✓ #5 first part"),
            "{s}"
        );
        assert!(s.contains("… and 1 more"), "{s}");
    }

    #[test]
    fn related_issues_open_over_this_one_and_why_is_shown() {
        let ctx = Context {
            why: vec![(Style::new().red(), "waits on a#3: status:blocked".into())],
            related: vec![(IssueRef::new("o/a", 3), "a#3 unblock".into())],
            ..Context::default()
        };
        let mut o = overlay_with(details(&[READY], None), ctx);
        let s = screen(&mut o);
        assert!(
            s.contains("Why it waits") && s.contains("waits on a#3"),
            "{s}"
        );
        assert!(s.contains("[ 2 ] → a#3 unblock"), "{s}");
        press(&mut o, KeyCode::Char('2'), Ok("x".into()));
        let (out, sent) = press(&mut o, KeyCode::Enter, Ok("x".into()));
        assert_eq!((out, sent), (Outcome::Open(IssueRef::new("o/a", 3)), None));
    }

    #[test]
    fn long_text_scrolls_to_its_end_and_keeps_the_buttons() {
        let long = QUESTION.replace(
            "Nobody reads it.",
            &"line\n".repeat(80).replace("line", "a line"),
        ) + "the end";
        let mut o = overlay(&long);
        assert!(!screen(&mut o).contains("the end"));
        for _ in 0..20 {
            press(&mut o, KeyCode::PageDown, Ok("x".into()));
        }
        let s = screen(&mut o);
        assert!(s.contains("The body.") && s.contains("[ B ]"), "{s}");
    }

    #[test]
    fn shows_every_comment_it_loaded_the_latest_on_top() {
        let mut d = details(&[NEEDS_INPUT], Some(QUESTION));
        let at = |id: &str, author: &str, body: &str| Comment {
            id: id.into(),
            author: author.into(),
            body: body.into(),
            created_at: jiff::Timestamp::now(),
        };
        d.comments.insert(0, at("c0", "me", "An earlier note."));
        d.comments.insert(0, at("c00", "bot", "Started on it."));
        d.comment_count = 5;
        let mut o = overlay_with(d, Context::default());
        let s = screen(&mut o);
        let (question, earlier) = (
            s.find("Question").unwrap(),
            s.find("Earlier comments (4)").unwrap(),
        );
        assert!(question < earlier, "{s}");
        assert!(s.contains("… 2 older on GitHub (o)"), "{s}");
        let (first, second) = (
            s.find("Started on it.").unwrap(),
            s.find("An earlier note.").unwrap(),
        );
        assert!(first < second, "oldest first: {s}");
        // The latest is not repeated.
        assert_eq!(s.matches("Drop the field?").count(), 1, "{s}");
    }

    #[test]
    fn any_open_issue_takes_a_comment_and_a_release_where_it_starts_work() {
        let watched = Context {
            watched: true,
            ..Context::default()
        };
        let mut o = overlay_with(details(&[], None), watched.clone());
        assert!(
            screen(&mut o)
                .contains("[ 3 ] write a comment: send it alone, or block or release with it")
        );
        press(&mut o, KeyCode::Char('3'), Ok("x".into()));
        press(&mut o, KeyCode::Enter, Ok("x".into()));
        typed(&mut o, "go");
        press(&mut o, KeyCode::Tab, Ok("x".into()));
        let s = screen(&mut o);
        assert!(
            s.contains("[ 3 ] comment + release: label it dispatch:ready, issuewright starts it"),
            "{s}"
        );
        press(&mut o, KeyCode::Char('3'), Ok("x".into()));
        let (_, sent) = press(&mut o, KeyCode::Enter, Ok("x".into()));
        assert_eq!(sent, Some(Act::Comment("go".into(), After::Release)));
        // In flight, a comment is all it takes.
        let o = overlay_with(details(&[RUNNING], None), watched);
        let shown = match &o.state {
            State::Shown(s) => s
                .buttons
                .iter()
                .map(|b| b.label.clone())
                .collect::<Vec<_>>(),
            _ => panic!("not shown"),
        };
        assert_eq!(shown, ["write a comment: send it alone, or block with it"]);
    }
}
