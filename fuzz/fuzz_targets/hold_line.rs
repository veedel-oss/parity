//! The first line of the holder on the target, which a compromised target
//! controls. A holder it accepts must format back to a line that parses the
//! same.
#![no_main]

use libfuzzer_sys::fuzz_target;
use parity_proto::{format_hold_line, parse_hold_line};

fuzz_target!(|line: &str| {
    let Some(Ok(hold)) = parse_hold_line(line) else {
        return;
    };
    if let Some(pid) = hold.pid {
        let again = format_hold_line(hold.protocol, &hold.version, pid);
        assert_eq!(parse_hold_line(&again), Some(Ok(hold)));
    }
});
