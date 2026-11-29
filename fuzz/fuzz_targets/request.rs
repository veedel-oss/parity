//! What collect mode decodes from the CLI: a decoded request encodes back
//! to the same request.
#![no_main]

use libfuzzer_sys::fuzz_target;
use parity_proto::Request;

fuzz_target!(|data: &[u8]| {
    if let Ok(r) = Request::decode(data) {
        assert_eq!(Request::decode(&r.encode()).ok(), Some(r));
    }
});
