//! Comparison of file trees, merged like sorted lists: `docs/architecture.md`,
//! Comparison.

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::sync::mpsc::{Receiver, sync_channel};

use parity_proto::{
    Entry, ErrorKind, FileKind, HashState, ReadFileRequest, SensitivePolicy, WalkRequest,
};
use serde::Serialize;

use crate::client::{Client, FileResult, WalkItem};
use crate::error::{Error, Result};

#[derive(Debug, Clone)]
pub struct FileOptions {
    pub roots: Vec<Vec<u8>>,
    pub excludes: Vec<Vec<u8>>,
    pub max_hash_size: u64,
    pub sensitive: SensitivePolicy,
    pub compare_mtime: bool,
    // Fetch contents of differing text files and show a diff.
    pub content: bool,
    pub max_content_size: u64,
}

#[derive(Debug, Serialize)]
pub struct FileReport {
    pub roots: Vec<String>,
    pub excludes: Vec<String>,
    pub differences: Vec<FileDiff>,
    // Files whose content could not be compared on purpose.
    pub skipped: Vec<Skipped>,
    pub errors: Vec<FileError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    OnlyA,
    OnlyB,
    Both,
}

#[derive(Debug, Serialize)]
pub struct FileDiff {
    pub path: String,
    #[serde(skip)]
    pub raw_path: Vec<u8>,
    pub presence: Presence,
    #[serde(rename = "type")]
    pub kind: &'static str,
    // For a directory present on one side only: number of entries below it,
    // which are not listed one by one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entries_below: Option<u64>,
    // For a directory: number of differences listed below it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub differences_below: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Change>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Change {
    pub field: &'static str,
    pub a: String,
    pub b: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Content {
    Diff { diff: String },
    Binary,
    TooLarge,
    Sensitive,
    Unavailable { reason: String },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Skipped {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FileError {
    pub target: String,
    pub path: String,
    pub message: String,
}

impl FileReport {
    pub fn has_differences(&self) -> bool {
        !self.differences.is_empty()
    }

    // Without the directories listed only for the differences below them.
    pub fn count(&self) -> usize {
        self.differences.iter().filter(|d| d.differs()).count()
    }
}

impl FileDiff {
    pub fn differs(&self) -> bool {
        self.presence != Presence::Both || !self.changes.is_empty()
    }
}

// A path from a target as text, in reports, JSON and messages, quoted as git
// quotes paths (docs/architecture.md, Errors and output).
pub fn show(p: &[u8]) -> String {
    if !needs_quotes(p) {
        // Valid UTF-8, checked by `needs_quotes`.
        return String::from_utf8_lossy(p).into_owned();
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
fn needs_quotes(p: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(p) else {
        return true;
    };
    s.chars().any(|c| c == '"' || c == '\\' || is_unsafe(c))
        || s.split('/').any(|n| n.starts_with(' ') || n.ends_with(' '))
}

// Orders paths component by component, the order of a depth-first walk with
// sorted names.
pub fn path_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let split = |p: &[u8]| -> Vec<Vec<u8>> {
        p.split(|&c| c == b'/')
            .filter(|c| !c.is_empty())
            .map(<[u8]>::to_vec)
            .collect()
    };
    split(a).cmp(&split(b))
}

pub fn is_within(path: &[u8], prefix: &[u8]) -> bool {
    prefix == b"/"
        || (path.starts_with(prefix) && (path.len() == prefix.len() || path[prefix.len()] == b'/'))
}

// Sorts roots in walk order and drops roots inside other roots, so both
// targets produce one ordered stream.
pub fn normalise_roots(mut roots: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    roots.sort_by(|a, b| path_cmp(a, b));
    let mut out: Vec<Vec<u8>> = Vec::new();
    for r in roots {
        if !out.iter().any(|o| is_within(&r, o)) {
            out.push(r);
        }
    }
    out
}

// Checks a path given on the command line: absolute and normalised, the
// same rules collect mode applies.
pub fn check_path(p: &str) -> Result<Vec<u8>> {
    let ok = p == "/"
        || (p.starts_with('/')
            && p[1..]
                .split('/')
                .all(|c| !c.is_empty() && c != "." && c != ".."));
    if !ok || p.contains('\0') {
        return Err(Error(format!(
            "invalid path '{p}': use an absolute path without '.', '..', '//' or a trailing '/'"
        )));
    }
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

fn opt<T: std::fmt::Display>(v: Option<&T>) -> String {
    v.map_or("-".into(), ToString::to_string)
}

// Result of the metadata comparison, before contents are fetched.
#[derive(Debug)]
pub struct Merged {
    pub report: FileReport,
    // Indexes into `report.differences` whose content should be fetched.
    pub content_candidates: Vec<usize>,
}

// Compares two ordered entry streams.
pub fn merge(
    a: impl Iterator<Item = Entry>,
    b: impl Iterator<Item = Entry>,
    opts: &FileOptions,
    targets: [&str; 2],
) -> Merged {
    let mut a = a.peekable();
    let mut b = b.peekable();
    let mut report = FileReport {
        roots: opts.roots.iter().map(|r| show(r)).collect(),
        excludes: opts.excludes.iter().map(|r| show(r)).collect(),
        differences: Vec::new(),
        skipped: Vec::new(),
        errors: Vec::new(),
    };
    let mut candidates = Vec::new();
    // Directory present on one side only, whose children are counted.
    let mut collapse: Option<(Presence, Vec<u8>, usize)> = None;
    // Collect mode also sends the directories above the roots, down to the
    // first that is not one: only that one matters.
    let above = |e: &Entry| {
        e.kind == FileKind::Directory
            && opts
                .roots
                .iter()
                .any(|r| *r != e.path && is_within(r, &e.path))
    };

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
                if above(&x) && above(&y) {
                    continue;
                }
                compare_pair(&x, &y, opts, targets, &mut report, &mut candidates);
                continue;
            }
        };
        if above(&e) {
            continue;
        }
        if let Some((s, prefix, idx)) = &collapse
            && *s == side
            && is_within(&e.path, prefix)
        {
            *report.differences[*idx].entries_below.get_or_insert(0) += 1;
            continue;
        }
        let idx = report.differences.len();
        report.differences.push(FileDiff {
            path: show(&e.path),
            raw_path: e.path.clone(),
            presence: side,
            kind: kind_name(e.kind),
            entries_below: None,
            differences_below: None,
            changes: Vec::new(),
            content: None,
        });
        collapse = (e.kind == FileKind::Directory).then_some((side, e.path, idx));
    }
    Merged {
        report,
        content_candidates: candidates,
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
    let mut changes = Vec::new();
    let mut push = |field, a: String, b: String| {
        if a != b {
            changes.push(Change { field, a, b });
        }
    };
    if x.kind != y.kind {
        push("type", kind_name(x.kind).into(), kind_name(y.kind).into());
    }
    push("mode", format!("{:04o}", x.mode), format!("{:04o}", y.mode));
    push("uid", x.uid.to_string(), y.uid.to_string());
    push("gid", x.gid.to_string(), y.gid.to_string());
    let same_kind = x.kind == y.kind;
    if same_kind && x.kind == FileKind::Regular && x.size.is_some() && y.size.is_some() {
        push("size", opt(x.size.as_ref()), opt(y.size.as_ref()));
    }
    // Also against another type, so a symlink is shown with its target.
    let target = |e: &Entry| match e.kind {
        FileKind::Symlink => e.link_target.as_deref().map(show),
        _ => Some("-".into()),
    };
    if (x.kind == FileKind::Symlink || y.kind == FileKind::Symlink)
        && let (Some(a), Some(b)) = (target(x), target(y))
    {
        push("link target", a, b);
    }
    if same_kind && x.rdev.is_some() && y.rdev.is_some() {
        let n = |v: &Option<u64>| v.map_or_default(device);
        push("device", n(&x.rdev), n(&y.rdev));
    }
    if opts.compare_mtime && x.mtime.is_some() && y.mtime.is_some() && x.mtime != y.mtime {
        let m = |v: &Option<(i64, u32)>| v.map_or_default(|(s, ns)| format!("{s}.{ns:09}"));
        push("mtime", m(&x.mtime), m(&y.mtime));
    }

    let mut content_differs = false;
    let mut skip_reason = None;
    if same_kind && x.kind == FileKind::Regular {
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
    let size_differs = changes.iter().any(|c| c.field == "size");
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
        path: show(&x.path),
        raw_path: x.path.clone(),
        presence: Presence::Both,
        kind: kind_name(x.kind),
        entries_below: None,
        differences_below: None,
        changes,
        content,
    });
}

fn hex(b: &[u8]) -> String {
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

fn is_text(b: &[u8]) -> bool {
    !b.contains(&0) && std::str::from_utf8(b).is_ok()
}

// A unified diff for text, otherwise a note that the files are binary.
pub fn content_diff(labels: [&str; 2], a: &[u8], b: &[u8]) -> Content {
    if !is_text(a) || !is_text(b) {
        return Content::Binary;
    }
    let (a, b) = (
        std::str::from_utf8(a).expect("checked"),
        std::str::from_utf8(b).expect("checked"),
    );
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
pub fn compare<C: Client + Send>(conns: [&mut C; 2], opts: &FileOptions) -> Result<FileReport> {
    let req = WalkRequest {
        roots: opts.roots.clone(),
        excludes: opts.excludes.clone(),
        hash: true,
        max_hash_size: opts.max_hash_size,
        sensitive: opts.sensitive.clone(),
        batch_size: 0,
    };
    let targets = [
        conns[0].hostname().to_string(),
        conns[1].hostname().to_string(),
    ];
    let [ca, cb] = conns;
    let mut merged = std::thread::scope(|s| -> Result<Merged> {
        let mut streams = Vec::new();
        let mut handles = Vec::new();
        for (c, t) in [&mut *ca, &mut *cb].into_iter().zip(&targets) {
            let (tx, rx) = sync_channel(16);
            let req = req.clone();
            handles.push(s.spawn(move || {
                c.walk(req, |item| {
                    // The receiver only goes away on a panic; keep reading so the
                    // session stays in step.
                    let _ = tx.send(item);
                })
            }));
            streams.push(Stream {
                rx,
                buf: Vec::new().into_iter(),
                target: t.clone(),
                errors: Vec::new(),
            });
        }
        let [mut sa, mut sb]: [Stream; 2] = streams.try_into().ok().expect("two streams");
        let mut m = merge(&mut sa, &mut sb, opts, [&targets[0], &targets[1]]);
        for h in handles {
            h.join().expect("walk thread panicked")?;
        }
        m.report.errors.extend(sa.errors);
        m.report.errors.extend(sb.errors);
        Ok(m)
    })?;
    // The connections are free again after the scope.
    fetch_contents(&mut merged, [ca, cb], opts, &targets)?;
    let mut report = merged.report;
    report.differences = add_parents(std::mem::take(&mut report.differences), &opts.roots);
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

// Adds the directories within the roots that differ only below, and counts
// the differences below each listed directory. Expects walk order.
fn add_parents(differences: Vec<FileDiff>, roots: &[Vec<u8>]) -> Vec<FileDiff> {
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
            if a.len() > listed && roots.iter().any(|r| is_within(a, r)) {
                stack.push(out.len());
                out.push(FileDiff {
                    path: show(a),
                    raw_path: a.to_vec(),
                    presence: Presence::Both,
                    kind: kind_name(FileKind::Directory),
                    entries_below: None,
                    differences_below: None,
                    changes: Vec::new(),
                    content: None,
                });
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

fn fetch_contents<C: Client + Send>(
    m: &mut Merged,
    conns: [&mut C; 2],
    opts: &FileOptions,
    targets: &[String; 2],
) -> Result<()> {
    let [ca, cb] = conns;
    let candidates = std::mem::take(&mut m.content_candidates);
    for group in candidates.chunks(64) {
        let paths: Vec<Vec<u8>> = group
            .iter()
            .map(|&i| m.report.differences[i].raw_path.clone())
            .collect();
        let fetch = |c: &mut C| -> Result<Vec<FileResult>> {
            paths
                .iter()
                .map(|p| {
                    c.read_file(ReadFileRequest {
                        path: p.clone(),
                        max_size: opts.max_content_size,
                        sensitive: opts.sensitive.clone(),
                    })
                })
                .collect()
        };
        let (ra, rb) = std::thread::scope(|s| {
            let ha = s.spawn(|| fetch(ca));
            let rb = fetch(cb);
            (ha.join().expect("fetch thread panicked"), rb)
        });
        let (ra, rb) = (ra?, rb?);
        for ((&i, a), b) in group.iter().zip(ra).zip(rb) {
            let d = &mut m.report.differences[i];
            d.content = Some(match (a, b) {
                (Ok(a), Ok(b)) => content_diff(
                    [
                        &show(&[targets[0].as_bytes(), b":", &d.raw_path].concat()),
                        &show(&[targets[1].as_bytes(), b":", &d.raw_path].concat()),
                    ],
                    &a,
                    &b,
                ),
                (Err((ErrorKind::Sensitive, _)), _) | (_, Err((ErrorKind::Sensitive, _))) => {
                    Content::Sensitive
                }
                (Err((ErrorKind::TooLarge, _)), _) | (_, Err((ErrorKind::TooLarge, _))) => {
                    Content::TooLarge
                }
                (Err((_, m)), _) | (_, Err((_, m))) => Content::Unavailable { reason: m },
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> FileOptions {
        FileOptions {
            roots: vec![b"/etc".to_vec()],
            excludes: vec![],
            max_hash_size: 1 << 20,
            sensitive: SensitivePolicy::default(),
            compare_mtime: false,
            content: true,
            max_content_size: 1 << 20,
        }
    }

    fn e(path: &str, kind: FileKind) -> Entry {
        Entry {
            path: path.as_bytes().to_vec(),
            kind,
            mode: 0o644,
            uid: 0,
            gid: 0,
            size: Some(1),
            mtime: Some((1, 0)),
            link_target: None,
            rdev: None,
            hash: if kind == FileKind::Regular {
                HashState::Xxh3([1; 16])
            } else {
                HashState::None
            },
            sensitive: false,
        }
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
    fn roots_are_normalised() {
        let r = normalise_roots(vec![
            b"/usr/local/etc".to_vec(),
            b"/etc/ssh".to_vec(),
            b"/etc".to_vec(),
        ]);
        assert_eq!(r, vec![b"/etc".to_vec(), b"/usr/local/etc".to_vec()]);
        assert_eq!(
            normalise_roots(vec![b"/etc".to_vec(), b"/".to_vec()]),
            vec![b"/".to_vec()]
        );
    }

    #[test]
    fn path_checks() {
        assert!(check_path("/etc").is_ok());
        assert!(check_path("/").is_ok());
        for p in ["etc", "/etc/", "/etc/../x", "//etc", "/etc/."] {
            assert!(check_path(p).is_err(), "{p}");
        }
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
        let fields: Vec<_> = m.report.differences[0]
            .changes
            .iter()
            .map(|c| c.field)
            .collect();
        assert_eq!(fields, ["mode", "uid", "size", "content"]);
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
        let out = add_parents(
            paths.iter().map(|&(p, c)| diff(p, c)).collect(),
            &[b"/etc".to_vec(), b"/srv/x".to_vec()],
        );
        let got: Vec<_> = out
            .iter()
            .map(|d| (d.path.as_str(), d.differences_below))
            .collect();
        assert_eq!(
            got,
            [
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
        assert!(!out[0].differs() && out[5].differs());

        let out = add_parents(vec![diff("/a", true)], &[b"/".to_vec()]);
        let got: Vec<_> = out.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(got, ["/", "/a"]);
        let out = add_parents(vec![diff("/", true), diff("/a", true)], &[b"/".to_vec()]);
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
    fn directories_above_the_roots_only_where_one_is_not() {
        let mut o = opts();
        o.roots = vec![b"/srv/a/x".to_vec(), b"/srv/b/x".to_vec()];
        let mut link = e("/srv/a", FileKind::Symlink);
        link.link_target = Some(b"/opt".to_vec());
        let mut srv = d("/srv");
        srv.mode = 0o700;
        let m = run(
            vec![srv, link, d("/srv/b"), d("/srv/b/x")],
            vec![d("/srv"), d("/srv/a"), d("/srv/a/x"), f("/srv/a/x/f")],
            &o,
        );
        let got: Vec<_> = m
            .report
            .differences
            .iter()
            .map(|d| (d.path.as_str(), d.presence, d.entries_below))
            .collect();
        assert_eq!(
            got,
            [
                ("/srv/a", Presence::Both, None),
                ("/srv/a/x", Presence::OnlyB, Some(1)),
                ("/srv/b/x", Presence::OnlyA, None),
            ]
        );
        assert_eq!(m.report.differences[0].changes[0].field, "type");
        // Not a directory on one side only, nothing on the other.
        let m = run(vec![e("/srv/a", FileKind::Symlink)], vec![], &o);
        assert_eq!(m.report.differences.len(), 1);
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

        use crate::client::fake::FakeConnection;

        // Each side has its own hashes and contents of /etc/a and /etc/s.
        let side = |target: &str, hash: u8, text: &'static str, walk_error: bool| {
            FakeConnection::new(target, move |r| match r {
                Request::Walk(_) => {
                    let mut a = f("/etc/a");
                    a.hash = HashState::Xxh3([hash; 16]);
                    let mut s = f("/etc/s");
                    s.hash = HashState::Xxh3([hash; 16]);
                    let mut v = vec![Response::Entries(vec![d("/etc"), a, s])];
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
}
