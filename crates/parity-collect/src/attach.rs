//! Attaches collect mode to the session of `parity-collect hold`:
//! `docs/collect-mode.md`, Attaching.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

use crate::sys;

pub(crate) fn valid_nonce(n: &str) -> bool {
    (16..=64).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_alphanumeric())
}

// Identity of the holder process from `/proc/<pid>/status`.
// Not unit tested: needs root and the holder process, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn holder_ids(pid: u32) -> Result<(u32, u32), String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .map_err(|e| format!("holder process {pid} not found: {e}"))?;
    parse_ids(&status).ok_or_else(|| format!("holder process {pid} has mixed UIDs or GIDs"))
}

// Returns the UID and GID if real, effective, saved and file system IDs are
// all the same.
fn parse_ids(status: &str) -> Option<(u32, u32)> {
    let ids = |key: &str| -> Option<u32> {
        let line = status.lines().find(|l| l.starts_with(key))?;
        let v: Vec<u32> = line[key.len()..]
            .split_whitespace()
            .map(|x| x.parse().ok())
            .collect::<Option<_>>()?;
        (v.len() == 4 && v.iter().all(|&x| x == v[0])).then(|| v[0])
    };
    Some((ids("Uid:")?, ids("Gid:")?))
}

// Not unit tested: needs root and the holder process, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn check_cmdline(pid: u32, nonce: &str) -> Result<(), String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline"))
        .map_err(|e| format!("holder process {pid} not found: {e}"))?;
    if cmdline_matches(&raw, nonce) {
        Ok(())
    } else {
        Err(format!(
            "process {pid} is not the Parity holder of this run"
        ))
    }
}

fn cmdline_matches(raw: &[u8], nonce: &str) -> bool {
    let args: Vec<&[u8]> = raw
        .strip_suffix(b"\0")
        .unwrap_or(raw)
        .split(|&b| b == 0)
        .collect();
    args.len() == 3 && args[1] == b"hold" && args[2] == nonce.as_bytes()
}

// UID of the user who escalated: `SUDO_UID` from sudo, otherwise the owner
// of the terminal (set by sshd to the login user), which covers su.
// Not unit tested: needs root and the holder process, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn invoking_uid() -> Result<u32, String> {
    if let Some(uid) = std::env::var("SUDO_UID").ok().and_then(|v| v.parse().ok()) {
        return Ok(uid);
    }
    // SAFETY: isatty has no preconditions.
    if unsafe { libc::isatty(0) } == 1 {
        let st = sys::fstat(0).map_err(|e| format!("cannot stat the terminal: {e}"))?;
        return Ok(st.st_uid);
    }
    Err("cannot tell which user escalated (no SUDO_UID and no terminal)".into())
}

struct Ids {
    uid: u32,
    gid: u32,
}

// As the holder's user, real and effective IDs: root may lack
// `CAP_SYS_PTRACE`, and before Linux 4.5 `/proc/<pid>/fd` checks the real
// IDs.
// Not unit tested: needs root and the holder process, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn open_as(ids: &Ids, pid: u32) -> Result<[OwnedFd; 3], String> {
    // SAFETY: a plain system call.
    if unsafe { libc::setresgid(ids.gid, ids.gid, 0) } != 0 {
        return Err(format!("setresgid: {}", io::Error::last_os_error()));
    }
    // SAFETY: a plain system call.
    if unsafe { libc::setresuid(ids.uid, ids.uid, 0) } != 0 {
        let e = io::Error::last_os_error();
        // SAFETY: a plain system call; we are root, so switching back
        // succeeds.
        if unsafe { libc::setresgid(0, 0, 0) } != 0 {
            exit_now(1);
        }
        return Err(format!("setresuid: {e}"));
    }
    let open = |n: u32, flags: libc::c_int| {
        let p = sys::cstring(format!("/proc/{pid}/fd/{n}").as_bytes()).expect("no NUL");
        sys::open(&p, flags | libc::O_CLOEXEC | libc::O_NOCTTY)
            .map_err(|e| format!("cannot open fd {n} of the holder: {e}"))
    };
    let fds = (|| {
        Ok([
            open(0, libc::O_RDONLY)?,
            open(1, libc::O_WRONLY)?,
            open(2, libc::O_WRONLY)?,
        ])
    })();
    // Never carry on with mixed credentials.
    // SAFETY: switching back to root, which the saved UID allows.
    if unsafe { libc::setresuid(0, 0, 0) } != 0 {
        exit_now(1);
    }
    // SAFETY: as above, now as root.
    if unsafe { libc::setresgid(0, 0, 0) } != 0 {
        exit_now(1);
    }
    fds
}

