//! Opening paths step by step from `/` with `openat` and `O_NOFOLLOW`, so a
//! symlink anywhere in the path is never followed (no `openat2`, which needs
//! Linux 5.6).

use std::ffi::{CStr, CString};
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use parity_proto::FileKind;
use xxhash_rust::xxh3::Xxh3;

use crate::{path, sys};

// Opens a validated absolute path as an `O_PATH` directory descriptor: good
// for `openat` and `fstatat` below it, but it cannot be read, so it never
// changes an access time.
fn open_path_dir(p: &[u8]) -> io::Result<OwnedFd> {
    let mut fd = sys::open(c"/", sys::PATH_FLAGS)?;
    for c in path::components(p) {
        fd = sys::openat(fd.as_fd(), &sys::cstring(c)?, sys::PATH_FLAGS)?;
    }
    Ok(fd)
}

// Opens a validated absolute path as a readable directory.
pub(crate) fn open_dir(p: &[u8]) -> io::Result<OwnedFd> {
    if p == b"/" {
        return sys::open(c"/", sys::DIR_FLAGS);
    }
    let (parent, name) = open_parent(p)?;
    sys::openat(parent.as_fd(), &name, sys::DIR_FLAGS)
}

// The parent directory of a validated path other than `/`, and its last component.
fn split(p: &[u8]) -> (&[u8], &[u8]) {
    let cut = p.iter().rposition(|&b| b == b'/').expect("absolute path");
    let parent = if cut == 0 { &b"/"[..] } else { &p[..cut] };
    (parent, &p[cut + 1..])
}

// Opens the parent directory of a validated path other than `/` (as
// `O_PATH`), and returns it with the last component.
pub(crate) fn open_parent(p: &[u8]) -> io::Result<(OwnedFd, CString)> {
    let (parent, name) = split(p);
    Ok((open_path_dir(parent)?, sys::cstring(name)?))
}

pub(crate) enum OpenError {
    Io(io::Error),
    NotRegular,
    TooLarge(u64),
    // On a pseudo file system such as proc or sysfs, never read.
    PseudoFs,
}

impl From<io::Error> for OpenError {
    fn from(e: io::Error) -> Self {
        OpenError::Io(e)
    }
}

// The file system of a directory that stays open, and whether it is a pseudo file system, once that was asked. While the directory
// is open, its device number belongs to no other file system, so a file with that number is on the same one.
pub(crate) struct KnownFs {
    dev: libc::dev_t,
    pseudo: Option<bool>,
}

impl KnownFs {
    // `dev` is what `fstat` gave for the open directory.
    pub(crate) fn of(dev: libc::dev_t) -> Self {
        KnownFs { dev, pseudo: None }
    }

    // Whether a file or directory with the device `dev` is on this file system.
    pub(crate) fn holds(&self, dev: libc::dev_t) -> bool {
        self.dev == dev
    }
}

// Whether a file with the device `dev` is on a pseudo file system: what `known` holds if the file is on its file system, else what
// `ask` says.
fn is_pseudo(
    known: Option<&mut KnownFs>,
    dev: libc::dev_t,
    ask: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    let Some(k) = known.filter(|k| k.holds(dev)) else {
        return ask();
    };
    if let Some(pseudo) = k.pseudo {
        return Ok(pseudo);
    }
    let pseudo = ask()?;
    k.pseudo = Some(pseudo);
    Ok(pseudo)
}

// What `openat` without following symlinks gives for a symlink and for a socket.
fn names_no_regular_file(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENXIO))
}

// Opens a regular file relative to `dir` without following symlinks and
// checks its size against `max`. Files on pseudo file systems are refused:
// reading them can block (`/proc/kmsg`) or have side effects.
pub(crate) fn open_regular_at(
    dir: BorrowedFd<'_>,
    name: &CStr,
    max: u64,
    known: Option<&mut KnownFs>,
) -> Result<(std::fs::File, libc::stat), OpenError> {
    let fd = match sys::openat(dir, name, sys::FILE_FLAGS) {
        Ok(fd) => fd,
        Err(e) if names_no_regular_file(&e) => return Err(OpenError::NotRegular),
        Err(e) => return Err(e.into()),
    };
    let st = sys::fstat(fd.as_fd())?;
    if sys::file_kind(st.st_mode) != FileKind::Regular {
        return Err(OpenError::NotRegular);
    }
    if is_pseudo(known, st.st_dev, || {
        Ok(sys::is_pseudo_fs_type(sys::fs_type(fd.as_fd())?))
    })? {
        return Err(OpenError::PseudoFs);
    }
    let size = st.st_size.cast_unsigned();
    if size > max {
        return Err(OpenError::TooLarge(size));
    }
    Ok((std::fs::File::from(fd), st))
}

// The directory of the last file that was opened, kept open: in a list of paths in the order of a walk most files are in the same
// directory as the one before.
#[derive(Default)]
pub(crate) struct LastDir(Option<(Vec<u8>, OwnedFd, KnownFs)>);

impl LastDir {
    // As `open_regular`.
    pub(crate) fn open_regular(
        &mut self,
        p: &[u8],
        max: u64,
    ) -> Result<(std::fs::File, libc::stat), OpenError> {
        let (parent, name) = split(p);
        let name = sys::cstring(name)?;
        if let Some((_, dir, known)) = self.0.as_mut().filter(|last| last.0 == parent) {
            match open_regular_at(dir.as_fd(), &name, max, Some(known)) {
                // The path may lead to another directory by now.
                Err(OpenError::Io(_)) => {}
                opened => return opened,
            }
        }
        self.0 = None;
        let dir = open_path_dir(parent).map_err(parent_error)?;
        let st = sys::fstatat(dir.as_fd(), c".")?;
        let (_, dir, known) = self
            .0
            .insert((parent.to_vec(), dir, KnownFs::of(st.st_dev)));
        open_regular_at(dir.as_fd(), &name, max, Some(known))
    }
}

