//! The overlay of `issuewright watch` that shows what a
//! `dispatch:needs-input` issue waits for, its latest comment, and answers a
//! question in the form of [`crate::question`] with a button per option.
//!
//! GitHub is asked on a thread of its own, so the screen never stalls.

use std::sync::mpsc::{self, Receiver, TryRecvError};

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};

use crate::config::Config;
use crate::github::{Comment, Gh};
use crate::model::IssueRef;
use crate::question::{self, Question};

pub struct Overlay {
    pub issue: IssueRef,
    title: String,
    state: State,
    scroll: usize,
    /// Lines the text can scroll, and lines shown, at the last draw.
    max_scroll: usize,
    page: usize,
}

enum State {
    Loading(Receiver<Result<Comment>>),
    Shown(Shown),
    /// The answer with this letter is on its way.
    Sending(Shown, char, Receiver<Result<()>>),
    Failed(String),
}

struct Shown {
    comment: Comment,
    question: Option<Question>,
    /// The picked option. None at first, so that a second Enter can't
    /// answer a question nobody has read.
    pick: Option<usize>,
}

/// What the screen does after a key or a reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Stay,
    Close,
    /// Close, and say this.
    Answered(char),
}

/// Runs `work` with issuewright's GitHub access on a thread.
fn ask<T: Send + 'static>(
    cfg: &Config,
    work: impl FnOnce(&Gh) -> Result<T> + Send + 'static,
) -> Receiver<Result<T>> {
    let (tx, rx) = mpsc::channel();
    let user = cfg.gh_user.clone();
    std::thread::spawn(move || {
        // Nobody listens once the overlay is closed.
        let _ = tx.send(Gh::new(user.as_deref()).and_then(|gh| work(&gh)));
    });
    rx
}

/// The thread's reply, once it is there.
fn reply<T>(rx: &Receiver<Result<T>>) -> Option<Result<T>> {
    match rx.try_recv() {
        Ok(r) => Some(r),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("asking GitHub crashed"))),
    }
}

impl Overlay {
    pub fn open(cfg: &Config, issue: IssueRef, title: String) -> Self {
        let r = issue.clone();
        let state = State::Loading(ask(cfg, move |gh| gh.pending_comment(&r)));
        Self::new(issue, title, state)
    }

