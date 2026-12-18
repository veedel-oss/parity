//! Walks directory trees and streams file metadata in batches.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use parity_proto::pattern::{Decision, RuleSet};
use parity_proto::{Entry, FileKind, HashState, Response, WalkRequest};
use xxhash_rust::xxh3::Xxh3;

use crate::fs::{self, KnownFs, OpenError};
use crate::sensitive::Sensitive;
use crate::{path, sys};

pub(crate) const MAX_EXCLUDES: usize = 4096;
pub(crate) const MAX_BATCH: u32 = 1000;
pub(crate) const DEFAULT_BATCH: u32 = 500;
// Entries between two checks for the end of the session, in a walk that does not hash.
const CLOSED_CHECK: u32 = 32;

pub(crate) type Sink<'a> = dyn FnMut(Response) -> io::Result<()> + 'a;

// Walks for a request that `check` accepted, with the excludes it returned. Returns only write errors and `closed`; problems
// with the file system are reported over `out`.
pub(crate) fn walk(
    req: &WalkRequest,
    excludes: RuleSet,
    sensitive: &Sensitive,
    closed: fn() -> bool,
    out: &mut Sink<'_>,
) -> io::Result<()> {
    let batch_size = match req.batch_size {
        0 => DEFAULT_BATCH,
        n => n.min(MAX_BATCH),
    } as usize;
    let mut w = Walker {
        req,
        excludes,
        sensitive,
        batch: Vec::with_capacity(batch_size),
        batch_size,
        hash_buf: vec![0; 64 * 1024],
        unchecked: 0,
        closed,
        out,
    };
    w.walk_from(&req.path)?;
    w.flush()?;
    (w.out)(Response::WalkEnd)
}

// Checks the limits and the path of a request and returns its excludes as rules.
pub(crate) fn check(req: &WalkRequest) -> Result<RuleSet, String> {
    if req.excludes.len() > MAX_EXCLUDES {
        return Err(format!("more than {MAX_EXCLUDES} excludes"));
    }
    path::validate(&req.path)?;
    RuleSet::parse(&req.excludes).map_err(|(_, e)| format!("invalid exclude: {e}"))
}

struct Walker<'a, 'b> {
    req: &'a WalkRequest,
    excludes: RuleSet,
    sensitive: &'a Sensitive,
    batch: Vec<Entry>,
    batch_size: usize,
    // Reused for every file that is hashed.
    hash_buf: Vec<u8>,
    // Entries since the last check for the end of the session.
    unchecked: u32,
    closed: fn() -> bool,
    out: &'a mut Sink<'b>,
}

