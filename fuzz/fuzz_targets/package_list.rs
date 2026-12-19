//! The package list of a target, which a compromised target controls.
#![no_main]

use libfuzzer_sys::fuzz_target;

// The start line comes from the input, so a crash input runs the same again.
fuzz_target!(|input: (&str, &[u8])| {
    let (start, list) = input;
    let _ = parity_analyze::packages::parse_list(list, start);
});
