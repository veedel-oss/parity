//! Matching one name of a path against one name of a pattern.

use super::parse::{ClassItem, Token};

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "for the rule sets, still to come")
)]
pub(crate) fn matches(tokens: &[Token], name: &[u8]) -> bool {
    let (mut p, mut n) = (tokens, name);
    // The tokens after the last `AnyRun` and the name where they were last tried.
    let mut star: Option<(&[Token], &[u8])> = None;
    loop {
        match (p.split_first(), n.split_first()) {
            (Some((Token::AnyRun, rest)), _) => {
                star = Some((rest, n));
                p = rest;
            }
            (Some((t, pr)), Some((&b, nr))) if byte(t, b) => {
                p = pr;
                n = nr;
            }
            (None, None) => return true,
            _ => {
                let Some((sp, Some((_, snr)))) = star.map(|(sp, sn)| (sp, sn.split_first())) else {
                    return false;
                };
                star = Some((sp, snr));
                p = sp;
                n = snr;
            }
        }
    }
}

fn byte(token: &Token, b: u8) -> bool {
    match token {
        Token::Byte(c) => *c == b,
        Token::AnyByte => true,
        Token::Class { negated, items } => *negated != items.iter().any(|item| member(item, b)),
        // `matches` takes it before it asks for a byte.
        Token::AnyRun => false,
    }
}

fn member(item: &ClassItem, b: u8) -> bool {
    match *item {
        ClassItem::Byte(c) => c == b,
        ClassItem::Range(lo, hi) => (lo..=hi).contains(&b),
        ClassItem::Posix(class) => class.matches(b),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Rule;
    use super::super::parse::Name;
    use super::*;

    // Matches `name` against the single name of the pattern `/<pattern>`.
    fn glob(pattern: &[u8], name: &[u8]) -> bool {
        let rule = Rule::parse(&[b"/", pattern].concat()).unwrap();
        let [Name::Tokens(tokens)] = rule.names.as_slice() else {
            panic!("{} is not one name of tokens", pattern.escape_ascii());
        };
        matches(tokens, name)
    }

    fn check(cases: &[(&[u8], &[u8], bool)]) {
        for &(pattern, name, expected) in cases {
            assert_eq!(
                glob(pattern, name),
                expected,
                "{} against {}",
                pattern.escape_ascii(),
                name.escape_ascii()
            );
        }
    }

    // The one-name rows of "Git's rules", with their neighbours.
    #[test]
    fn git_rules() {
        check(&[
            (b"a", b"a", true),
            (b"a", b"b", false),
            (b"*", b".dot", true),
            (b"*", b"a", true),
            (b"?dot", b".dot", true),
            (b"a**", b"a", true),
            (b"a**", b"ab", true),
            (b"**b", b"b", true),
            (b"a\\*b", b"a*b", true),
            (b"a\\*b", b"axb", false),
            (b"a\\b", b"ab", true),
            (b"a\\b", b"a\\b", false),
            (b"tr ", b"tr", true),
            (b"tr ", b"tr ", false),
            (b"tr\\ ", b"tr ", true),
            (b"tr\\ ", b"tr", false),
            (b"tab\t", b"tab\t", true),
            (b"tab\t", b"tab", false),
            (b"[[:upper:]]", b"Z", true),
            (b"[[:upper:]]", b"q", false),
            (b"[!q]", b"Z", true),
            (b"[!q]", b"q", false),
            (b"[^q]", b"Z", true),
            (b"[^q]", b"q", false),
            (b"[]q]", b"q", true),
            (b"[]q]", b"]", true),
            (b"[]q]", b"Z", false),
            (b"[q\\]]", b"q", true),
            (b"[q\\]]", b"]", true),
            (b"[q\\]]", b"\\", false),
            (b"a[]-]b", b"a-b", true),
            (b"a[]-]b", b"a]b", true),
            (b"a[]-]b", b"axb", false),
            // A reversed range keeps its first byte.
            (b"[z-a]", b"z", true),
            (b"[z-a]", b"a", false),
            (b"[z-a]", b"q", false),
            (b"[z-a]", b"Z", false),
        ]);
    }

    #[test]
    fn classes() {
        check(&[
            (b"[a-c]", b"a", true),
            (b"[a-c]", b"b", true),
            (b"[a-c]", b"c", true),
            (b"[a-c]", b"`", false),
            (b"[a-c]", b"d", false),
            (b"[[:digit:]x]", b"0", true),
            (b"[[:digit:]x]", b"9", true),
            (b"[[:digit:]x]", b"x", true),
            (b"[[:digit:]x]", b"a", false),
            (b"[!a-c]", b"d", true),
            (b"[!a-c]", b"b", false),
            // A bracket takes one byte.
            (b"[a-c]", b"", false),
            (b"[a-c]", b"ab", false),
            (b"x[a-c]", b"xa", true),
        ]);
    }

    #[test]
    fn single_bytes() {
        check(&[
            (b"?dot", b"dot", false),
            (b"?dot", b"..dot", false),
            (b"?", b"", false),
            (b"a?c", b"abc", true),
            (b"a?c", b"ac", false),
            (b"~", b"~", true),
            (b"~", b"a", false),
            (b"a~", b"a~", true),
            (b"lost+found", b"lost+found", true),
            (b"lost+found", b"lostfound", false),
            (b"a b", b"a b", true),
            (b"a b", b"ab", false),
            (b"a*b", b"ab", true),
        ]);
    }

    #[test]
    fn not_utf8() {
        check(&[
            (b"caf?", b"caf\xe9", true),
            (b"caf[\xe9]", b"caf\xe9", true),
            (b"caf??", b"caf\xe9", false),
            (b"caf\xe9", b"caf\xe9", true),
            (b"caf\xe9", b"cafe", false),
            (b"\xff*", b"\xffz", true),
            (b"\xff*", b"z\xff", false),
        ]);
    }

    // The cases of the matcher this one replaces.
    #[test]
    fn globbing() {
        check(&[
            (b"ssh_host_*_key", b"ssh_host_ed25519_key", true),
            (b"ssh_host_*_key", b"ssh_host_ed25519_key.pub", false),
            (b"*", b"", true),
            (b"a*b*c", b"aXXbYYc", true),
            (b"a*b*c", b"aXXbYY", false),
            (b"exact", b"exact", true),
            (b"exact", b"exactly", false),
            (b"exact", b"exac", false),
            (b"*key", b"host_key", true),
            (b"key*", b"key_old", true),
            (b"key*", b"old_key", false),
            (b"a**b", b"aXb", true),
            // The suffix cannot reuse bytes the prefix or a middle part took.
            (b"ab*ba", b"aba", false),
            (b"a*bc*cd", b"abcd", false),
            (b"a*bc*cd", b"abccd", true),
            // The part between the two `*` appears twice, or the part after the last is missing.
            (b"*x*y", b"axbxcy", true),
            (b"*xy*z", b"xyx", false),
        ]);
    }

    #[test]
    fn middle_parts() {
        check(&[
            (b"*b*", b"abc", true),
            (b"*b*", b"ac", false),
            (b"*b?*", b"abbc", true),
            (b"*b?*", b"ab", false),
        ]);
    }

    #[test]
    fn many_stars() {
        let name = [b'a'; 4000];
        assert!(!glob(b"a*a*a*a*a*a*a*a*a*a*b", &name));
        assert!(glob(b"a*a*a*a*a*a*a*a*a*a*", &name));
        assert!(glob(b"*aab", &[&name[..], b"ab"].concat()));
    }
}
