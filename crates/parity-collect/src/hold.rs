//! `parity-collect hold <nonce>`, the unprivileged half of an escalated session:
//! `docs/architecture.md`, Connection model.

use std::ffi::{CStr, OsString};
use std::io::Write;

use parity_proto::{PROTOCOL, format_hold_line};

use crate::attach::valid_nonce;
use crate::sys;

// The access ACL as Linux stores it: linux/posix_acl_xattr.h and linux/posix_acl.h, which libc lacks.
const ACL_XATTR: &CStr = c"system.posix_acl_access";
const ACL_XATTR_VERSION: u32 = 2;
const ACL_USER: u16 = 0x02;
const ACL_GROUP: u16 = 0x08;
const ACL_WRITE: u16 = 0x02;

// Not unit tested: the holder process itself, e2e tests.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn main(args: &[OsString]) -> u8 {
    let nonce = match args {
        [n] => n.to_str().filter(|n| valid_nonce(n)),
        _ => None,
    };
    if nonce.is_none() {
        let _ = writeln!(
            std::io::stderr(),
            "parity-collect hold: started by the parity CLI over SSH, not meant to be run by hand"
        );
        return 2;
    }
    let exe = match own_binary() {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "parity-collect hold: {e}");
            return 1;
        }
    };
    if let Err(e) = check_safe_path(&exe) {
        let _ = writeln!(std::io::stderr(), "parity-collect hold: {e}");
        return 3;
    }
    let exe = std::os::unix::ffi::OsStrExt::as_bytes(exe.as_os_str());
    let line = hold_line(std::process::id(), exe);
    let mut out = std::io::stdout().lock();
    if out
        .write_all(line.as_bytes())
        .and_then(|()| out.flush())
        .is_err()
    {
        return 1;
    }
    drop(out);
    wait_for_hangup();
    0
}

// The line the CLI reads first: docs/collect-mode.md, Attaching.
fn hold_line(pid: u32, exe: &[u8]) -> String {
    format_hold_line(PROTOCOL, env!("CARGO_PKG_VERSION"), pid, exe)
}

// Owner, mode and access ACL of one path on the way from the binary up to `/`.
struct PathInfo {
    path: std::path::PathBuf,
    uid: u32,
    mode: u32,
    is_dir: bool,
    // As lgetxattr returned it.
    acl: std::io::Result<Vec<u8>>,
}

// Collect mode and attach run as root, and the CLI runs this very binary as root after the holder: refuse if check_chain refuses it or
// a directory above it.
// Not unit tested: the real path of the binary, e2e tests; escalation::collect_mode_refuses_unsafe_binary and
// escalation::attach_refuses_unsafe_binary for collect mode and attach.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn check_own_binary() -> Result<(), String> {
    check_safe_path(&own_binary()?)
}

// Not unit tested: the real path of the binary, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn own_binary() -> Result<std::path::PathBuf, String> {
    std::fs::read_link("/proc/self/exe").map_err(|e| format!("cannot find own binary: {e}"))
}

// Not unit tested: reads the real paths; check_chain has the rules and is tested.
#[cfg_attr(test, mutants::skip)]
fn check_safe_path(exe: &std::path::Path) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let mut chain = Vec::new();
    for cur in exe.ancestors() {
        let m =
            std::fs::metadata(cur).map_err(|e| format!("cannot check {}: {e}", cur.display()))?;
        let acl =
            sys::cstring(cur.as_os_str().as_bytes()).and_then(|c| sys::lgetxattr(&c, ACL_XATTR));
        chain.push(PathInfo {
            path: cur.to_path_buf(),
            uid: m.uid(),
            mode: m.mode() & 0o7777,
            is_dir: m.is_dir(),
            acl,
        });
    }
    check_chain(exe, &chain)
}

// Whether an access ACL, as lgetxattr returned it, lets a named user or group write, whatever its mask says.
fn acl_lets_others_write(acl: &std::io::Result<Vec<u8>>) -> Result<bool, String> {
    let bytes = match acl {
        Ok(bytes) => bytes,
        // No ACL, or a file system without POSIX ACLs. ENOTSUP is EOPNOTSUPP on Linux.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)) => {
            return Ok(false);
        }
        Err(e) => return Err(e.to_string()),
    };
    let malformed = || "unknown format".to_string();
    let (version, entries) = bytes.split_first_chunk::<4>().ok_or_else(malformed)?;
    let (entries, rest) = entries.as_chunks::<8>();
    if u32::from_le_bytes(*version) != ACL_XATTR_VERSION || !rest.is_empty() {
        return Err(malformed());
    }
    Ok(entries.iter().any(|&[t0, t1, p0, p1, ..]| {
        let tag = u16::from_le_bytes([t0, t1]);
        (tag == ACL_USER || tag == ACL_GROUP) && u16::from_le_bytes([p0, p1]) & ACL_WRITE != 0
    }))
}

