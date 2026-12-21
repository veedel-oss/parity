//! Comparison of file trees, merged like sorted lists: `docs/architecture.md`,
//! Comparison.

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::sync::mpsc::{Receiver, sync_channel};

use parity_proto::pattern::{Rule, RuleSet};
use parity_proto::{
    Entry, ErrorKind, FileKind, FileState, HashFilesRequest, HashResult, MAX_REQUEST_FRAME,
    ReadFileRequest, Request, SensitivePolicy, WalkRequest, hex,
};
use serde::Serialize;

use crate::client::{Client, FileResult, WalkItem, on_both};
use crate::error::{Error, Result};

// Where the walk starts.
pub(crate) const ROOT: &[u8] = b"/";

#[derive(Debug, Clone)]
pub(crate) struct FileOptions {
    pub excludes: Vec<Vec<u8>>,
    pub max_hash_size: u64,
    pub sensitive: SensitivePolicy,
    pub compare_mtime: bool,
    pub diff_paths: DiffPaths,
    pub max_content_size: u64,
}

// The paths whose differing files get a content diff: none with `--no-diff`.
#[derive(Debug, Clone)]
pub(crate) struct DiffPaths {
    patterns: Vec<Vec<u8>>,
    rules: RuleSet,
}

impl DiffPaths {
    pub(crate) fn new(patterns: Vec<Vec<u8>>) -> Result<DiffPaths> {
        let rules = RuleSet::parse(&patterns)
            .map_err(|(i, e)| Error(format!("invalid pattern '{}': {e}", show(&patterns[i]))))?;
        Ok(DiffPaths { patterns, rules })
    }

    pub(crate) fn patterns(&self) -> &[Vec<u8>] {
        &self.patterns
    }

    fn covers(&self, path: &[u8]) -> bool {
        self.rules.covers(path, false)
    }
}