impl Walker<'_, '_> {
    fn flush(&mut self) -> io::Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(self.batch_size));
        (self.out)(Response::Entries(batch))
    }

    fn push(&mut self, e: Entry) -> io::Result<()> {
        // Without this, a walk would go on until the batch is full and its write fails, which can take long on a slow disk. The check
        // is a system call, as much as an entry costs whose file is not read: reading one can take long, so `hash` asks for it.
        self.unchecked += 1;
        if self.unchecked >= CLOSED_CHECK {
            self.unchecked = 0;
            if (self.closed)() {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "session closed"));
            }
        }
        self.batch.push(e);
        if self.batch.len() >= self.batch_size {
            self.flush()?;
        }
        Ok(())
    }

    fn error(&mut self, p: &[u8], e: impl std::fmt::Display) -> io::Result<()> {
        self.flush()?;
        (self.out)(Response::WalkError {
            path: p.to_vec(),
            message: e.to_string(),
        })
    }

    fn walk_from(&mut self, start: &[u8]) -> io::Result<()> {
        if self.excludes.covers(start, true) {
            return Ok(());
        }
        let fd = match fs::open_dir(start) {
            Ok(fd) => fd,
            Err(e) => return self.report(start, start_error(e)),
        };
        let st = match sys::fstat(fd.as_fd()) {
            Ok(st) => st,
            Err(e) => return self.error(start, e),
        };
        let covered = self.sensitive.matches(start, true);
        let e = self.entry(start.to_vec(), &st, covered);
        self.push(e)?;
        self.descend(fd, start, covered, &mut KnownFs::of(st.st_dev))
    }

    // Nothing for a path that vanished or a missing start.
    fn report(&mut self, p: &[u8], e: Option<impl std::fmt::Display>) -> io::Result<()> {
        match e {
            Some(e) => self.error(p, e),
            None => Ok(()),
        }
    }

    fn visit(
        &mut self,
        dir: BorrowedFd<'_>,
        name: &CStr,
        p: Vec<u8>,
        excluded: Decision,
        parent: Option<bool>,
        known: &mut KnownFs,
    ) -> io::Result<()> {
        let st = match sys::fstatat(dir, name) {
            Ok(st) => st,
            // Of unknown kind: excluded as a file and as a directory, it is skipped before the stat (`descend`).
            Err(e) => return self.report(&p, unless_vanished(e)),
        };
        let is_dir = sys::file_kind(st.st_mode) == FileKind::Directory;
        if excluded.of(is_dir) == Some(true) {
            return Ok(());
        }
        let covered = self.sensitive.matches_below(parent, &p, is_dir);
        let mut e = self.entry(p, &st, covered);
        match e.kind {
            FileKind::Symlink if self.reveals(e.sensitive) => {
                e.link_target = sys::readlinkat(dir, name).ok();
            }
            FileKind::Regular if self.req.hash => {
                e.hash = self.hash(dir, name, &st, e.sensitive, known);
            }
            _ => {}
        }
        if !is_dir {
            return self.push(e);
        }
        let p = e.path.clone();
        self.push(e)?;
        let fd = match sys::openat(dir, name, sys::DIR_FLAGS) {
            Ok(fd) => fd,
            Err(e) => return self.report(&p, unless_vanished(e)),
        };
        if known.holds(st.st_dev) {
            return self.descend(fd, &p, covered, known);
        }
        // Another file system: known by the device of the open directory, not by that of the name, which can be another by now.
        match sys::fstat(fd.as_fd()) {
            Ok(st) => self.descend(fd, &p, covered, &mut KnownFs::of(st.st_dev)),
            Err(e) => self.error(&p, e),
        }
    }

    // `covered`: whether a sensitive pattern covers the directory `p`. `known`: the file system of `fd` or of a directory above it that
    // is still open.
    fn descend(
        &mut self,
        fd: OwnedFd,
        p: &[u8],
        covered: bool,
        known: &mut KnownFs,
    ) -> io::Result<()> {
        let (dir, names) = match sys::Dir::read(fd) {
            Ok(x) => x,
            Err(e) => return self.error(p, e),
        };
        // Asked once for the directory: no rule reaches into most of them, and then no child is matched against the rules.
        let excludable = self.excludes.may_cover_at_or_below(p);
        let sensitive = self.sensitive.decides_below(covered, p);
        for name in names {
            let child = path::join(p, name.as_bytes());
            // Excluded as a file and as a directory, the kind does not matter: skip it unstat'ed, as a mount point whose server is gone would hang.
            let excluded = if excludable {
                self.excludes.decide_kinds(&child)
            } else {
                Decision {
                    file: None,
                    dir: None,
                }
            };
            if excluded.file == Some(true) && excluded.dir == Some(true) {
                continue;
            }
            if path::too_long(&child) {
                self.error(&child, "path too long")?;
                continue;
            }
            self.visit(dir.as_fd(), &name, child, excluded, sensitive, known)?;
        }
        Ok(())
    }

    // Whether an entry shows more than its kind, owner and mode.
    fn reveals(&self, sensitive: bool) -> bool {
        !sensitive || self.req.sensitive.metadata
    }

    // Without link target and hash, which need the parent directory (`visit`). `covered`: whether a sensitive pattern covers `p`.
    fn entry(&self, p: Vec<u8>, st: &libc::stat, covered: bool) -> Entry {
        let kind = sys::file_kind(st.st_mode);
        let sensitive = covered || self.sensitive.is_link_of_sensitive(st);
        let reveal = self.reveals(sensitive);
        Entry {
            kind,
            mode: st.st_mode & 0o7777,
            uid: st.st_uid,
            gid: st.st_gid,
            size: reveal.then_some(st.st_size.cast_unsigned()),
            mtime: reveal.then_some((st.st_mtime, u32::try_from(st.st_mtime_nsec).unwrap_or(0))),
            link_target: None,
            rdev: (reveal && matches!(kind, FileKind::CharDevice | FileKind::BlockDevice))
                .then_some(st.st_rdev),
            hash: HashState::None,
            sensitive,
            path: p,
        }
    }

    // The hash of the regular file `name` in `dir`.
    fn hash(
        &mut self,
        dir: BorrowedFd<'_>,
        name: &CStr,
        st: &libc::stat,
        sensitive: bool,
        known: &mut KnownFs,
    ) -> HashState {
        // Never for sensitive paths, not even with the metadata opt-in: XXH3 is not built to be hard to reverse, so the hash of a
        // short secret could give the secret away.
        if sensitive {
            return HashState::Withheld;
        }
        let (max, closed) = (self.req.max_hash_size, self.closed);
        if st.st_size.cast_unsigned() > max {
            return HashState::TooLarge;
        }
        // The session is checked after this entry (`push`).
        self.unchecked = CLOSED_CHECK;
        let (mut file, _) = match fs::open_regular_at(dir, name, max, Some(known)) {
            Ok(x) => x,
            Err(e) => return hash_error(e),
        };
        let mut h = Xxh3::new();
        let mut chunks = 0u32;
        match fs::read_chunks(&mut file, max, &mut self.hash_buf, |b| {
            h.update(b);
            // Large files take a while: stop early if the session has ended (the walk then ends at the next entry).
            chunks = chunks.wrapping_add(1);
            if chunks.is_multiple_of(256) && closed() {
                return Err(io::Error::other("session closed"));
            }
            Ok(())
        }) {
            Ok(Ok(())) => HashState::Xxh3(h.digest128().to_be_bytes()),
            Ok(Err(e)) => hash_error(e),
            Err(e) => HashState::Error(e.to_string()),
        }
    }
}