    fn new(issue: IssueRef, title: String, state: State) -> Self {
        Self {
            issue,
            title,
            state,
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
                Some(Ok(comment)) => {
                    self.state = State::Shown(Shown {
                        question: question::parse(&comment.body),
                        comment,
                        pick: None,
                    })
                }
                Some(Err(e)) => self.state = State::Failed(format!("{e:#}")),
            },
            State::Sending(_, letter, rx) => match reply(rx) {
                None => {}
                Some(Ok(())) => return Outcome::Answered(*letter),
                Some(Err(e)) => self.state = State::Failed(format!("{e:#}")),
            },
            State::Shown(_) | State::Failed(_) => {}
        }
        Outcome::Stay
    }

    pub fn key(&mut self, cfg: &Config, k: KeyEvent) -> Outcome {
        let issue = self.issue.clone();
        self.key_with(k, |id, answer| {
            ask(cfg, move |gh| gh.answer(&issue, &id, &answer))
        })
    }

    /// `send` posts an answer (its text) to the comment with an id.
    fn key_with(
        &mut self,
        k: KeyEvent,
        send: impl FnOnce(String, String) -> Receiver<Result<()>>,
    ) -> Outcome {
        // An answer on its way is waited for: its outcome has to be seen.
        let sending = matches!(self.state, State::Sending(..));
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') if !sending => return Outcome::Close,
            KeyCode::Down | KeyCode::Char('j') => self.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_by(self.page as isize),
            KeyCode::PageUp => self.scroll_by(-(self.page as isize)),
            _ => {}
        }
        let State::Shown(shown) = &mut self.state else {
            return Outcome::Stay;
        };
        let Some(q) = &shown.question else {
            return Outcome::Stay;
        };
        let last = q.choices.len() - 1;
        match k.code {
            KeyCode::Right | KeyCode::Tab => {
                shown.pick = Some(shown.pick.map_or(0, |p| (p + 1).min(last)))
            }
            KeyCode::Left | KeyCode::BackTab => {
                shown.pick = Some(shown.pick.map_or(0, |p| p.saturating_sub(1)))
            }
            KeyCode::Char(c) => {
                let c = c.to_ascii_uppercase();
                if let Some(i) = q.choices.iter().position(|x| x.letter == c) {
                    shown.pick = Some(i);
                }
            }
            KeyCode::Enter => {
                if let Some(c) = shown.pick.map(|p| &q.choices[p]) {
                    let letter = c.letter;
                    let rx = send(shown.comment.id.clone(), c.answer());
                    let sending = |s| match s {
                        State::Shown(shown) => State::Sending(shown, letter, rx),
                        s => s,
                    };
                    let shown = std::mem::replace(&mut self.state, State::Failed(String::new()));
                    self.state = sending(shown);
                }
            }
            _ => {}
        }
        Outcome::Stay
    }

    fn scroll_by(&mut self, by: isize) {
        self.scroll = self.scroll.saturating_add_signed(by).min(self.max_scroll);
    }

    pub fn draw(&mut self, f: &mut Frame, name: &str) {
        let area = centered(f.area());
        f.render_widget(Clear, area);
        let block = Block::bordered()
            .title(Line::from(vec![
                Span::styled(format!(" {name} "), Style::new().bold()),
                Span::raw(format!("{} ", self.title)),
            ]))
            .border_style(Style::new().yellow());
        let inner = block.inner(area);
        f.render_widget(block, area);
        let width = inner.width as usize;
        let mut text: Vec<Line> = Vec::new();
        let mut buttons: Vec<Line> = Vec::new();
        let hint = match &self.state {
            State::Loading(_) => {
                text.push(Line::styled("asking GitHub…", dim()));
                "Esc close"
            }
            State::Failed(e) => {
                text.extend(
                    wrap(e, width)
                        .into_iter()
                        .map(|l| Line::styled(l, Style::new().red())),
                );
                "Esc close · o open on GitHub"
            }
            State::Shown(s) | State::Sending(s, ..) => {
                text.push(Line::styled(
                    format!(
                        "{} · {}",
                        s.comment.author,
                        crate::watch::ago(s.comment.created_at)
                    ),
                    dim(),
                ));
                text.push(Line::default());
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
                        buttons = button_lines(q, s.pick, width);
                    }
                    None => text.extend(
                        wrap(&question::plain(&s.comment.body), width)
                            .into_iter()
                            .map(Line::from),
                    ),
                }
                match (&self.state, &s.question, s.pick) {
                    (State::Sending(..), ..) => "sending the answer…",
                    (_, None, _) => {
                        "no options to pick: o answer on GitHub · ↑↓ PgUp PgDn scroll · Esc close"
                    }
                    (_, Some(_), None) => {
                        "letter or ←→ pick an option · ↑↓ PgUp PgDn scroll · o open on GitHub · Esc close"
                    }
                    (_, Some(_), Some(_)) => {
                        "Enter send the answer and release the issue · letter or ←→ pick · Esc close"
                    }
                }
            }
        };
        // The text keeps a few lines however long the options are.
        let room = (inner.height as usize).saturating_sub(4);
        let [body, options, footer] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(buttons.len().min(room) as u16),
            Constraint::Length(1),
        ])
        .areas(inner);
        self.page = (body.height as usize).max(1);
        self.max_scroll = text.len().saturating_sub(body.height as usize);
        self.scroll = self.scroll.min(self.max_scroll);
        let shown: Vec<Line> = text.into_iter().skip(self.scroll).collect();
        f.render_widget(Paragraph::new(shown), body);
        f.render_widget(Paragraph::new(buttons), options);
        f.render_widget(Paragraph::new(Line::styled(hint, dim())), footer);
    }
}

/// The options as buttons, the picked one filled, with an empty line around.
fn button_lines(q: &Question, pick: Option<usize>, width: usize) -> Vec<Line<'static>> {
    let mut out = vec![Line::default()];
    for (i, c) in q.choices.iter().enumerate() {
        let on = pick == Some(i);
        let button = if on {
            Style::new().black().on_yellow().bold()
        } else {
            Style::new().yellow().bold().bg(Color::Indexed(237))
        };
        let text = match &c.note {
            Some(n) => format!("({n}) {}", c.text),
            None => c.text.clone(),
        };
        for (j, l) in wrap(&text, width.saturating_sub(6)).into_iter().enumerate() {
            let label = if j == 0 {
                Span::styled(format!("[ {} ]", c.letter), button)
            } else {
                Span::raw("     ")
            };
            let style = if on {
                Style::new().bold()
            } else {
                Style::new()
            };
            out.push(Line::from(vec![label, " ".into(), Span::styled(l, style)]));
        }
    }
    out.push(Line::default());
    out
}

