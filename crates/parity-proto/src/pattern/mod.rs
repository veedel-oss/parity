//! Path patterns in gitignore syntax, for excludes and sensitive paths: `docs/collect-mode.md`, Patterns and sensitive paths.

mod name;
mod parse;

use parse::Name;
pub use parse::{MAX_PATTERN, PatternError};

// One pattern, as [`Rule::parse`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    negated: bool,
    // A trailing `/`: the rule matches directories only.
    dir_only: bool,
    names: Vec<Name>,
}

impl Rule {
    // A `!` in front: the rule lifts earlier ones.
    pub fn negated(&self) -> bool {
        self.negated
    }
}
