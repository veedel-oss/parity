//! Path patterns, for sensitive paths and excludes.
//!
//! A pattern is an absolute, normalised path whose components may contain
//! `*`, matching any run of bytes within one component. A pattern covers a
//! path if the path matches it or lies below a path that does. A pattern
//! without `*` covers the path itself and everything below it.

use crate::path;

#[derive(Debug)]
pub(crate) struct Pattern {
    components: Vec<Vec<u8>>,
}

impl Pattern {
    pub(crate) fn new(p: &[u8]) -> Result<Self, String> {
        path::validate(p)?;
        Ok(Pattern {
            components: path::components(p).map(<[u8]>::to_vec).collect(),
        })
    }

    // Components of the pattern, each of them may contain `*`.
    pub(crate) fn components(&self) -> &[Vec<u8>] {
        &self.components
    }

    // `comps` are the components of a validated path.
    fn covers(&self, comps: &[&[u8]]) -> bool {
        self.components.len() <= comps.len()
            && self.components.iter().zip(comps).all(|(g, c)| glob(g, c))
    }
}

// Whether one of `patterns` covers `p`, a validated path.
pub(crate) fn any_covers(patterns: &[Pattern], p: &[u8]) -> bool {
    let comps: Vec<&[u8]> = path::components(p).collect();
    patterns.iter().any(|pat| pat.covers(&comps))
}

// Matches `name` against `pat`, where `*` matches any run of bytes. The
// part before the first `*` is a prefix, the part after the last a suffix,
// and each part between is taken where it first appears in what is left.
pub(crate) fn glob(pat: &[u8], name: &[u8]) -> bool {
    let mut parts: Vec<&[u8]> = pat.split(|&b| b == b'*').collect();
    let last = parts.pop().expect("split yields at least one part");
    if parts.is_empty() {
        return name == last;
    }
    let Some(mut rest) = name.strip_prefix(parts[0]) else {
        return false;
    };
    for part in &parts[1..] {
        let Some(i) = find(rest, part) else {
            return false;
        };
        rest = &rest[i + part.len()..];
    }
    rest.ends_with(last)
}

// Where `needle` first appears in `hay`.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    (0..=hay.len().checked_sub(needle.len())?).find(|&i| hay[i..].starts_with(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globbing() {
        assert!(glob(b"ssh_host_*_key", b"ssh_host_ed25519_key"));
        assert!(!glob(b"ssh_host_*_key", b"ssh_host_ed25519_key.pub"));
        assert!(glob(b"*", b""));
        assert!(glob(b"a*b*c", b"aXXbYYc"));
        assert!(!glob(b"a*b*c", b"aXXbYY"));
        assert!(glob(b"exact", b"exact"));
        assert!(!glob(b"exact", b"exactly"));
        assert!(!glob(b"exact", b"exac"));
        assert!(glob(b"*key", b"host_key"));
        assert!(glob(b"key*", b"key_old"));
        assert!(!glob(b"key*", b"old_key"));
        assert!(glob(b"a**b", b"aXb"));
        // The suffix cannot reuse bytes the prefix or a middle part took.
        assert!(!glob(b"ab*ba", b"aba"));
        assert!(!glob(b"a*bc*cd", b"abcd"));
        assert!(glob(b"a*bc*cd", b"abccd"));
        // A middle part is taken where it first appears.
        assert!(glob(b"*x*y", b"axbxcy"));
        assert!(!glob(b"*xy*z", b"xyx"));
    }

    #[test]
    fn finding() {
        assert_eq!(find(b"abcabc", b"bc"), Some(1));
        assert_eq!(find(b"abc", b"abc"), Some(0));
        assert_eq!(find(b"abc", b""), Some(0));
        assert_eq!(find(b"ab", b"abc"), None);
        assert_eq!(find(b"abc", b"x"), None);
    }

    fn covers(pattern: &str, p: &str) -> bool {
        any_covers(&[Pattern::new(pattern.as_bytes()).unwrap()], p.as_bytes())
    }

    #[test]
    fn covering() {
        assert!(covers("/var/lib/*/tmp", "/var/lib/app/tmp"));
        assert!(covers("/var/lib/*/tmp", "/var/lib/app/tmp/x/y"));
        assert!(!covers("/var/lib/*/tmp", "/var/lib/tmp"));
        assert!(!covers("/var/lib/*/tmp", "/var/lib/app/sub/tmp"));
        assert!(!covers("/var/lib/*/tmp", "/var/lib/app/tmpx"));
        assert!(!covers("/var/lib/*/tmp", "/var/lib/app"));
        // Without `*`: the path itself and everything below it.
        assert!(covers("/etc", "/etc"));
        assert!(covers("/etc", "/etc/x"));
        assert!(!covers("/etc", "/etcx"));
        assert!(!covers("/etc/x", "/etc"));
        assert!(covers("/", "/"));
        assert!(covers("/", "/etc"));
    }

    #[test]
    fn invalid_patterns() {
        for p in ["", "relative", "/a/../b", "/a/", "//a"] {
            assert!(Pattern::new(p.as_bytes()).is_err(), "{p}");
        }
    }
}
