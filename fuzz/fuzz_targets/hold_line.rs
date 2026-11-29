//! The first line of the holder on the target, which a compromised target
//! controls.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|line: &str| {
    let _ = parity_analyze::ssh::parse_hold_line(line);
});
