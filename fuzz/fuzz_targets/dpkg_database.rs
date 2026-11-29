//! The dpkg database and journal of a target, which a compromised target
//! controls. The input is split at the first NUL byte into the status
//! database and one journal entry.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut parts = data.splitn(2, |&b| b == 0);
    let status = parts.next().unwrap_or_default();
    let update = parts.next().unwrap_or_default();
    let _ = parity_analyze::packages::parse_database(status, &[update.to_vec()]);
});
