//! The first message of each side: a decoded hello encodes back to the same
//! hello.
#![no_main]

use libfuzzer_sys::fuzz_target;
use parity_proto::Hello;

fuzz_target!(|data: &[u8]| {
    if let Ok(h) = Hello::decode(data) {
        assert_eq!(Hello::decode(&h.encode()).ok(), Some(h));
    }
});
