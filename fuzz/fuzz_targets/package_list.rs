//! The package list of a target, which a compromised target controls.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = parity_analyze::packages::parse_list(data, "n");
});
