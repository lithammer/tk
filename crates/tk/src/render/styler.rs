//! tk chooses whether to emit colour once per stream at startup.
//!
//! A full reset (`\x1b[0m`) would also clear the enclosing span. [`Close`]
//! resets only the SGR families the span sets. For example, resetting
//! the foreground colour with `39` preserves the title's bold text.

use core::fmt;

use anstyle::{Effects, Style};

use super::palette::PaletteEntry;

/// Whether styled output is emitted for one stream.
///
/// tk emits SGR or plain output. Legacy Windows consoles use plain output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorChoice {
    /// Emit raw SGR escape codes.
    Always,
    /// Emit plain text without SGR codes.
    Never,
}

/// Resolve the per-stream colour choice from the env/TTY inputs.
///
/// Precedence:
///
/// 1. `NO_COLOR` (any non-empty value) → [`ColorChoice::Never`].
/// 2. `CLICOLOR_FORCE` (any non-empty value) → [`ColorChoice::Always`].
/// 3. `is_tty` → [`ColorChoice::Always`] when true, otherwise
///    [`ColorChoice::Never`].
///
/// Caller is responsible for any platform-specific downgrade (e.g.
/// legacy Windows console without VT support) — see
/// [`apply_terminal_capability`] and [`resolve_styler_from_env`].
#[must_use]
pub fn resolve_choice(no_color: bool, clicolor_force: bool, is_tty: bool) -> ColorChoice {
    if no_color {
        ColorChoice::Never
    } else if clicolor_force || is_tty {
        ColorChoice::Always
    } else {
        ColorChoice::Never
    }
}

/// Use plain text when a TTY cannot render SGR escapes, even when the
/// requested policy is [`Always`].
///
/// `vt_enabled` is the result of `anstyle_query::windows::enable_ansi_colors()`
/// (or any equivalent VT-mode probe) — `None` on non-Windows or when
/// the query is irrelevant, `Some(true)` if the console supports SGR
/// (including modern Windows Terminal with VT already on), `Some(false)`
/// for legacy `cmd.exe` where VT could not be enabled.
/// `term_supports_ansi` is `anstyle_query::term_supports_ansi_color()`
/// — `TERM` advertises an ANSI-capable terminal even when the OS
/// console doesn't, so an inherited xterm-style `TERM` rescues the
/// `Always` choice.
///
/// [`Always`]: ColorChoice::Always
/// [`Never`]: ColorChoice::Never
#[must_use]
pub fn apply_terminal_capability(
    base: ColorChoice,
    is_tty: bool,
    vt_enabled: Option<bool>,
    term_supports_ansi: bool,
) -> ColorChoice {
    if base != ColorChoice::Always {
        return base;
    }
    // Non-Windows or VT-query irrelevant → no downgrade.
    let Some(vt_ok) = vt_enabled else {
        return base;
    };
    if vt_ok {
        return base;
    }
    // VT could not be enabled. Allow `TERM` to override (an inherited
    // ANSI-capable terminal description means the user really does see
    // SGR somehow — typically a relayed pty), and only honour the
    // CLICOLOR_FORCE / non-TTY paths that brought us here when the
    // console isn't going to render bytes anyway.
    if term_supports_ansi || !is_tty {
        base
    } else {
        ColorChoice::Never
    }
}

