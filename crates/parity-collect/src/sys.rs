//! Thin wrappers around the system calls of collect mode:
//! `docs/collect-mode.md`, System calls.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};

use libc::{O_CLOEXEC, O_DIRECTORY, O_NOATIME, O_NOCTTY, O_NOFOLLOW, O_NONBLOCK, O_PATH};

pub(crate) const DIR_FLAGS: libc::c_int =
    flags(&[O_DIRECTORY, O_NOFOLLOW, O_NOATIME, O_CLOEXEC, O_NOCTTY]);

// For directories that are only passed through, never read.
pub(crate) const PATH_FLAGS: libc::c_int = flags(&[O_PATH, O_DIRECTORY, O_NOFOLLOW, O_CLOEXEC]);

// `O_NONBLOCK` so that a file replaced by a FIFO between `stat` and `open`
// cannot block the walk. Regular files ignore it.
pub(crate) const FILE_FLAGS: libc::c_int =
    flags(&[O_NOFOLLOW, O_NOATIME, O_CLOEXEC, O_NOCTTY, O_NONBLOCK]);

// Read only (O_RDONLY is 0) with all of `all`. Not unit tested on its own:
// ^ is the same as | for distinct flags; open_flags checks the result.
#[cfg_attr(test, mutants::skip)]
const fn flags(all: &[libc::c_int]) -> libc::c_int {
    let mut f = libc::O_RDONLY;
    let mut i = 0;
    while i < all.len() {
        f |= all[i];
        i += 1;
    }
    f
}

// Not unit tested: depends on the user running the tests.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

