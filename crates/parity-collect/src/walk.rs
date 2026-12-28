//! Walks directory trees and streams file metadata in batches.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use parity_proto::pattern::{Decision, RuleSet};
use parity_proto::{Entry, FileKind, HashState, MAX_ENTRIES, Response, WalkRequest};

use crate::fs::{self, KnownFs, OpenError};
use crate::output::Output;
use crate::{path, sys};

pub(crate) const MAX_EXCLUDES: usize = 4096;
const DEFAULT_BATCH: usize = 500;
// Names between two checkpoints, in a walk that does not hash.
const CLOSED_CHECK: usize = 32;

// Walks for a request that `check` accepted, with the excludes it returned. Returns only write errors and the end of the
// session; problems with the file system are reported over `out`.
pub(crate) fn walk(req: &WalkRequest, excludes: RuleSet, out: &mut Output<'_>) -> io::Result<()> {
    let batch_size = match req.batch_size {
        0 => DEFAULT_BATCH,
        n => (n as usize).min(MAX_ENTRIES),
    };
    let mut w = Walker {
        req,
        excludes,
        batch: Vec::with_capacity(batch_size),
        batch_size,
        hash_buf: vec![0; fs::HASH_BUF],
        names: 0,
        out,
    };
    w.walk_from(&req.path)?;
    w.flush()?;
    w.out.send(&Response::WalkEnd)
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
    batch: Vec<Entry>,
    batch_size: usize,
    // Reused for every file that is hashed.
    hash_buf: Vec<u8>,
    // Counts the names for `Output::step`.
    names: usize,
    out: &'a mut Output<'b>,
}

impl Walker<'_, '_> {
    fn flush(&mut self) -> io::Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(self.batch_size));
        self.out.send(&Response::Entries(batch))
    }

    // For every name the walk looks at, also one that is excluded or has vanished. The checkpoint is a system call, as much as an entry
    // costs whose file is not read: reading one can take long, so `hash` asks for it.
    fn step(&mut self) -> io::Result<()> {
        self.names += 1;
        self.out.step(self.names, CLOSED_CHECK)
    }

    fn push(&mut self, e: Entry) -> io::Result<()> {
        self.step()?;
        self.batch.push(e);
        if self.batch.len() >= self.batch_size {
            self.flush()?;
        }
        Ok(())
    }

    fn error(&mut self, p: &[u8], e: impl std::fmt::Display) -> io::Result<()> {
        self.flush()?;
        self.out.send(&Response::WalkError {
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
        self.push(entry(start.to_vec(), &st))?;
        self.descend(fd, start, &mut KnownFs::of(st.st_dev))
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
        known: &mut KnownFs,
    ) -> io::Result<()> {
        let st = match sys::fstatat(dir, name) {
            Ok(st) => st,
            // Of unknown kind: excluded as a file and as a directory, it is skipped before the stat (`descend`).
            Err(e) => {
                self.step()?;
                return self.report(&p, unless_vanished(e));
            }
        };
        let is_dir = sys::file_kind(st.st_mode) == FileKind::Directory;
        if excluded.of(is_dir) == Some(true) {
            return self.step();
        }
        let mut e = entry(p, &st);
        match e.kind {
            FileKind::Symlink => {
                e.link_target = sys::readlinkat(dir, name).ok();
            }
            FileKind::Regular if self.req.hash => {
                e.hash = self.hash(dir, name, &st, known)?;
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
            return self.descend(fd, &p, known);
        }
        // Another file system: known by the device of the open directory, not by that of the name, which can be another by now.
        match sys::fstat(fd.as_fd()) {
            Ok(st) => self.descend(fd, &p, &mut KnownFs::of(st.st_dev)),
            Err(e) => self.error(&p, e),
        }
    }

    // `known`: the file system of `fd` or of a directory above it that is still open.
    fn descend(&mut self, fd: OwnedFd, p: &[u8], known: &mut KnownFs) -> io::Result<()> {
        let (dir, names) = match sys::Dir::read(fd, &mut |n| self.out.step(n, sys::NAMES_CHECK))? {
            Ok(x) => x,
            Err(e) => return self.error(p, e),
        };
        // Asked once for the directory: no rule reaches into most of them, and then no child is matched against the rules.
        let excludable = self.excludes.may_cover_at_or_below(p);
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
                self.step()?;
                continue;
            }
            if path::too_long(&child) {
                self.error(&child, "path too long")?;
                continue;
            }
            self.visit(dir.as_fd(), &name, child, excluded, known)?;
        }
        Ok(())
    }

    // The hash of the regular file `name` in `dir`. The error comes from the checkpoints while a large file is read.
    fn hash(
        &mut self,
        dir: BorrowedFd<'_>,
        name: &CStr,
        st: &libc::stat,
        known: &mut KnownFs,
    ) -> io::Result<HashState> {
        let max = self.req.max_hash_size;
        if st.st_size.cast_unsigned() > max {
            return Ok(HashState::TooLarge);
        }
        // The session is checked after this entry (`push`).
        self.names = CLOSED_CHECK - 1;
        let (mut file, _) = match fs::open_regular_at(dir, name, max, Some(known)) {
            Ok(x) => x,
            Err(e) => return Ok(hash_error(e)),
        };
        let hash = fs::hash(&mut file, max, &mut self.hash_buf, self.out)?;
        Ok(hash.map_or_else(hash_error, HashState::Xxh3))
    }
}

// Without link target and hash, which need the parent directory (`Walker::visit`).
fn entry(p: Vec<u8>, st: &libc::stat) -> Entry {
    let kind = sys::file_kind(st.st_mode);
    let state = sys::file_state(st);
    Entry {
        path: p,
        kind,
        mode: st.st_mode & 0o7777,
        uid: st.st_uid,
        gid: st.st_gid,
        size: state.size,
        mtime: state.mtime,
        ctime: state.ctime,
        ino: state.ino,
        link_target: None,
        rdev: matches!(kind, FileKind::CharDevice | FileKind::BlockDevice).then_some(st.st_rdev),
        hash: HashState::None,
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
