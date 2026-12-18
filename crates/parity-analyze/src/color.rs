//! Colours on a terminal: docs/architecture.md, Colours.

use std::ffi::OsStr;
use std::io::IsTerminal;

use clap::ValueEnum;

/// When to colour the output, the value of `--color`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum When {
    /// On a terminal, unless `NO_COLOR` is set or `TERM` is dumb or unset
    Auto,
    /// Also into a pipe or a file
    Always,
    /// Plain text
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Style {
    Plain,
    Bold,
    Red,
    Green,
    Yellow,
    Cyan,
    BoldRed,
    BoldGreen,
    BoldYellow,
}

/// Whether one output stream gets colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Colors(pub bool);

impl Colors {
    // Each piece ends with a reset, so no colour carries over to the next
    // line or into the text from a target.
    pub(crate) fn paint(self, style: Style, text: &str) -> String {
        let code = match style {
            Style::Plain => return text.into(),
            Style::Bold => "1",
            Style::Red => "31",
            Style::Green => "32",
            Style::Yellow => "33",
            Style::Cyan => "36",
            Style::BoldRed => "1;31",
            Style::BoldGreen => "1;32",
            Style::BoldYellow => "1;33",
        };
        if self.0 {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.into()
        }
    }
}

// --color first, then NO_COLOR (no-color.org: set and not empty), then the
// stream, which must be a terminal with TERM set and not dumb, as for git.
pub(crate) fn enabled(
    when: When,
    no_color: Option<&OsStr>,
    term: Option<&OsStr>,
    terminal: bool,
) -> bool {
    match when {
        When::Always => true,
        When::Never => false,
        When::Auto => {
            terminal && no_color.is_none_or(OsStr::is_empty) && term.is_some_and(|t| t != "dumb")
        }
    }
}

// Not unit tested: reads the environment and asks the stream, e2e tests.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn of(when: When, stream: &impl IsTerminal) -> Colors {
    Colors(enabled(
        when,
        std::env::var_os("NO_COLOR").as_deref(),
        std::env::var_os("TERM").as_deref(),
        stream.is_terminal(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles() {
        let on = Colors(true);
        let all = [
            (Style::Bold, "\x1b[1mx\x1b[0m"),
            (Style::Red, "\x1b[31mx\x1b[0m"),
            (Style::Green, "\x1b[32mx\x1b[0m"),
            (Style::Yellow, "\x1b[33mx\x1b[0m"),
            (Style::Cyan, "\x1b[36mx\x1b[0m"),
            (Style::BoldRed, "\x1b[1;31mx\x1b[0m"),
            (Style::BoldGreen, "\x1b[1;32mx\x1b[0m"),
            (Style::BoldYellow, "\x1b[1;33mx\x1b[0m"),
        ];
        for (style, painted) in all {
            assert_eq!(on.paint(style, "x"), painted);
            assert_eq!(Colors(false).paint(style, "x"), "x");
        }
        assert_eq!(on.paint(Style::Plain, "x"), "x");
    }

    #[test]
    fn when_to_colour() {
        let os = |s| Some(OsStr::new(s));
        let xterm = os("xterm-256color");
        assert!(enabled(When::Auto, None, xterm, true));
        assert!(enabled(When::Auto, os(""), xterm, true), "NO_COLOR empty");
        assert!(!enabled(When::Auto, os("1"), xterm, true));
        assert!(!enabled(When::Auto, os("0"), xterm, true), "any value");
        assert!(!enabled(When::Auto, None, xterm, false));
        assert!(!enabled(When::Auto, None, os("dumb"), true));
        assert!(!enabled(When::Auto, None, None, true));
        assert!(enabled(When::Always, os("1"), None, false));
        assert!(!enabled(When::Never, None, xterm, true));
    }
}
