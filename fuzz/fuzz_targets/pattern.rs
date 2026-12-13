//! A pattern and a path, both arbitrary: the matcher never panics or hangs on
//! them. The first byte is the length of the pattern.
#![no_main]

use libfuzzer_sys::fuzz_target;
use parity_proto::pattern::RuleSet;

fuzz_target!(|data: &[u8]| {
    let Some((first, rest)) = data.split_first() else {
        return;
    };
    let (pattern, path) = rest.split_at((*first as usize).min(rest.len()));
    let Ok(rules) = RuleSet::parse(&[pattern.to_vec()]) else {
        return;
    };
    for is_dir in [false, true] {
        rules.decide(path, is_dir);
        rules.covers(path, is_dir);
    }
    rules.may_cover_at_or_below(path);
});
