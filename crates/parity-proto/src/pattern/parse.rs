//! Parsing a pattern into a [`Rule`].

use super::Rule;

// Longest pattern, counted after the spaces and tabs in front and the unescaped spaces at the end are removed.
pub const MAX_PATTERN: usize = 4096;

// Why [`Rule::parse`] refuses a pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternError {
    NotAbsolute,
    OnlySlash,
    TooLong,
    Nul,
    Newline,
    TrailingCr,
    EmptyName,
    DotName,
    UnclosedBracket,
    SlashInBracket,
    UnknownClass,
    EscapedSlash,
    TrailingBackslash,
}

impl std::fmt::Display for PatternError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PatternError::NotAbsolute => {
                write!(f, "does not start with '/' (any depth is '/**/name')")
            }
            PatternError::OnlySlash => write!(f, "names no path"),
            PatternError::TooLong => write!(f, "longer than {MAX_PATTERN} bytes"),
            PatternError::Nul => write!(f, "contains a NUL byte"),
            PatternError::Newline => write!(f, "contains a line feed"),
            PatternError::TrailingCr => write!(f, "ends with a carriage return"),
            PatternError::EmptyName => write!(f, "has an empty name ('//')"),
            PatternError::DotName => write!(f, "has a '.' or '..' name"),
            PatternError::UnclosedBracket => {
                write!(f, r"has a '[' without ']' (a literal '[' is '\[')")
            }
            PatternError::SlashInBracket => write!(f, "has a '/' inside '[...]'"),
            PatternError::UnknownClass => write!(f, "has an unknown class '[:...:]'"),
            PatternError::EscapedSlash => write!(f, r"has '\/' (write '/')"),
            PatternError::TrailingBackslash => write!(f, r"ends with a single '\'"),
        }
    }
}

// Names of a pattern that follow each other, each as its tokens: what stands between two `**` names.
pub(crate) type Part = Vec<Vec<Token>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Token {
    Byte(u8),
    // `?`
    AnyByte,
    // A run of `*`
    AnyRun,
    // `[...]`
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClassItem {
    Byte(u8),
    // Both ends included, the first never above the second.
    Range(u8, u8),
    Posix(PosixClass),
}

// The classes of `[:name:]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PosixClass {
    Alnum,
    Alpha,
    Blank,
    Cntrl,
    Digit,
    Graph,
    Lower,
    Print,
    Punct,
    Space,
    Upper,
    Xdigit,
}

impl PosixClass {
    fn named(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"alnum" => Self::Alnum,
            b"alpha" => Self::Alpha,
            b"blank" => Self::Blank,
            b"cntrl" => Self::Cntrl,
            b"digit" => Self::Digit,
            b"graph" => Self::Graph,
            b"lower" => Self::Lower,
            b"print" => Self::Print,
            b"punct" => Self::Punct,
            b"space" => Self::Space,
            b"upper" => Self::Upper,
            b"xdigit" => Self::Xdigit,
            _ => return None,
        })
    }

    // As Git has them: ASCII only, and `space` without vertical tab and form feed.
    pub(crate) fn matches(self, b: u8) -> bool {
        match self {
            Self::Alnum => b.is_ascii_alphanumeric(),
            Self::Alpha => b.is_ascii_alphabetic(),
            Self::Blank => matches!(b, b'\t' | b' '),
            Self::Cntrl => b.is_ascii_control(),
            Self::Digit => b.is_ascii_digit(),
            Self::Graph => b.is_ascii_graphic(),
            Self::Lower => b.is_ascii_lowercase(),
            Self::Print => matches!(b, b' '..=b'~'),
            Self::Punct => b.is_ascii_punctuation(),
            Self::Space => matches!(b, b'\t' | b'\n' | b'\r' | b' '),
            Self::Upper => b.is_ascii_uppercase(),
            Self::Xdigit => b.is_ascii_hexdigit(),
        }
    }
}

impl Rule {
    // Reads a pattern as Git reads a line of a `.gitignore` in the root directory, after `trim`, or says why it refuses it.
    pub fn parse(pattern: &[u8]) -> Result<Rule, PatternError> {
        let p = trim(pattern);
        if p.len() > MAX_PATTERN {
            return Err(PatternError::TooLong);
        }
        if p.contains(&0) {
            return Err(PatternError::Nul);
        }
        if p.contains(&b'\n') {
            return Err(PatternError::Newline);
        }
        if p.ends_with(b"\r") {
            return Err(PatternError::TrailingCr);
        }
        let (negated, p) = match p {
            [b'!', rest @ ..] => (true, rest),
            _ => (false, p),
        };
        let [b'/', p @ ..] = p else {
            return Err(PatternError::NotAbsolute);
        };
        if p.is_empty() {
            return Err(PatternError::OnlySlash);
        }
        let (parts, dir_only) = parts(p)?;
        Ok(Rule {
            negated,
            dir_only,
            parts,
        })
    }
}