pub(crate) fn cstring(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

// Calls `f` until it does not fail with EINTR. A negative result is a
// failure, as for every call here.
pub(crate) fn retry<T: PartialOrd + Default>(mut f: impl FnMut() -> T) -> io::Result<T> {
    loop {
        let r = f();
        if r >= T::default() {
            return Ok(r);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

pub(crate) fn open(path: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    openat_raw(libc::AT_FDCWD, path, flags)
}

pub(crate) fn openat(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    openat_raw(dir.as_raw_fd(), name, flags)
}

// `dir` is an open directory or `AT_FDCWD`.
fn openat_raw(dir: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: name is a valid C string; the returned fd is owned by us.
    let fd = retry(|| unsafe { libc::openat(dir, name.as_ptr(), flags) })?;
    // SAFETY: fd is a freshly opened descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(crate) fn fstatat(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: st points to writable memory of the right size.
    retry(|| unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    // SAFETY: fstatat succeeded and filled st.
    Ok(unsafe { st.assume_init() })
}

pub(crate) fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: st points to writable memory of the right size.
    retry(|| unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstat succeeded and filled st.
    Ok(unsafe { st.assume_init() })
}

pub(crate) fn readlinkat(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<Vec<u8>> {
    // Linux limits link targets to PATH_MAX; a longer one is refused so a
    // batch of entries always fits in a frame.
    let mut buf = [0u8; 4097];
    // SAFETY: buf is writable for buf.len() bytes.
    let n = retry(|| unsafe {
        libc::readlinkat(
            dir.as_raw_fd(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    })?
    // retry returns no negative result.
    .cast_unsigned();
    if n == buf.len() {
        return Err(io::Error::other("link target too long"));
    }
    Ok(buf[..n].to_vec())
}

// XATTR_SIZE_MAX of linux/limits.h, the largest value of an extended attribute; libc lacks it.
const XATTR_SIZE_MAX: usize = 65536;

// The value of the extended attribute `name` of `path`, without following a symlink at its end.
// Not unit tested: the result depends on the file system of the path; hold::check_chain has the rules and is tested.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn lgetxattr(path: &CStr, name: &CStr) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; XATTR_SIZE_MAX];
    // SAFETY: path and name are valid C strings; buf is writable for buf.len() bytes.
    let n = retry(|| unsafe {
        libc::lgetxattr(
            path.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    })?
    // retry returns no negative result.
    .cast_unsigned();
    buf.truncate(n);
    Ok(buf)
}

// An open directory whose names were read. Its stream owns the descriptor, so reading needs no duplicate, and the descriptor stays
// good for `openat` and `fstatat` until the value is dropped: `as_fd` lends it for no longer.
pub(crate) struct Dir(*mut libc::DIR);

// Names between two checkpoints while a directory is read: it can have millions, which can take long on a slow disk.
pub(crate) const NAMES_CHECK: usize = 4096;

impl Dir {
    // Takes the directory `fd` and returns it with its names, without `.` and `..`, as `in_order` returns them. The outer error
    // comes from `check`, called after every name with their number so far, the inner one from reading the directory.
    pub(crate) fn read(
        fd: OwnedFd,
        check: &mut dyn FnMut(usize) -> io::Result<()>,
    ) -> io::Result<io::Result<(Dir, Vec<CString>)>> {
        // SAFETY: fd is a valid directory fd we own.
        let d = unsafe { libc::fdopendir(fd.as_raw_fd()) };
        if d.is_null() {
            return Ok(Err(io::Error::last_os_error()));
        }
        // The stream owns the descriptor now: closedir closes it.
        let _ = fd.into_raw_fd();
        let dir = Dir(d);
        let names = dir.names(check)?;
        Ok(names.map(|names| (dir, names)))
    }

    fn names(
        &self,
        check: &mut dyn FnMut(usize) -> io::Result<()>,
    ) -> io::Result<io::Result<Vec<CString>>> {
        let d = self.0;
        let mut names = Vec::new();
        loop {
            // Lets us tell the end of the directory from an error.
            set_errno(0);
            // SAFETY: d is a valid DIR*.
            let ent = unsafe { libc::readdir(d) };
            if ent.is_null() {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(0) {
                    break;
                }
                return Ok(Err(e));
            }
            // SAFETY: readdir returned a dirent that stays valid until the next
            // readdir or closedir.
            let ent = unsafe { &*ent };
            // SAFETY: d_name is a NUL-terminated string inside the dirent.
            let name = unsafe { CStr::from_ptr(ent.d_name.as_ptr()) };
            if name.to_bytes() != b"." && name.to_bytes() != b".." {
                if let Err(e) = one_component(name) {
                    return Ok(Err(e));
                }
                names.push(name.to_owned());
                check(names.len())?;
            }
        }
        Ok(Ok(in_order(names)))
    }
}

// O_NOFOLLOW protects only the last component of a path: with a name such as `link/etc`, a broken file system could lead collect mode through a
// symlink. Newer kernels refuse such names themselves (CVE-2019-10220).
fn one_component(name: &CStr) -> io::Result<()> {
    if name.is_empty() || name.to_bytes().contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the file system returned a name that is empty or contains a /",
        ));
    }
    Ok(())
}

// Sorted bytewise, each name once: readdir(3) can return a name twice that was removed and created again meanwhile. The CLI insists on this
// order (docs/protocol.md, Session).
fn in_order(mut names: Vec<CString>) -> Vec<CString> {
    names.sort_unstable();
    names.dedup();
    names
}

impl AsFd for Dir {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: self.0 is a valid DIR*.
        let fd = unsafe { libc::dirfd(self.0) };
        // SAFETY: the stream keeps fd open until self is dropped.
        unsafe { BorrowedFd::borrow_raw(fd) }
    }
}

impl Drop for Dir {
    // Not unit tested: whether a descriptor is closed shows only in its number, which another thread of the tests can take at once.
    #[cfg_attr(test, mutants::skip)]
    fn drop(&mut self) {
        // SAFETY: self.0 is valid and closed exactly once.
        unsafe { libc::closedir(self.0) };
    }
}

fn set_errno(v: libc::c_int) {
    // SAFETY: provided by both glibc and musl, always returns the valid
    // address of this thread's errno.
    let errno = unsafe { libc::__errno_location() };
    // SAFETY: see above.
    unsafe { *errno = v };
}

// To the hard limit, so deep trees can be walked with one descriptor per
// level.
// Not unit tested: depends on the limits of the system.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn raise_fd_limit() {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: lim is valid writable memory.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut lim) } == 0
        && lim.rlim_cur < lim.rlim_max
    {
        lim.rlim_cur = lim.rlim_max;
        // SAFETY: lim is a valid rlimit.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const lim) };
    }
}

// File system types whose files are not data: reading them can block,
// change state or expose kernel internals.
const PSEUDO_FS: &[u32] = &[
    0x0000_9fa0, // proc
    0x6265_6572, // sysfs
    0x6462_6720, // debugfs
    0x7472_6163, // tracefs
    0x7363_6673, // securityfs
    0x0027_e0eb, // cgroup
    0x6367_7270, // cgroup2
    0xcafe_4a11, // bpf
    0x6165_676c, // pstore
    0x6265_6570, // configfs
    0xde5e_81e4, // efivarfs
    0x0000_1cd1, // devpts
    0x6573_5543, // fusectl
    0xf97c_ff8c, // selinuxfs
    0x4341_5d53, // smackfs
    0x4249_4e4d, // binfmt_misc
    0x1980_0202, // mqueue
    0x6e73_6673, // nsfs
];

// The file system type (`f_type` of `statfs`) of an open file.
// Not unit tested: depends on the file systems of the system.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn fs_type(fd: BorrowedFd<'_>) -> io::Result<u32> {
    let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: st points to writable memory of the right size.
    retry(|| unsafe { libc::fstatfs(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstatfs succeeded and filled st.
    let t = unsafe { st.assume_init() }.f_type;
    // Magic numbers are 32 bits; f_type is wider, and signed on some targets.
    let low = i128::from(t) & 0xffff_ffff;
    Ok(u32::try_from(low).expect("masked to 32 bits"))
}

// Whether a file system type is a pseudo file system.
pub(crate) fn is_pseudo_fs_type(t: u32) -> bool {
    PSEUDO_FS.contains(&t)
}

// Whether nobody reads stdout any more (the SSH session has ended).
// Not unit tested: needs a real stdout whose reader goes away, e2e tests.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn output_closed() -> bool {
    let mut fd = libc::pollfd {
        fd: 1,
        events: 0,
        revents: 0,
    };
    // SAFETY: fd is a valid pollfd; timeout 0 does not block.
    let r = unsafe { libc::poll(&raw mut fd, 1, 0) };
    r > 0 && fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
}

pub(crate) fn file_state(st: &libc::stat) -> parity_proto::FileState {
    let time = |s, ns| (s, u32::try_from(ns).unwrap_or(0));
    parity_proto::FileState {
        size: st.st_size.cast_unsigned(),
        mtime: time(st.st_mtime, st.st_mtime_nsec),
        ctime: time(st.st_ctime, st.st_ctime_nsec),
        ino: st.st_ino,
    }
}

pub(crate) fn file_kind(mode: libc::mode_t) -> parity_proto::FileKind {
    use parity_proto::FileKind::{
        BlockDevice, CharDevice, Directory, Fifo, Regular, Socket, Symlink, Unknown,
    };
    match mode & libc::S_IFMT {
        libc::S_IFREG => Regular,
        libc::S_IFDIR => Directory,
        libc::S_IFLNK => Symlink,
        libc::S_IFCHR => CharDevice,
        libc::S_IFBLK => BlockDevice,
        libc::S_IFIFO => Fifo,
        libc::S_IFSOCK => Socket,
        _ => Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_returns_errors_other_than_eintr() {
        let mut calls = 0;
        let r = retry(|| {
            calls += 1;
            assert_eq!(calls, 1, "retried an error other than EINTR");
            set_errno(libc::EACCES);
            -1
        });
        assert_eq!(r.unwrap_err().raw_os_error(), Some(libc::EACCES));
    }

    #[test]
    fn names_that_lead_elsewhere_are_errors() {
        for name in [c"", c"/", c"/etc", c"link/etc", c"../../etc", c"a/"] {
            assert!(one_component(name).is_err(), "{name:?}");
        }
        for name in [c"a", c"..a", c"a\\b", c" ", c"\xff\n"] {
            assert!(one_component(name).is_ok(), "{name:?}");
        }
    }

    #[test]
    fn names_are_sorted_and_unique() {
        let names = |v: &[&CStr]| v.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        let read = names(&[c"b", c"a.b", c"b", c"a", c"\xff", c"b"]);
        assert_eq!(in_order(read), names(&[c"a", c"a.b", c"b", c"\xff"]));
    }

    #[test]
    fn pseudo_fs_types() {
        // The kernel's magic numbers (linux/magic.h), as libc names them.
        for t in [
            libc::PROC_SUPER_MAGIC,
            libc::SYSFS_MAGIC,
            libc::DEBUGFS_MAGIC,
            libc::TRACEFS_MAGIC,
            libc::SECURITYFS_MAGIC,
            libc::CGROUP_SUPER_MAGIC,
            libc::CGROUP2_SUPER_MAGIC,
            libc::BPF_FS_MAGIC,
            libc::DEVPTS_SUPER_MAGIC,
        ] {
            assert!(is_pseudo_fs_type(u32::try_from(t).unwrap()), "{t:#x}");
        }
        // File systems with data.
        for t in [
            libc::EXT4_SUPER_MAGIC,
            libc::TMPFS_MAGIC,
            libc::XFS_SUPER_MAGIC,
            libc::BTRFS_SUPER_MAGIC,
            libc::NFS_SUPER_MAGIC,
            libc::OVERLAYFS_SUPER_MAGIC,
        ] {
            assert!(!is_pseudo_fs_type(u32::try_from(t).unwrap()), "{t:#x}");
        }
    }

    // docs/collect-mode.md, System calls.
    #[test]
    fn open_flags() {
        use libc::*;
        let has = |flags: c_int, all: &[c_int]| all.iter().all(|f| flags & f == *f);
        assert!(has(
            DIR_FLAGS,
            &[O_DIRECTORY, O_NOFOLLOW, O_NOATIME, O_CLOEXEC, O_NOCTTY]
        ));
        assert!(has(
            PATH_FLAGS,
            &[O_PATH, O_DIRECTORY, O_NOFOLLOW, O_CLOEXEC]
        ));
        assert!(has(
            FILE_FLAGS,
            &[O_NOFOLLOW, O_NOATIME, O_CLOEXEC, O_NOCTTY, O_NONBLOCK]
        ));
        assert_eq!(DIR_FLAGS & O_ACCMODE, O_RDONLY);
        assert_eq!(FILE_FLAGS & O_ACCMODE, O_RDONLY);
    }

    #[test]
    fn file_kinds() {
        use parity_proto::FileKind::*;
        for (mode, kind) in [
            (libc::S_IFREG, Regular),
            (libc::S_IFDIR, Directory),
            (libc::S_IFLNK, Symlink),
            (libc::S_IFCHR, CharDevice),
            (libc::S_IFBLK, BlockDevice),
            (libc::S_IFIFO, Fifo),
            (libc::S_IFSOCK, Socket),
            (0, Unknown),
        ] {
            assert_eq!(file_kind(mode | 0o644), kind, "{mode:o}");
        }
    }
}
