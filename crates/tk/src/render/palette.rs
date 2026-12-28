//! A nested span's close resets its SGR families to their defaults.
//! Outer and inner entries must use disjoint families so closing an
//! inner span leaves the outer style in place.

use anstyle::{AnsiColor, Color, Style};

use crate::domain::item_class::ItemClass;
use crate::domain::mutation_state::MutationState;
use crate::domain::priority::Priority;
use crate::domain::status::ItemStatus;

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NestingRole {
    Outer,
    Inner,
    Standalone,
}

// Generate ALL alongside the variants so the byte and nesting checks
// visit every entry, including entries that share a style.
macro_rules! palette {
    ($($entry:ident: $role:ident => $style:expr,)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum PaletteEntry {
            $($entry,)+
        }

        impl PaletteEntry {
            pub(super) fn style(self) -> Style {
                match self {
                    $(Self::$entry => $style,)+
                }
            }

            #[cfg(test)]
            pub(super) const ALL: &[Self] = &[$(Self::$entry,)+];

            #[cfg(test)]
            pub(super) fn nesting_role(self) -> NestingRole {
                match self {
                    $(Self::$entry => NestingRole::$role,)+
                }
            }
        }
    };
}

palette! {
    Header: Outer => Style::new().bold(),
    BlockedRow: Outer => Style::new().dimmed(),

    Separator: Standalone => Style::new().dimmed(),
    ErrorLabel: Standalone => fg(AnsiColor::Red).bold(),

    IdEpic: Inner => fg(AnsiColor::Cyan),
    IdTicket: Inner => fg(AnsiColor::Cyan),
    KindBug: Inner => fg(AnsiColor::Red),
    KindEpic: Inner => fg(AnsiColor::Magenta),

    SelectionBadge: Inner => fg(AnsiColor::BrightBlack),

    MutationFailed: Inner => fg(AnsiColor::BrightRed),
    MutationPending: Inner => fg(AnsiColor::BrightBlack),
    // An Indeterminate creation may already have succeeded. Keep it
    // distinct from MutationFailed.
    MutationApplying: Inner => fg(AnsiColor::Yellow),
    MutationAbandoned: Inner => fg(AnsiColor::Magenta),
    MutationSkipped: Inner => fg(AnsiColor::BrightBlack),
    MutationCancelled: Inner => fg(AnsiColor::BrightBlack),
    MutationApplied: Inner => fg(AnsiColor::Green),

    StatusOpen: Inner => Style::new(),
    StatusActive: Inner => fg(AnsiColor::Yellow),
    StatusDone: Inner => fg(AnsiColor::Green),

    PriorityP0: Inner => fg(AnsiColor::Red),
    PriorityP1: Inner => fg(AnsiColor::Yellow),
    PriorityP2: Inner => Style::new(),
    PriorityP3: Inner => Style::new(),

    // Match spans several writes but never contains another palette entry.
    Match: Inner => fg(AnsiColor::BrightYellow),
    HunkSeparator: Inner => fg(AnsiColor::Blue),
}

pub use PaletteEntry::*;

#[must_use]
pub fn status_entry(status: ItemStatus) -> PaletteEntry {
    match status {
        ItemStatus::Open => StatusOpen,
        ItemStatus::Active => StatusActive,
        ItemStatus::Done => StatusDone,
    }
}

#[must_use]
pub fn priority_entry(priority: Priority) -> PaletteEntry {
    match priority {
        Priority::P0 => PriorityP0,
        Priority::P1 => PriorityP1,
        Priority::P2 => PriorityP2,
        Priority::P3 => PriorityP3,
    }
}

#[must_use]
pub fn id_entry(class: ItemClass) -> PaletteEntry {
    match class {
        ItemClass::Epic => IdEpic,
        ItemClass::Ticket => IdTicket,
    }
}

#[must_use]
pub fn mutation_state_entry(state: MutationState) -> PaletteEntry {
    match state {
        MutationState::Pending => MutationPending,
        MutationState::Failed => MutationFailed,
        MutationState::Applying => MutationApplying,
        MutationState::Skipped => MutationSkipped,
        MutationState::Cancelled => MutationCancelled,
        MutationState::Abandoned => MutationAbandoned,
        MutationState::Applied => MutationApplied,
    }
}

const fn fg(color: AnsiColor) -> Style {
    Style::new().fg_color(Some(Color::Ansi(color)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutation_state_entry_maps_every_state() {
        let expected = [
            (MutationState::Pending, MutationPending),
            (MutationState::Failed, MutationFailed),
            (MutationState::Applying, MutationApplying),
            (MutationState::Skipped, MutationSkipped),
            (MutationState::Cancelled, MutationCancelled),
            (MutationState::Abandoned, MutationAbandoned),
            (MutationState::Applied, MutationApplied),
        ];

        assert_eq!(
            expected.len(),
            MutationState::ALL.len(),
            "every MutationState needs exactly one row in this table"
        );

        for state in MutationState::ALL {
            let Some((_, want)) = expected.iter().find(|(candidate, _)| *candidate == state) else {
                panic!("no row in this table for {state}");
            };
            assert_eq!(
                mutation_state_entry(state),
                *want,
                "wrong palette entry for {state}"
            );
        }
    }
}