// Removes spaces and tabs at the front and, as Git does, the spaces at the end that no `\` escapes.
fn trim(mut p: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = p {
        p = rest;
    }
    let mut kept = 0;
    let mut bytes = p.iter();
    while let Some(&b) = bytes.next() {
        if b == b'\\' {
            bytes.next();
        }
        if b != b' ' {
            kept = p.len() - bytes.len();
        }
    }
    &p[..kept]
}

// The names after the leading `/`, as the parts between the `**` names, and whether a trailing `/` ends them.
fn parts(mut p: &[u8]) -> Result<(Vec<Part>, bool), PatternError> {
    let mut parts = Vec::new();
    let mut part = Part::new();
    let mut add = |tokens, stars| -> Result<(), PatternError> {
        match name(tokens, stars)? {
            Some(tokens) => part.push(tokens),
            None => parts.push(std::mem::take(&mut part)),
        }
        Ok(())
    };
    let mut tokens = Vec::new();
    let mut stars = 0;
    while let Some((&b, rest)) = p.split_first() {
        p = rest;
        match b {
            b'/' => {
                add(std::mem::take(&mut tokens), stars)?;
                stars = 0;
            }
            b'\\' => {
                let (&c, rest) = p.split_first().ok_or(PatternError::TrailingBackslash)?;
                if c == b'/' {
                    return Err(PatternError::EscapedSlash);
                }
                tokens.push(Token::Byte(c));
                p = rest;
            }
            b'?' => tokens.push(Token::AnyByte),
            b'*' => {
                stars += 1;
                if tokens.last() != Some(&Token::AnyRun) {
                    tokens.push(Token::AnyRun);
                }
            }
            b'[' => {
                let (class, rest) = bracket(p)?;
                tokens.push(class);
                p = rest;
            }
            _ => tokens.push(Token::Byte(b)),
        }
    }
    // Nothing after the last `/`: it is a trailing one.
    let dir_only = tokens.is_empty();
    if !dir_only {
        add(tokens, stars)?;
    }
    parts.push(part);
    Ok((parts, dir_only))
}

// The tokens of a name, None for a `**` name: two or more `*` and nothing else. `stars` is the number of `*` the name has.
fn name(tokens: Vec<Token>, stars: usize) -> Result<Option<Vec<Token>>, PatternError> {
    match tokens.as_slice() {
        [] => Err(PatternError::EmptyName),
        [Token::Byte(b'.')] | [Token::Byte(b'.'), Token::Byte(b'.')] => Err(PatternError::DotName),
        [Token::AnyRun] if stars > 1 => Ok(None),
        _ => Ok(Some(tokens)),
    }
}

// A bracket expression from after its `[`, read as Git's wildmatch reads it, and what follows its `]`.
fn bracket(p: &[u8]) -> Result<(Token, &[u8]), PatternError> {
    let (negated, mut p) = match p {
        [b'!' | b'^', rest @ ..] => (true, rest),
        _ => (false, p),
    };
    let mut items = Vec::new();
    let mut slash = false;
    // Bounded by the input, not by `member` taking bytes: each turn takes at least one, so `p.len()` turns are enough.
    for _ in 0..p.len() {
        // A `]` first is a member.
        if let [b']', rest @ ..] = p
            && !items.is_empty()
        {
            if slash {
                return Err(PatternError::SlashInBracket);
            }
            return Ok((Token::Class { negated, items }, rest));
        }
        if let [b'[', b':', rest @ ..] = p
            && let Some((class, rest)) = posix(rest)?
        {
            items.push(ClassItem::Posix(class));
            p = rest;
            continue;
        }
        let (lo, rest) = member(p)?;
        p = rest;
        let item = match p {
            [b'-', rest @ ..] if !matches!(rest, [] | [b']', ..]) => {
                let (hi, rest) = member(rest)?;
                p = rest;
                slash |= hi == b'/';
                // Git matches the first byte of a reversed range.
                if lo <= hi {
                    ClassItem::Range(lo, hi)
                } else {
                    ClassItem::Byte(lo)
                }
            }
            _ => ClassItem::Byte(lo),
        };
        slash |= lo == b'/';
        items.push(item);
    }
    Err(PatternError::UnclosedBracket)
}

