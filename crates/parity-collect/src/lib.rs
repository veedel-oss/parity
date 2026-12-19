//! Collect mode: runs as root on the target, reads requests from stdin,
//! answers on stdout, logs to stderr and exits. Read-only (AGENTS.md).

// docs/maintaining.md, Lints.
#![deny(
    clippy::exit,
    clippy::multiple_unsafe_ops_per_block,
    clippy::print_stdout,
    clippy::unwrap_used
)]

use std::ffi::OsString;
use std::io::{BufReader, BufWriter, Write};
use std::os::fd::{AsFd, OwnedFd};

mod attach;
mod fs;
mod hold;
mod output;
mod path;
mod sensitive;
pub mod session;
mod sys;
mod walk;

// Takes the effective UID, so tests can check both outcomes. Messages name
// no UID: output gets passed on, and CodeQL counts UIDs as account data.
fn require_root(euid: u32) -> Result<(), String> {
    if euid == 0 {
        Ok(())
    } else {
        Err("must run as root (effective UID 0); the parity CLI starts it with sudo or su".into())
    }
}

// The internal command line: docs/architecture.md, Components.
#[derive(Debug, PartialEq, Eq)]
enum Command<'a> {
    Collect,
    Attach(&'a [OsString]),
    Hold(&'a [OsString]),
    Version,
    Unknown,
}

fn command(args: &[OsString]) -> Command<'_> {
    let Some((first, rest)) = args.split_first() else {
        return Command::Collect;
    };
    match first.to_str() {
        Some("attach") => Command::Attach(rest),
        Some("hold") => Command::Hold(rest),
        Some("--version") if rest.is_empty() => Command::Version,
        _ => Command::Unknown,
    }
}

fn version_line() -> String {
    format!("parity-collect {}\n", env!("CARGO_PKG_VERSION"))
}

// Not unit tested: the exit code of a real process, e2e tests; commands::collector_unknown_argument checks exit 2.
#[cfg_attr(test, mutants::skip)]
pub fn main(args: &[OsString]) -> u8 {
    let attach = match command(args) {
        Command::Hold(rest) => return hold::main(rest),
        Command::Version => return u8::from(write_stdout(&version_line()).is_err()),
        Command::Unknown => {
            let _ = writeln!(
                std::io::stderr(),
                "parity-collect: started by the parity CLI over SSH, not meant to be run by hand"
            );
            return 2;
        }
        Command::Collect => None,
        Command::Attach(rest) => Some(rest),
    };
    match guard(sys::euid(), hold::check_own_binary)
        .and_then(|()| collect(attach).map_err(|e| (1, e)))
    {
        Ok(()) => 0,
        Err((code, e)) => {
            let _ = writeln!(std::io::stderr(), "parity-collect: {e}");
            code
        }
    }
}

// Not unit tested: writes to the real stdout, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn write_stdout(line: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(line.as_bytes())?;
    out.flush()
}

// What runs before collect mode or attach, with the exit code of a refusal: 3 for the binary, as in the holder.
fn guard(euid: u32, check_binary: impl FnOnce() -> Result<(), String>) -> Result<(), (u8, String)> {
    require_root(euid).map_err(|e| (1, e))?;
    check_binary().map_err(|e| (3, e))
}

// Not unit tested: serves the real stdin and stdout, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn collect(attach: Option<&[OsString]>) -> Result<(), String> {
    if let Some(args) = attach {
        attach::attach(args)?;
    }
    sys::raise_fd_limit();
    let dup = |fd: std::os::fd::BorrowedFd<'_>| -> Result<OwnedFd, String> {
        fd.try_clone_to_owned().map_err(|e| e.to_string())
    };
    let stdin = dup(std::io::stdin().as_fd())?;
    let stdout = dup(std::io::stdout().as_fd())?;
    let mut input = BufReader::new(std::fs::File::from(stdin));
    let mut output = BufWriter::new(std::fs::File::from(stdout));
    session::run(&mut input, &mut output, &session::Config::target()).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_check() {
        assert!(require_root(0).is_ok());
        let e = require_root(1000).unwrap_err();
        assert!(e.contains("must run as root"), "{e}");
        assert!(!e.contains("1000"), "names no UID: {e}");
    }

    #[test]
    fn refuses_without_root_before_the_binary() {
        let (code, e) = guard(1000, || panic!("checked the binary without root")).unwrap_err();
        assert_eq!(code, 1);
        assert!(e.contains("must run as root"), "{e}");
    }

    #[test]
    fn refuses_an_unsafe_binary() {
        assert_eq!(guard(0, || Err("unsafe".into())), Err((3, "unsafe".into())));
        assert_eq!(guard(0, || Ok(())), Ok(()));
    }

    #[test]
    fn commands() {
        let args = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(command(&[]), Command::Collect);
        let a = args(&["attach", "42", "nonce"]);
        assert_eq!(command(&a), Command::Attach(&a[1..]));
        let a = args(&["hold", "nonce"]);
        assert_eq!(command(&a), Command::Hold(&a[1..]));
        assert_eq!(command(&args(&["--version"])), Command::Version);
        for a in [
            &["--version", "x"][..],
            &["collect"],
            &["--attach", "42", "nonce"],
            &["--help"],
        ] {
            assert_eq!(command(&args(a)), Command::Unknown, "{a:?}");
        }
    }

    // docs/decisions.md, Versions and releases.
    #[test]
    fn major_version_is_the_protocols() {
        assert_eq!(
            env!("CARGO_PKG_VERSION_MAJOR"),
            parity_proto::PROTOCOL.major.to_string()
        );
    }

    #[test]
    fn version() {
        assert_eq!(
            version_line(),
            format!("parity-collect {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
}
