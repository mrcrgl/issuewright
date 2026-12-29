//! The question a session leaves on an issue, read back from its comment.
//! `questions.md` gives sessions the form; this parses it, whatever the
//! language of its words.

use std::sync::LazyLock;

use regex::Regex;

/// `- **A (recommended):** text`
static OPTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*[-*]\s+\*\*([A-Z])\s*(?:\(([^)]*)\))?\s*(?::\s*\*\*|\*\*\s*:)\s*(.*)$")
        .unwrap()
});
/// `**Question:** text`
static LEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\*\*[^*]+(?::\s*\*\*|\*\*\s*:)\s*(.*)$").unwrap());
static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<summary>.*?</summary>|</?details[^>]*>|<!--.*?-->").unwrap()
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub letter: char,
    /// What the parentheses after the letter say: "recommended".
    pub note: Option<String>,
    pub text: String,
}

impl Choice {
    /// The comment that picks this option. It repeats the option's text, so
    /// it stands on its own beside later comments.
    pub fn answer(&self) -> String {
        format!("**{}:** {}", self.letter, self.text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub text: String,
    /// At least two, lettered from A without gaps.
    pub choices: Vec<Choice>,
    /// What the collapsed part holds.
    pub context: String,
}

/// The question in a comment, or `None` when it isn't in the form.
pub fn parse(body: &str) -> Option<Question> {
    let split = body.to_ascii_lowercase().find("<details");
    let (head, context) = body.split_at(split.unwrap_or(body.len()));
    let mut lines = head.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut text = LEAD.captures(lines.next()?)?[1].to_string();
    let mut choices: Vec<Choice> = Vec::new();
    for line in lines {
        if let Some(c) = OPTION.captures(line) {
            choices.push(Choice {
                letter: c[1].chars().next()?,
                note: c.get(2).map(|n| n.as_str().to_string()),
                text: c[3].to_string(),
            });
        } else {
            // A line that goes on where the one before ended.
            let last = choices.last_mut().map_or(&mut text, |c| &mut c.text);
            last.push(' ');
            last.push_str(line);
        }
    }
    let lettered = choices.iter().zip('A'..='Z').all(|(c, l)| c.letter == l);
    let filled = !text.trim().is_empty() && choices.iter().all(|c| !c.text.trim().is_empty());
    (choices.len() >= 2 && lettered && filled).then(|| Question {
        text: text.trim().to_string(),
        choices,
        context: plain(context),
    })
}

/// `body` without the HTML that folds a part of it away.
pub fn plain(body: &str) -> String {
    TAG.replace_all(body, "").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_form_in_any_language() {
        let q = parse(
            "**Frage:** Soll das Feld weg?\r\n- **A (empfohlen):** Ja, es bricht alte Clients.\r\n- **B:** Nein: es bleibt.\r\n\r\n\
             <details>\r\n<summary>Kontext</summary>\r\n\r\nWeil **C:** nichts zählt.\r\n- **C:** keine Option\r\n\r\n</details>\r\n",
        )
        .unwrap();
        assert_eq!(q.text, "Soll das Feld weg?");
        assert_eq!(q.choices.len(), 2);
        assert_eq!(q.choices[0].note.as_deref(), Some("empfohlen"));
        assert_eq!(q.choices[1].note, None);
        assert_eq!(q.choices[1].answer(), "**B:** Nein: es bleibt.");
        assert!(q.context.starts_with("Weil"), "{}", q.context);
        assert!(!q.context.contains('<'), "{}", q.context);
    }

    #[test]
    fn joins_wrapped_lines_and_takes_three_options() {
        let q = parse(
            "**Question:** One\ntwo?\n- **A (recommended):** a\n  more\n- **B:** b\n- **C**: c",
        )
        .unwrap();
        assert_eq!(q.text, "One two?");
        assert_eq!(q.choices[0].text, "a more");
        assert_eq!(q.choices[2].letter, 'C');
        assert_eq!(q.context, "");
    }

    #[test]
    fn other_comments_are_no_question() {
        for body in [
            "",
            "The session ended while the issue was still `dispatch:running`.",
            "**A:** yes",
            "**Question:** only one way?\n- **A:** yes",
            "**Question:** gap?\n- **A:** a\n- **C:** c",
            "**Question:** empty?\n- **A:** a\n- **B:**",
            "Two notes:\n- **A:** a\n- **B:** b",
        ] {
            assert_eq!(parse(body), None, "{body}");
        }
    }

    #[test]
    fn the_form_given_to_sessions_parses() {
        let form = include_str!("questions.md");
        let start = form.find("**Question:**").unwrap();
        let end = form.find("</details>").unwrap();
        let q = parse(&form[start..end]).unwrap();
        assert_eq!(q.choices.len(), 2);
        assert!(q.choices[0].note.is_some());
    }
}