// One member byte of a bracket expression, after a `\` the byte it escapes, and what follows it.
fn member(p: &[u8]) -> Result<(u8, &[u8]), PatternError> {
    match p {
        [] | [b'\\'] => Err(PatternError::UnclosedBracket),
        [b'\\', b, rest @ ..] | [b, rest @ ..] => Ok((*b, rest)),
    }
}

// A class `[:name:]` from after its `[:`, and what follows its `]`; None if the next `]` has no `:` before it, which makes the `[` a member.
fn posix(p: &[u8]) -> Result<Option<(PosixClass, &[u8])>, PatternError> {
    let mut parts = p.splitn(2, |&b| b == b']');
    let (Some(text), Some(rest)) = (parts.next(), parts.next()) else {
        return Err(PatternError::UnclosedBracket);
    };
    let Some(name) = text.strip_suffix(b":") else {
        return Ok(None);
    };
    let class = PosixClass::named(name).ok_or(PatternError::UnknownClass)?;
    Ok(Some((class, rest)))
}

#[cfg(test)]
mod tests {
    use super::*;

    // One name of a pattern, between two `/`.
    enum Name {
        // A `**` name.
        AnyNames,
        Tokens(Vec<Token>),
    }

    fn rule(negated: bool, dir_only: bool, names: Vec<Name>) -> Rule {
        let mut parts = vec![Part::new()];
        for name in names {
            match name {
                Name::AnyNames => parts.push(Part::new()),
                Name::Tokens(tokens) => parts.last_mut().unwrap().push(tokens),
            }
        }
        Rule {
            negated,
            dir_only,
            parts,
        }
    }

    // A name of literal bytes.
    fn lit(name: &[u8]) -> Name {
        Name::Tokens(name.iter().map(|&b| Token::Byte(b)).collect())
    }

    // A name of one bracket expression.
    fn set(negated: bool, items: Vec<ClassItem>) -> Name {
        Name::Tokens(vec![Token::Class { negated, items }])
    }

    #[test]
    fn accepted() {
        let longest = [b"/".as_slice(), &[b'a'; MAX_PATTERN - 1]].concat();
        assert_eq!(longest.len(), 4096);
        // Counted after `trim`.
        let padded = [b" \t".as_slice(), &longest, b"  "].concat();
        for p in [
            &b"/a"[..],
            b"!/a",
            b"/a/",
            b"/a/**/b",
            b"/**",
            b"/a\\*b",
            b"/tr\\ ",
            b"/[]q]",
            b"/[q\\]]",
            b"/a[]-]b",
            b"/[z-a]",
            b"/[[:upper:]]",
            b"/caf\xe9",
            b"/a\rb",
            &longest,
            &padded,
            // The other patterns measured with git check-ignore.
            b"/*",
            b"/a/?dot",
            b"/a/*",
            b"/a/**",
            b"/a/**/",
            b"/**/file",
            b"/a/**/**/b",
            b"/a**",
            b"/a/**b",
            b"/a/***",
            b"/a\\b",
            b"/tr ",
            b"/tab\t",
            b"/[!q]",
            b"/[^q]",
            b"!/a/file",
            b"!/a/b",
            // Special cases of the built-in sensitive list and the default excludes.
            b"/etc/ssh/ssh_host_*_key",
            b"/home/*/.ssh",
            b"/var/lib/*/tmp",
            b"/etc/shadow-",
            b"/lost+found",
        ] {
            assert!(Rule::parse(p).is_ok(), "{}", p.escape_ascii());
        }
    }

    #[test]
    fn flags() {
        let parse = |p: &[u8]| Rule::parse(p).unwrap();
        assert!(parse(b"!/a").negated);
        assert!(!parse(b"/a").negated);
        assert!(parse(b"/a/").dir_only);
        assert!(parse(b"/a/**/").dir_only);
        assert!(!parse(b"/a").dir_only);
        assert!(!parse(b"/a/**").dir_only);
        assert_eq!(parse(b"!/a/"), rule(true, true, vec![lit(b"a")]));
        for p in [&b"/a "[..], b"/a  ", b" /a", b"\t/a", b" \t/a  "] {
            assert_eq!(parse(p), parse(b"/a"), "{}", p.escape_ascii());
        }
        assert_eq!(parse(b" !/a"), parse(b"!/a"));
        assert_eq!(parse(b"/a/ "), parse(b"/a/"));
        assert_ne!(parse(b"/a\\ "), parse(b"/a"));
        assert_ne!(parse(b"/a\t"), parse(b"/a"));
        // A `\` escapes the `\` before the space, not the space.
        assert_eq!(parse(b"/a\\\\ "), parse(b"/a\\\\"));
    }