impl FileOptions {
    // The size up to which a file gets a content diff.
    fn max_diffed_size(&self) -> u64 {
        self.max_content_size.min(self.max_hash_size)
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct FileReport {
    pub filesystem_root: String,
    pub excludes: Vec<String>,
    pub diff_paths: Vec<String>,
    pub differences: Vec<FileDiff>,
    // Files whose content could not be compared on purpose.
    pub skipped: Vec<Skipped>,
    // Files that were not the same any more when they were hashed.
    pub changed_during_run: Vec<ChangedFile>,
    // Files in `changed_during_run` that are not in `differences`.
    #[serde(skip)]
    pub only_changed: usize,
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
    // Whether to fetch the contents for `content`.
    #[serde(skip)]
    pub fetch: bool,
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
    #[serde(skip)]
    pub raw_path: Vec<u8>,
    pub reason: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ChangedFile {
    pub target: String,
    pub path: String,
    pub change: RunChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunChange {
    Changed,
    Vanished,
    OtherType,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FileError {
    pub target: String,
    pub path: String,
    pub message: String,
}

impl FileReport {
    pub(crate) fn has_differences(&self) -> bool {
        !self.differences.is_empty() || !self.changed_during_run.is_empty()
    }

    // Without the directories listed only for the differences below them.
    pub(crate) fn count(&self) -> usize {
        self.differences.iter().filter(|d| d.differs()).count() + self.only_changed
    }

    fn skip(&mut self, path: &[u8], reason: &str) {
        self.skipped.push(Skipped {
            path: show(path),
            raw_path: path.to_vec(),
            reason: reason.into(),
        });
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
            fetch: false,
        }
    }

    // Notes that the contents differ, of files of these sizes. Above either limit they are not read: a file that is too large for a hash
    // is too large for a diff.
    fn content_differs(&mut self, sizes: [u64; 2], opts: &FileOptions) {
        if !opts.diff_paths.covers(&self.raw_path) {
            return;
        }
        if sizes.iter().all(|&s| s <= opts.max_diffed_size()) {
            self.fetch = true;
        } else {
            self.content = Some(Content::TooLarge);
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

// Result of the metadata comparison, before files are hashed.
#[derive(Debug)]
pub(crate) struct Merged {
    pub report: FileReport,
    pub pairs: Vec<Pair>,
}

// A file on both targets that only its hash can tell apart.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Pair {
    path: Vec<u8>,
    // From the walk of each target.
    states: [FileState; 2],
    // The index into `report.differences`, if the metadata differs.
    difference: Option<usize>,
}

// Compares two ordered entry streams.
pub(crate) fn merge(
    a: impl Iterator<Item = Entry>,
    b: impl Iterator<Item = Entry>,
    opts: &FileOptions,
) -> Merged {
    let mut a = a.peekable();
    let mut b = b.peekable();
    let mut report = FileReport {
        filesystem_root: show(ROOT),
        excludes: opts.excludes.iter().map(|r| show(r)).collect(),
        diff_paths: opts.diff_paths.patterns().iter().map(|r| show(r)).collect(),
        differences: Vec::new(),
        skipped: Vec::new(),
        changed_during_run: Vec::new(),
        only_changed: 0,
        errors: Vec::new(),
    };
    let mut pairs = Vec::new();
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
                pairs.extend(compare_pair(&x, &y, opts, &mut report));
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
    Merged { report, pairs }
}

// The link target to compare: `-` for another type, so that a symlink against one is shown with its target.
fn link_target(e: &Entry) -> Option<&[u8]> {
    match e.kind {
        FileKind::Symlink => e.link_target.as_deref(),
        _ => Some(b"-"),
    }
}

// Returns the pair if its files have to be hashed.
fn compare_pair(x: &Entry, y: &Entry, opts: &FileOptions, report: &mut FileReport) -> Option<Pair> {
    let same_kind = x.kind == y.kind;
    let files = same_kind && x.kind == FileKind::Regular;
    let mut diff = FileDiff::new(&x.path, Presence::Both, x.kind);
    let changes = &mut diff.changes;
    changes.extend(change("type", Some(x.kind), Some(y.kind), |k| {
        kind_name(k).into()
    }));
    changes.extend(change("mode", Some(x.mode), Some(y.mode), |m| {
        format!("{m:04o}")
    }));
    changes.extend(change("uid", Some(x.uid), Some(y.uid), |v| v.to_string()));
    changes.extend(change("gid", Some(x.gid), Some(y.gid), |v| v.to_string()));
    let size = files.then(|| change("size", x.size, y.size, |v| v.to_string()));
    let size_differs = size.as_ref().is_some_and(Option::is_some);
    changes.extend(size.flatten());
    changes.extend(change("link target", link_target(x), link_target(y), show));
    if same_kind {
        changes.extend(change("device", x.rdev, y.rdev, device));
    }
    if opts.compare_mtime {
        changes.extend(change("mtime", x.mtime, y.mtime, |(s, ns)| {
            format!("{s}.{ns:09}")
        }));
    }

    let mut states = None;
    if files {
        match (x.state(), y.state()) {
            (Some(a), Some(b)) if size_differs => diff.content_differs([a.size, b.size], opts),
            (Some(a), Some(b)) if a.size <= opts.max_hash_size => states = Some([a, b]),
            (Some(_), Some(_)) => report.skip(
                &x.path,
                "larger than the hash size limit, content not compared",
            ),
            _ if size_differs => {}
            _ => report.skip(&x.path, "sensitive path, content not compared"),
        }
    }
    let difference = (!diff.changes.is_empty()).then(|| {
        report.differences.push(diff);
        report.differences.len() - 1
    });
    states.map(|states| Pair {
        path: x.path.clone(),
        states,
        difference,
    })
}

// Compares the hashes of a pair. What it adds to the report comes after everything else, whatever its path.
fn compare_hashes(
    pair: &Pair,
    results: [HashResult; 2],
    opts: &FileOptions,
    targets: &[String; 2],
    report: &mut FileReport,
) {
    // Gone from both targets: ignored, like a file that vanishes during the walk.
    if let [Err((ErrorKind::NotFound, _)), Err((ErrorKind::NotFound, _))] = &results {
        return;
    }
    let mut difference = pair.difference;
    if let [Ok((a, _)), Ok((b, _))] = &results {
        if a == b {
            return;
        }
        let i = *difference.get_or_insert_with(|| {
            let diff = FileDiff::new(&pair.path, Presence::Both, FileKind::Regular);
            report.differences.push(diff);
            report.differences.len() - 1
        });
        let diff = &mut report.differences[i];
        diff.changes.push(Change {
            field: "content",
            a: hex(&a[..6]),
            b: hex(&b[..6]),
        });
        diff.content_differs(pair.states.map(|s| s.size), opts);
    }
    let (changed, mut pseudo) = (report.changed_during_run.len(), false);
    for ((result, state), target) in results.into_iter().zip(pair.states).zip(targets) {
        let change = match result {
            Ok((_, now)) if now == state => continue,
            Err((ErrorKind::PseudoFs, _)) => {
                pseudo = true;
                continue;
            }
            // Too large: it has grown. Sensitive: it is now a hard link to a sensitive file.
            Ok(_) | Err((ErrorKind::TooLarge | ErrorKind::Sensitive, _)) => RunChange::Changed,
            Err((ErrorKind::NotFound, _)) => RunChange::Vanished,
            Err((ErrorKind::NotRegular, _)) => RunChange::OtherType,
            Err((_, message)) => {
                report.errors.push(FileError {
                    target: target.clone(),
                    path: show(&pair.path),
                    message: format!("cannot hash: {message}"),
                });
                continue;
            }
        };
        report.changed_during_run.push(ChangedFile {
            target: target.clone(),
            path: show(&pair.path),
            change,
        });
    }
    if difference.is_none() && report.changed_during_run.len() > changed {
        report.only_changed += 1;
    }
    if pseudo {
        report.skip(
            &pair.path,
            "on a pseudo file system (proc, sysfs, ...), content not compared",
        );
    }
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
    Content::Diff {
        diff: unified_diff(labels, a, b),
    }
}

// With the histogram algorithm, called directly: `similar::TextDiff` compiles every algorithm of the crate, which nearly doubles the build
// time of this crate. The hooks are those of `TextDiff`, so is the format, with 3 lines of context.
fn unified_diff(labels: [&str; 2], a: &str, b: &str) -> String {
    use similar::DiffableStr as _;
    use similar::algorithms::{Capture, Compact, Replace, histogram};
    let old = a.tokenize_lines();
    let new = b.tokenize_lines();
    let mut hook = Compact::new(Replace::new(Capture::new()), &old, &new);
    let Ok(()) = histogram::diff(&mut hook, &old, 0..old.len(), &new, 0..new.len());
    let ops = hook.into_inner().into_inner().into_ops();
    let mut out = String::new();
    for (i, hunk) in similar::group_diff_ops(ops, 3).iter().enumerate() {
        if i == 0 {
            let _ = writeln!(out, "--- {}\n+++ {}", labels[0], labels[1]);
        }
        let _ = writeln!(out, "{}", similar::udiff::UnifiedHunkHeader::new(hunk));
        for change in hunk.iter().flat_map(|op| op.iter_changes(&old, &new)) {
            let line: &str = change.value();
            let _ = write!(out, "{}{line}", change.tag());
            if !line.ends_with(['\r', '\n']) {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    out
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

// Walks both targets in parallel and compares, then hashes the files that only
// their content can tell apart, and fetches the contents of differing text files.
pub(crate) fn compare<C: Client + Send>(
    conns: [&mut C; 2],
    opts: &FileOptions,
) -> Result<FileReport> {
    let req = WalkRequest {
        path: ROOT.to_vec(),
        excludes: opts.excludes.clone(),
        hash: false,
        max_hash_size: 0,
        sensitive: opts.sensitive.clone(),
        batch_size: 0,
    };
    let targets = conns.each_ref().map(|c| c.hostname().to_string());
    let [ca, cb] = conns;
    let (merged, walk_errors) = std::thread::scope(|s| -> Result<_> {
        let [(tx_a, mut sa), (tx_b, mut sb)] = targets.each_ref().map(|t| {
            let (tx, rx) = sync_channel(16);
            let stream = Stream {
                rx,
                buf: Vec::new().into_iter(),
                target: t.clone(),
                errors: Vec::new(),
            };
            (tx, stream)
        });
        let walks = s.spawn(|| {
            on_both([&mut *ca, &mut *cb], [tx_a, tx_b], |c, tx| {
                c.walk(req.clone(), |item| {
                    // The receiver only goes away on a panic.
                    let _ = tx.send(item);
                })
            })
        });
        // A walk that failed ends its stream like one that is complete, so the error decides.
        let merged = merge(&mut sa, &mut sb, opts);
        walks.join().expect("walk thread panicked")?;
        Ok((merged, sa.errors.into_iter().chain(sb.errors)))
    })?;
    // The connections are free again after the scope.
    let Merged { mut report, pairs } = merged;
    hash_pairs(&mut report, &pairs, [&mut *ca, &mut *cb], opts, &targets)?;
    report.errors.extend(walk_errors);
    fetch_contents(&mut report.differences, [ca, cb], opts, &targets)?;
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

// Runs `read` on both connections at once and gives `compare` the two answers for each of `items` as soon as both arrived. A target is
// at most `ahead` answers ahead of the other.
fn read_pairs<C: Client + Send, I, T: Send>(
    conns: [&mut C; 2],
    ahead: usize,
    read: impl Fn(&mut C, &mut dyn FnMut(T)) -> Result<()> + Sync,
    items: impl Iterator<Item = I>,
    mut compare: impl FnMut(I, T, T),
) -> Result<()> {
    std::thread::scope(|s| {
        let [(tx_a, rx_a), (tx_b, rx_b)] = [sync_channel(ahead), sync_channel(ahead)];
        let reads = s.spawn(|| {
            on_both(conns, [tx_a, tx_b], |c, tx| {
                read(c, &mut |answer| {
                    // The receiver goes away when the other target failed, which stops this one.
                    let _ = tx.send(answer);
                })
            })
        });
        for ((item, a), b) in items.zip(rx_a).zip(rx_b) {
            compare(item, a, b);
        }
        reads.join().expect("read thread panicked")?;
        Ok(())
    })
}

// Bytes of encoded paths in one request for hashes, so that the paths cost few round trips.
const HASH_BATCH: usize = 512 << 10;

// Hashes that one target may be ahead of the other, so that a slow file on one does not stop the other.
const HASHES_AHEAD: usize = 16_384;

// The paths of `pairs` in requests of at most `max` bytes of encoded paths, but at least one path.
fn batches(pairs: &[Pair], max: usize) -> impl Iterator<Item = &[Pair]> {
    let mut rest = pairs;
    std::iter::from_fn(move || {
        let mut bytes = 0;
        let fitting = rest.iter().take_while(|p| {
            // With its length in front (docs/protocol.md, Encoding).
            bytes += 4 + p.path.len();
            bytes <= max
        });
        let n = fitting.count().max(1);
        // None after the last path.
        let (batch, tail) = rest.split_at_checked(n)?;
        rest = tail;
        Some(batch)
    })
}

// Hashes `pairs` on both targets at once and adds what differs to `report`.
fn hash_pairs<C: Client + Send>(
    report: &mut FileReport,
    pairs: &[Pair],
    conns: [&mut C; 2],
    opts: &FileOptions,
    targets: &[String; 2],
) -> Result<()> {
    let request = |paths| HashFilesRequest {
        paths,
        max_size: opts.max_hash_size,
        sensitive: opts.sensitive.clone(),
    };
    // Every request holds the sensitive patterns too.
    let empty = Request::HashFiles(request(vec![])).encode().len();
    let max = HASH_BATCH.min(MAX_REQUEST_FRAME.saturating_sub(empty));
    let hash = |c: &mut C, sink: &mut dyn FnMut(HashResult)| {
        batches(pairs, max).try_for_each(|batch| {
            let paths = batch.iter().map(|p| p.path.clone()).collect();
            c.hash_files(request(paths), &mut *sink)
        })
    };
    read_pairs(conns, HASHES_AHEAD, hash, pairs.iter(), |pair, a, b| {
        compare_hashes(pair, [a, b], opts, targets, report);
    })?;
    // Back into the order of the walk.
    report
        .differences
        .sort_by(|x, y| path_cmp(&x.raw_path, &y.raw_path));
    report
        .skipped
        .sort_by(|x, y| path_cmp(&x.raw_path, &y.raw_path));
    Ok(())
}

// Requests for contents that go ahead of the answers, in bytes: half of what a pipe holds (pipe(7)), for `Client::read_files`.
const READ_AHEAD: usize = 32 << 10;

// Reads the contents of the `differences` marked for it from both targets at once and compares each pair as it arrives, so that only a
// few are in memory.
fn fetch_contents<C: Client + Send>(
    differences: &mut [FileDiff],
    conns: [&mut C; 2],
    opts: &FileOptions,
    targets: &[String; 2],
) -> Result<()> {
    let paths: Vec<Vec<u8>> = differences
        .iter()
        .filter(|d| d.fetch)
        .map(|d| d.raw_path.clone())
        .collect();
    let read = |c: &mut C, sink: &mut dyn FnMut(FileResult)| {
        let reqs = paths.iter().map(|p| ReadFileRequest {
            path: p.clone(),
            max_size: opts.max_diffed_size(),
            sensitive: opts.sensitive.clone(),
        });
        c.read_files(reqs, READ_AHEAD, &mut *sink)
    };
    let marked = differences.iter_mut().filter(|d| d.fetch);
    read_pairs(conns, 1, read, marked, |d, a, b| {
        d.content = Some(compare_contents(&d.raw_path, a, b, targets));
    })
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
    use parity_proto::Response;
    use parity_proto::pattern::PatternError;

    fn opts() -> FileOptions {
        FileOptions {
            excludes: vec![],
            max_hash_size: 1 << 20,
            sensitive: SensitivePolicy::default(),
            compare_mtime: false,
            diff_paths: DiffPaths::new(vec![b"/**".to_vec()]).unwrap(),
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
        merge(a.into_iter(), b.into_iter(), o)
    }

    // As collect mode sends a sensitive path without the metadata opt-in.
    fn sensitive(path: &str) -> Entry {
        Entry {
            size: None,
            mtime: None,
            ctime: None,
            ino: None,
            sensitive: true,
            ..f(path)
        }
    }

    fn sized(path: &str, size: u64) -> Entry {
        Entry {
            size: Some(size),
            ..f(path)
        }
    }

    // The differences whose contents are fetched.
    fn fetched(r: &FileReport) -> Vec<&str> {
        let marked = r.differences.iter().filter(|d| d.fetch);
        marked.map(|d| d.path.as_str()).collect()
    }

    fn pair_paths(m: &Merged) -> Vec<String> {
        m.pairs.iter().map(|p| show(&p.path)).collect()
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
        let state = f("/etc/a").state().unwrap();
        let pair = |path: &[u8]| Pair {
            path: path.to_vec(),
            states: [state; 2],
            difference: None,
        };
        assert_eq!(m.pairs, [pair(b"/etc/a"), pair(b"/etc/b")]);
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
        assert_eq!(pair_paths(&m), ["/etc/z"]);
        assert_eq!(fetched(&m.report), Vec::<&str>::new());
    }

    #[test]
    fn metadata_changes() {
        let mut x = f("/etc/a");
        x.mode = 0o600;
        x.uid = 5;
        x.mtime = Some((2, 0));
        let m = run(
            vec![d("/etc"), x.clone()],
            vec![f("/etc"), f("/etc/a")],
            &opts(),
        );
        assert_eq!(fields(&m), ["type", "mode", "uid"]);
        let pair = Pair {
            path: b"/etc/a".to_vec(),
            states: [x.state().unwrap(), f("/etc/a").state().unwrap()],
            difference: Some(1),
        };
        assert_eq!(m.pairs, [pair]);
        assert_eq!(fetched(&m.report), Vec::<&str>::new());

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

    // Their contents differ for sure: no hash, but a diff.
    #[test]
    fn files_of_different_sizes_are_not_hashed() {
        let m = run(vec![sized("/etc/a", 2)], vec![f("/etc/a")], &opts());
        assert_eq!(fields(&m), ["size"]);
        assert_eq!(m.pairs, []);
        assert_eq!(fetched(&m.report), ["/etc/a"]);
        assert_eq!(m.report.differences[0].content, None);
    }

    #[test]
    fn skipped_files_are_listed_not_different() {
        let t = || {
            vec![
                sized("/etc/big", (1 << 20) + 1),
                sized("/etc/fits", 1 << 20),
                sensitive("/etc/shadow"),
            ]
        };
        let m = run(t(), t(), &opts());
        assert!(!m.report.has_differences());
        let skipped: Vec<_> = m
            .report
            .skipped
            .iter()
            .map(|s| (s.path.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(
            skipped,
            [
                (
                    "/etc/big",
                    "larger than the hash size limit, content not compared"
                ),
                ("/etc/shadow", "sensitive path, content not compared"),
            ]
        );
        assert_eq!(pair_paths(&m), ["/etc/fits"]);
    }

    // Also if it is sensitive on one target only, and with the metadata opt-in, where the sizes can differ.
    #[test]
    fn sensitive_files_are_never_read() {
        let revealed = |size| Entry {
            ctime: None,
            ino: None,
            sensitive: true,
            ..sized("/etc/s", size)
        };
        for (a, b, expected, skipped) in [
            (sensitive("/etc/s"), f("/etc/s"), vec![], 1),
            (f("/etc/s"), sensitive("/etc/s"), vec![], 1),
            (revealed(1), revealed(1), vec![], 1),
            (revealed(1), revealed(2), vec!["size"], 0),
            (revealed(1), sized("/etc/s", 2), vec!["size"], 0),
        ] {
            let m = run(vec![a], vec![b], &opts());
            assert_eq!(fields(&m), expected);
            assert_eq!(m.report.skipped.len(), skipped);
            assert_eq!(m.pairs, []);
            assert_eq!(fetched(&m.report), Vec::<&str>::new());
        }
    }

    #[test]
    fn large_contents_are_not_fetched() {
        let large = |max_content_size, max_hash_size, diffs: bool| FileOptions {
            max_hash_size,
            diff_paths: DiffPaths::new(if diffs {
                vec![b"/etc".to_vec()]
            } else {
                vec![]
            })
            .unwrap(),
            max_content_size,
            ..opts()
        };
        for (o, sizes, fetch, content) in [
            (large(9, 99, true), [9, 8], true, None),
            (large(9, 99, true), [10, 8], false, Some(Content::TooLarge)),
            (large(9, 99, true), [8, 10], false, Some(Content::TooLarge)),
            // No hash means no diff either.
            (large(99, 9, true), [9, 8], true, None),
            (large(99, 9, true), [8, 10], false, Some(Content::TooLarge)),
            (large(9, 99, false), [9, 8], false, None),
            (large(9, 99, false), [10, 8], false, None),
        ] {
            let [a, b] = sizes.map(|s| vec![sized("/etc/a", s)]);
            let d = run(a, b, &o).report.differences.remove(0);
            assert_eq!((d.fetch, d.content), (fetch, content), "{sizes:?}");
        }
    }

    #[test]
    fn only_the_diff_paths_get_diffs() {
        let paths = |p: &[&str]| FileOptions {
            diff_paths: DiffPaths::new(p.iter().map(|p| p.as_bytes().to_vec()).collect()).unwrap(),
            ..opts()
        };
        for (patterns, path, fetch) in [
            (&["/etc"][..], "/etc/a", true),
            (&["/etc"], "/etc/x/y", true),
            (&["/etc"], "/etcx", false),
            (&["/etc"], "/srv/a", false),
            (&["/etc", "/srv/*.conf"], "/srv/a.conf", true),
            (&["/etc", "!/etc"], "/etc/a", false),
            // Below a covered directory nothing is lifted, as with --exclude.
            (&["/etc", "!/etc/a"], "/etc/a", true),
            (&["/etc/*", "!/etc/a"], "/etc/a", false),
            (&["/etc/*", "!/etc/a"], "/etc/b", true),
            (&[], "/etc/a", false),
        ] {
            let [a, b] = [1, 2].map(|s| vec![sized(path, s)]);
            let d = run(a, b, &paths(patterns)).report.differences.remove(0);
            assert_eq!((d.fetch, d.content), (fetch, None), "{patterns:?} {path}");
        }
        // Too large outside the paths: no diff, and no reason either.
        let o = FileOptions {
            max_content_size: 1,
            ..paths(&["/etc"])
        };
        let [a, b] = [5, 6].map(|s| vec![sized("/srv/a", s)]);
        assert_eq!(run(a, b, &o).report.differences[0].content, None);
        // Files of the same size that their hashes tell apart.
        let mut m = run(vec![f("/srv/a")], vec![f("/srv/a")], &paths(&["/etc"]));
        let targets = ["a", "b"].map(String::from);
        let results = [Ok(([1; 16], state())), Ok(([2; 16], state()))];
        compare_hashes(
            &m.pairs[0],
            results,
            &paths(&["/etc"]),
            &targets,
            &mut m.report,
        );
        assert_eq!(fields(&m), ["content"]);
        assert_eq!(fetched(&m.report), Vec::<&str>::new());
    }

    #[test]
    fn the_report_lists_the_diff_paths() {
        let o = FileOptions {
            diff_paths: DiffPaths::new(vec![b"/etc".to_vec(), b"!/etc/x".to_vec()]).unwrap(),
            ..opts()
        };
        assert_eq!(
            run(vec![], vec![], &o).report.diff_paths,
            ["/etc", "!/etc/x"]
        );
        assert!(DiffPaths::new(vec![b"etc".to_vec()]).is_err());
    }

    // The report of one pair without other differences.
    fn hashed(results: [HashResult; 2]) -> FileReport {
        let mut m = run(vec![f("/etc/a")], vec![f("/etc/a")], &opts());
        let targets = ["a", "b"].map(String::from);
        compare_hashes(&m.pairs[0], results, &opts(), &targets, &mut m.report);
        m.report
    }

    fn state() -> FileState {
        f("/etc/a").state().unwrap()
    }

    fn failed(kind: ErrorKind) -> HashResult {
        Err((kind, "message".into()))
    }

    #[test]
    fn hashes_tell_files_apart() {
        let r = hashed([Ok(([1; 16], state())), Ok(([1; 16], state()))]);
        assert!(!r.has_differences());

        let r = hashed([Ok(([0xab; 16], state())), Ok(([1; 16], state()))]);
        let content = Change {
            field: "content",
            a: "abababababab".into(),
            b: "010101010101".into(),
        };
        assert_eq!(r.differences[0].path, "/etc/a");
        assert_eq!(r.differences[0].kind, "file");
        assert_eq!(r.differences[0].changes, [content]);
        assert_eq!(fetched(&r), ["/etc/a"]);
        assert_eq!((r.count(), r.only_changed), (1, 0));
        assert_eq!(r.changed_during_run, []);
    }

    #[test]
    fn files_that_change_during_the_run_are_listed() {
        let now = [
            FileState { size: 2, ..state() },
            FileState {
                mtime: (2, 0),
                ..state()
            },
            FileState {
                ctime: (2, 0),
                ..state()
            },
            FileState { ino: 2, ..state() },
        ];
        let changed = |r: &FileReport| -> Vec<(String, RunChange)> {
            let listed = r.changed_during_run.iter();
            listed
                .inspect(|c| assert_eq!(c.path, "/etc/a"))
                .map(|c| (c.target.clone(), c.change))
                .collect()
        };
        let on = |target: &str, change| (target.to_string(), change);
        for s in now {
            // Nothing to report when the contents are equal.
            let r = hashed([Ok(([1; 16], s)), Ok(([1; 16], s))]);
            assert!(!r.has_differences());
            let r = hashed([Ok(([1; 16], state())), Ok(([2; 16], s))]);
            assert_eq!(changed(&r), [on("b", RunChange::Changed)]);
            assert_eq!(r.count(), 1);
        }
        for (kind, change) in [
            (ErrorKind::NotFound, RunChange::Vanished),
            (ErrorKind::NotRegular, RunChange::OtherType),
            (ErrorKind::TooLarge, RunChange::Changed),
            (ErrorKind::Sensitive, RunChange::Changed),
        ] {
            let r = hashed([failed(kind), Ok(([1; 16], state()))]);
            assert_eq!(changed(&r), [on("a", change)]);
            assert!(r.has_differences());
            assert_eq!((r.differences.len(), r.count()), (0, 1));
            assert_eq!(r.errors, []);
        }
        let r = hashed([failed(ErrorKind::NotFound), Ok(([1; 16], now[0]))]);
        let both = [on("a", RunChange::Vanished), on("b", RunChange::Changed)];
        assert_eq!(changed(&r), both);
        assert_eq!(r.count(), 1);
    }

    #[test]
    fn files_gone_from_both_targets_are_ignored() {
        let gone = || failed(ErrorKind::NotFound);
        let r = hashed([gone(), gone()]);
        assert_eq!(r.changed_during_run, []);
        assert!(!r.has_differences());
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn hash_errors_are_errors() {
        for kind in [ErrorKind::Io, ErrorKind::InvalidRequest] {
            let r = hashed([Ok(([1; 16], state())), failed(kind)]);
            let error = FileError {
                target: "b".into(),
                path: "/etc/a".into(),
                message: "cannot hash: message".into(),
            };
            assert_eq!(r.errors, [error]);
            assert!(!r.has_differences());
            assert_eq!(r.count(), 0);
        }
    }

    #[test]
    fn files_on_pseudo_file_systems_are_skipped() {
        let pseudo = || failed(ErrorKind::PseudoFs);
        for results in [
            [pseudo(), pseudo()],
            [pseudo(), Ok(([1; 16], state()))],
            [Ok(([1; 16], state())), pseudo()],
        ] {
            let r = hashed(results);
            assert!(!r.has_differences());
            assert_eq!(r.skipped.len(), 1);
            assert_eq!(
                r.skipped[0].reason,
                "on a pseudo file system (proc, sysfs, ...), content not compared"
            );
        }
    }

    // The metadata of a file that then vanished stays, and it counts once.
    #[test]
    fn hashes_add_to_a_known_difference() {
        let mut x = f("/etc/a");
        x.mode = 0o600;
        let targets = ["a", "b"].map(String::from);
        let same = || Ok(([1; 16], state()));
        let gone = || failed(ErrorKind::NotFound);
        for (results, expected, listed) in [
            ([Ok(([2; 16], state())), same()], vec!["mode", "content"], 0),
            ([gone(), same()], vec!["mode"], 1),
            ([gone(), gone()], vec!["mode"], 0),
        ] {
            let mut m = run(vec![x.clone()], vec![f("/etc/a")], &opts());
            compare_hashes(&m.pairs[0], results, &opts(), &targets, &mut m.report);
            assert_eq!(fields(&m), expected);
            assert_eq!(m.report.changed_during_run.len(), listed);
            assert_eq!(m.report.count(), 1);
        }
    }

    #[test]
    fn batches_hold_paths_up_to_their_size() {
        let pairs: Vec<Pair> = ["/aa", "/bb", "/cccccccc", "/d", "/e"]
            .map(|p| Pair {
                path: p.as_bytes().to_vec(),
                states: [state(); 2],
                difference: None,
            })
            .into();
        let sizes = |max| batches(&pairs, max).map(<[Pair]>::len).collect::<Vec<_>>();
        assert_eq!(sizes(12), [1, 1, 1, 2]);
        assert_eq!(sizes(14), [2, 1, 2]);
        assert_eq!(sizes(100), [5]);
        assert_eq!(batches(&[], 100).count(), 0);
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
        assert_eq!(
            diff,
            "--- a:/f\n+++ b:/f\n@@ -1,2 +1,2 @@\n one\n-two\n+three\n"
        );
        assert_eq!(content_diff(["a", "b"], b"\0\x01", b"x"), Content::Binary);
        assert_eq!(content_diff(["a", "b"], b"\xff", b"x"), Content::Binary);
    }

    #[test]
    fn unified_diffs() {
        let lines = |r: std::ops::RangeInclusive<u32>| {
            r.fold(String::new(), |mut s, i| {
                let _ = writeln!(s, "{i}");
                s
            })
        };
        // Two hunks, each with 3 lines of context, and the header once.
        let a = lines(1..=20);
        let b = format!("1\ntwo\n{}18b\n{}", lines(3..=18), lines(19..=20));
        assert_eq!(
            unified_diff(["a", "b"], &a, &b),
            "--- a\n+++ b\n\
             @@ -1,5 +1,5 @@\n 1\n-2\n+two\n 3\n 4\n 5\n\
             @@ -16,5 +16,6 @@\n 16\n 17\n 18\n+18b\n 19\n 20\n"
        );
        // A last line without newline, and line ends kept as they are.
        assert_eq!(
            unified_diff(["a", "b"], "x\r\ny", "x\r\nz\n"),
            "--- a\n+++ b\n@@ -1,2 +1,2 @@\n x\r\n-y\n\\ No newline at end of file\n+z\n"
        );
        // The histogram algorithm: the added block with its blank line, not the blank line before it.
        let a = "# A\na\n\n# B\nb\n";
        let b = "# A\na\n\n# C\nc\n\n# B\nb\n";
        assert_eq!(
            unified_diff(["a", "b"], a, b),
            "--- a\n+++ b\n@@ -1,5 +1,8 @@\n # A\n a\n \n+# C\n+c\n+\n # B\n b\n"
        );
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
            fetch: false,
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
        let m = run(vec![sized("/etc/a", 2)], vec![d("/etc/a")], &opts());
        assert_eq!(fields(&m), ["type"]);
        assert_eq!(m.pairs, []);
        assert_eq!(m.report.skipped, []);
        assert_eq!(fetched(&m.report), Vec::<&str>::new());
    }

    // A target whose walk gives `entries`, with each of `walk_errors` in its place, after an entry of the same path. `hash` and `text` answer for each path.
    fn target(
        name: &'static str,
        mut entries: Vec<Entry>,
        walk_errors: &[&'static str],
        hash: impl Fn(&str) -> HashResult + Send + 'static,
        text: impl Fn(&str) -> FileResult + Send + 'static,
    ) -> FakeConnection {
        let mut walk = Vec::new();
        for p in walk_errors.iter().map(|p| p.as_bytes()) {
            let after = entries.partition_point(|e| path_cmp(&e.path, p).is_le());
            let rest = entries.split_off(after);
            walk.push(Response::Entries(std::mem::replace(&mut entries, rest)));
            walk.push(Response::WalkError {
                path: p.to_vec(),
                message: "denied".into(),
            });
        }
        walk.extend([Response::Entries(entries), Response::WalkEnd]);
        walk.retain(|r| !matches!(r, Response::Entries(v) if v.is_empty()));
        let error = |(kind, message)| Response::Error { kind, message };
        FakeConnection::new(name, move |r| match r {
            Request::Walk(w) => {
                assert_eq!((w.path.as_slice(), w.hash), (ROOT, false));
                walk.clone()
            }
            Request::HashFiles(r) => {
                assert_eq!(r.max_size, 1 << 20);
                vec![Response::Hashes(
                    r.paths.iter().map(|p| hash(&show(p))).collect(),
                )]
            }
            Request::ReadFile(r) => match text(&show(&r.path)) {
                Ok(text) => vec![Response::Chunk(text), Response::ChunkEnd],
                Err(e) => vec![error(e)],
            },
            other => panic!("unexpected request {other:?}"),
        })
    }

    // The paths a target was asked to hash, and those it was asked to send.
    fn asked(c: &FakeConnection) -> [Vec<String>; 2] {
        let (mut hashed, mut read) = (Vec::new(), Vec::new());
        for r in &c.sent {
            match r {
                Request::HashFiles(r) => hashed.extend(r.paths.iter().map(|p| show(p))),
                Request::ReadFile(r) => read.push(show(&r.path)),
                _ => {}
            }
        }
        [hashed, read]
    }

    #[test]
    fn compare_reads_only_what_it_needs() {
        let side = |name: &'static str, own_size, only: &str, walk_errors: &[&'static str]| {
            let n = name.as_bytes()[0];
            let mut entries = vec![
                d("/"),
                d("/etc"),
                f("/etc/a"),
                f("/etc/gone"),
                f("/etc/proc"),
                f("/etc/s"),
                f("/etc/same"),
                sized("/etc/size", own_size),
                d("/etc/unreadable"),
                sized("/etc/z", (1 << 20) + 1),
                d(only),
                f(&format!("{only}/x")),
            ];
            entries[3].mode = u32::from(n);
            let hash = move |p: &str| match p {
                "/etc/same" => Ok(([0; 16], state())),
                "/etc/gone" if n == b'b' => failed(ErrorKind::NotFound),
                "/etc/proc" => failed(ErrorKind::PseudoFs),
                _ => Ok(([n; 16], state())),
            };
            let text = move |p: &str| match p {
                "/etc/s" => Err((ErrorKind::Sensitive, "sensitive".into())),
                _ => Ok(format!("{name}\n").into_bytes()),
            };
            target(name, entries, walk_errors, hash, text)
        };
        let mut a = side("a", 2, "/srv", &["/etc/unreadable", "/etc/x"]);
        let mut b = side("b", 3, "/var", &[]);
        let r = compare([&mut a, &mut b], &opts()).unwrap();

        let contents: Vec<_> = r
            .differences
            .iter()
            .map(|d| (d.path.as_str(), d.content.as_ref()))
            .collect();
        let diff = |p| Content::Diff {
            diff: format!("--- a:{p}\n+++ b:{p}\n@@ -1 +1 @@\n-a\n+b\n"),
        };
        // In the order of the walk, although the hashes came after it.
        assert_eq!(
            contents,
            [
                ("/", None),
                ("/etc", None),
                ("/etc/a", Some(&diff("/etc/a"))),
                ("/etc/gone", None),
                ("/etc/s", Some(&Content::Sensitive)),
                ("/etc/size", Some(&diff("/etc/size"))),
                ("/srv", None),
                ("/var", None),
            ]
        );
        let skipped: Vec<_> = r.skipped.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(skipped, ["/etc/proc", "/etc/z"]);
        let gone = ChangedFile {
            target: "b".into(),
            path: "/etc/gone".into(),
            change: RunChange::Vanished,
        };
        assert_eq!(r.changed_during_run, [gone]);
        let errors: Vec<_> = r
            .errors
            .iter()
            .map(|e| (e.target.as_str(), e.path.as_str(), e.message.as_str()))
            .collect();
        assert_eq!(
            errors,
            [
                ("a", "/etc/unreadable", "denied"),
                ("a", "/etc/x", "denied")
            ]
        );

        // Nothing below a directory on one target only, and no hash where the sizes differ.
        for c in [a, b] {
            assert_eq!(
                asked(&c),
                [
                    vec!["/etc/a", "/etc/gone", "/etc/proc", "/etc/s", "/etc/same"],
                    vec!["/etc/a", "/etc/s", "/etc/size"],
                ]
            );
        }
    }

    #[test]
    fn compare_hashes_nothing_without_pairs() {
        let side = |name| target(name, vec![d("/")], &[], |_| panic!(), |_| panic!());
        let (mut a, mut b) = (side("a"), side("b"));
        let r = compare([&mut a, &mut b], &opts()).unwrap();
        assert!(!r.has_differences());
        assert_eq!((a.sent.len(), b.sent.len()), (1, 1));
    }

    // A target with `n` regular files, whose hashes and contents differ from those of another `name`.
    fn target_with_files(name: &'static str, n: usize) -> FakeConnection {
        let files = (0..n).map(|i| f(&format!("/f{i:03}")));
        target(
            name,
            [d("/")].into_iter().chain(files).collect(),
            &[],
            |_| Ok(([name.as_bytes()[0]; 16], state())),
            move |p| Ok(format!("{name} {p}\n").into_bytes()),
        )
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
            // The walk, the hashes in one request, then the first files in one go.
            assert_eq!(c.sent_after[..4], [0, 2, 3, 3]);
        }
    }

    // The sensitive patterns leave 1 KiB of a request for the paths.
    #[test]
    fn requests_for_hashes_fit_in_a_frame() {
        let pattern = [b"/".as_slice(), &[b'a'; 4087]].concat();
        let o = FileOptions {
            sensitive: SensitivePolicy {
                extra: vec![pattern; 256],
                metadata: false,
            },
            diff_paths: DiffPaths::new(vec![]).unwrap(),
            ..opts()
        };
        let [mut a, mut b] = ["a", "b"].map(|t| target_with_files(t, 300));
        compare([&mut a, &mut b], &o).unwrap();
        for c in [a, b] {
            assert_eq!(asked(&c)[0].len(), 300);
            let sizes: Vec<_> = c.sent.iter().map(|r| r.encode().len()).collect();
            assert!(sizes.iter().all(|&n| n <= MAX_REQUEST_FRAME), "{sizes:?}");
        }
    }

    #[test]
    fn contents_are_read_up_to_the_smaller_limit() {
        for (max_content_size, max_hash_size) in [(9, 5), (5, 9)] {
            let limits = FileOptions {
                max_hash_size,
                max_content_size,
                ..opts()
            };
            let mut m = run(vec![sized("/etc/a", 1)], vec![sized("/etc/a", 2)], &limits);
            let targets = ["a", "b"].map(String::from);
            let [mut a, mut b] =
                ["a", "b"].map(|t| FakeConnection::new(t, |_| vec![Response::ChunkEnd]));
            let differences = &mut m.report.differences;
            fetch_contents(differences, [&mut a, &mut b], &limits, &targets).unwrap();
            for c in [a, b] {
                let [Request::ReadFile(r)] = &c.sent[..] else {
                    panic!("{:?}", c.sent)
                };
                assert_eq!(r.max_size, 5);
            }
        }
    }

    // A target with 100 files that answers the first `steps` of the walk, the hashes and the contents.
    fn target_with_steps(name: &'static str, steps: usize) -> FakeConnection {
        let mut whole = target_with_files(name, 100);
        FakeConnection::new(name, move |r| {
            let (step, answers) = match r {
                Request::Walk(_) => (0, 2),
                Request::HashFiles(_) => (1, 1),
                _ => (2, 2),
            };
            if step >= steps {
                return vec![];
            }
            whole.send(r).unwrap();
            (0..answers).map(|_| whole.recv().unwrap()).collect()
        })
    }

    #[test]
    fn compare_stops_when_a_target_failed() {
        for steps in 0..3 {
            for failing in 0..2 {
                // The other target does not answer the step in which this one fails, until it is stopped, or is far ahead in it.
                for ahead in 0..2 {
                    let mut conns = ["a", "b"].map(|t| target_with_steps(t, steps));
                    conns[1 - failing] = target_with_steps("c", steps + ahead);
                    conns[1 - failing].slow = true;
                    let [a, b] = &mut conns;
                    let e = compare([a, b], &opts()).unwrap_err();
                    let case = format!("{steps} {failing} {ahead}");
                    assert_eq!(e.0, "the fake has no answer left", "{case}");
                }
            }
        }
    }
}
