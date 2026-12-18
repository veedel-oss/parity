//! Comparison of file trees, merged like sorted lists: `docs/architecture.md`,
//! Comparison.

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::sync::mpsc::{Receiver, sync_channel};

use parity_proto::pattern::Rule;
use parity_proto::{
    Entry, ErrorKind, FileKind, HashState, ReadFileRequest, SensitivePolicy, WalkRequest, hex,
};
use serde::Serialize;

use crate::client::{Client, FileResult, WalkItem};
use crate::error::{Error, Result};

// Where the walk starts.
pub(crate) const ROOT: &[u8] = b"/";

#[derive(Debug, Clone)]
pub(crate) struct FileOptions {
    pub excludes: Vec<Vec<u8>>,
    pub max_hash_size: u64,
    pub sensitive: SensitivePolicy,
    pub compare_mtime: bool,
    // Fetch contents of differing text files and show a diff.
    pub content: bool,
    pub max_content_size: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct FileReport {
    pub filesystem_root: String,
    pub excludes: Vec<String>,
    pub differences: Vec<FileDiff>,
    // Files whose content could not be compared on purpose.
    pub skipped: Vec<Skipped>,
    pub errors: Vec<FileError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Presence {
    OnlyA,
    OnlyB,
    Both,
}

#[derive(Debug, Serialize)]
pub(crate) struct FileDiff {
    pub path: String,
    #[serde(skip)]
    pub raw_path: Vec<u8>,
    pub presence: Presence,
    #[serde(rename = "type")]
    pub kind: &'static str,
    // For a directory present on one side only: number of entries below it,
    // which are not listed one by one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entries_below: Option<usize>,
    // For a directory: number of differences listed below it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub differences_below: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Change>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Change {
    pub field: &'static str,
    pub a: String,
    pub b: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum Content {
    Diff { diff: String },
    Binary,
    TooLarge,
    Sensitive,
    Unavailable { reason: String },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Skipped {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FileError {
    pub target: String,
    pub path: String,
    pub message: String,
}

impl FileReport {
    pub(crate) fn has_differences(&self) -> bool {
        !self.differences.is_empty()
    }

    // Without the directories listed only for the differences below them.
    pub(crate) fn count(&self) -> usize {
        self.differences.iter().filter(|d| d.differs()).count()
    }
}

impl FileDiff {
    pub(crate) fn new(path: &[u8], presence: Presence, kind: FileKind) -> FileDiff {
        FileDiff {
            path: show(path),
            raw_path: path.to_vec(),
            presence,
            kind: kind_name(kind),
            entries_below: None,
            differences_below: None,
            changes: Vec::new(),
            content: None,
        }
    }

    pub(crate) fn differs(&self) -> bool {
        self.presence != Presence::Both || !self.changes.is_empty()
    }
}

// A path from a target as text, in reports, JSON and messages, quoted as git
// quotes paths (docs/architecture.md, Errors and output).
pub(crate) fn show(p: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(p)
        && !needs_quotes(s)
    {
        return s.to_string();
    }
    let mut s = String::with_capacity(p.len() + 2);
    s.push('"');
    for chunk in p.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\u{7}' => s.push_str(r"\a"),
                '\u{8}' => s.push_str(r"\b"),
                '\t' => s.push_str(r"\t"),
                '\n' => s.push_str(r"\n"),
                '\u{b}' => s.push_str(r"\v"),
                '\u{c}' => s.push_str(r"\f"),
                '\r' => s.push_str(r"\r"),
                '"' => s.push_str(r#"\""#),
                '\\' => s.push_str(r"\\"),
                c if is_unsafe(c) => {
                    let mut buf = [0; 4];
                    for b in c.encode_utf8(&mut buf).bytes() {
                        let _ = write!(s, "\\{b:03o}");
                    }
                }
                c => s.push(c),
            }
        }
        for b in chunk.invalid() {
            let _ = write!(s, "\\{b:03o}");
        }
    }
    s.push('"');
    s
}

// Control characters, and the marks that change the direction of text.
fn is_unsafe(c: char) -> bool {
    matches!(
        c,
        '\u{0}'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{61c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

// As git, and also for a name with a space at its start or end, which would
// not show otherwise.
fn needs_quotes(s: &str) -> bool {
    s.chars().any(|c| c == '"' || c == '\\' || is_unsafe(c))
        || s.split('/').any(|n| n.starts_with(' ') || n.ends_with(' '))
}

// Orders paths component by component, the order of a depth-first walk with
// sorted names.
pub(crate) fn path_cmp(a: &[u8], b: &[u8]) -> Ordering {
    fn names(p: &[u8]) -> impl Iterator<Item = &[u8]> {
        p.split(|&c| c == b'/').filter(|n| !n.is_empty())
    }
    names(a).cmp(names(b))
}

pub(crate) fn is_within(path: &[u8], prefix: &[u8]) -> bool {
    prefix == b"/"
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| matches!(rest, [] | [b'/', ..]))
}

// Checks a pattern given on the command line with the parser collect mode uses; the bytes go on as given.
pub(crate) fn check_pattern(p: &str) -> Result<Vec<u8>> {
    Rule::parse(p.as_bytes()).map_err(|e| Error(format!("invalid pattern '{p}': {e}")))?;
    Ok(p.as_bytes().to_vec())
}

fn kind_name(k: FileKind) -> &'static str {
    match k {
        FileKind::Regular => "file",
        FileKind::Directory => "directory",
        FileKind::Symlink => "symlink",
        FileKind::CharDevice => "char device",
        FileKind::BlockDevice => "block device",
        FileKind::Fifo => "fifo",
        FileKind::Socket => "socket",
        FileKind::Unknown => "unknown",
    }
}

// major:minor of a Linux device number, as `lsblk` shows it.
fn device(rdev: u64) -> String {
    let major = ((rdev >> 8) & 0xfff) + ((rdev >> 32) & 0xffff_f000);
    let minor = (rdev & 0xff) + ((rdev >> 12) & 0xffff_ff00);
    format!("{major}:{minor}")
}

// The change of a field, if both sides have it and it differs.
fn change<T: PartialEq>(
    field: &'static str,
    a: Option<T>,
    b: Option<T>,
    text: impl Fn(T) -> String,
) -> Option<Change> {
    let (a, b) = (a?, b?);
    (a != b).then(|| Change {
        field,
        a: text(a),
        b: text(b),
    })
}

// Result of the metadata comparison, before contents are fetched.
#[derive(Debug)]
pub(crate) struct Merged {
    pub report: FileReport,
    // Indexes into `report.differences` whose content should be fetched.
    pub content_candidates: Vec<usize>,
}

// Compares two ordered entry streams.
pub(crate) fn merge(
    a: impl Iterator<Item = Entry>,
    b: impl Iterator<Item = Entry>,
    opts: &FileOptions,
    targets: [&str; 2],
) -> Merged {
    let mut a = a.peekable();
    let mut b = b.peekable();
    let mut report = FileReport {
        filesystem_root: show(ROOT),
        excludes: opts.excludes.iter().map(|r| show(r)).collect(),
        differences: Vec::new(),
        skipped: Vec::new(),
        errors: Vec::new(),
    };
    let mut candidates = Vec::new();
    // Directory present on one side only, whose children are counted.
    let mut collapse: Option<(Presence, Vec<u8>, usize)> = None;

    loop {
        let order = match (a.peek(), b.peek()) {
            (None, None) => break,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(x), Some(y)) => path_cmp(&x.path, &y.path),
        };
        let (side, e) = match order {
            Ordering::Less => (Presence::OnlyA, a.next().expect("peeked")),
            Ordering::Greater => (Presence::OnlyB, b.next().expect("peeked")),
            Ordering::Equal => {
                let (x, y) = (a.next().expect("peeked"), b.next().expect("peeked"));
                collapse = None;
                compare_pair(&x, &y, opts, targets, &mut report, &mut candidates);
                continue;
            }
        };
        if let Some((s, prefix, idx)) = &collapse
            && *s == side
            && is_within(&e.path, prefix)
        {
            *report.differences[*idx].entries_below.get_or_insert(0) += 1;
            continue;
        }
        let idx = report.differences.len();
        report
            .differences
            .push(FileDiff::new(&e.path, side, e.kind));
        collapse = (e.kind == FileKind::Directory).then_some((side, e.path, idx));
    }
    Merged {
        report,
        content_candidates: candidates,
    }
}

// The link target to compare: `-` for another type, so that a symlink against one is shown with its target.
fn link_target(e: &Entry) -> Option<&[u8]> {
    match e.kind {
        FileKind::Symlink => e.link_target.as_deref(),
        _ => Some(b"-"),
    }
}

fn compare_pair(
    x: &Entry,
    y: &Entry,
    opts: &FileOptions,
    targets: [&str; 2],
    report: &mut FileReport,
    candidates: &mut Vec<usize>,
) {
    let same_kind = x.kind == y.kind;
    let files = same_kind && x.kind == FileKind::Regular;
    let mut changes = Vec::new();
    changes.extend(change("type", Some(x.kind), Some(y.kind), |k| {
        kind_name(k).into()
    }));
    changes.extend(change("mode", Some(x.mode), Some(y.mode), |m| {
        format!("{m:04o}")
    }));
    changes.extend(change("uid", Some(x.uid), Some(y.uid), |v| v.to_string()));
    changes.extend(change("gid", Some(x.gid), Some(y.gid), |v| v.to_string()));
    if files {
        changes.extend(change("size", x.size, y.size, |v| v.to_string()));
    }
    let size_differs = changes.iter().any(|c| c.field == "size");
    changes.extend(change("link target", link_target(x), link_target(y), show));
    if same_kind {
        changes.extend(change("device", x.rdev, y.rdev, device));
    }
    if opts.compare_mtime {
        changes.extend(change("mtime", x.mtime, y.mtime, |(s, ns)| {
            format!("{s}.{ns:09}")
        }));
    }

    let mut content_differs = false;
    let mut skip_reason = None;
    if files {
        for (e, t) in [(x, targets[0]), (y, targets[1])] {
            if let HashState::Error(m) = &e.hash {
                report.errors.push(FileError {
                    target: t.to_string(),
                    path: show(&e.path),
                    message: format!("cannot hash: {m}"),
                });
            }
        }
        match (&x.hash, &y.hash) {
            (HashState::Xxh3(h1), HashState::Xxh3(h2)) => {
                if h1 != h2 {
                    content_differs = true;
                    changes.push(Change {
                        field: "content",
                        a: hex(&h1[..6]),
                        b: hex(&h2[..6]),
                    });
                }
            }
            (HashState::Withheld, _) | (_, HashState::Withheld) => {
                skip_reason = Some("sensitive path, content not compared");
            }
            (HashState::TooLarge, _) | (_, HashState::TooLarge) => {
                skip_reason = Some("larger than the hash size limit, content not compared");
            }
            (HashState::PseudoFs, _) | (_, HashState::PseudoFs) => {
                skip_reason =
                    Some("on a pseudo file system (proc, sysfs, ...), content not compared");
            }
            _ => {}
        }
    }
    if let Some(reason) = skip_reason
        && !size_differs
    {
        report.skipped.push(Skipped {
            path: show(&x.path),
            reason: reason.into(),
        });
    }
    if changes.is_empty() {
        return;
    }
    let idx = report.differences.len();
    let sensitive = x.sensitive || y.sensitive;
    let fits = |e: &Entry| e.size.is_some_and(|s| s <= opts.max_content_size);
    let content = if !content_differs || !opts.content {
        None
    } else if sensitive {
        Some(Content::Sensitive)
    } else if !(fits(x) && fits(y)) {
        Some(Content::TooLarge)
    } else {
        candidates.push(idx);
        None
    };
    report.differences.push(FileDiff {
        changes,
        content,
        ..FileDiff::new(&x.path, Presence::Both, x.kind)
    });
}

// `None` for binary content.
fn text(b: &[u8]) -> Option<&str> {
    std::str::from_utf8(b).ok().filter(|s| !s.contains('\0'))
}

// A unified diff for text, otherwise a note that the files are binary.
pub(crate) fn content_diff(labels: [&str; 2], a: &[u8], b: &[u8]) -> Content {
    let (Some(a), Some(b)) = (text(a), text(b)) else {
        return Content::Binary;
    };
    let diff = similar::TextDiff::from_lines(a, b)
        .unified_diff()
        .context_radius(3)
        .header(labels[0], labels[1])
        .to_string();
    Content::Diff { diff }
}

struct Stream {
    rx: Receiver<WalkItem>,
    buf: std::vec::IntoIter<Entry>,
    target: String,
    errors: Vec<FileError>,
}

impl Iterator for Stream {
    type Item = Entry;
    fn next(&mut self) -> Option<Entry> {
        loop {
            if let Some(e) = self.buf.next() {
                return Some(e);
            }
            match self.rx.recv() {
                Ok(WalkItem::Entries(v)) => self.buf = v.into_iter(),
                Ok(WalkItem::Error { path, message }) => self.errors.push(FileError {
                    target: self.target.clone(),
                    path: show(&path),
                    message,
                }),
                Err(_) => return None,
            }
        }
    }
}

// Walks both targets in parallel and compares, then fetches the contents of
// differing text files.
pub(crate) fn compare<C: Client + Send>(
    conns: [&mut C; 2],
    opts: &FileOptions,
) -> Result<FileReport> {
    let req = WalkRequest {
        path: ROOT.to_vec(),
        excludes: opts.excludes.clone(),
        hash: true,
        max_hash_size: opts.max_hash_size,
        sensitive: opts.sensitive.clone(),
        batch_size: 0,
    };
    let targets = conns.each_ref().map(|c| c.hostname().to_string());
    let [ca, cb] = conns;
    let merged = std::thread::scope(|s| -> Result<Merged> {
        let [(mut sa, ha), (mut sb, hb)] =
            [(&mut *ca, &targets[0]), (&mut *cb, &targets[1])].map(|(c, t)| {
                let (tx, rx) = sync_channel(16);
                let req = req.clone();
                let walk = s.spawn(move || {
                    c.walk(req, |item| {
                        // The receiver only goes away on a panic; keep reading so the
                        // session stays in step.
                        let _ = tx.send(item);
                    })
                });
                let stream = Stream {
                    rx,
                    buf: Vec::new().into_iter(),
                    target: t.clone(),
                    errors: Vec::new(),
                };
                (stream, walk)
            });
        let mut m = merge(&mut sa, &mut sb, opts, [&targets[0], &targets[1]]);
        for h in [ha, hb] {
            h.join().expect("walk thread panicked")?;
        }
        m.report.errors.extend(sa.errors);
        m.report.errors.extend(sb.errors);
        Ok(m)
    })?;
    // The connections are free again after the scope.
    let Merged {
        mut report,
        content_candidates,
    } = merged;
    fetch_contents(
        &mut report.differences,
        &content_candidates,
        [ca, cb],
        opts,
        &targets,
    )?;
    report.differences = add_parents(report.differences);
    Ok(report)
}

// The directories above a path, `/` first.
fn ancestors(p: &[u8]) -> impl Iterator<Item = &[u8]> {
    p.iter()
        .enumerate()
        .filter(|&(_, &c)| c == b'/')
        .map(|(i, _)| &p[..i.max(1)])
        .filter(|a| a.len() < p.len())
}

// Adds the directories that differ only below, and counts the differences
// below each listed directory. Expects walk order.
fn add_parents(differences: Vec<FileDiff>) -> Vec<FileDiff> {
    let mut out: Vec<FileDiff> = Vec::with_capacity(differences.len());
    // Indexes into `out` of the entries above the current one.
    let mut stack: Vec<usize> = Vec::new();
    for d in differences {
        while stack
            .last()
            .is_some_and(|&i| !is_within(&d.raw_path, &out[i].raw_path))
        {
            stack.pop();
        }
        let listed = stack.last().map_or(0, |&i| out[i].raw_path.len());
        for a in ancestors(&d.raw_path) {
            if a.len() > listed {
                stack.push(out.len());
                out.push(FileDiff::new(a, Presence::Both, FileKind::Directory));
            }
        }
        for &i in &stack {
            *out[i].differences_below.get_or_insert(0) += 1;
        }
        stack.push(out.len());
        out.push(d);
    }
    out
}

// Requests for contents that go ahead of the answers, in bytes: half of what a pipe holds (pipe(7)), for `Client::read_files`.
const READ_AHEAD: usize = 32 << 10;

// Reads the contents of the `candidates` among `differences` from both targets at once and compares each pair as it arrives, so that
// only a few are in memory.
fn fetch_contents<C: Client + Send>(
    differences: &mut [FileDiff],
    candidates: &[usize],
    conns: [&mut C; 2],
    opts: &FileOptions,
    targets: &[String; 2],
) -> Result<()> {
    let paths = candidates
        .iter()
        .map(|&i| differences[i].raw_path.as_slice());
    let contents: Vec<Content> = std::thread::scope(|s| {
        let [ra, rb] = conns.map(|c| {
            let (tx, rx) = sync_channel(1);
            let reqs = paths.clone().map(|p| ReadFileRequest {
                path: p.to_vec(),
                max_size: opts.max_content_size,
                sensitive: opts.sensitive.clone(),
            });
            s.spawn(move || {
                let read = c.read_files(reqs, READ_AHEAD, |file| {
                    // The receiver goes away when the other target failed.
                    tx.send(Ok(file))
                        .map_err(|_| Error("the comparison ended".into()))
                });
                if let Err(e) = read {
                    let _ = tx.send(Err(e));
                }
            });
            rx
        });
        let pairs = paths.clone().zip(ra).zip(rb);
        pairs
            .map(|((path, a), b)| Ok(compare_contents(path, a?, b?, targets)))
            .collect::<Result<_>>()
    })?;
    for (&i, content) in candidates.iter().zip(contents) {
        differences[i].content = Some(content);
    }
    Ok(())
}

fn compare_contents(path: &[u8], a: FileResult, b: FileResult, targets: &[String; 2]) -> Content {
    match (a, b) {
        (Ok(a), Ok(b)) => {
            let [la, lb] = targets
                .each_ref()
                .map(|t| show(&[t.as_bytes(), b":", path].concat()));
            content_diff([&la, &lb], &a, &b)
        }
        (Err((ErrorKind::Sensitive, _)), _) | (_, Err((ErrorKind::Sensitive, _))) => {
            Content::Sensitive
        }
        (Err((ErrorKind::TooLarge, _)), _) | (_, Err((ErrorKind::TooLarge, _))) => {
            Content::TooLarge
        }
        (Err((_, m)), _) | (_, Err((_, m))) => Content::Unavailable { reason: m },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::fake::{FakeConnection, entry};
    use parity_proto::pattern::PatternError;

    fn opts() -> FileOptions {
        FileOptions {
            excludes: vec![],
            max_hash_size: 1 << 20,
            sensitive: SensitivePolicy::default(),
            compare_mtime: false,
            content: true,
            max_content_size: 1 << 20,
        }
    }

    fn e(path: &str, kind: FileKind) -> Entry {
        entry(path.as_bytes(), kind)
    }

    fn f(path: &str) -> Entry {
        e(path, FileKind::Regular)
    }
    fn d(path: &str) -> Entry {
        e(path, FileKind::Directory)
    }

    fn run(a: Vec<Entry>, b: Vec<Entry>, o: &FileOptions) -> Merged {
        merge(a.into_iter(), b.into_iter(), o, ["a", "b"])
    }

    #[test]
    fn ordering_matches_walk_order() {
        let mut v = vec!["/etc/a-b", "/etc/a/b", "/etc/a", "/etc", "/etc/ab", "/"];
        v.sort_by(|a, b| path_cmp(a.as_bytes(), b.as_bytes()));
        assert_eq!(
            v,
            ["/", "/etc", "/etc/a", "/etc/a/b", "/etc/a-b", "/etc/ab"]
        );
    }

    #[test]
    fn pattern_checks() {
        for p in ["/etc", "/a/**/b", "!/var/log", "/a/"] {
            assert_eq!(check_pattern(p).unwrap(), p.as_bytes(), "{p}");
        }
        for p in ["/", "relative", "*.bak", "/a[b", "/a/../b"] {
            assert!(check_pattern(p).is_err(), "{p}");
        }
        let e = check_pattern("*.bak").unwrap_err();
        assert_eq!(
            e.to_string(),
            format!("invalid pattern '*.bak': {}", PatternError::NotAbsolute)
        );
    }

    #[test]
    fn identical_trees() {
        let t = || vec![d("/etc"), f("/etc/a"), f("/etc/b")];
        let m = run(t(), t(), &opts());
        assert!(!m.report.has_differences());
        assert_eq!(m.content_candidates, Vec::<usize>::new());
    }

    #[test]
    fn presence_and_collapsing() {
        let a = vec![
            d("/etc"),
            d("/etc/only"),
            f("/etc/only/x"),
            d("/etc/only/sub"),
            f("/etc/only/sub/y"),
            f("/etc/z"),
        ];
        let b = vec![d("/etc"), f("/etc/new"), f("/etc/z")];
        let m = run(a, b, &opts());
        let diffs: Vec<_> = m
            .report
            .differences
            .iter()
            .map(|d| (d.path.as_str(), d.presence, d.entries_below))
            .collect();
        assert_eq!(
            diffs,
            vec![
                ("/etc/new", Presence::OnlyB, None),
                ("/etc/only", Presence::OnlyA, Some(3)),
            ]
        );
    }

    #[test]
    fn metadata_changes() {
        let mut x = f("/etc/a");
        x.mode = 0o600;
        x.uid = 5;
        x.size = Some(2);
        x.hash = HashState::Xxh3([2; 16]);
        x.mtime = Some((2, 0));
        let m = run(vec![x], vec![f("/etc/a")], &opts());
        assert_eq!(fields(&m), ["mode", "uid", "size", "content"]);
        assert_eq!(m.content_candidates, vec![0]);

        let mut o = opts();
        o.compare_mtime = true;
        let mut x = f("/etc/a");
        x.mtime = Some((2, 0));
        let m = run(vec![x], vec![f("/etc/a")], &o);
        assert_eq!(m.report.differences[0].changes[0].field, "mtime");
    }

    #[test]
    fn type_change_and_links() {
        let mut l = e("/etc/a", FileKind::Symlink);
        l.link_target = Some(b"x".to_vec());
        let mut l2 = l.clone();
        l2.link_target = Some(b"y".to_vec());
        let m = run(vec![l.clone()], vec![l2], &opts());
        assert_eq!(m.report.differences[0].changes[0].field, "link target");
        let m = run(vec![l], vec![f("/etc/a")], &opts());
        assert_eq!(m.report.differences[0].changes[0].field, "type");
    }

    #[test]
    fn skipped_files_are_listed_not_different() {
        let mut big = f("/etc/big");
        big.hash = HashState::TooLarge;
        let mut s = f("/etc/shadow");
        s.hash = HashState::Withheld;
        s.size = None;
        s.sensitive = true;
        let m = run(vec![big.clone(), s.clone()], vec![big, s], &opts());
        assert!(!m.report.has_differences());
        assert_eq!(m.report.skipped.len(), 2);
    }

    #[test]
    fn sensitive_and_large_content_is_not_fetched() {
        let mut x = f("/etc/s");
        x.sensitive = true;
        x.hash = HashState::Xxh3([3; 16]);
        let mut y = f("/etc/s");
        y.sensitive = true;
        let mut big = f("/etc/t");
        big.size = Some(10 << 20);
        big.hash = HashState::Xxh3([3; 16]);
        let mut big2 = big.clone();
        big2.hash = HashState::Xxh3([4; 16]);
        let m = run(vec![x, big], vec![y, big2], &opts());
        assert_eq!(m.content_candidates, Vec::<usize>::new());
        assert_eq!(m.report.differences[0].content, Some(Content::Sensitive));
        assert_eq!(m.report.differences[1].content, Some(Content::TooLarge));
    }

    #[test]
    fn hash_errors_are_errors() {
        let mut x = f("/etc/a");
        x.hash = HashState::Error("I/O error".into());
        let m = run(vec![x], vec![f("/etc/a")], &opts());
        assert_eq!(m.report.errors.len(), 1);
        assert_eq!(m.report.errors[0].target, "a");
    }

    #[test]
    fn paths_are_quoted_as_git_does() {
        for (p, want) in [
            (&b"/etc/a b.conf"[..], "/etc/a b.conf"),
            (b"/etc/\xc3\xa9t\xc3\xa9", "/etc/\u{e9}t\u{e9}"),
            (b"/etc/-dash", "/etc/-dash"),
            (b"/a\\b", r#""/a\\b""#),
            (b"/q\"x", r#""/q\"x""#),
            (b"/new\nline", r#""/new\nline""#),
            (b"/c\x07\x08\t\x0b\x0c\r", r#""/c\a\b\t\v\f\r""#),
            (b"/esc\x1b[31m", r#""/esc\033[31m""#),
            (b"/nul\x01\x1f", r#""/nul\001\037""#),
            (b"/del\x7f", r#""/del\177""#),
            (b"/latin\xe9", r#""/latin\351""#),
            (b"/c1\xc2\x80\xc2\x9f", r#""/c1\302\200\302\237""#),
            (b"/rtl\xe2\x80\xae", r#""/rtl\342\200\256""#),
            (b"/arabic\xd8\x9c", r#""/arabic\330\234""#),
            (b"/lrm\xe2\x80\x8e", r#""/lrm\342\200\216""#),
            (b"/rlm\xe2\x80\x8f", r#""/rlm\342\200\217""#),
            (b"/embed\xe2\x80\xaa", r#""/embed\342\200\252""#),
            (b"/isolate\xe2\x81\xa6", r#""/isolate\342\201\246""#),
            (b"/isolate\xe2\x81\xa9", r#""/isolate\342\201\251""#),
            (b"/x/ lead", r#""/x/ lead""#),
            (b"/x/trail /y", r#""/x/trail /y""#),
            (b"/x/mid dle", "/x/mid dle"),
        ] {
            assert_eq!(show(p), want, "{p:?}");
        }
    }

    #[test]
    fn diffs() {
        let c = content_diff(["a:/f", "b:/f"], b"one\ntwo\n", b"one\nthree\n");
        let Content::Diff { diff } = c else { panic!() };
        assert!(
            diff.contains("--- a:/f") && diff.contains("-two") && diff.contains("+three"),
            "{diff}"
        );
        assert_eq!(content_diff(["a", "b"], b"\0\x01", b"x"), Content::Binary);
        assert_eq!(content_diff(["a", "b"], b"\xff", b"x"), Content::Binary);
    }

    #[test]
    fn within() {
        assert!(is_within(b"/etc", b"/etc"));
        assert!(is_within(b"/etc/a", b"/etc"));
        assert!(!is_within(b"/etcx", b"/etc"));
        assert!(is_within(b"/etc", b"/"));
    }

    fn fields(m: &Merged) -> Vec<&'static str> {
        m.report
            .differences
            .iter()
            .flat_map(|d| d.changes.iter().map(|c| c.field))
            .collect()
    }

    #[test]
    fn fields_compared_only_where_they_mean_something() {
        // Sizes and link targets of directories, devices of different types.
        let mut x = d("/etc/a");
        x.link_target = Some(b"x".to_vec());
        let mut y = x.clone();
        y.size = Some(2);
        y.link_target = Some(b"y".to_vec());
        let mut chr = e("/etc/c", FileKind::CharDevice);
        chr.rdev = Some(1);
        let mut blk = e("/etc/c", FileKind::BlockDevice);
        blk.rdev = Some(2);
        let mut t = f("/etc/t");
        t.mtime = Some((2, 0));
        let m = run(vec![x, chr, t], vec![y, blk, f("/etc/t")], &opts());
        assert_eq!(fields(&m), ["type"]);
    }

    #[test]
    fn ancestors_from_the_top() {
        assert_eq!(ancestors(b"/").count(), 0);
        assert_eq!(ancestors(b"/a/b").collect::<Vec<_>>(), [&b"/"[..], b"/a"]);
    }

    #[test]
    fn directories_above_differences_are_listed() {
        let diff = |p: &str, changed: bool| FileDiff {
            path: p.into(),
            raw_path: p.as_bytes().to_vec(),
            presence: Presence::Both,
            kind: "file",
            entries_below: None,
            differences_below: None,
            changes: if changed {
                vec![Change {
                    field: "type",
                    a: "symlink".into(),
                    b: "directory".into(),
                }]
            } else {
                vec![]
            },
            content: None,
        };
        let paths = [
            ("/etc/a/b/c", false),
            ("/etc/a/d", false),
            ("/etc/e", true),
            ("/etc/e/f", false),
            ("/srv", true),
            ("/srv/x/y", false),
        ];
        let out = add_parents(paths.iter().map(|&(p, c)| diff(p, c)).collect());
        let got: Vec<_> = out
            .iter()
            .map(|d| (d.path.as_str(), d.differences_below))
            .collect();
        assert_eq!(
            got,
            [
                ("/", Some(6)),
                ("/etc", Some(4)),
                ("/etc/a", Some(2)),
                ("/etc/a/b", Some(1)),
                ("/etc/a/b/c", None),
                ("/etc/a/d", None),
                ("/etc/e", Some(1)),
                ("/etc/e/f", None),
                ("/srv", Some(1)),
                ("/srv/x", Some(1)),
                ("/srv/x/y", None),
            ]
        );
        assert_eq!(
            (out[0].kind, out[0].presence),
            ("directory", Presence::Both)
        );
        assert!(!out[0].differs() && out[6].differs());

        let out = add_parents(vec![diff("/", true), diff("/a", true)]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].differences_below, Some(1));
    }

    #[test]
    fn devices_show_major_and_minor() {
        assert_eq!(device(0x0103), "1:3");
        assert_eq!(device(0x0000_1234_5678_9abc), "6298:591751100");
        let mut x = e("/dev/a", FileKind::CharDevice);
        x.rdev = Some(0x0103);
        let mut y = x.clone();
        y.rdev = Some(0x0105);
        let m = run(vec![x], vec![y], &opts());
        let c = &m.report.differences[0].changes[0];
        assert_eq!(
            (c.field, c.a.as_str(), c.b.as_str()),
            ("device", "1:3", "1:5")
        );
    }

    #[test]
    fn link_target_against_another_type() {
        let mut link = e("/etc/l", FileKind::Symlink);
        link.link_target = Some(b"/srv".to_vec());
        let m = run(vec![link.clone()], vec![d("/etc/l")], &opts());
        let c: Vec<_> = m.report.differences[0]
            .changes
            .iter()
            .map(|c| (c.field, c.a.as_str(), c.b.as_str()))
            .collect();
        assert!(c.contains(&("link target", "/srv", "-")), "{c:?}");
        let m = run(vec![d("/etc/l")], vec![link.clone()], &opts());
        assert!(fields(&m).contains(&"link target"));
        // Withheld for a sensitive path.
        link.link_target = None;
        let m = run(vec![link], vec![d("/etc/l")], &opts());
        assert!(!fields(&m).contains(&"link target"));
    }

    #[test]
    fn content_only_between_regular_files() {
        let mut x = f("/etc/a");
        x.hash = HashState::Error("I/O error".into());
        let m = run(vec![x], vec![d("/etc/a")], &opts());
        assert_eq!(m.report.errors, Vec::<FileError>::new());
        assert_eq!(fields(&m), ["type"]);
    }

    #[test]
    fn content_change_shows_hash_prefixes() {
        let mut x = f("/etc/a");
        x.hash = HashState::Xxh3([0xab; 16]);
        let m = run(vec![x], vec![f("/etc/a")], &opts());
        let c = &m.report.differences[0].changes[0];
        assert_eq!(
            (c.a.as_str(), c.b.as_str()),
            ("abababababab", "010101010101")
        );
    }

    #[test]
    fn skipped_unless_the_size_differs() {
        let mut x = f("/etc/p");
        x.hash = HashState::PseudoFs;
        let m = run(vec![x.clone()], vec![x.clone()], &opts());
        assert_eq!(m.report.skipped.len(), 1);
        let mut y = x.clone();
        y.mode = 0o600;
        let m = run(vec![x.clone()], vec![y], &opts());
        assert_eq!(m.report.skipped.len(), 1);
        let mut y = x.clone();
        y.size = Some(2);
        let m = run(vec![x], vec![y], &opts());
        assert_eq!(m.report.skipped, Vec::<Skipped>::new());
    }

    #[test]
    fn content_fetched_only_when_wanted() {
        let mut x = f("/etc/a");
        x.hash = HashState::Xxh3([2; 16]);
        let mut o = opts();
        o.content = false;
        let m = run(vec![x.clone()], vec![f("/etc/a")], &o);
        assert_eq!(m.content_candidates, Vec::<usize>::new());
        assert_eq!(m.report.differences[0].content, None);

        // One side sensitive or too large is enough.
        let mut s = x.clone();
        s.sensitive = true;
        let mut big = x;
        big.size = Some(10 << 20);
        let mut small = f("/etc/a");
        small.size = Some(10 << 20);
        let m = run(vec![s], vec![f("/etc/a")], &opts());
        assert_eq!(m.report.differences[0].content, Some(Content::Sensitive));
        let m = run(vec![big], vec![f("/etc/a")], &opts());
        assert_eq!(m.report.differences[0].content, Some(Content::TooLarge));
    }

    #[test]
    fn compare_fetches_differing_contents() {
        use parity_proto::{Request, Response};

        // Each side has its own hashes and contents of /etc/a and /etc/s.
        let side = |target: &str, hash: u8, text: &'static str, walk_error: bool| {
            FakeConnection::new(target, move |r| match r {
                Request::Walk(w) => {
                    assert_eq!(w.path, ROOT);
                    let mut a = f("/etc/a");
                    a.hash = HashState::Xxh3([hash; 16]);
                    let mut s = f("/etc/s");
                    s.hash = HashState::Xxh3([hash; 16]);
                    let mut v = vec![Response::Entries(vec![d("/"), d("/etc"), a, s])];
                    if walk_error {
                        v.push(Response::WalkError {
                            path: b"/etc/x".to_vec(),
                            message: "denied".into(),
                        });
                    }
                    v.push(Response::WalkEnd);
                    v
                }
                Request::ReadFile(r) if r.path == b"/etc/a" => {
                    vec![Response::Chunk(text.into()), Response::ChunkEnd]
                }
                Request::ReadFile(r) if r.path == b"/etc/s" => vec![Response::Error {
                    kind: ErrorKind::Sensitive,
                    message: "sensitive".into(),
                }],
                other => panic!("unexpected request {other:?}"),
            })
        };
        let (mut a, mut b) = (side("a", 1, "one\n", true), side("b", 2, "two\n", false));
        let r = compare([&mut a, &mut b], &opts()).unwrap();

        let contents: Vec<_> = r
            .differences
            .iter()
            .map(|d| (d.path.as_str(), d.content.as_ref()))
            .collect();
        let diff = "--- a:/etc/a\n+++ b:/etc/a\n@@ -1 +1 @@\n-one\n+two\n".to_string();
        assert_eq!(
            contents,
            [
                ("/", None),
                ("/etc", None),
                ("/etc/a", Some(&Content::Diff { diff })),
                ("/etc/s", Some(&Content::Sensitive)),
            ]
        );
        let errors: Vec<_> = r
            .errors
            .iter()
            .map(|e| (e.target.as_str(), e.path.as_str(), e.message.as_str()))
            .collect();
        assert_eq!(errors, [("a", "/etc/x", "denied")]);
    }

    // A target with `n` regular files, whose hashes and contents differ from those of another `target`.
    fn target_with_files(target: &'static str, n: usize) -> FakeConnection {
        use parity_proto::{Request, Response};
        FakeConnection::new(target, move |r| match r {
            Request::Walk(_) => {
                let files = (0..n).map(|i| {
                    let mut e = f(&format!("/f{i:03}"));
                    e.hash = HashState::Xxh3([target.as_bytes()[0]; 16]);
                    e
                });
                vec![
                    Response::Entries([d("/")].into_iter().chain(files).collect()),
                    Response::WalkEnd,
                ]
            }
            Request::ReadFile(r) => {
                let text = format!("{target} {}\n", show(&r.path));
                vec![Response::Chunk(text.into_bytes()), Response::ChunkEnd]
            }
            other => panic!("unexpected request {other:?}"),
        })
    }

    #[test]
    fn compare_fetches_ahead_and_in_order() {
        let [mut a, mut b] = ["a", "b"].map(|t| target_with_files(t, 100));
        let r = compare([&mut a, &mut b], &opts()).unwrap();
        // The first is `/`, added as their parent.
        assert_eq!(r.differences.len(), 101);
        for d in &r.differences[1..] {
            let p = &d.path;
            let diff = format!("--- a:{p}\n+++ b:{p}\n@@ -1 +1 @@\n-a {p}\n+b {p}\n");
            assert_eq!(d.content, Some(Content::Diff { diff }));
        }
        for c in [a, b] {
            // The walk, then the first files in one go.
            assert_eq!(c.sent_after[..3], [0, 2, 2]);
        }
    }

    #[test]
    fn compare_stops_fetching_when_a_target_failed() {
        use parity_proto::{Request, Response};
        for failing in [0, 1] {
            let mut conns = ["a", "b"].map(|t| target_with_files(t, 100));
            let mut walk = target_with_files("c", 100);
            conns[failing] = FakeConnection::new("c", move |r| match r {
                Request::Walk(_) => {
                    walk.send(r).unwrap();
                    vec![walk.recv().unwrap(), walk.recv().unwrap()]
                }
                _ => vec![Response::Bye],
            });
            let [a, b] = &mut conns;
            let e = compare([a, b], &opts()).unwrap_err();
            assert_eq!(e.0, "unexpected answer from c: Bye");
            // Of 2 messages for the walk and 2 for each file.
            assert!(conns[1 - failing].received < 20);
        }
    }
}