    #[test]
    fn parsed() {
        use ClassItem::{Posix, Range};
        use Token::{AnyByte, AnyRun, Byte, Class};
        let t = Name::Tokens;
        let b = ClassItem::Byte;
        for (p, names) in [
            (&b"/a"[..], vec![lit(b"a")]),
            (b"/a/b", vec![lit(b"a"), lit(b"b")]),
            (b"/.a/...", vec![lit(b".a"), lit(b"...")]),
            (b"/caf\xe9", vec![lit(b"caf\xe9")]),
            (
                b"/a?*b",
                vec![t(vec![Byte(b'a'), AnyByte, AnyRun, Byte(b'b')])],
            ),
            (b"/*?*", vec![t(vec![AnyRun, AnyByte, AnyRun])]),
            // A run of `*` inside a name is one `*`, a name of two or more `*` and nothing else is `**`, as in Git.
            (b"/*", vec![t(vec![AnyRun])]),
            (b"/a**", vec![t(vec![Byte(b'a'), AnyRun])]),
            (b"/a***b", vec![t(vec![Byte(b'a'), AnyRun, Byte(b'b')])]),
            (b"/**", vec![Name::AnyNames]),
            (b"/***", vec![Name::AnyNames]),
            (b"/a/*/b", vec![lit(b"a"), t(vec![AnyRun]), lit(b"b")]),
            (b"/a/**/b", vec![lit(b"a"), Name::AnyNames, lit(b"b")]),
            (b"/a/***/b", vec![lit(b"a"), Name::AnyNames, lit(b"b")]),
            (b"/**/**", vec![Name::AnyNames, Name::AnyNames]),
            (b"/\\**", vec![t(vec![Byte(b'*'), AnyRun])]),
            (b"/*\\*", vec![t(vec![AnyRun, Byte(b'*')])]),
            (b"/a\\*b", vec![lit(b"a*b")]),
            (b"/a\\b", vec![lit(b"ab")]),
            (b"/\\[a\\?", vec![lit(b"[a?")]),
            (b"/\\!a", vec![lit(b"!a")]),
            (b"/tr\\ ", vec![lit(b"tr ")]),
            (b"/a\\ \\ ", vec![lit(b"a  ")]),
            (b"/a\\\\ ", vec![lit(b"a\\")]),
            (b"/tab\t", vec![lit(b"tab\t")]),
            (b"/a\rb", vec![lit(b"a\rb")]),
            (b"/\r/a\r\t", vec![lit(b"\r"), lit(b"a\r\t")]),
            (b"/[]q]", vec![set(false, vec![b(b']'), b(b'q')])]),
            (b"/[q\\]]", vec![set(false, vec![b(b'q'), b(b']')])]),
            (
                b"/a[]-]b",
                vec![t(vec![
                    Byte(b'a'),
                    Class {
                        negated: false,
                        items: vec![b(b']'), b(b'-')],
                    },
                    Byte(b'b'),
                ])],
            ),
            (b"/[!q]", vec![set(true, vec![b(b'q')])]),
            (b"/[^q]", vec![set(true, vec![b(b'q')])]),
            (b"/[!]q]", vec![set(true, vec![b(b']'), b(b'q')])]),
            (b"/[!!]", vec![set(true, vec![b(b'!')])]),
            (b"/[[]", vec![set(false, vec![b(b'[')])]),
            (b"/[a-c]", vec![set(false, vec![Range(b'a', b'c')])]),
            (b"/[a-a]", vec![set(false, vec![Range(b'a', b'a')])]),
            // Git matches the first byte of a reversed range.
            (b"/[z-a]", vec![set(false, vec![b(b'z')])]),
            (
                b"/[a-c-e]",
                vec![set(false, vec![Range(b'a', b'c'), b(b'-'), b(b'e')])],
            ),
            (b"/[-a]", vec![set(false, vec![b(b'-'), b(b'a')])]),
            (b"/[a-]", vec![set(false, vec![b(b'a'), b(b'-')])]),
            (b"/[--a]", vec![set(false, vec![Range(b'-', b'a')])]),
            (b"/[]-a]", vec![set(false, vec![Range(b']', b'a')])]),
            (b"/[\\a-c]", vec![set(false, vec![Range(b'a', b'c')])]),
            (b"/[A-\\]]", vec![set(false, vec![Range(b'A', b']')])]),
            (b"/[a-\\]]", vec![set(false, vec![b(b'a')])]),
            (b"/[A-[]", vec![set(false, vec![Range(b'A', b'[')])]),
            (b"/[[-z]", vec![set(false, vec![Range(b'[', b'z')])]),
            (
                b"/[[:upper:]]",
                vec![set(false, vec![Posix(PosixClass::Upper)])],
            ),
            (
                b"/[x[:digit:]-]",
                vec![set(false, vec![b(b'x'), Posix(PosixClass::Digit), b(b'-')])],
            ),
            (
                b"/[[:alpha:]-z]",
                vec![set(false, vec![Posix(PosixClass::Alpha), b(b'-'), b(b'z')])],
            ),
            // `[:` without `:]` before the next `]` is a `[` and a `:`.
            (b"/[[:a]", vec![set(false, vec![b(b'['), b(b':'), b(b'a')])]),
            (b"/[[:]", vec![set(false, vec![b(b'['), b(b':')])]),
        ] {
            assert_eq!(
                Rule::parse(p),
                Ok(rule(false, false, names)),
                "{}",
                p.escape_ascii()
            );
        }
    }

