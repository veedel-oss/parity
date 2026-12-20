//! Path patterns in gitignore syntax, for excludes, sensitive paths and diff paths: `docs/collect-mode.md`, Patterns and sensitive paths.

mod name;
mod parse;

pub use parse::{MAX_PATTERN, PatternError};
use parse::{Part, Token};

// One pattern, as [`Rule::parse`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    // A `!` in front: the rule lifts earlier ones.
    negated: bool,
    // A trailing `/`: the rule matches directories only.
    dir_only: bool,
    // What stands between the `**` names, so one part more than the rule has of them.
    parts: Vec<Part>,
}

// What the last rule that matches a path itself decides, as a file and as a directory: `Some(true)` covered, `Some(false)` lifted by
// `!`, `None` no rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub file: Option<bool>,
    pub dir: Option<bool>,
}

impl Decision {
    pub fn of(self, is_dir: bool) -> Option<bool> {
        if is_dir { self.dir } else { self.file }
    }
}

// Ordered rules: the last rule that matches a path wins, as in a `.gitignore`.
#[derive(Debug, Clone)]
pub struct RuleSet {
    rules: Vec<Rule>,
}

impl RuleSet {
    // The index is that of the pattern that was refused.
    pub fn parse(patterns: &[Vec<u8>]) -> Result<RuleSet, (usize, PatternError)> {
        let rules = patterns
            .iter()
            .enumerate()
            .map(|(i, p)| Rule::parse(p).map_err(|e| (i, e)));
        Ok(RuleSet {
            rules: rules.collect::<Result<_, _>>()?,
        })
    }

    pub fn has_negation(&self) -> bool {
        self.rules.iter().any(|r| r.negated)
    }

    pub fn decide(&self, path: &[u8], is_dir: bool) -> Option<bool> {
        self.decide_kinds(path).of(is_dir)
    }

    // In one pass over the rules, for a name whose kind is not known yet.
    pub fn decide_kinds(&self, path: &[u8]) -> Decision {
        let mut decision = Decision {
            file: None,
            dir: None,
        };
        if self.rules.is_empty() {
            return decision;
        }
        let names = names(path);
        for rule in self.rules.iter().rev() {
            let mut matched = false;
            rule.decide_depths(&names, true, |depth| {
                if depth == names.len() {
                    matched = true;
                }
            });
            if matched {
                let verdict = Some(!rule.negated);
                decision.dir = decision.dir.or(verdict);
                if !rule.dir_only {
                    decision.file = verdict;
                    break;
                }
            }
        }
        decision
    }

    // As Git decides: from the top, the first directory above `path` that is covered decides; else `decide(path)`.
    pub fn covers(&self, path: &[u8], is_dir: bool) -> bool {
        !self.rules.is_empty() && self.verdicts(&names(path), is_dir).contains(&Some(true))
    }

    // Whether a rule without `!` can match `path` or a path below it, by names only: if not, no rule decides a path below it as covered.
    pub fn may_cover_at_or_below(&self, path: &[u8]) -> bool {
        let names = names(path);
        self.rules
            .iter()
            .any(|r| !r.negated && r.parts.first().is_some_and(|first| fits(first, &names)))
    }

    // For each depth of `names` from the top, the root first, what the last rule that matches the names down to it decides.
    fn verdicts(&self, names: &[&[u8]], is_dir: bool) -> Vec<Option<bool>> {
        let mut verdicts = vec![None; names.len() + 1];
        for rule in &self.rules {
            rule.decide_depths(names, is_dir, |depth| verdicts[depth] = Some(!rule.negated));
        }
        verdicts
    }
}

impl Rule {
    // Calls `hit` with each depth of `names` where the rule matches, in one pass: the parts before the last `**` name each
    // where they first fit, then the part after it at every depth where it starts at or after them.
    fn decide_depths(&self, names: &[&[u8]], is_dir: bool, mut hit: impl FnMut(usize)) {
        let mut decide = |depth: usize| {
            // Only the last depth can be something other than a directory.
            if depth < names.len() || is_dir || !self.dir_only {
                hit(depth);
            }
        };
        let Some((first, parts)) = self.parts.split_first() else {
            return;
        };
        let Some(mut rest) = prefix(first, names) else {
            return;
        };
        let Some((last, middle)) = parts.split_last() else {
            decide(first.len());
            return;
        };
        for part in middle {
            let Some(after) = first_fit(part, rest) else {
                return;
            };
            rest = after;
        }
        let end = names.len() - rest.len();
        // A last `**` name takes one name or more.
        let start = if last.is_empty() { end + 1 } else { end };
        for depth in start + last.len()..=names.len() {
            if fits(last, &names[depth - last.len()..depth]) {
                decide(depth);
            }
        }
    }
}

