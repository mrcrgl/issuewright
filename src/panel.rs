//! What the overlays of `issuewright watch` share: the box over the screen with
//! text that scrolls, buttons and a line of keys, and asking GitHub on a thread
//! of its own, so the screen never stalls.

use std::sync::LazyLock;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use regex::Regex;

use crate::config::Config;
use crate::github::Gh;

/// Terminal control sequences, such as colors and window titles.
static ESCAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b\n]*(?:\x07|\x1b\\)").unwrap()
});

/// Runs `work` with issuewright's GitHub access on a thread.
pub fn ask<T: Send + 'static>(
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
pub fn reply<T>(rx: &Receiver<Result<T>>) -> Option<Result<T>> {
    match rx.try_recv() {
        Ok(r) => Some(r),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("asking GitHub crashed"))),
    }
}

/// The box, and how far its text is scrolled.
pub struct Panel {
    scroll: usize,
    /// Lines the text can scroll, and lines shown, at the last draw.
    max_scroll: usize,
    page: usize,
}

impl Panel {
    pub fn new() -> Self {
        Self {
            scroll: 0,
            max_scroll: 0,
            page: 1,
        }
    }

    /// Scrolls, if `code` is a key for it.
    pub fn key(&mut self, code: KeyCode) {
        let page = self.page as isize;
        let by = match code {
            KeyCode::Down | KeyCode::Char('j') => 1,
            KeyCode::Up | KeyCode::Char('k') => -1,
            KeyCode::PageDown | KeyCode::Char(' ') => page,
            KeyCode::PageUp => -page,
            _ => return,
        };
        self.scroll = self.scroll.saturating_add_signed(by).min(self.max_scroll);
    }

    /// Columns the text has on a screen of this size.
    pub fn width(screen: Rect) -> usize {
        Block::bordered().inner(centered(screen)).width as usize
    }

    /// Draws the box; `text` scrolls, `buttons` and `hint` stay below it.
    pub fn draw(
        &mut self,
        f: &mut Frame,
        title: Line,
        text: Vec<Line>,
        buttons: Vec<Line>,
        hint: &str,
    ) {
        let area = centered(f.area());
        f.render_widget(Clear, area);
        let block = Block::bordered()
            .title(title)
            .border_style(Style::new().yellow());
        let inner = block.inner(area);
        f.render_widget(block, area);
        // The text keeps a few lines however long the buttons are.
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

/// How a button looks, filled when it is the picked one.
pub fn button(picked: bool) -> Style {
    if picked {
        Style::new().black().on_yellow().bold()
    } else {
        Style::new().yellow().bold().bg(Color::Indexed(237))
    }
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

pub fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// `text` without what could steer the terminal or reorder what it shows:
/// escape sequences, control characters other than line breaks and tabs, and
/// marks that change the writing direction. Text on GitHub is written by others.
pub fn clean(text: &str) -> String {
    ESCAPE
        .replace_all(text, "")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

/// `text`, cleaned, in lines of at most `width` columns, broken at spaces where
/// possible. Lines keep their indentation; a tab counts as four spaces.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let columns = |s: &str| Span::raw(s).width();
    let width = width.max(1);
    let mut out = Vec::new();
    for line in clean(text).replace('\t', "    ").lines() {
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

    #[test]
    fn wraps_at_spaces_and_breaks_long_words() {
        assert_eq!(wrap("one two three", 8), ["one two", "three"]);
        assert_eq!(wrap("a\n\n  b", 8), ["a", "", "  b"]);
        assert_eq!(wrap("abcdefghij kl", 4), ["abcd", "efgh", "ij", "kl"]);
    }

    #[test]
    fn text_cant_steer_the_terminal() {
        assert_eq!(clean("a\x1b[31mred\x1b[0m\r\n\tb\x07\u{9b}"), "ared\n\tb");
        assert_eq!(clean("\x1b]0;title\x07x\x1b]8;;u\x1b\\y"), "xy");
        assert_eq!(clean("\x1bcz\u{202e}w"), "czw");
        assert_eq!(wrap("a\x1b[2Jb", 9), ["ab"]);
    }
}
