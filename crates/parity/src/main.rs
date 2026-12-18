//! The parity CLI. Collect mode is the binary `parity-collect`, which this one does not contain.

#![forbid(unsafe_code)]

use std::process::ExitCode;

// Not unit tested: the exit code of a real process, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn main() -> ExitCode {
    ExitCode::from(parity_analyze::main(std::env::args_os().skip(1)))
}