// The error for a directory of a path that cannot be opened.
fn parent_error(e: io::Error) -> OpenError {
    match e.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR) => OpenError::NotRegular,
        _ => e.into(),
    }
}

// Opens a regular file by validated absolute path.
pub(crate) fn open_regular(p: &[u8], max: u64) -> Result<(std::fs::File, libc::stat), OpenError> {
    let (dir, name) = open_parent(p).map_err(parent_error)?;
    open_regular_at(dir.as_fd(), &name, max, None)
}

// Reads a file in chunks of at most `buf`, stopping with an error if it grows
// beyond `max` while being read. The outer error comes from `sink`, the inner
// one from reading the file.
pub(crate) fn read_chunks(
    file: &mut impl Read,
    max: u64,
    buf: &mut [u8],
    mut sink: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<Result<(), OpenError>> {
    let mut total = 0u64;
    loop {
        let n = match file.read(buf) {
            Ok(0) => return Ok(Ok(())),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Ok(Err(e.into())),
        };
        total += n as u64;
        if total > max {
            return Ok(Err(OpenError::TooLarge(total)));
        }
        sink(&buf[..n])?;
    }
}

// The buffer for `hash`.
pub(crate) const HASH_BUF: usize = 64 << 10;

// XXH3-128 of a file of at most `max` bytes. The outer error is the end of the session, which a large file does not wait for.
pub(crate) fn hash(
    file: &mut impl Read,
    max: u64,
    buf: &mut [u8],
    closed: fn() -> bool,
) -> io::Result<Result<[u8; 16], OpenError>> {
    let mut h = Xxh3::new();
    let mut chunks = 0u32;
    let read = read_chunks(file, max, buf, |b| {
        h.update(b);
        chunks = chunks.wrapping_add(1);
        if chunks.is_multiple_of(256) && closed() {
            return Err(io::Error::other("session closed"));
        }
        Ok(())
    })?;
    Ok(read.map(|()| h.digest128().to_be_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlinks_and_sockets_are_no_regular_files() {
        for (code, expected) in [
            (libc::ELOOP, true),
            (libc::ENXIO, true),
            (libc::ENOENT, false),
            (libc::EACCES, false),
        ] {
            let e = io::Error::from_raw_os_error(code);
            assert_eq!(names_no_regular_file(&e), expected, "{e}");
        }
    }

    #[test]
    fn a_known_file_system_is_asked_once() {
        let asked = std::cell::Cell::new(0);
        let ask = |pseudo| {
            asked.set(asked.get() + 1);
            Ok(pseudo)
        };
        for pseudo in [true, false] {
            asked.set(0);
            let mut known = KnownFs::of(7);
            // Another file system: asked every time, and not remembered.
            assert_eq!(
                is_pseudo(Some(&mut known), 8, || ask(!pseudo)).unwrap(),
                !pseudo
            );
            assert_eq!(
                is_pseudo(Some(&mut known), 7, || ask(pseudo)).unwrap(),
                pseudo
            );
            assert_eq!(
                is_pseudo(Some(&mut known), 7, || ask(!pseudo)).unwrap(),
                pseudo
            );
            assert_eq!(
                is_pseudo(Some(&mut known), 8, || ask(!pseudo)).unwrap(),
                !pseudo
            );
            assert_eq!(asked.get(), 3);
            assert_eq!(is_pseudo(None, 7, || ask(!pseudo)).unwrap(), !pseudo);
        }
        // An answer that failed is not remembered.
        let mut known = KnownFs::of(7);
        assert!(is_pseudo(Some(&mut known), 7, || Err(io::Error::other("x"))).is_err());
        assert!(is_pseudo(Some(&mut known), 7, || Ok(true)).unwrap());
    }

    // Hands out its reads one by one, then the end of the file.
    struct Reads(Vec<io::Result<&'static [u8]>>);

    impl Read for Reads {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let b = self.0.remove(0)?;
            buf[..b.len()].copy_from_slice(b);
            Ok(b.len())
        }
    }

    fn read_all(
        reads: Vec<io::Result<&'static [u8]>>,
        max: u64,
    ) -> (Vec<u8>, Result<(), OpenError>) {
        let mut got = Vec::new();
        let r = read_chunks(&mut Reads(reads), max, &mut [0; 8], |b| {
            got.extend_from_slice(b);
            Ok(())
        });
        (got, r.unwrap())
    }

    #[test]
    fn interrupted_reads_are_retried() {
        let interrupted = io::Error::from(io::ErrorKind::Interrupted);
        let (got, r) = read_all(vec![Ok(b"ab"), Err(interrupted), Ok(b"cd")], 4);
        assert_eq!(got, b"abcd");
        assert!(r.is_ok());
    }

    #[test]
    fn other_read_errors_end_the_file() {
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        let (got, r) = read_all(vec![Ok(b"ab"), Err(denied), Ok(b"cd")], 4);
        assert_eq!(got, b"ab");
        assert!(matches!(r, Err(OpenError::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied));
    }

    #[test]
    fn growing_beyond_max_is_too_large() {
        let (got, r) = read_all(vec![Ok(b"ab"), Ok(b"cd"), Ok(b"e")], 4);
        assert_eq!(got, b"abcd");
        assert!(matches!(r, Err(OpenError::TooLarge(5))));
    }
}