// `None` for a path that vanished since its directory was read.
fn unless_vanished(e: io::Error) -> Option<io::Error> {
    (e.kind() != io::ErrorKind::NotFound).then_some(e)
}

// The message for a start that cannot be opened, `None` for a missing one,
// which shows up as missing in the comparison.
fn start_error(e: io::Error) -> Option<String> {
    let e = unless_vanished(e)?;
    Some(match e.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR) => {
            "a path component is a symlink or not a directory".into()
        }
        _ => e.to_string(),
    })
}

fn hash_error(e: OpenError) -> HashState {
    match e {
        OpenError::TooLarge(_) => HashState::TooLarge,
        OpenError::NotRegular => HashState::Error("not a regular file".into()),
        OpenError::PseudoFs => HashState::PseudoFs,
        OpenError::Io(e) => HashState::Error(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vanished_paths_are_no_error() {
        assert!(unless_vanished(io::Error::from(io::ErrorKind::NotFound)).is_none());
        let e = unless_vanished(io::Error::from(io::ErrorKind::PermissionDenied)).unwrap();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn start_errors() {
        let os = io::Error::from_raw_os_error;
        assert_eq!(start_error(os(libc::ENOENT)), None);
        let symlink = "a path component is a symlink or not a directory";
        assert_eq!(start_error(os(libc::ELOOP)).unwrap(), symlink);
        assert_eq!(start_error(os(libc::ENOTDIR)).unwrap(), symlink);
        assert_eq!(
            start_error(os(libc::EACCES)).unwrap(),
            os(libc::EACCES).to_string()
        );
    }

    #[test]
    fn limits() {
        let req = |excludes| WalkRequest {
            path: b"/x".to_vec(),
            excludes: vec![b"/y".to_vec(); excludes],
            ..Default::default()
        };
        assert!(check(&req(MAX_EXCLUDES)).is_ok());
        assert!(check(&req(MAX_EXCLUDES + 1)).is_err());
    }
}