    // Each class by its name, with the bytes it matches as measured with `git check-ignore`.
    #[test]
    fn posix_classes() {
        use PosixClass::{
            Alnum, Alpha, Blank, Cntrl, Digit, Graph, Lower, Print, Punct, Space, Upper, Xdigit,
        };
        // Name, class, the ranges of bytes it matches.
        type Class = (&'static str, PosixClass, &'static [(u8, u8)]);
        let classes: [Class; 12] = [
            ("alnum", Alnum, &[(b'0', b'9'), (b'A', b'Z'), (b'a', b'z')]),
            ("alpha", Alpha, &[(b'A', b'Z'), (b'a', b'z')]),
            ("blank", Blank, &[(b'\t', b'\t'), (b' ', b' ')]),
            ("cntrl", Cntrl, &[(0, 0x1f), (0x7f, 0x7f)]),
            ("digit", Digit, &[(b'0', b'9')]),
            ("graph", Graph, &[(b'!', b'~')]),
            ("lower", Lower, &[(b'a', b'z')]),
            ("print", Print, &[(b' ', b'~')]),
            (
                "punct",
                Punct,
                &[(b'!', b'/'), (b':', b'@'), (b'[', b'`'), (b'{', b'~')],
            ),
            (
                "space",
                Space,
                &[(b'\t', b'\n'), (b'\r', b'\r'), (b' ', b' ')],
            ),
            ("upper", Upper, &[(b'A', b'Z')]),
            (
                "xdigit",
                Xdigit,
                &[(b'0', b'9'), (b'A', b'F'), (b'a', b'f')],
            ),
        ];
        for (name, class, members) in classes {
            let p = format!("/[[:{name}:]]");
            assert_eq!(
                Rule::parse(p.as_bytes()),
                Ok(rule(
                    false,
                    false,
                    vec![set(false, vec![ClassItem::Posix(class)])]
                )),
                "{p}"
            );
            for b in 0..=u8::MAX {
                assert_eq!(
                    class.matches(b),
                    members.iter().any(|&(lo, hi)| (lo..=hi).contains(&b)),
                    "{class:?} {b:#04x}"
                );
            }
        }
    }