// Whether `part` matches `names` one to one, as far as both go.
fn fits(part: &[Vec<Token>], names: &[&[u8]]) -> bool {
    part.iter()
        .zip(names)
        .all(|(tokens, name)| name::matches(tokens, name))
}

// The names after `part`, if it fits the first ones.
fn prefix<'a, 'b>(part: &[Vec<Token>], names: &'a [&'b [u8]]) -> Option<&'a [&'b [u8]]> {
    let (head, rest) = names.split_at_checked(part.len())?;
    fits(part, head).then_some(rest)
}

// The names after `part`, where it first fits.
fn first_fit<'a, 'b>(part: &[Vec<Token>], mut names: &'a [&'b [u8]]) -> Option<&'a [&'b [u8]]> {
    loop {
        if let Some(rest) = prefix(part, names) {
            return Some(rest);
        }
        names = names.split_first()?.1;
    }
}

// The names of `path`, without empty ones.
fn names(path: &[u8]) -> Vec<&[u8]> {
    path.split(|&b| b == b'/')
        .filter(|n| !n.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(patterns: &[&[u8]]) -> RuleSet {
        RuleSet::parse(&patterns.iter().map(|p| p.to_vec()).collect::<Vec<_>>()).unwrap()
    }

    // Patterns, path, `is_dir`, what `decide` and `covers` give.
    type Case<'a> = (&'a [&'a [u8]], &'a [u8], bool, Option<bool>, bool);

    fn check(cases: &[Case<'_>]) {
        for &(patterns, path, is_dir, decided, covered) in cases {
            let rules = set(patterns);
            let shown: Vec<_> = patterns
                .iter()
                .map(|p| p.escape_ascii().to_string())
                .collect();
            let what = format!(
                "{shown:?} against {} (is_dir {is_dir})",
                path.escape_ascii()
            );
            assert_eq!(rules.decide(path, is_dir), decided, "decide: {what}");
            assert_eq!(rules.covers(path, is_dir), covered, "covers: {what}");
        }
    }

    // Each pattern and pair of rules measured with git check-ignore, against the paths it matches and does not match, except
    // `/a[x/y]file`, which is refused.
    #[test]
    fn git_rules() {
        check(&[
            (&[b"/a"], b"/a", false, Some(true), true),
            (&[b"/a"], b"/a/file", false, None, true),
            (&[b"/a/"], b"/a", true, Some(true), true),
            (&[b"/a/"], b"/a/file", false, None, true),
            (&[b"/a/"], b"/a", false, None, false),
            (&[b"/*"], b"/.dot", false, Some(true), true),
            (&[b"/*"], b"/a", false, Some(true), true),
            (&[b"/a/?dot"], b"/a/.dot", false, Some(true), true),
            (&[b"/a/*"], b"/a/file", false, Some(true), true),
            (&[b"/a/*"], b"/a", true, None, false),
            (&[b"/**"], b"/a", false, Some(true), true),
            (&[b"/**"], b"/q", false, Some(true), true),
            (&[b"/a/**"], b"/a/file", false, Some(true), true),
            (&[b"/a/**"], b"/a/b/c/file", false, Some(true), true),
            (&[b"/a/**"], b"/a", true, None, false),
            (&[b"/a/**/"], b"/a/b", true, Some(true), true),
            (&[b"/a/**/"], b"/a/b/file", false, None, true),
            (&[b"/a/**/"], b"/a/file", false, None, false),
            (&[b"/**/file"], b"/a/file", false, Some(true), true),
            (&[b"/**/file"], b"/a/b/c/file", false, Some(true), true),
            (&[b"/a/**/b"], b"/a/b", false, Some(true), true),
            (&[b"/a/**/b"], b"/a/x/b", false, Some(true), true),
            (&[b"/a/**/**/b"], b"/a/b", false, Some(true), true),
            (&[b"/a/**/**/b"], b"/a/x/b", false, Some(true), true),
            (&[b"/a**"], b"/a", false, Some(true), true),
            (&[b"/a**"], b"/ab", false, Some(true), true),
            (&[b"/a/**b"], b"/a/b", false, Some(true), true),
            (&[b"/a/**b"], b"/a/x/b", false, None, false),
            (&[b"/a/***"], b"/a/file", false, Some(true), true),
            (&[b"/a/***"], b"/a", true, None, false),
            (&[b"/a\\*b"], b"/a*b", false, Some(true), true),
            (&[b"/a\\*b"], b"/axb", false, None, false),
            (&[b"/a\\b"], b"/ab", false, Some(true), true),
            (&[b"/a\\b"], b"/a\\b", false, None, false),
            (&[b"/tr "], b"/tr", false, Some(true), true),
            (&[b"/tr "], b"/tr ", false, None, false),
            (&[b"/tr\\ "], b"/tr ", false, Some(true), true),
            (&[b"/tab\t"], b"/tab\t", false, Some(true), true),
            (&[b"/[[:upper:]]"], b"/Z", false, Some(true), true),
            (&[b"/[[:upper:]]"], b"/q", false, None, false),
            (&[b"/[!q]"], b"/Z", false, Some(true), true),
            (&[b"/[!q]"], b"/q", false, None, false),
            (&[b"/[^q]"], b"/Z", false, Some(true), true),
            (&[b"/[^q]"], b"/q", false, None, false),
            (&[b"/[]q]"], b"/q", false, Some(true), true),
            (&[b"/[q\\]]"], b"/q", false, Some(true), true),
            (&[b"/a[]-]b"], b"/a-b", false, Some(true), true),
            (&[b"/[z-a]"], b"/q", false, None, false),
            (&[b"/[z-a]"], b"/Z", false, None, false),
            (&[b"/a", b"!/a/file"], b"/a/file", false, Some(false), true),
            (&[b"/a/*", b"!/a/b"], b"/a/file", false, Some(true), true),
            (&[b"/a/*", b"!/a/b"], b"/a/x/b", false, None, true),
            (&[b"/a/*", b"!/a/b"], b"/a/b", true, Some(false), false),
            (&[b"/a/*", b"!/a/b"], b"/a/b/file", false, None, false),
        ]);
    }

    // Measured with `git check-ignore`, on directories that exist.
    #[test]
    fn any_names() {
        check(&[
            (&[b"/**/file"], b"/file", false, Some(true), true),
            (&[b"/a/**/b"], b"/a/x/y/b", false, Some(true), true),
            (&[b"/a/**/b"], b"/a/b/c", false, None, true),
            (&[b"/a/**/**"], b"/a", true, None, false),
            (&[b"/a/**/**"], b"/a/b", false, Some(true), true),
            (&[b"/**/**/"], b"/a", true, Some(true), true),
            (
                &[b"/**/a/**/a/**/b"],
                b"/a/x/a/y/a/b",
                false,
                Some(true),
                true,
            ),
            (&[b"/**/a/**/a/**/b"], b"/a/a/b", false, Some(true), true),
            (&[b"/**/a/**/a/**/b"], b"/a/a/a/c", false, None, false),
            (&[b"/**/a/b"], b"/a/a/b", false, Some(true), true),
            (&[b"/**/a/b"], b"/a/b/a", false, None, true),
            (&[b"/**/a/b"], b"/b/a", false, None, false),
        ]);
    }

    #[test]
    fn covers() {
        let covers = |patterns: &[&[u8]], path: &[u8], is_dir| set(patterns).covers(path, is_dir);
        assert!(!covers(&[b"/a", b"!/a"], b"/a", false));
        assert!(covers(&[b"!/a", b"/a"], b"/a", false));
        for patterns in [
            &[&b"/**"[..]][..],
            &[b"/**/"],
            &[b"/*"],
            &[b"/**/**"],
            &[b"!/a", b"/**"],
        ] {
            for path in [&b"/"[..], b"", b"//"] {
                assert!(
                    !covers(patterns, path, true),
                    "{patterns:?} {}",
                    path.escape_ascii()
                );
            }
        }
        // Path prefixes and one-name globs.
        for (pattern, path, expected) in [
            (&b"/var/lib/*/tmp"[..], &b"/var/lib/app/tmp"[..], true),
            (b"/var/lib/*/tmp", b"/var/lib/app/tmp/x/y", true),
            (b"/var/lib/*/tmp", b"/var/lib/tmp", false),
            (b"/var/lib/*/tmp", b"/var/lib/app/sub/tmp", false),
            (b"/var/lib/*/tmp", b"/var/lib/app/tmpx", false),
            (b"/var/lib/*/tmp", b"/var/lib/app", false),
            (b"/etc", b"/etc", true),
            (b"/etc", b"/etc/x", true),
            (b"/etc", b"/etcx", false),
            (b"/etc/x", b"/etc", false),
        ] {
            for is_dir in [false, true] {
                assert_eq!(
                    covers(&[pattern], path, is_dir),
                    expected,
                    "{} {}",
                    pattern.escape_ascii(),
                    path.escape_ascii()
                );
            }
        }
    }

    // Empty names are skipped.
    #[test]
    fn empty_names() {
        let rules = set(&[b"/a/b"]);
        for path in [&b"/a/b"[..], b"a/b", b"//a//b/", b"/a/b/"] {
            assert_eq!(
                rules.decide(path, false),
                Some(true),
                "{}",
                path.escape_ascii()
            );
        }
        assert!(rules.covers(b"//a/b//c", false));
    }

    #[test]
    fn may_cover_at_or_below() {
        let ssh = set(&[b"/home/*/.ssh"]);
        for path in [
            &b"/home"[..],
            b"/home/u",
            b"/home/u/.ssh",
            b"/home/u/.ssh/id",
        ] {
            assert!(ssh.may_cover_at_or_below(path), "{}", path.escape_ascii());
        }
        for path in [&b"/etc"[..], b"/home/u/Documents"] {
            assert!(!ssh.may_cover_at_or_below(path), "{}", path.escape_ascii());
        }
        let key = set(&[b"/srv/**/key"]);
        assert!(key.may_cover_at_or_below(b"/srv/a/b"));
        assert!(!key.may_cover_at_or_below(b"/etc"));
        assert!(!set(&[b"!/a"]).may_cover_at_or_below(b"/a"));
    }

    #[test]
    fn bounded() {
        let rules = set(&[b"/**/a/**/a/**/a/**/b"]);
        let path = b"/a".repeat(500);
        assert_eq!(rules.decide(&path, false), None);
        assert!(!rules.covers(&path, false));
    }

    #[test]
    fn bounded_covers() {
        let mut pattern = b"/**".to_vec();
        while pattern.len() + 2 <= 4091 {
            pattern.extend_from_slice(b"/a");
        }
        pattern.extend_from_slice(b"/b");
        let rules = set(&[&pattern]);
        let path = b"/a".repeat(2048);
        assert_eq!(rules.decide(&path, false), None);
        assert!(!rules.covers(&path, false));
    }

    // A long middle part that fails only at its last name, at every place it is tried.
    #[test]
    fn bounded_middle() {
        let pattern = [b"/**".as_slice(), &b"/a".repeat(1000), b"/c/**/b"].concat();
        let rules = set(&[&pattern]);
        let path = b"/a".repeat(2048);
        assert_eq!(rules.decide(&path, false), None);
        assert!(!rules.covers(&path, false));
        let path = [b"/a".repeat(2047).as_slice(), b"/c/b"].concat();
        assert_eq!(rules.decide(&path, false), Some(true));
    }

    // The reference for the one pass: a loop over the names that goes back only to the last `**` name.
    fn reference(rule: &Rule, names: &[&[u8]], is_dir: bool) -> bool {
        if rule.dir_only && !is_dir {
            return false;
        }
        // The names of the rule in one list, None for a `**` name.
        let mut flat: Vec<Option<&[Token]>> = Vec::new();
        for (i, part) in rule.parts.iter().enumerate() {
            if i > 0 {
                flat.push(None);
            }
            flat.extend(part.iter().map(|tokens| Some(tokens.as_slice())));
        }
        let (mut p, mut n) = (flat.as_slice(), names);
        // The rule names after the last `**` name and the path names where they were last tried.
        let mut any = None;
        loop {
            match (p.split_first(), n.split_first()) {
                // A last `**` name takes one name or more.
                (Some((None, [])), _) => return !n.is_empty(),
                (Some((None, rest)), _) => {
                    any = Some((rest, n));
                    p = rest;
                }
                (Some((Some(tokens), pr)), Some((name, nr))) if name::matches(tokens, name) => {
                    p = pr;
                    n = nr;
                }
                (None, None) => return true,
                _ => {
                    let Some((ap, an)) = any else {
                        return false;
                    };
                    let Some((_, anr)) = an.split_first() else {
                        return false;
                    };
                    any = Some((ap, anr));
                    p = ap;
                    n = anr;
                }
            }
        }
    }

    fn reference_decide(rules: &[Rule], names: &[&[u8]], is_dir: bool) -> Option<bool> {
        rules
            .iter()
            .rev()
            .find(|r| reference(r, names, is_dir))
            .map(|r| !r.negated)
    }

    fn reference_covers(rules: &[Rule], names: &[&[u8]], is_dir: bool) -> bool {
        (1..names.len()).any(|end| reference_decide(rules, &names[..end], true) == Some(true))
            || reference_decide(rules, names, is_dir) == Some(true)
    }

    // Every sequence of up to `most` names over `names`, the empty one first.
    fn sequences(names: &[&str], most: usize) -> Vec<String> {
        let mut all = vec![Vec::<&str>::new()];
        let mut last = all.clone();
        for _ in 0..most {
            last = last
                .iter()
                .flat_map(|s| names.iter().map(move |n| [s.as_slice(), &[*n]].concat()))
                .collect();
            all.extend(last.iter().cloned());
        }
        all.iter().map(|s| s.join("/")).collect()
    }

    #[test]
    fn one_pass() {
        let rules = |most| {
            let mut rules = Vec::new();
            for names in sequences(&["a", "*", "**"], most).iter().skip(1) {
                for negation in ["", "!"] {
                    for slash in ["", "/"] {
                        rules.push(
                            Rule::parse(format!("{negation}/{names}{slash}").as_bytes()).unwrap(),
                        );
                    }
                }
            }
            rules
        };
        let paths: Vec<Vec<u8>> = sequences(&["a", "b"], 4)
            .iter()
            .map(|p| format!("/{p}").into_bytes())
            .collect();
        // Pairs of up to 3 names each keep the test to seconds in a debug build.
        let pairs = rules(3);
        assert_eq!((rules(4).len(), pairs.len(), paths.len()), (480, 156, 31));
        let sets = rules(4).into_iter().map(|r| vec![r]).chain(
            pairs
                .iter()
                .flat_map(|r| pairs.iter().map(|s| vec![r.clone(), s.clone()])),
        );
        for set in sets {
            let rules = RuleSet { rules: set };
            for path in &paths {
                let names = names(path);
                for is_dir in [false, true] {
                    let (decided, covered) =
                        (rules.decide(path, is_dir), rules.covers(path, is_dir));
                    let p = path.escape_ascii();
                    assert_eq!(
                        decided,
                        reference_decide(&rules.rules, &names, is_dir),
                        "decide: {rules:?} {p} {is_dir}"
                    );
                    assert_eq!(
                        covered,
                        reference_covers(&rules.rules, &names, is_dir),
                        "covers: {rules:?} {p} {is_dir}"
                    );
                }
            }
        }
    }

    #[test]
    fn parse_reports_the_index() {
        let patterns = [b"/a".to_vec(), b"b".to_vec(), b"/c".to_vec()];
        assert_eq!(
            RuleSet::parse(&patterns).unwrap_err(),
            (1, PatternError::NotAbsolute)
        );
    }

    #[test]
    fn has_negation() {
        assert!(!set(&[b"/a", b"/b"]).has_negation());
        assert!(set(&[b"/a", b"!/b"]).has_negation());
    }
}
