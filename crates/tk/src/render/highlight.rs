//! Find `tk grep` matches before sanitizing the line. Escaping a control
//! byte can change both the text that matches and the offsets of later matches.

use std::io::Write;

use regex::Regex;

use crate::render::palette;
use crate::render::sanitize;
use crate::render::styler::SubStyler;

/// Write one sanitized line with each nonempty match in [`palette::Match`].
pub fn write_highlighted_line<W: Write + ?Sized>(
    stdout: &mut W,
    text: &str,
    re: &Regex,
    styler: SubStyler,
) -> std::io::Result<()> {
    let bytes = text.as_bytes();
    let mut last = 0;
    for m in re.find_iter(text) {
        if m.start() == m.end() {
            continue;
        }
        sanitize::write_sanitized_line(stdout, &bytes[last..m.start()])?;
        let (open, close) = styler.delimiters(palette::Match);
        write!(stdout, "{open}")?;
        sanitize::write_sanitized_line(stdout, &bytes[m.start()..m.end()])?;
        write!(stdout, "{close}")?;
        last = m.end();
    }
    sanitize::write_sanitized_line(stdout, &bytes[last..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::Styler;

    fn highlight(text: &str, pattern: &str, styler: Styler) -> String {
        let re = Regex::new(pattern).unwrap();
        let mut buf: Vec<u8> = Vec::new();
        write_highlighted_line(&mut buf, text, &re, styler.for_stdout()).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn wraps_matches_in_bright_yellow_under_color() {
        // Bright yellow foreground opens `\x1b[93m` and closes `\x1b[39m`.
        let out = highlight("the auth token", "auth", Styler::always());
        assert_eq!(out, "the \u{1b}[93mauth\u{1b}[39m token");
    }

    #[test]
    fn highlighted_and_plain_spans_escape_controls() {
        for (styler, expected) in [
            (Styler::plain(), r"before\x1b[auth\x07]after\x7f"),
            (
                Styler::always(),
                "before\\x1b[\x1b[93mauth\\x07\x1b[39m]after\\x7f",
            ),
        ] {
            let out = highlight("before\x1b[auth\x07]after\x7f", "auth\\x07", styler);
            assert_eq!(out, expected);
        }
    }

    #[test]
    fn highlights_every_non_overlapping_match() {
        let out = highlight("auth and auth", "auth", Styler::always());
        assert_eq!(out, "\u{1b}[93mauth\u{1b}[39m and \u{1b}[93mauth\u{1b}[39m");
    }

    #[test]
    fn zero_width_match_is_not_highlighted() {
        let out = highlight("abc", "x*", Styler::always());
        assert_eq!(out, "abc");
    }
}
