//! Frames from the other side: a frame read within the limit is written
//! back and read again unchanged.
#![no_main]

use libfuzzer_sys::fuzz_target;
use parity_proto::{read_frame, write_frame};

// Small, so the fuzzer reaches the limit.
const MAX: usize = 64;

fuzz_target!(|data: &[u8]| {
    if let Ok(Some(payload)) = read_frame(&mut &data[..], MAX) {
        let mut buf = Vec::new();
        write_frame(&mut buf, &payload).unwrap();
        assert_eq!(read_frame(&mut &buf[..], MAX).unwrap(), Some(payload));
    }
});
