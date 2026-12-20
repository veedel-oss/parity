//! The session that lists the packages of a target as the SSH user: `docs/architecture.md`, Packages.

use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::process::Stdio;

use crate::client::Stop;
use crate::error::{Error, Result, bail};
use crate::packages::{Package, parse_list, start_line};
use crate::ssh::{
    SILENCE_STEPS, Ssh, SshArgs, StderrForward, further_args, hostname, once_more_if_refused,
    plain_args, random_token, session_refused, sh_quote, silence_limit, spawn, ssh_failed,
    validate_target,
};
use crate::watched::Watched;

const LIST_PACKAGES: &str = include_str!("list_packages.sh");

// For the text before the start line, and for the list.
const MAX_LIST: usize = 8 << 20;

fn list_command(nonce: &str) -> String {
    format!(
        "sh -c {} parity {}",
        sh_quote(LIST_PACKAGES),
        sh_quote(nonce)
    )
}

// Skips what is before the line START and that line. False if it does not come within MAX bytes.
fn skip_to_start(out: &mut impl BufRead, start: &str, max: usize) -> io::Result<bool> {
    for line in out.take(max as u64).split(b'\n') {
        if line? == start.as_bytes() {
            return Ok(true);
        }
    }
    Ok(false)
}

// The list after the line START, up to its end line or the end of the output. None if it is larger than MAX.
fn read_list(out: &mut impl BufRead, start: &str, max: usize) -> io::Result<Option<Vec<u8>>> {
    let end = format!("{start} ");
    let mut out = out.take(max as u64 + 1);
    let mut list = Vec::new();
    loop {
        let line = list.len();
        if out.read_until(b'\n', &mut list)? == 0 {
            break;
        }
        if list[line..].starts_with(end.as_bytes()) {
            break;
        }
    }
    Ok((list.len() <= max).then_some(list))
}

// The error for a session that ended with CODE, None if a signal killed it, without the start line.
fn no_start(hostname: &str, code: Option<i32>) -> Error {
    if code == Some(255) {
        return ssh_failed(hostname);
    }
    Error(format!(
        "{hostname} did not run the command that lists its packages: the SSH key, sshd or the user's shell there allows only other commands. \
         'parity compare targets --become none --check filesystem' works with a key that only runs parity-collect"
    ))
}

fn read_error(hostname: &str, e: &io::Error) -> Error {
    match e.kind() {
        ErrorKind::TimedOut => Error(format!(
            "no answer from {hostname} for {SILENCE_STEPS} minutes: the connection is dead, or dpkg-query hangs there"
        )),
        _ => Error(format!("cannot read from {hostname}: {e}")),
    }
}

// Whether the script of a session runs.
#[derive(Debug, Clone, Copy)]
enum Start {
    Runs,
    // The session ended before, with this exit code of ssh, None if ssh did not end by itself.
    Ended { code: Option<i32>, refused: bool },
}

// A session that runs list_packages.sh on a target.
#[derive(Debug)]
pub(crate) struct PackageQuery {
    pub hostname: String,
    pub ssh: Ssh,
    stdout: BufReader<Watched>,
    stderr: StderrForward,
    nonce: String,
}

// Not unit tested: talks to a real ssh process, e2e tests.
#[cfg_attr(test, mutants::skip)]
impl PackageQuery {
    // Over a connection of its own. Returns when the script runs, so after a password prompt of ssh (if any).
    pub(crate) fn open(target: &str, opts: &SshArgs) -> Result<Self> {
        validate_target(target)?;
        let nonce = random_token(32)?;
        let args = plain_args(opts, target, &list_command(&nonce));
        let mut q = Self::start(target, args, nonce)?;
        let start = q.wait_for_start()?;
        q.limit_silence();
        q.started(start)
    }

    // Over the open connection of the control socket CTL.
    pub(crate) fn over(ctl: &OsStr, target: &str, opts: &SshArgs) -> Result<Self> {
        let (q, start) = once_more_if_refused(
            || {
                let nonce = random_token(32)?;
                let args = further_args(opts, ctl, "-T", target, &list_command(&nonce));
                let mut q = Self::start(target, args, nonce)?;
                q.limit_silence();
                let start = q.wait_for_start()?;
                Ok((q, start))
            },
            |(_, start)| matches!(start, Start::Ended { refused: true, .. }),
        )?;
        q.started(start)
    }

    fn started(self, start: Start) -> Result<Self> {
        match start {
            Start::Runs => Ok(self),
            Start::Ended { code, .. } => Err(no_start(&self.hostname, code)),
        }
    }

    fn start(target: &str, args: Vec<OsString>, nonce: String) -> Result<Self> {
        let hostname = hostname(target);
        let mut child = spawn(&hostname, args, Stdio::null())?;
        let stdout = BufReader::new(Watched::new(child.stdout.take().expect("piped")));
        let stderr =
            StderrForward::start(&hostname, child.stderr.take().expect("piped"), io::stderr());
        Ok(PackageQuery {
            hostname,
            ssh: Ssh::new(child),
            stdout,
            stderr,
            nonce,
        })
    }

    fn limit_silence(&mut self) {
        let limit = silence_limit(&self.hostname);
        self.stdout.get_mut().set_limit(limit);
    }