    #[test]
    fn refused() {
        use PatternError::{
            DotName, EmptyName, EscapedSlash, Newline, NotAbsolute, Nul, OnlySlash, SlashInBracket,
            TooLong, TrailingBackslash, TrailingCr, UnclosedBracket, UnknownClass,
        };
        let long = [b"/".as_slice(), &[b'a'; MAX_PATTERN]].concat();
        let padded = [b" ".as_slice(), &long, b" "].concat();
        let long_nul = [b"/\0".as_slice(), &[b'a'; MAX_PATTERN - 1]].concat();
        let long_cr = [b"/".as_slice(), &[b'a'; MAX_PATTERN - 1], b"\r"].concat();
        for (p, e) in [
            (&b"a"[..], NotAbsolute),
            (b"*.bak", NotAbsolute),
            (b"!a", NotAbsolute),
            (b"", NotAbsolute),
            (b"  \t ", NotAbsolute),
            (b"!", NotAbsolute),
            (b"! /a", NotAbsolute),
            (b"!!/a", NotAbsolute),
            (b"/", OnlySlash),
            (b"!/", OnlySlash),
            (b"/ ", OnlySlash),
            (b"\t/", OnlySlash),
            (&long, TooLong),
            (&padded, TooLong),
            (&long_nul, TooLong),
            (b"/a\0b", Nul),
            (b"/a\0\nb", Nul),
            (b"/a\nb", Newline),
            (b"/a\n", Newline),
            (b"/a\r", TrailingCr),
            (b"/a\r ", TrailingCr),
            (b"/a/\r", TrailingCr),
            (b"\r", TrailingCr),
            (&long_cr, TooLong),
            (b"/a\0\r", Nul),
            (b"/a\n\r", Newline),
            (b"//a", EmptyName),
            (b"/a//file", EmptyName),
            (b"/a//b", EmptyName),
            (b"/a//", EmptyName),
            (b"//", EmptyName),
            (b"!//", EmptyName),
            (b"/a/./file", DotName),
            (b"/a/./b", DotName),
            (b"/a/../b", DotName),
            (b"/..", DotName),
            (b"/.", DotName),
            (b"/a/./", DotName),
            (b"/a/\\.", DotName),
            (b"/a/.\\./b", DotName),
            (b"/a[b", UnclosedBracket),
            (b"/a[", UnclosedBracket),
            (b"/a[]", UnclosedBracket),
            (b"/a[!]", UnclosedBracket),
            (b"/a[b/c", UnclosedBracket),
            (b"/a[\\", UnclosedBracket),
            (b"/a[b\\]", UnclosedBracket),
            (b"/[a-", UnclosedBracket),
            (b"/[a-\\", UnclosedBracket),
            (b"/[[:alpha:]", UnclosedBracket),
            (b"/[[:alpha", UnclosedBracket),
            (b"/a[x/y]file", SlashInBracket),
            (b"/a[x/y]b", SlashInBracket),
            (b"/[\\/]", SlashInBracket),
            (b"/[.-/]", SlashInBracket),
            (b"/[/-0]", SlashInBracket),
            (b"/[//]", SlashInBracket),
            (b"/[/.-/]", SlashInBracket),
            (b"/[[:bogus:]]", UnknownClass),
            (b"/[[:ALPHA:]]", UnknownClass),
            (b"/[[::]]", UnknownClass),
            (b"/[[:bogus:]", UnknownClass),
            (b"/a\\/b", EscapedSlash),
            (b"/\\/", EscapedSlash),
            (b"/a\\/", EscapedSlash),
            (b"/a\\", TrailingBackslash),
            (b"/\\", TrailingBackslash),
            (b"/a\\\\\\", TrailingBackslash),
            // The `\` keeps the spaces before it.
            (b"/a  \\", TrailingBackslash),
        ] {
            assert_eq!(Rule::parse(p), Err(e), "{}", p.escape_ascii());
        }
    }

    #[test]
    fn messages() {
        use PatternError::{
            DotName, EmptyName, EscapedSlash, Newline, NotAbsolute, Nul, OnlySlash, SlashInBracket,
            TooLong, TrailingBackslash, TrailingCr, UnclosedBracket, UnknownClass,
        };
        for (e, m) in [
            (
                NotAbsolute,
                "does not start with '/' (any depth is '/**/name')",
            ),
            (OnlySlash, "names no path"),
            (TooLong, "longer than 4096 bytes"),
            (Nul, "contains a NUL byte"),
            (Newline, "contains a line feed"),
            (TrailingCr, "ends with a carriage return"),
            (EmptyName, "has an empty name ('//')"),
            (DotName, "has a '.' or '..' name"),
            (
                UnclosedBracket,
                r"has a '[' without ']' (a literal '[' is '\[')",
            ),
            (SlashInBracket, "has a '/' inside '[...]'"),
            (UnknownClass, "has an unknown class '[:...:]'"),
            (EscapedSlash, r"has '\/' (write '/')"),
            (TrailingBackslash, r"ends with a single '\'"),
        ] {
            assert_eq!(e.to_string(), m);
        }
    }
}
