use std::cell::Cell;

use clap::ValueEnum;

/// Accent palette used by the terminal interface.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum Theme {
    /// Neon pink accents.
    #[default]
    #[value(alias = "neon-pink")]
    Pink,
    /// Warm copper accents.
    Copper,
    /// Cool glacier accents.
    Glacier,
    /// Bright chartreuse accents.
    Chartreuse,
    /// Deep lagoon accents.
    Lagoon,
    /// Soft pale moonlight accents.
    Lite,
}

thread_local! {
    static CURRENT: Cell<Theme> = const { Cell::new(Theme::Pink) };
}

impl Theme {
    /// Returns the theme selected for this thread.
    pub(crate) fn current() -> Self {
        CURRENT.with(Cell::get)
    }

    /// Selects this theme for the current thread.
    pub(crate) fn select(self) {
        CURRENT.with(|current| current.set(self));
    }

    /// Returns the CLI spelling of this theme.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Pink => "pink",
            Self::Copper => "copper",
            Self::Glacier => "glacier",
            Self::Chartreuse => "chartreuse",
            Self::Lagoon => "lagoon",
            Self::Lite => "lite",
        }
    }
}