/// Build a [`Styler`] from the color environment and terminal status.
#[must_use]
pub fn resolve_styler_from_env(stdout_tty: bool) -> Styler {
    use std::io::IsTerminal;
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let clicolor_force = std::env::var_os("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty());
    let stderr_tty = std::io::stderr().is_terminal();
    // `enable_ansi_colors` is `None` on non-Windows. On Windows it
    // attempts to flip the VT processing bit on the current console
    // (idempotent; the call has no effect on already-VT-enabled
    // consoles like Windows Terminal). One call suffices for both
    // streams because they share a console.
    let vt = anstyle_query::windows::enable_ansi_colors();
    let term_ansi = anstyle_query::term_supports_ansi_color();
    let stdout_base = resolve_choice(no_color, clicolor_force, stdout_tty);
    let stderr_base = resolve_choice(no_color, clicolor_force, stderr_tty);
    Styler {
        stdout: apply_terminal_capability(stdout_base, stdout_tty, vt, term_ansi),
        stderr: apply_terminal_capability(stderr_base, stderr_tty, vt, term_ansi),
    }
}

/// Process-wide styler carried on `cli::Deps`. Holds per-stream
/// [`ColorChoice`] values so a piped stdout (`tk list | less`) does not
/// silence colour on stderr.
#[derive(Debug, Clone, Copy)]
pub struct Styler {
    pub stdout: ColorChoice,
    pub stderr: ColorChoice,
}

impl Styler {
    /// All-plain styler. The default that scenario and command-handler
    /// tests use so byte-exact assertions hold without TTY mocking.
    #[must_use]
    pub const fn plain() -> Self {
        Self {
            stdout: ColorChoice::Never,
            stderr: ColorChoice::Never,
        }
    }

    /// All-on styler: both streams emit SGR. The sibling of [`plain`](Self::plain)
    /// that under-colour tests use to assert the SGR a real terminal would see.
    #[must_use]
    pub const fn always() -> Self {
        Self {
            stdout: ColorChoice::Always,
            stderr: ColorChoice::Always,
        }
    }

    /// Sub-styler bound to the stdout choice. Use when wrapping content
    /// destined for `deps.stdout`.
    #[must_use]
    pub const fn for_stdout(self) -> SubStyler {
        SubStyler {
            choice: self.stdout,
        }
    }

    /// Uses stderr's color choice independently of stdout redirection.
    #[must_use]
    pub const fn for_stderr(self) -> SubStyler {
        SubStyler {
            choice: self.stderr,
        }
    }
}

/// Apply one stream's colour choice to every span written to it.
#[derive(Debug, Clone, Copy)]
pub struct SubStyler {
    choice: ColorChoice,
}

impl SubStyler {
    #[must_use]
    pub fn wrap(self, entry: PaletteEntry, text: &str) -> Styled<'_> {
        Styled {
            style: self.style(entry),
            text,
        }
    }

    /// Pair the opening style with its reset when a span takes several writes.
    #[must_use]
    pub fn delimiters(self, entry: PaletteEntry) -> (Style, Close) {
        let style = self.style(entry);
        (style, Close(style))
    }

    fn style(self, entry: PaletteEntry) -> Style {
        match self.choice {
            ColorChoice::Always => entry.style(),
            ColorChoice::Never => Style::new(),
        }
    }
}

/// Display the text between the opening style and its [`Close`].
#[derive(Debug, Clone, Copy)]
pub struct Styled<'a> {
    style: Style,
    text: &'a str,
}

impl<'a> Styled<'a> {
    #[must_use]
    pub fn plain(text: &'a str) -> Self {
        Self {
            style: Style::new(),
            text,
        }
    }
}

impl fmt::Display for Styled<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}{}", self.style, self.text, Close(self.style))
    }
}

/// Reset only the SGR families set by the opening [`Style`].
#[derive(Debug, Clone, Copy)]
pub struct Close(Style);

