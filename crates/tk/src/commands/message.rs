//! Parse messages for `tk add`.

use thiserror::Error;

/// Title and body for a new Ticket or Epic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMessage {
    pub title: String,
    pub body: String,
}

/// Why a message cannot supply a title and body.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParseError {
    /// The message has no nonblank paragraph.
    #[error("message is empty")]
    Empty,
    /// A NUL byte anywhere in the message.
    #[error("message contains a NUL byte")]
    NulByte,
}

/// Join the first nonblank paragraph's lines with spaces to form the title.
/// Use the remaining paragraphs for the body, keeping their spacing and
/// dropping outer blank lines. Convert CRLF and bare CR to LF before splitting.
pub fn parse(raw: &str) -> Result<ParsedMessage, ParseError> {
    if raw.bytes().any(|b| b == 0) {
        return Err(ParseError::NulByte);
    }
    let normalized = normalize_line_endings(raw);
    let lines: Vec<&str> = normalized.lines().collect();

    let first = first_non_blank(&lines).ok_or(ParseError::Empty)?;
    let last = last_non_blank(&lines).expect("first_non_blank found one, so last exists");

    let mut title_end = first + 1;
    while title_end <= last && !is_blank(lines[title_end]) {
        title_end += 1;
    }

    let mut title = trim_line(lines[first]).to_owned();
    for line in &lines[first + 1..title_end] {
        title.push(' ');
        title.push_str(trim_line(line));
    }

    let mut body_start = title_end;
    while body_start <= last && is_blank(lines[body_start]) {
        body_start += 1;
    }
    let body = if body_start <= last {
        lines[body_start..=last].join("\n")
    } else {
        String::new()
    };

    Ok(ParsedMessage { title, body })
}

fn normalize_line_endings(raw: &str) -> String {
    raw.replace("\r\n", "\n").replace('\r', "\n")
}

fn trim_line(line: &str) -> &str {
    line.trim_matches([' ', '\t'])
}

fn is_blank(line: &str) -> bool {
    trim_line(line).is_empty()
}

fn first_non_blank(lines: &[&str]) -> Option<usize> {
    lines.iter().position(|l| !is_blank(l))
}

fn last_non_blank(lines: &[&str]) -> Option<usize> {
    lines.iter().rposition(|l| !is_blank(l))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_multi_line_title_and_preserves_body() {
        let parsed = parse(
            "\n  First title line  \nSecond title line\n\nBody line one  \n\n\nBody line two\t\n\n",
        )
        .unwrap();
        assert_eq!(parsed.title, "First title line Second title line");
        assert_eq!(parsed.body, "Body line one  \n\n\nBody line two\t");
    }

    #[test]
    fn empty_input_is_rejected() {
        assert_eq!(parse("").unwrap_err(), ParseError::Empty);
        assert_eq!(parse("\n\n\t  \n").unwrap_err(), ParseError::Empty);
    }

    #[test]
    fn nul_byte_is_rejected() {
        assert_eq!(parse("title\0body").unwrap_err(), ParseError::NulByte);
    }

    #[test]
    fn crlf_normalises_to_lf() {
        let parsed = parse("Title\r\n\r\nBody line 1\r\nBody line 2\r\n").unwrap();
        assert_eq!(parsed.title, "Title");
        assert_eq!(parsed.body, "Body line 1\nBody line 2");
    }

    #[test]
    fn leading_blank_lines_are_skipped_and_first_paragraph_becomes_title() {
        // Title paragraph must contain non-blank content; leading blank
        // lines are skipped to find the first paragraph, so a non-blank
        // body becomes the title here.
        let parsed = parse("\n\nBody as title").unwrap();
        assert_eq!(parsed.title, "Body as title");
        assert_eq!(parsed.body, "");
    }
}