    fn wait_for_start(&mut self) -> Result<Start> {
        match skip_to_start(&mut self.stdout, &start_line(&self.nonce), MAX_LIST) {
            Ok(true) => Ok(Start::Runs),
            Ok(false) => {
                let status = self.ssh.end(&self.hostname, &mut self.stderr);
                Ok(Start::Ended {
                    code: status.and_then(|s| s.code()),
                    refused: session_refused(status, &self.stderr),
                })
            }
            Err(e) => Err(read_error(&self.hostname, &e)),
        }
    }

    // None if the target has no dpkg packages.
    pub(crate) fn read(&mut self) -> Result<Option<Vec<Package>>> {
        let start = start_line(&self.nonce);
        let Some(list) = read_list(&mut self.stdout, &start, MAX_LIST)
            .map_err(|e| read_error(&self.hostname, &e))?
        else {
            bail!(
                "cannot list the packages on {}: the list is larger than {} MiB",
                self.hostname,
                MAX_LIST >> 20
            )
        };
        let code = self.end();
        parse_list(&list, &start).map_err(|reason| {
            if code == Some(255) {
                return ssh_failed(&self.hostname);
            }
            Error(format!(
                "cannot list the packages on {}: {reason}",
                self.hostname
            ))
        })
    }

    // The exit code of ssh, None if it did not end by itself. What it wrote to stderr is shown then.
    fn end(&mut self) -> Option<i32> {
        self.ssh.end(&self.hostname, &mut self.stderr)?.code()
    }
}

// Not unit tested: ends a real ssh process, e2e tests.
#[cfg_attr(test, mutants::skip)]
impl Stop for PackageQuery {
    fn stopper(&self) -> Box<dyn FnOnce() + Send> {
        self.ssh.stopper()
    }
}

// Not unit tested: ends a real ssh process, e2e tests.
#[cfg_attr(test, mutants::skip)]
impl Drop for PackageQuery {
    fn drop(&mut self) {
        self.ssh.kill();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::packages::test_nonce;

    fn test_start() -> String {
        start_line(&test_nonce())
    }

    #[test]
    fn command_runs_the_script() {
        let script = sh_quote(LIST_PACKAGES);
        assert!(script.starts_with("'# shellcheck shell=sh"), "{script}");
        let test_nonce = test_nonce();
        assert_eq!(
            list_command(&test_nonce),
            format!("sh -c {script} parity {test_nonce}")
        );
    }

    #[test]
    fn skips_text_before_the_start_line() {
        let start = test_start();
        let mut out = Cursor::new(format!("Welcome\nno break\n{start}\nbash\n"));
        assert!(skip_to_start(&mut out, &start, 100).unwrap());
        let mut left = String::new();
        out.read_to_string(&mut left).unwrap();
        assert_eq!(left, "bash\n");
    }

    #[test]
    fn output_without_the_start_line() {
        let [start, other] = [(); 2].map(|()| test_start());
        for out in [
            "",
            "Welcome\n",
            &format!("{other}\n"),
            &format!("x{start}\n"),
            &format!("{start} 0\n"),
        ] {
            let found = skip_to_start(&mut Cursor::new(out), &start, 100).unwrap();
            assert!(!found, "{out:?}");
        }
    }

    #[test]
    fn endless_text_before_the_start_line() {
        let start = test_start();
        let text = format!("12345\n{start}\n");
        let found = |max| skip_to_start(&mut Cursor::new(&text), &start, max).unwrap();
        assert!(found(text.len() - 1));
        assert!(!found(text.len() - 2));
    }

    // The session can stay open after the list, so nothing after it is read.
    #[test]
    fn reads_up_to_the_end_line() {
        let start = test_start();
        let list = format!("bash\n{start} 0\n");
        let mut out = Cursor::new(format!("{list}more\n"));
        assert_eq!(
            read_list(&mut out, &start, 100).unwrap().unwrap(),
            list.as_bytes()
        );
        assert_eq!(out.position(), list.len() as u64);
        let cut = "bash\nda";
        assert_eq!(
            read_list(&mut Cursor::new(cut), &start, 100)
                .unwrap()
                .unwrap(),
            cut.as_bytes()
        );
    }

    #[test]
    fn list_up_to_its_limit() {
        assert_eq!(MAX_LIST, 8 * 1024 * 1024);
        let start = test_start();
        let list = format!("bash\n{start} 0\n");
        let read = |max| read_list(&mut Cursor::new(&list), &start, max).unwrap();
        assert_eq!(read(list.len()).unwrap(), list.as_bytes());
        assert_eq!(read(list.len() - 1), None);
        // Nor one line without an end.
        assert_eq!(
            read_list(&mut BufReader::new(io::repeat(b'x')), &start, 10).unwrap(),
            None
        );
    }

    #[test]
    fn errors() {
        assert_eq!(
            no_start("a", Some(255)).0,
            "ssh to a failed (exit status 255); see ssh's message above"
        );
        let refused = "a did not run the command that lists its packages: the SSH key, sshd or the user's shell there allows only other commands. \
                       'parity compare targets --become none --check filesystem' works with a key that only runs parity-collect";
        for code in [Some(0), Some(1), None] {
            assert_eq!(no_start("a", code).0, refused);
        }
        assert_eq!(
            read_error("a", &ErrorKind::TimedOut.into()).0,
            "no answer from a for 10 minutes: the connection is dead, or dpkg-query hangs there"
        );
        assert_eq!(
            read_error("a", &ErrorKind::BrokenPipe.into()).0,
            "cannot read from a: broken pipe"
        );
    }
}