impl fmt::Display for Close {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_plain() {
            return Ok(());
        }
        let effects = self.0.get_effects();
        let any_underline_effect = effects.contains(Effects::UNDERLINE)
            || effects.contains(Effects::DOUBLE_UNDERLINE)
            || effects.contains(Effects::CURLY_UNDERLINE)
            || effects.contains(Effects::DOTTED_UNDERLINE)
            || effects.contains(Effects::DASHED_UNDERLINE);
        // Underline colour closes before underline effect: a `59` reset
        // returns the colour to default while leaving the line itself
        // active, which `24` then turns off.
        if self.0.get_underline_color().is_some() {
            f.write_str("\x1b[59m")?;
        }
        if any_underline_effect {
            f.write_str("\x1b[24m")?;
        }
        if self.0.get_bg_color().is_some() {
            f.write_str("\x1b[49m")?;
        }
        if self.0.get_fg_color().is_some() {
            f.write_str("\x1b[39m")?;
        }
        // SGR 22 closes BOLD and DIMMED together; emit once even if both
        // are set.
        if effects.contains(Effects::BOLD) || effects.contains(Effects::DIMMED) {
            f.write_str("\x1b[22m")?;
        }
        if effects.contains(Effects::ITALIC) {
            f.write_str("\x1b[23m")?;
        }
        if effects.contains(Effects::BLINK) {
            f.write_str("\x1b[25m")?;
        }
        if effects.contains(Effects::INVERT) {
            f.write_str("\x1b[27m")?;
        }
        if effects.contains(Effects::HIDDEN) {
            f.write_str("\x1b[28m")?;
        }
        if effects.contains(Effects::STRIKETHROUGH) {
            f.write_str("\x1b[29m")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::palette;

    #[test]
    fn resolve_choice_precedence_matches_adr_0014_chain() {
        assert_eq!(resolve_choice(true, true, true), ColorChoice::Never);
        assert_eq!(resolve_choice(false, true, false), ColorChoice::Always);
        assert_eq!(resolve_choice(false, false, true), ColorChoice::Always);
        assert_eq!(resolve_choice(false, false, false), ColorChoice::Never);
    }

    #[test]
    fn capability_downgrade_passes_through_when_not_windows() {
        // `vt_enabled = None` ≡ non-Windows; the chosen `Always` survives.
        assert_eq!(
            apply_terminal_capability(ColorChoice::Always, true, None, false),
            ColorChoice::Always,
        );
        assert_eq!(
            apply_terminal_capability(ColorChoice::Never, true, None, false),
            ColorChoice::Never,
        );
    }

    #[test]
    fn capability_downgrade_passes_through_when_vt_succeeded() {
        // Modern Windows Terminal / VT-enabled cmd.exe: SGR is fine.
        assert_eq!(
            apply_terminal_capability(ColorChoice::Always, true, Some(true), false),
            ColorChoice::Always,
        );
    }

    #[test]
    fn capability_downgrade_forces_never_on_legacy_console() {
        // Legacy cmd.exe: TTY but VT could not be enabled and TERM
        // doesn't advertise ANSI. Expect plain output.
        assert_eq!(
            apply_terminal_capability(ColorChoice::Always, true, Some(false), false),
            ColorChoice::Never,
        );
    }

    #[test]
    fn capability_downgrade_respects_term_supports_ansi() {
        // VT-enable failed but TERM=xterm-256color in the env (e.g. a
        // relayed pty under Cygwin). Keep SGR — the bytes will reach
        // an ANSI-capable consumer somewhere.
        assert_eq!(
            apply_terminal_capability(ColorChoice::Always, true, Some(false), true),
            ColorChoice::Always,
        );
    }

    #[test]
    fn capability_downgrade_keeps_non_tty_always() {
        // CLICOLOR_FORCE=1 with stdout piped: we asked for Always
        // explicitly, the pipe consumer (e.g. `less -R`) renders it.
        // VT-enable failure on the parent console is irrelevant.
        assert_eq!(
            apply_terminal_capability(ColorChoice::Always, false, Some(false), false),
            ColorChoice::Always,
        );
    }

    #[test]
    fn capability_downgrade_leaves_never_alone() {
        // Never never upgrades.
        assert_eq!(
            apply_terminal_capability(ColorChoice::Never, true, Some(true), true),
            ColorChoice::Never,
        );
    }

    #[test]
    fn for_stderr_uses_stderr_choice_independently_of_stdout() {
        let styler = Styler {
            stdout: ColorChoice::Never,
            stderr: ColorChoice::Always,
        };
        let entry = palette::KindBug;
        let stdout_wrapped = format!("{}", styler.for_stdout().wrap(entry, "TEXT"));
        let stderr_wrapped = format!("{}", styler.for_stderr().wrap(entry, "TEXT"));
        assert_eq!(stdout_wrapped, "TEXT");
        assert_eq!(stderr_wrapped, "\x1b[31mTEXT\x1b[39m");
    }

    #[test]
    fn close_covers_all_single_family_effects() {
        let cases: &[(Style, &str)] = &[
            (Style::new().bold(), "\x1b[22m"),
            (Style::new().dimmed(), "\x1b[22m"),
            (Style::new().italic(), "\x1b[23m"),
            (Style::new().underline(), "\x1b[24m"),
            (Style::new().blink(), "\x1b[25m"),
            (Style::new().invert(), "\x1b[27m"),
            (Style::new().hidden(), "\x1b[28m"),
            (Style::new().strikethrough(), "\x1b[29m"),
        ];
        for (style, expected) in cases {
            assert_eq!(format!("{}", Close(*style)), *expected);
        }
    }

    fn expected_bytes(entry: PaletteEntry) -> (&'static str, &'static str) {
        match entry {
            palette::ErrorLabel => ("\x1b[1m\x1b[31m", "\x1b[39m\x1b[22m"),
            palette::Header => ("\x1b[1m", "\x1b[22m"),
            palette::IdEpic | palette::IdTicket => ("\x1b[36m", "\x1b[39m"),
            palette::KindBug | palette::PriorityP0 => ("\x1b[31m", "\x1b[39m"),
            palette::KindEpic | palette::MutationAbandoned => ("\x1b[35m", "\x1b[39m"),
            palette::StatusOpen | palette::PriorityP2 | palette::PriorityP3 => ("", ""),
            palette::StatusActive | palette::PriorityP1 | palette::MutationApplying => {
                ("\x1b[33m", "\x1b[39m")
            }
            palette::StatusDone | palette::MutationApplied => ("\x1b[32m", "\x1b[39m"),
            palette::BlockedRow | palette::Separator => ("\x1b[2m", "\x1b[22m"),
            palette::SelectionBadge
            | palette::MutationPending
            | palette::MutationSkipped
            | palette::MutationCancelled => ("\x1b[90m", "\x1b[39m"),
            palette::MutationFailed => ("\x1b[91m", "\x1b[39m"),
            palette::Match => ("\x1b[93m", "\x1b[39m"),
            palette::HunkSeparator => ("\x1b[34m", "\x1b[39m"),
        }
    }

    #[test]
    fn palette_entries_emit_expected_bytes_under_each_choice() {
        let on = Styler::always().for_stdout();
        let off = Styler::plain().for_stdout();
        for &entry in PaletteEntry::ALL {
            let (open, close) = expected_bytes(entry);
            let (on_open, on_close) = on.delimiters(entry);
            let (off_open, off_close) = off.delimiters(entry);
            assert_eq!(on_open.to_string(), open, "{entry:?} open");
            assert_eq!(on_close.to_string(), close, "{entry:?} close");
            assert_eq!(off_open.to_string(), "", "{entry:?} plain open");
            assert_eq!(off_close.to_string(), "", "{entry:?} plain close");
            assert_eq!(
                on.wrap(entry, "TEXT").to_string(),
                format!("{open}TEXT{close}"),
                "{entry:?} wrap",
            );
            assert_eq!(
                off.wrap(entry, "TEXT").to_string(),
                "TEXT",
                "{entry:?} plain wrap"
            );
        }
    }

    #[test]
    fn outer_and_inner_palette_entries_touch_disjoint_sgr_families() {
        use palette::NestingRole;

        let entries = |role| {
            PaletteEntry::ALL
                .iter()
                .copied()
                .filter(move |entry| entry.nesting_role() == role)
        };
        for outer in entries(NestingRole::Outer) {
            let (_, outer_close) = expected_bytes(outer);
            assert!(!outer_close.is_empty(), "{outer:?} closes nothing");
            for inner in entries(NestingRole::Inner) {
                let (_, inner_close) = expected_bytes(inner);
                for reset in inner_close.split_inclusive('m') {
                    assert!(
                        !outer_close.contains(reset),
                        "{inner:?} would cancel {outer:?} with {reset:?}"
                    );
                }
            }
        }
    }
}
