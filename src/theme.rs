use std::cell::Cell;

use clap::ValueEnum;

/// Accent palette used by the terminal interface.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum Theme {
    /// Warm copper accents.
    #[default]
    Copper,
    /// Cool glacier accents.
    Glacier,
    /// Bright chartreuse accents.
    Chartreuse,
    /// Deep lagoon accents.
    Lagoon,
}

thread_local! {
    static CURRENT: Cell<Theme> = const { Cell::new(Theme::Copper) };
}

impl Theme {
    /// Returns the theme selected for this thread, defaulting to copper.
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
            Self::Copper => "copper",
            Self::Glacier => "glacier",
            Self::Chartreuse => "chartreuse",
            Self::Lagoon => "lagoon",
        }
    }
}
