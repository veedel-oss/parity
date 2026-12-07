//! Colours on a terminal with `--color auto`, unless `NO_COLOR` is set or
//! `TERM` is dumb, and into a pipe only with `--color always`
//! (docs/architecture.md, Colours).

use libtest_mimic::Failed;

use crate::vms::Vms;
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    ("report_on_a_terminal", Access::Reads, report_on_a_terminal),
    ("error_on_a_terminal", Access::Reads, error_on_a_terminal),
    ("none_with_no_color", Access::Reads, none_with_no_color),
    (
        "none_on_a_dumb_terminal",
        Access::Reads,
        none_on_a_dumb_terminal,
    ),
    (
        "none_with_color_never",
        Access::Reads,
        none_with_color_never,
    ),
    (
        "into_a_pipe_with_color_always",
        Access::Reads,
        into_a_pipe_with_color_always,
    ),
];

const NOT_FOUND: &str = "ping --parity-collect-path /opt/none/parity-collect vm1";

fn report_on_a_terminal(vms: &Vms) -> Result<(), Failed> {
    vms.parity("compare targets --check packages vm1 vm1")
        .env("NO_COLOR", "")
        .env("TERM", "xterm")
        .password("testerpw")
        .run()?
        .exit(0)?
        .line("\x1b[1;32mResult: identical\x1b[0m")?;
    Ok(())
}

fn error_on_a_terminal(vms: &Vms) -> Result<(), Failed> {
    vms.parity(NOT_FOUND)
        .env("NO_COLOR", "")
        .env("TERM", "xterm")
        .run()?
        .exit(2)?
        .line_starting("\x1b[1;31mparity:\x1b[0m parity-collect not found")?;
    Ok(())
}

fn none_with_no_color(vms: &Vms) -> Result<(), Failed> {
    no_colour(
        &vms.parity(NOT_FOUND)
            .env("NO_COLOR", "1")
            .env("TERM", "xterm")
            .run()?,
    )
}

fn none_on_a_dumb_terminal(vms: &Vms) -> Result<(), Failed> {
    no_colour(
        &vms.parity(NOT_FOUND)
            .env("NO_COLOR", "")
            .env("TERM", "dumb")
            .run()?,
    )
}

fn none_with_color_never(vms: &Vms) -> Result<(), Failed> {
    vms.parity("compare targets --color never --check packages vm1 vm1")
        .env("NO_COLOR", "")
        .env("TERM", "xterm")
        .password("testerpw")
        .run()?
        .exit(0)?
        .line("Result: identical")?;
    Ok(())
}

fn into_a_pipe_with_color_always(vms: &Vms) -> Result<(), Failed> {
    vms.parity("compare targets --color always --become none --check packages root@vm1 root@vm1")
        .piped()?
        .exit(0)?
        .line("\x1b[1;32mResult: identical\x1b[0m")?;
    vms.parity("packages --color always --become none root@vm1")
        .piped()?
        .exit(0)?
        .line_starting("  \x1b[1mSTATUS\x1b[0m")?;
    Ok(())
}

fn no_colour(out: &crate::parity::Outcome) -> Result<(), Failed> {
    out.exit(2)?;
    if out.text.contains('\x1b') {
        return Err(format!("colours in:\n{}", out.text.escape_debug()).into());
    }
    out.line_starting("parity: parity-collect not found")?;
    Ok(())
}
