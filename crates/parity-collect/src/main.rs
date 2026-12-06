//! The binary `parity-collect`: collect mode and its holder on a target. The parity CLI starts it over SSH.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::process::ExitCode;

// Not unit tested: the exit code of a real process, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    ExitCode::from(parity_collect::main(&args))
}
