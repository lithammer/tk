//! `tk show` and `tk grep` share the label line, facet bar and optional
//! Pending Promotion Binding row. Grep highlights matches in the title.

use std::io::Write;

use jiff::Timestamp;
use regex::Regex;

use crate::domain::effort::Effort;
use crate::domain::item_class::ItemClass;
use crate::domain::priority::Priority;
use crate::domain::status::ItemStatus;
use crate::domain::ticket_kind::TicketKind;
use crate::render::highlight;
use crate::render::palette;
use crate::render::sanitize;
use crate::render::styler::SubStyler;

/// Borrowed view of the fields the header renders, built by each command from
/// its own row type (`ItemDetail` for show, `GrepItem` for grep).
pub(crate) struct Header<'a> {
    pub has_pending_promotion: bool,
    pub status: ItemStatus,
    pub display_id: &'a str,
    pub item_class: ItemClass,
    pub title: &'a str,
    pub priority: Option<Priority>,
    pub effort: Option<Effort>,
    pub ticket_kind: Option<TicketKind>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Closing a match must leave the rest of the title bold.
/// Omit the Updated facet until the Item's timestamps differ.
pub(crate) fn render_header<W: Write + ?Sized>(
    stdout: &mut W,
    header: &Header<'_>,
    title_highlight: Option<&Regex>,
    styler: SubStyler,
) -> std::io::Result<()> {
    // Label line: <status-glyph> <display-id> · <title>
    write!(
        stdout,
        "{} ",
        styler.wrap(palette::status_entry(header.status), header.status.glyph())
    )?;
    write!(
        stdout,
        "{} \u{b7} ",
        styler.wrap(palette::id_entry(header.item_class), header.display_id)
    )?;
    let (open, close) = styler.delimiters(palette::Header);
    write!(stdout, "{open}")?;
    match title_highlight {
        Some(re) => highlight::write_highlighted_line(stdout, header.title, re, styler)?,
        None => sanitize::write_sanitized_line(stdout, header.title.as_bytes())?,
    }
    write!(stdout, "{close}")?;
    stdout.write_all(b"\n")?;

    // Facet bar.
    stdout.write_all(b"  ")?;
    match header.item_class {
        ItemClass::Epic => {
            write!(
                stdout,
                "{}",
                styler.wrap(palette::KindEpic, ItemClass::Epic.label())
            )?;
        }
        ItemClass::Ticket => {
            if let Some(priority) = header.priority {
                write!(
                    stdout,
                    "{}",
                    styler.wrap(palette::priority_entry(priority), priority.text())
                )?;
            } else {
                stdout.write_all(b"Priority: unset")?;
            }
            stdout.write_all(" \u{b7} ".as_bytes())?;
            if let Some(effort) = header.effort {
                write!(stdout, "Effort: {effort} \u{b7} ")?;
            }
            let kind = header
                .ticket_kind
                .expect("Tickets always carry a TicketKind (schema CHECK)");
            match kind {
                TicketKind::Bug => {
                    write!(stdout, "{}", styler.wrap(palette::KindBug, kind.label()))?;
                }
                TicketKind::Task => stdout.write_all(kind.label().as_bytes())?,
            }
        }
    }
    let created_at = header.created_at.strftime("%Y-%m-%d %H:%M");
    write!(stdout, " \u{b7} Created: {created_at}")?;
    if header.updated_at != header.created_at {
        let updated_at = header.updated_at.strftime("%Y-%m-%d %H:%M");
        write!(stdout, " \u{b7} Updated: {updated_at}")?;
    }
    stdout.write_all(b"\n")?;
    if header.has_pending_promotion {
        stdout.write_all(b"  Binding: pending promotion\n")?;
    }
    Ok(())
}
