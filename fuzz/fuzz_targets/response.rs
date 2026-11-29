//! What the CLI decodes from a target: a decoded response encodes back to
//! the same response.
#![no_main]

use libfuzzer_sys::fuzz_target;
use parity_proto::Response;

fuzz_target!(|data: &[u8]| {
    if let Ok(r) = Response::decode(data) {
        assert_eq!(Response::decode(&r.encode()).ok(), Some(r));
    }
});