fn centered(screen: Rect) -> Rect {
    let width = screen.width.saturating_sub(4).min(100);
    let height = screen.height.saturating_sub(2).min(32);
    Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    }
}

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// `text` in lines of at most `width` columns, broken at spaces where
/// possible. Lines keep their indentation; a tab counts as four spaces.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let columns = |s: &str| Span::raw(s).width();
    let width = width.max(1);
    let mut out = Vec::new();
    for line in text.replace('\t', "    ").lines() {
        let mut at = String::new();
        for word in line.split_inclusive(' ') {
            if !at.is_empty() && columns(&at) + columns(word.trim_end()) > width {
                out.push(std::mem::take(&mut at).trim_end().to_string());
            }
            if columns(word.trim_end()) <= width {
                at.push_str(word);
                continue;
            }
            for c in word.chars() {
                if !at.is_empty() && columns(&at) + columns(c.encode_utf8(&mut [0; 4])) > width {
                    out.push(std::mem::take(&mut at));
                }
                at.push(c);
            }
        }
        out.push(at.trim_end().to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;

    const BODY: &str = "**Question:** Drop the field?\n- **A (recommended):** Yes, old clients break.\n\
                        - **B:** No, it stays.\n\n<details>\n<summary>Context</summary>\n\nNobody reads it.\n\n</details>";

    fn overlay(body: &str) -> Overlay {
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Comment {
            id: "c1".into(),
            author: "me".into(),
            body: body.into(),
            created_at: jiff::Timestamp::now(),
        }))
        .unwrap();
        let mut o = Overlay::new(
            IssueRef::new("o/a", 21),
            "a title".into(),
            State::Loading(rx),
        );
        assert_eq!(o.poll(), Outcome::Stay);
        o
    }

    fn screen(o: &mut Overlay) -> String {
        let backend = ratatui::backend::TestBackend::new(110, 30);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| o.draw(f, "a#21")).unwrap();
        term.backend().to_string()
    }

    /// Presses a key; returns what was sent, if anything.
    fn press(o: &mut Overlay, code: KeyCode, result: Result<()>) -> (Outcome, Option<String>) {
        let mut sent = None;
        let out = o.key_with(KeyEvent::new(code, KeyModifiers::NONE), |id, answer| {
            sent = Some(format!("{id} {answer}"));
            let (tx, rx) = mpsc::channel();
            tx.send(result).unwrap();
            rx
        });
        (out, sent)
    }

    #[test]
    fn shows_the_question_with_a_button_per_option() {
        let s = screen(&mut overlay(BODY));
        for want in [
            "a#21",
            "a title",
            "Drop the field?",
            "[ A ] (recommended) Yes, old clients break.",
            "[ B ] No, it stays.",
            "Nobody reads it.",
        ] {
            assert!(s.contains(want), "{want} not in\n{s}");
        }
    }

    #[test]
    fn answers_only_after_a_pick() {
        let mut o = overlay(BODY);
        assert_eq!(press(&mut o, KeyCode::Enter, Ok(())), (Outcome::Stay, None));
        press(&mut o, KeyCode::Char('b'), Ok(()));
        let (_, sent) = press(&mut o, KeyCode::Enter, Ok(()));
        assert_eq!(sent.as_deref(), Some("c1 **B:** No, it stays."));
        // Neither a second answer nor a closed overlay before the outcome.
        assert_eq!(press(&mut o, KeyCode::Enter, Ok(())), (Outcome::Stay, None));
        assert_eq!(press(&mut o, KeyCode::Esc, Ok(())).0, Outcome::Stay);
        assert_eq!(o.poll(), Outcome::Answered('B'));
    }

    #[test]
    fn a_failed_answer_stays_on_screen() {
        let mut o = overlay(BODY);
        press(&mut o, KeyCode::Right, Ok(()));
        press(&mut o, KeyCode::Enter, Err(anyhow::anyhow!("HTTP 502")));
        assert_eq!(o.poll(), Outcome::Stay);
        assert!(screen(&mut o).contains("HTTP 502"));
        assert_eq!(press(&mut o, KeyCode::Esc, Ok(())).0, Outcome::Close);
    }

    #[test]
    fn a_comment_without_options_is_only_shown() {
        let mut o = overlay("The merge failed: conflicts.");
        let s = screen(&mut o);
        assert!(s.contains("The merge failed: conflicts."), "{s}");
        assert!(s.contains("no options to pick"), "{s}");
        press(&mut o, KeyCode::Char('a'), Ok(()));
        assert_eq!(press(&mut o, KeyCode::Enter, Ok(())), (Outcome::Stay, None));
    }

    #[test]
    fn long_text_scrolls_to_its_end_and_keeps_the_buttons() {
        let long = BODY.replace(
            "Nobody reads it.",
            &"line\n".repeat(80).replace("line", "a line"),
        ) + "the end";
        let mut o = overlay(&long);
        assert!(!screen(&mut o).contains("the end"));
        for _ in 0..20 {
            press(&mut o, KeyCode::PageDown, Ok(()));
        }
        let s = screen(&mut o);
        assert!(s.contains("the end") && s.contains("[ B ]"), "{s}");
    }

    #[test]
    fn wraps_at_spaces_and_breaks_long_words() {
        assert_eq!(wrap("one two three", 8), ["one two", "three"]);
        assert_eq!(wrap("a\n\n  b", 8), ["a", "", "  b"]);
        assert_eq!(wrap("abcdefghij kl", 4), ["abcd", "efgh", "ij", "kl"]);
    }
}