// The rules: docs/collect-mode.md, The binary run as root.
fn check_chain(exe: &std::path::Path, chain: &[PathInfo]) -> Result<(), String> {
    for p in chain {
        let writable = p.mode & 0o002 != 0;
        let sticky_dir = p.is_dir && p.mode & 0o1000 != 0;
        // The reason names no UID (see require_root); `ls -l` shows the owner.
        let reason = if p.uid != 0 {
            "it does not belong to root".to_string()
        } else if writable && !sticky_dir {
            format!("it is writable by others (mode {:04o})", p.mode)
        } else if !p.is_dir && p.mode & 0o020 != 0 {
            format!("it is writable by its group (mode {:04o})", p.mode)
        } else if acl_lets_others_write(&p.acl)
            .map_err(|e| format!("cannot check the ACL of {}: {e}", p.path.display()))?
        {
            "its ACL gives a named user or group write access".to_string()
        } else {
            continue;
        };
        return Err(format!(
            "refusing to run {} as root: {} can be changed by other users: {reason}",
            exe.display(),
            p.path.display()
        ));
    }
    Ok(())
}

// Waits until stdin has no writer left or stdout has no reader left. Polling
// with no requested events reports only these conditions, so no data on
// stdin is consumed.
// Not unit tested: waits for a real ssh session to end, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn wait_for_hangup() {
    let mut fds = [
        libc::pollfd {
            fd: 0,
            events: 0,
            revents: 0,
        },
        libc::pollfd {
            fd: 1,
            events: 0,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: fds is a valid array of pollfd.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if r > 0 {
            return;
        }
        if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::path::Path;

    const USER: u32 = 1000;

    fn no_acl() -> io::Result<Vec<u8>> {
        Err(io::Error::from_raw_os_error(libc::ENODATA))
    }

    // The bytes of an access ACL (linux/posix_acl_xattr.h) for mode 0777, with entries for a named user or group: tag and
    // permissions.
    fn acl(named: &[(u16, u16)]) -> Vec<u8> {
        let mut b = 2u32.to_le_bytes().to_vec();
        let mut entry = |tag: u16, perm: u16, id: u32| {
            b.extend(tag.to_le_bytes());
            b.extend(perm.to_le_bytes());
            b.extend(id.to_le_bytes());
        };
        entry(0x01, 7, u32::MAX);
        for &(tag, perm) in named {
            entry(tag, perm, 4242);
        }
        entry(0x04, 7, u32::MAX);
        entry(0x10, 7, u32::MAX);
        entry(0x20, 7, u32::MAX);
        b
    }

    // The chain of /usr/local/bin/parity-collect with the given owner and mode of
    // the binary and of the directory it is in.
    fn chain(file: (u32, u32), dir: (u32, u32)) -> Vec<PathInfo> {
        let info = |path: &str, (uid, mode): (u32, u32), is_dir| PathInfo {
            path: path.into(),
            uid,
            mode,
            is_dir,
            acl: no_acl(),
        };
        vec![
            info("/usr/local/bin/parity-collect", file, false),
            info("/usr/local/bin", dir, true),
            info("/usr/local", (0, 0o755), true),
            info("/usr", (0, 0o755), true),
            info("/", (0, 0o755), true),
        ]
    }

    fn check(file: (u32, u32), dir: (u32, u32)) -> Result<(), String> {
        check_chain(
            Path::new("/usr/local/bin/parity-collect"),
            &chain(file, dir),
        )
    }

    #[test]
    fn line() {
        assert_eq!(
            hold_line(42, b"/usr/bin/x"),
            format!(
                "PARITY-HOLD {} {} {} 42 2f7573722f62696e2f78\n",
                PROTOCOL.major,
                PROTOCOL.minor,
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn owners() {
        assert!(check((0, 0o755), (0, 0o755)).is_ok());
        // Not even the SSH user's: the owner of the binary can change it, and the owner of a directory above it can put another binary in its place.
        let e = check((USER, 0o755), (0, 0o755)).unwrap_err();
        assert!(
            e.contains(
                "/usr/local/bin/parity-collect can be changed by other users: it does not belong to root"
            ),
            "{e}"
        );
        assert!(!e.contains("1000"), "names no UID: {e}");
        let e = check((0, 0o755), (USER, 0o755)).unwrap_err();
        assert!(
            e.ends_with("/usr/local/bin can be changed by other users: it does not belong to root"),
            "{e}"
        );
        let e = check((1001, 0o755), (0, 0o755)).unwrap_err();
        assert!(e.ends_with("it does not belong to root"), "{e}");
        assert!(!e.contains("1001"), "names no UID: {e}");
    }

    #[test]
    fn modes() {
        // Group write on a directory: Debian's /usr/local/bin is root:staff 2775.
        assert!(check((0, 0o755), (0, 0o2775)).is_ok());
        // Group write on the binary. With an ACL, the group bits show its mask.
        let e = check((0, 0o775), (0, 0o755)).unwrap_err();
        assert!(
            e.contains(
                "/usr/local/bin/parity-collect can be changed by other users: it is writable by its group (mode 0775)"
            ),
            "{e}"
        );
        // Writable by others.
        assert!(check((0, 0o757), (0, 0o755)).is_err());
        let e = check((0, 0o755), (0, 0o777)).unwrap_err();
        assert!(
            e.contains(
                "/usr/local/bin can be changed by other users: it is writable by others (mode 0777)"
            ),
            "{e}"
        );
        // A sticky directory protects its entries, a sticky file nothing.
        assert!(check((0, 0o755), (0, 0o1777)).is_ok());
        assert!(check((0, 0o1757), (0, 0o755)).is_err());
    }

    #[test]
    fn whole_chain_is_checked() {
        let mut c = chain((0, 0o755), (0, 0o755));
        c[4].mode = 0o777;
        let e = check_chain(Path::new("/usr/local/bin/parity-collect"), &c).unwrap_err();
        assert!(e.contains(": / can be changed"), "{e}");
    }

    #[test]
    fn acls() {
        // As `getfattr -e hex` shows it after `setfacl -m u:65534:rwx,g:65534:r-x` on a file of mode 0755.
        let hex = "0200000001000700ffffffff02000700feff000004000500ffffffff08000500feff000010000700ffffffff20000500ffffffff";
        let set = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
            .collect::<Result<Vec<u8>, _>>()
            .unwrap();
        assert_eq!(acl_lets_others_write(&Ok(set)), Ok(true));
        let named = |entries: &[(u16, u16)]| acl_lets_others_write(&Ok(acl(entries)));
        // Only the owner, the owning group, the mask and others.
        assert_eq!(named(&[]), Ok(false));
        assert_eq!(
            acl_lets_others_write(&Ok(2u32.to_le_bytes().to_vec())),
            Ok(false)
        );
        assert_eq!(named(&[(0x02, 2)]), Ok(true));
        assert_eq!(named(&[(0x08, 7)]), Ok(true));
        assert_eq!(named(&[(0x02, 5), (0x08, 4)]), Ok(false));
        assert_eq!(named(&[(0x02, 5), (0x08, 6)]), Ok(true));
        // A tag that is not a named user or group.
        assert_eq!(named(&[(0x40, 7)]), Ok(false));
    }

    #[test]
    fn acl_errors() {
        let errno = |e| acl_lets_others_write(&Err(io::Error::from_raw_os_error(e)));
        // No ACL, or a file system without POSIX ACLs.
        assert_eq!(errno(libc::ENODATA), Ok(false));
        assert_eq!(errno(libc::ENOTSUP), Ok(false));
        assert_eq!(errno(libc::EOPNOTSUPP), Ok(false));
        assert!(errno(libc::EACCES).is_err());
        assert!(errno(libc::ERANGE).is_err());
        let malformed = |b: &[u8]| acl_lets_others_write(&Ok(b.to_vec())).is_err();
        assert!(malformed(&[]));
        assert!(malformed(&[2, 0, 0]));
        let good = acl(&[]);
        assert!(!malformed(&good));
        // Another version, an entry cut short, a byte too many.
        assert!(malformed(&[&[1, 0, 0, 0], &good[4..]].concat()));
        assert!(malformed(&good[..good.len() - 1]));
        assert!(malformed(&[&good[..], &[0]].concat()));
    }

    #[test]
    fn chain_with_acls() {
        let path = Path::new("/usr/local/bin/parity-collect");
        // A named group with write access to the directory, while group write on it passes.
        let mut c = chain((0, 0o755), (0, 0o2775));
        c[1].acl = Ok(acl(&[(0x08, 7)]));
        let e = check_chain(path, &c).unwrap_err();
        assert!(
            e.ends_with(
                "/usr/local/bin can be changed by other users: its ACL gives a named user or group write access"
            ),
            "{e}"
        );
        assert!(!e.contains("4242"), "names no GID: {e}");
        // A named user who may only read passes.
        c[1].acl = Ok(acl(&[]));
        c[0].acl = Ok(acl(&[(0x02, 4)]));
        assert!(check_chain(path, &c).is_ok());
        // An ACL that cannot be read refuses.
        c[3].acl = Err(io::Error::from_raw_os_error(libc::EACCES));
        let e = check_chain(path, &c).unwrap_err();
        assert!(e.starts_with("cannot check the ACL of /usr: "), "{e}");
        c[3].acl = Ok(vec![2, 0, 0, 0, 1]);
        let e = check_chain(path, &c).unwrap_err();
        assert_eq!(e, "cannot check the ACL of /usr: unknown format");
    }
}