// Ends the process at once, without unwinding or running destructors.
fn exit_now(code: libc::c_int) -> ! {
    // SAFETY: _exit has no preconditions.
    unsafe { libc::_exit(code) }
}

// Attaches to the holder and makes its descriptors stdin, stdout and
// stderr of a detached child. Returns in the child; the parent exits, which
// ends sudo or su and the terminal session.
// Not unit tested: needs root and the holder process, e2e tests.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn attach(args: &[OsString]) -> Result<(), String> {
    let (pid, nonce) = match args {
        [pid, nonce] => (pid.to_str(), nonce.to_str()),
        _ => return Err("usage: parity-collect attach <pid> <nonce>".into()),
    };
    let pid: u32 = pid
        .and_then(|p| p.parse().ok())
        .filter(|&p| p > 1)
        .ok_or("invalid holder pid")?;
    let nonce = nonce.filter(|n| valid_nonce(n)).ok_or("invalid nonce")?;

    let expected = invoking_uid()?;
    let check = || -> Result<Ids, String> {
        let (uid, gid) = holder_ids(pid)?;
        if uid != expected {
            return Err(format!(
                "holder process {pid} belongs to another user than the one who escalated"
            ));
        }
        check_cmdline(pid, nonce)?;
        Ok(Ids { uid, gid })
    };
    let ids = check()?;
    let fds = open_as(&ids, pid)?;
    for fd in &fds {
        let st = sys::fstat(fd.as_raw_fd()).map_err(|e| e.to_string())?;
        if sys::file_kind(st.st_mode) != parity_proto::FileKind::Fifo {
            return Err("the holder's descriptors are not pipes".into());
        }
    }
    // The holder must still be the same process now that the files are open.
    check()?;

    // Standard daemon steps. SIGHUP is ignored before the fork so the hangup
    // of the terminal session cannot reach the child before it has its own
    // session.
    // SAFETY: SIG_IGN installs no handler.
    unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    // SAFETY: single-threaded at this point, so the child can carry on.
    match unsafe { libc::fork() } {
        -1 => return Err(format!("fork: {}", io::Error::last_os_error())),
        0 => {}
        _ => exit_now(0),
    }
    // SAFETY: a plain system call.
    unsafe { libc::setsid() };
    for (fd, target) in fds.iter().zip([0, 1, 2]) {
        // SAFETY: both are descriptors of this process.
        if unsafe { libc::dup2(fd.as_raw_fd(), target) } == -1 {
            exit_now(1);
        }
    }
    drop(fds);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce() {
        assert!(valid_nonce("abcdefghijklmnop"));
        assert!(!valid_nonce("short"));
        assert!(!valid_nonce("abcdefghijklmnop;rm"));
        assert!(!valid_nonce(&"a".repeat(65)));
    }

    #[test]
    fn ids() {
        let s = "Name:\tparity\nUid:\t1000\t1000\t1000\t1000\nGid:\t100\t100\t100\t100\n";
        assert_eq!(parse_ids(s), Some((1000, 100)));
        let s = "Uid:\t1000\t0\t1000\t1000\nGid:\t100\t100\t100\t100\n";
        assert_eq!(parse_ids(s), None);
        assert_eq!(parse_ids("Uid:\t1\t1\t1\t1\n"), None);
    }

    // A different nonce in every run, not for security.
    fn test_nonce() -> String {
        use std::hash::{BuildHasher, RandomState};
        format!("{:016x}", RandomState::new().hash_one(0u8))
    }

    #[test]
    fn cmdline() {
        let test_nonce = test_nonce();
        assert!(valid_nonce(&test_nonce));
        let cmdline = |s: &str| s.replace(' ', "\0") + "\0";
        assert!(cmdline_matches(
            cmdline(&format!("/usr/bin/parity-collect hold {test_nonce}")).as_bytes(),
            &test_nonce
        ));
        assert!(!cmdline_matches(
            cmdline("/usr/bin/parity-collect hold other").as_bytes(),
            &test_nonce
        ));
        assert!(!cmdline_matches(
            cmdline(&format!("sleep {test_nonce}")).as_bytes(),
            &test_nonce
        ));
        assert!(!cmdline_matches(
            cmdline(&format!("x hold {test_nonce} extra")).as_bytes(),
            &test_nonce
        ));
    }
}
