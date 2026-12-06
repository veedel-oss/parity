//! The parity CLI. Collect mode is the binary `parity-collect`, which this one does not contain.

#![forbid(unsafe_code)]

use std::process::exit;

// Not unit tested: the exit code of a real process, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn main() {
    exit(parity_analyze::main(std::env::args_os().skip(1).collect()));
}
