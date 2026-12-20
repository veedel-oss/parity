//! Runs the system `ssh` and starts collect mode on the target, with sudo or
//! su: `docs/architecture.md`, Connection model.

use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use parity_proto::{
    Hello, Holder, MAX_FRAME, PROTOCOL, Protocol, Request, Response, parse_hold_line, read_frame,
    write_frame,
};
use rand::distr::Alphanumeric;
use rand::rngs::{StdRng, SysRng};
use rand::{RngExt, SeedableRng};

use crate::client::{Client, SignsOfLife};
use crate::error::{Error, Result, bail};
use crate::files::show;
use crate::packages::Package;
use crate::query::PackageQuery;
use crate::watched::{Limit, Watched};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Become {
    /// sudo, asking for the SSH user's password if sudo needs one
    Sudo,
    /// su, asking for root's password
    Su,
    /// No escalation, the SSH user is root
    None,
}

impl Become {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Become::Sudo => "sudo",
            Become::Su => "su",
            Become::None => "none",
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct ConnArgs {
    /// How to become root on the targets
    #[arg(long = "become", value_enum, default_value = "sudo")]
    pub become_: Become,
    /// Path of parity-collect on the targets, or a command name looked up in the SSH user's PATH
    #[arg(long, value_name = "PATH", default_value = "parity-collect")]
    pub parity_collect_path: String,
    #[command(flatten)]
    pub ssh: SshArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct SshArgs {
    /// ssh configuration file (passed to ssh as -F)
    #[arg(long, value_name = "FILE")]
    pub ssh_config: Option<PathBuf>,
    /// ssh option (passed to ssh as -o), may be repeated
    #[arg(long = "ssh-option", value_name = "OPTION")]
    pub ssh_options: Vec<String>,
}

// One starting with `-` could be read as an ssh option. That rejects no real target: no valid user name (POSIX) or host name
// (RFC 1123) starts with `-`, and OpenSSH refuses both too, even after `--`.
pub(crate) fn validate_target(t: &str) -> Result<()> {
    if t.is_empty() {
        bail!("empty target");
    }
    let name = hostname(t);
    let note = if name == t {
        ""
    } else {
        " (user name not shown)"
    };
    if t.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("invalid target {name:?}{note}: contains whitespace or control characters");
    }
    if t.starts_with('-') {
        bail!("invalid target '{name}'{note}: a target must not start with '-'");
    }
    Ok(())
}

// The target as reports and messages show it: without the user name, which
// is the operator's login, not part of the target. See docs/decisions.md.
pub(crate) fn hostname(target: &str) -> String {
    let (scheme, rest) = match target.strip_prefix("ssh://") {
        Some(r) => ("ssh://", r),
        None => ("", target),
    };
    let host = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    format!("{scheme}{host}")
}

fn validate_parity_collect_path(p: &str) -> Result<()> {
    if p.is_empty() || p.starts_with('-') || p.chars().any(char::is_control) {
        bail!("invalid --parity-collect-path {p:?}");
    }
    Ok(())
}

// Quotes a word for a POSIX shell, the remote login shell runs the command. Without `=`, so a first word is never an assignment.
pub(crate) fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+:,@".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

// The CLI's own check of parity-collect in the target's shell, before the binary runs: docs/collect-mode.md, The binary run as root.
const CHECK_BINARY: &str = include_str!("check_binary.sh");

// Checks parity-collect at PATH on the target, then runs it there with ARGS.
pub(crate) fn run_command(path: &str, args: &[&str]) -> String {
    let mut c = format!(
        "sh -c {} parity run {}",
        sh_quote(CHECK_BINARY),
        sh_quote(path)
    );
    for a in args {
        c.push(' ');
        c.push_str(&sh_quote(a));
    }
    c
}

// Only checks the binary at EXE, the one the holder reports, before the escalation session runs it as root.
pub(crate) fn check_command(exe: &str) -> String {
    format!(
        "sh -c {} parity check {}",
        sh_quote(CHECK_BINARY),
        sh_quote(exe)
    )
}

// Builds the ssh command line. Options always come before `--`, the target
// right after it, so the target can never be read as an option.
fn ssh_args(opts: &SshArgs, extra: &[&OsStr], target: &str, remote: &str) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    if let Some(f) = &opts.ssh_config {
        a.push("-F".into());
        a.push(f.into());
    }
    for o in &opts.ssh_options {
        a.push("-o".into());
        a.push(o.into());
    }
    a.extend(extra.iter().map(|x| x.to_os_string()));
    a.push("--".into());
    a.push(target.into());
    a.push(remote.into());
    a
}

// A connection for one session. As a shared master, its ssh would carry other sessions of the user, and they would end with it.
pub(crate) fn plain_args(opts: &SshArgs, target: &str, remote: &str) -> Vec<OsString> {
    let extra = ["-T", "-o", "ControlMaster=no"].map(OsStr::new);
    ssh_args(opts, &extra, target, remote)
}

// Options before those of the user, since ssh takes the first value.
fn own_first(own: &[&OsStr], opts: &SshArgs, target: &str, remote: &str) -> Vec<OsString> {
    let mut a: Vec<OsString> = own.iter().map(|x| x.to_os_string()).collect();
    a.extend(ssh_args(opts, &[], target, remote));
    a
}

// A connection that carries further sessions over the control socket CTL, and ends with its ssh.
fn master_args(opts: &SshArgs, ctl: &OsStr, target: &str, remote: &str) -> Vec<OsString> {
    let own = [
        OsStr::new("-T"),
        OsStr::new("-M"),
        OsStr::new("-S"),
        ctl,
        OsStr::new("-o"),
        OsStr::new("ControlPersist=no"),
    ];
    own_first(&own, opts, target, remote)
}

// A further session over the connection of CTL, with or without a terminal (TTY is -tt or -T). With another ControlMaster, ssh would not use the
// connection. If it cannot carry the session, ssh fails instead of logging in again: nothing would end that login with the connection, and its
// prompt could wait without a limit.
pub(crate) fn further_args(
    opts: &SshArgs,
    ctl: &OsStr,
    tty: &str,
    target: &str,
    remote: &str,
) -> Vec<OsString> {
    let own = [
        OsStr::new("-o"),
        OsStr::new("ProxyCommand=false"),
        OsStr::new(tty),
        OsStr::new("-S"),
        ctl,
        OsStr::new("-o"),
        OsStr::new("ControlMaster=no"),
    ];
    own_first(&own, opts, target, remote)
}

// What ssh says when sshd refuses a further session (mux.c of OpenSSH).
const REFUSED: &str = "Session open refused by peer";

// Whether sshd refused a further session, so that its command did not run: ssh's own exit code with that message on its stderr. The exit code
// alone also comes after the command, for example when a signal ended it.
pub(crate) fn session_refused(status: Option<ExitStatus>, stderr: &StderrForward) -> bool {
    status.and_then(|s| s.code()) == Some(255) && stderr.refused()
}

// Runs a further session that follows another one, and once more if it was REFUSED. sshd frees the slot of a session only a moment after the
// session has ended, so it can refuse the one that follows at once, although the target allows it. When ssh has ended after that, the slot is
// free.
pub(crate) fn once_more_if_refused<T>(
    mut run: impl FnMut() -> Result<T>,
    refused: impl Fn(&T) -> bool,
) -> Result<T> {
    let first = run()?;
    if refused(&first) { run() } else { Ok(first) }
}

pub(crate) fn spawn(hostname: &str, args: Vec<OsString>, stdin: Stdio) -> Result<Child> {
    Command::new("ssh")
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            Error(format!(
                "cannot run ssh: {e}; Parity needs the ssh client to reach {hostname}"
            ))
        })
}

// How long to wait for the last lines of the remote stderr.
const STDERR_LIMIT: Duration = Duration::from_secs(1);

// Keeps the last lines of the remote stderr for error messages while
// forwarding all of it to the local stderr.
#[derive(Debug)]
pub(crate) struct StderrForward {
    thread: Option<JoinHandle<()>>,
    lines: Arc<Mutex<Lines>>,
}

#[derive(Debug, Default)]
struct Lines {
    last: Vec<String>,
    // REFUSED came, also if its line is no longer kept.
    refused: bool,
    // No line is shown any more.
    ended: bool,
}

impl StderrForward {
    pub(crate) fn start(
        hostname: &str,
        r: impl Read + Send + 'static,
        mut out: impl Write + Send + 'static,
    ) -> Self {
        let hostname = hostname.to_string();
        let lines = Arc::new(Mutex::new(Lines::default()));
        let shared = Arc::clone(&lines);
        let thread = std::thread::spawn(move || {
            for line in BufReader::new(r).split(b'\n') {
                let Ok(line) = line else { break };
                let line = String::from_utf8_lossy(&line).trim_end().to_string();
                let mut lines = shared.lock().expect("no thread panics with the lock");
                if lines.ended {
                    break;
                }
                let _ = writeln!(out, "[{hostname}] {line}");
                lines.refused |= line.contains(REFUSED);
                lines.last.push(line);
                if lines.last.len() > 20 {
                    lines.last.remove(0);
                }
            }
        });
        StderrForward {
            thread: Some(thread),
            lines,
        }
    }

    // Forwards every byte at once and keeps no lines: for a session that can ask for a password, as a prompt ends without a line break.
    fn start_unchanged(
        r: impl Read + Send + 'static,
        mut out: impl Write + Send + 'static,
    ) -> Self {
        let lines = Arc::new(Mutex::new(Lines::default()));
        let shared = Arc::clone(&lines);
        let thread = std::thread::spawn(move || {
            let mut r = BufReader::new(r);
            // The end of what came before, as REFUSED can come in parts.
            let mut seen = Vec::new();
            while let Ok(part) = r.fill_buf() {
                let n = part.len();
                let mut lines = shared.lock().expect("no thread panics with the lock");
                if n == 0 || lines.ended {
                    break;
                }
                let _ = out.write_all(part).and_then(|()| out.flush());
                seen.extend_from_slice(part);
                lines.refused |= seen.windows(REFUSED.len()).any(|w| w == REFUSED.as_bytes());
                seen.drain(..seen.len().saturating_sub(REFUSED.len()));
                drop(lines);
                r.consume(n);
            }
        });
        StderrForward {
            thread: Some(thread),
            lines,
        }
    }

    // Whether ssh said REFUSED, after `finish`.
    fn refused(&self) -> bool {
        let lines = self.lines.lock().expect("no thread panics with the lock");
        lines.refused
    }

    // The lines kept, none from the second call on. A process that outlives ssh, such as a proxy, can hold the stream open: it does not hold
    // the CLI up, and what it still writes does not get into the report.
    pub(crate) fn finish(&mut self) -> Vec<String> {
        if let Some(t) = self.thread.take() {
            ends_within(STDERR_LIMIT, || t.is_finished());
        }
        let mut lines = self.lines.lock().expect("no thread panics with the lock");
        lines.ended = true;
        std::mem::take(&mut lines.last)
    }
}

// Control socket of one connection, removed again at the end.
#[derive(Debug)]
struct ControlPath {
    path: PathBuf,
    dir: Option<PathBuf>,
}

impl ControlPath {
    fn new() -> Result<Self> {
        let tag = format!("parity-{}-{}", std::process::id(), random_token(8)?);
        // A Unix socket path is limited to about 100 bytes.
        if let Some(run) = std::env::var_os("XDG_RUNTIME_DIR") {
            let p = PathBuf::from(run).join(format!("{tag}.sock"));
            if p.as_os_str().len() < 90 && p.parent().is_some_and(std::path::Path::is_dir) {
                return Ok(ControlPath { path: p, dir: None });
            }
        }
        let dir = PathBuf::from("/tmp").join(&tag);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| Error(format!("cannot create {}: {e}", dir.display())))?;
        Ok(ControlPath {
            path: dir.join("c"),
            dir: Some(dir),
        })
    }
}

// Not unit tested: removes a socket in the real XDG_RUNTIME_DIR or /tmp.
#[cfg_attr(test, mutants::skip)]
impl ControlPath {
    fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(d) = &self.dir {
            let _ = std::fs::remove_dir(d);
        }
    }
}

// Not unit tested: as `remove`.
#[cfg_attr(test, mutants::skip)]
impl Drop for ControlPath {
    fn drop(&mut self) {
        self.remove();
    }
}

fn system_rng() -> Result<StdRng> {
    StdRng::try_from_rng(&mut SysRng)
        .map_err(|e| Error(format!("cannot get random numbers from the system: {e}")))
}

pub(crate) fn random_nonce() -> Result<u64> {
    Ok(system_rng()?.random())
}

pub(crate) fn random_token(n: usize) -> Result<String> {
    Ok(system_rng()?
        .sample_iter(Alphanumeric)
        .take(n)
        .map(char::from)
        .collect())
}

// How long a target may send nothing, not even a sign of life (docs/collect-mode.md, Signs of life).
const SILENCE_STEP: Duration = Duration::from_secs(60);
pub(crate) const SILENCE_STEPS: u32 = 10;

fn silence_line(hostname: &str, minutes: u32) -> String {
    let s = if minutes == 1 { "" } else { "s" };
    let after = if minutes < SILENCE_STEPS {
        format!(" after {SILENCE_STEPS} minutes")
    } else {
        String::new()
    };
    format!("no answer from {hostname} for {minutes} minute{s}, giving up{after}")
}

fn silence_error(hostname: &str) -> Error {
    Error(format!(
        "no answer from {hostname} for {SILENCE_STEPS} minutes: the connection is dead, or parity-collect was killed or hangs there, for example \
         on a network mount whose server is gone. If it hangs, it stays on {hostname} until the kernel lets it go."
    ))
}

pub(crate) fn silence_limit(hostname: &str) -> Limit {
    Limit {
        step: SILENCE_STEP,
        steps: SILENCE_STEPS,
        hostname: hostname.to_string(),
        silent: |hostname, minutes| {
            let _ = writeln!(std::io::stderr(), "{}", silence_line(hostname, minutes));
        },
    }
}

// How much the CLI reads after a write has failed: far more than the pipes and ssh hold on the way, which is all that a collector that has
// ended leaves behind.
const MAX_LEFT: u64 = 16 << 20;

// Reads what is left of the output of HOSTNAME after a write has failed. Returns an error if that does not end.
fn drain(output: impl Read, hostname: &str) -> Option<Error> {
    match std::io::copy(&mut output.take(MAX_LEFT + 1), &mut std::io::sink()) {
        Ok(n) if n > MAX_LEFT => Some(Error(format!(
            "{hostname} takes no more requests, but goes on sending"
        ))),
        Err(e) if e.kind() == ErrorKind::TimedOut => Some(silence_error(hostname)),
        _ => None,
    }
}

// How long ssh may take to end after the session: far more than it needs to close the connection.
const END_LIMIT: Duration = Duration::from_secs(10);

// Asks `ended` again and again until it has ended, or LIMIT is over.
fn ends_within(limit: Duration, mut ended: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if ended() {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

// How long the check of the holder's binary may take: far more than its few short commands over the open connection need.
const CHECK_LIMIT: Duration = Duration::from_mins(1);

fn check_hangs(hostname: &str) -> Error {
    Error(format!(
        "the check of parity-collect on {hostname} did not end within {} seconds: the connection is dead, or the check hangs there, for example \
         on a network mount whose server is gone. If it hangs, it stays on {hostname} until the kernel lets it go.",
        CHECK_LIMIT.as_secs()
    ))
}

// How long ssh may take to end after SIGTERM.
const TERM_LIMIT: Duration = Duration::from_secs(2);

// The ssh process of a connection, which another thread can kill.
#[derive(Debug, Clone)]
pub(crate) struct Ssh(Arc<Process>);

#[derive(Debug)]
struct Process {
    child: Mutex<Child>,
    control: Option<ControlPath>,
}

// Not unit tested: a real ssh process, e2e tests; one that SIGTERM does not end is checked by hand.
#[cfg_attr(test, mutants::skip)]
impl Ssh {
    pub(crate) fn new(child: Child) -> Self {
        Self::with_control(child, None)
    }

    fn with_control(child: Child, control: Option<ControlPath>) -> Self {
        Ssh(Arc::new(Process {
            child: Mutex::new(child),
            control,
        }))
    }

    fn child(&self) -> MutexGuard<'_, Child> {
        self.0.child.lock().expect("no thread panics with the lock")
    }

    // Whether it ends by itself. A target can keep it open for as long as it likes.
    fn ends(&self) -> bool {
        ends_within(END_LIMIT, || self.has_ended())
    }

    // Waits for its end after the last answer of HOSTNAME. One that does not end is killed, and the run goes on: then there is no status.
    pub(crate) fn end(&self, hostname: &str, stderr: &mut StderrForward) -> Option<ExitStatus> {
        let ended = self.ends();
        let status = self.status();
        if !ended {
            self.kill();
        }
        stderr.finish();
        if !ended {
            let _ = writeln!(
                std::io::stderr(),
                "{hostname} did not end the session within {} seconds, so parity ended ssh",
                END_LIMIT.as_secs()
            );
        }
        status
    }

    fn has_ended(&self) -> bool {
        !matches!(self.child().try_wait(), Ok(None))
    }

    // None while it runs.
    fn status(&self) -> Option<ExitStatus> {
        self.child().try_wait().ok().flatten()
    }

    // SIGTERM first, so that ssh ends its proxy too. A proxy that outlives ssh can keep the connection, and with it collect mode on the target.
    pub(crate) fn kill(&self) {
        self.terminate();
        if !ends_within(TERM_LIMIT, || self.has_ended()) {
            let mut child = self.child();
            let _ = child.kill();
            let _ = child.wait();
        }
        // The thread that owns the connection can still be busy when the CLI ends.
        if let Some(c) = &self.0.control {
            c.remove();
        }
    }

    // std sends only SIGKILL, so a shell does it: not every system has `kill` as a program.
    fn terminate(&self) {
        let mut child = self.child();
        // Once its end is known, the PID can belong to another process.
        if matches!(child.try_wait(), Ok(None)) {
            let _ = Command::new("sh")
                .args(["-c", r#"kill "$1""#, "sh", &child.id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

// A running collect mode on one target.
#[derive(Debug)]
pub(crate) struct Connection {
    pub hostname: String,
    pub ssh: Ssh,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<Watched>,
    stderr: StderrForward,
    signs: SignsOfLife,
    pub remote: Hello,
    parity_collect_path: String,
    target: String,
    control: OsString,
    options: SshArgs,
}

// A line of the protocol session before the holder's: the holder, or None for a line that is not the holder's, which is shown and skipped (for
// example from shell startup files).
pub(crate) fn hold_line(hostname: &str, line: &str) -> Result<Option<Holder>> {
    let unrecognised = || {
        Error(format!(
            "unrecognised answer from parity-collect on {hostname}: {}",
            show(line.trim_end().as_bytes())
        ))
    };
    let Some(hold) = parse_hold_line(line) else {
        return Ok(None);
    };
    let hold = hold.map_err(|_| unrecognised())?;
    check_protocol(hostname, PROTOCOL, hold.protocol, &hold.version)?;
    hold.holder.map(Some).ok_or_else(unrecognised)
}

// The command run in the escalation session.
pub(crate) fn escalation_command(b: Become, exe: &str, pid: u32, nonce: &str) -> String {
    let inner = format!("{} attach {pid} {nonce}", sh_quote(exe));
    match b {
        Become::Sudo => format!("sudo -- {inner}"),
        Become::Su => format!("su -c {} root", sh_quote(&inner)),
        Become::None => inner,
    }
}

// Whether the collector on HOSTNAME, of PROTOCOL and VERSION, serves a CLI that needs NEEDED, this one's [`PROTOCOL`]: docs/protocol.md, Session.
pub(crate) fn check_protocol(
    hostname: &str,
    needed: Protocol,
    protocol: Protocol,
    version: &str,
) -> Result<()> {
    if protocol.serves(needed) {
        return Ok(());
    }
    let fix = if protocol.major > needed.major {
        "upgrade parity on this machine".to_string()
    } else {
        format!("install or upgrade the parity-collect package on {hostname}")
    };
    bail!(
        "parity-collect {} on {hostname} speaks protocol {protocol}, but parity {} needs protocol {needed} or a later {}.x; {fix}",
        show(version.as_bytes()),
        env!("CARGO_PKG_VERSION"),
        needed.major,
    )
}

impl Connection {
    // With sudo or su, the password prompt (if any) appears on the terminal.
    pub(crate) fn open(target: &str, opts: &ConnArgs) -> Result<Connection> {
        validate_target(target)?;
        validate_parity_collect_path(&opts.parity_collect_path)?;
        let hostname = hostname(target);
        let mut c = match opts.become_ {
            Become::None => Self::open_direct(target, &hostname, opts),
            Become::Sudo | Become::Su => Self::open_escalated(target, &hostname, opts),
        }?;
        c.handshake()?;
        Ok(c)
    }

    fn from_child(
        target: &str,
        opts: &ConnArgs,
        mut child: Child,
        control: ControlPath,
    ) -> Connection {
        let hostname = hostname(target);
        let path = control.path.clone().into_os_string();
        let stdin = child.stdin.take().map(BufWriter::new);
        let stdout = BufReader::new(Watched::new(child.stdout.take().expect("piped")));
        let stderr = StderrForward::start(
            &hostname,
            child.stderr.take().expect("piped"),
            std::io::stderr(),
        );
        Connection {
            hostname,
            ssh: Ssh::with_control(child, Some(control)),
            stdin,
            stdout,
            stderr,
            signs: SignsOfLife::new(Instant::now()),
            remote: Hello {
                protocol: Protocol { major: 0, minor: 0 },
                version: String::new(),
            },
            parity_collect_path: opts.parity_collect_path.clone(),
            target: target.to_string(),
            control: path,
            options: opts.ssh.clone(),
        }
    }

    // The packages of the target, None if it has no dpkg packages. Over this connection, so without a second login.
    // Not unit tested: talks to a real ssh process, e2e tests.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn packages(&mut self) -> Result<Option<Vec<Package>>> {
        PackageQuery::over(&self.control, &self.target, &self.options)?.read()
    }

    fn open_direct(target: &str, hostname: &str, opts: &ConnArgs) -> Result<Connection> {
        let control = ControlPath::new()?;
        let remote = run_command(&opts.parity_collect_path, &[]);
        let args = master_args(&opts.ssh, control.path.as_os_str(), target, &remote);
        let child = spawn(hostname, args, Stdio::piped())?;
        Ok(Self::from_child(target, opts, child, control))
    }

    // Not unit tested: talks to a real ssh process, e2e tests.
    #[cfg_attr(test, mutants::skip)]
    fn open_escalated(target: &str, hostname: &str, opts: &ConnArgs) -> Result<Connection> {
        let control = ControlPath::new()?;
        let nonce = random_token(32)?;
        let remote = run_command(&opts.parity_collect_path, &["hold", &nonce]);
        let ctl = control.path.clone().into_os_string();
        let args = master_args(&opts.ssh, &ctl, target, &remote);
        let child = spawn(hostname, args, Stdio::piped())?;
        let mut c = Self::from_child(target, opts, child, control);
        let holder = c.read_hold_line().inspect_err(|_| c.kill())?;
        Self::check_holder_binary(target, hostname, opts, &ctl, &holder.exe)
            .inspect_err(|_| c.kill())?;

        let cmd = escalation_command(opts.become_, &holder.exe, holder.pid, &nonce);
        let (status, _) = once_more_if_refused(
            || Self::escalate(further_args(&opts.ssh, &ctl, "-tt", target, &cmd)),
            |(status, stderr)| session_refused(Some(*status), stderr),
        )?;
        if !status.success() {
            c.kill();
            return Err(escalation_failure(opts.become_, hostname, status.code()));
        }
        Ok(c)
    }

    // One escalation session: how its ssh ended, and its stderr. What sudo or su print comes on stdout, but on stderr if the target allows no
    // terminal.
    // Not unit tested: talks to a real ssh process, e2e tests.
    #[cfg_attr(test, mutants::skip)]
    fn escalate(args: Vec<OsString>) -> Result<(ExitStatus, StderrForward)> {
        let cannot_run = |e| Error(format!("cannot run ssh: {e}"));
        let mut child = Command::new("ssh")
            .args(args)
            .stdin(Stdio::inherit())
            .stdout(terminal_or_stderr())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(cannot_run)?;
        let mut stderr =
            StderrForward::start_unchanged(child.stderr.take().expect("piped"), std::io::stderr());
        let status = child.wait().map_err(cannot_run)?;
        stderr.finish();
        Ok((status, stderr))
    }

    // Runs check_command on the binary the holder reported, over the master connection of CTL, before it runs as root. A holder that
    // someone has replaced could report a binary its own check would refuse.
    // Not unit tested: talks to a real ssh process, e2e tests; a check that hangs takes a minute and is checked by hand.
    #[cfg_attr(test, mutants::skip)]
    fn check_holder_binary(
        target: &str,
        hostname: &str,
        opts: &ConnArgs,
        ctl: &OsStr,
        exe: &str,
    ) -> Result<()> {
        let mut child = Command::new("ssh")
            .args(further_args(
                &opts.ssh,
                ctl,
                "-T",
                target,
                &check_command(exe),
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error(format!("cannot run ssh: {e}")))?;
        let mut stderr = StderrForward::start(
            hostname,
            child.stderr.take().expect("piped"),
            std::io::stderr(),
        );
        let ssh = Ssh::new(child);
        // No prompt can come here: the session runs over the open connection or not at all.
        if !ends_within(CHECK_LIMIT, || ssh.has_ended()) {
            ssh.kill();
            stderr.finish();
            return Err(check_hangs(hostname));
        }
        let status = ssh.status();
        let lines = stderr.finish();
        if status.is_some_and(|s| s.success()) {
            return Ok(());
        }
        Err(classify_exit(
            hostname,
            &opts.parity_collect_path,
            status,
            &lines,
        ))
    }

    // Reads lines until the holder's line. Other lines (for example from
    // shell startup files) are shown and skipped.
    // Not unit tested: talks to a real ssh process, e2e tests.
    #[cfg_attr(test, mutants::skip)]
    fn read_hold_line(&mut self) -> Result<Holder> {
        for _ in 0..200 {
            let mut line = Vec::new();
            let n = (&mut self.stdout)
                .take(4096)
                .read_until(b'\n', &mut line)
                .map_err(|e| Error(format!("cannot read from ssh: {e}")))?;
            if n == 0 {
                return Err(self.ended_early());
            }
            let line = String::from_utf8_lossy(&line);
            if let Some(h) = hold_line(&self.hostname, &line)? {
                return Ok(h);
            }
            let _ = writeln!(std::io::stderr(), "[{}] {}", self.hostname, line.trim_end());
        }
        bail!("no answer from parity-collect on {}", self.hostname)
    }

    // Not unit tested: waits for a real ssh process, e2e tests; the silence limit takes 10 minutes and is checked by hand.
    #[cfg_attr(test, mutants::skip)]
    fn ended_early(&mut self) -> Error {
        drop(self.stdin.take());
        // A write can fail while answers to earlier requests still come: ssh ends only when they are read.
        let mut error = drain(&mut self.stdout, &self.hostname);
        if error.is_none() && !self.ssh.ends() {
            error = Some(Error(format!(
                "parity-collect on {} closed its output, but did not end",
                self.hostname
            )));
        }
        if let Some(e) = error {
            // Without stdin, the drop does not end ssh.
            self.ssh.kill();
            return e;
        }
        let status = self.ssh.status();
        let lines = self.stderr.finish();
        classify_exit(&self.hostname, &self.parity_collect_path, status, &lines)
    }

    // Not unit tested: talks to a real ssh process, e2e tests.
    #[cfg_attr(test, mutants::skip)]
    fn kill(&mut self) {
        // Close our end first, so nothing that still holds the session's
        // pipes on our side (a proxy, a relay) waits for input forever.
        drop(self.stdin.take());
        self.ssh.kill();
        self.stderr.finish();
    }

    // Not unit tested: talks to a real ssh process, e2e tests.
    #[cfg_attr(test, mutants::skip)]
    fn handshake(&mut self) -> Result<()> {
        let hello = match Hello::decode(&self.read()?) {
            Ok(h) => h,
            Err(parity_proto::Error::BadMagic) => bail!(
                "unexpected output from {} instead of the Parity protocol; do shell startup files on the target print text?",
                self.hostname
            ),
            Err(e) => bail!("invalid hello from {}: {e}", self.hostname),
        };
        check_protocol(&self.hostname, PROTOCOL, hello.protocol, &hello.version)
            .inspect_err(|_| self.kill())?;
        self.remote = hello;
        // Only now: before the hello, ssh, sudo or su can wait for a password.
        let limit = silence_limit(&self.hostname);
        self.stdout.get_mut().set_limit(limit);
        let ours = Hello::new(env!("CARGO_PKG_VERSION")).encode();
        self.write(&ours)
    }

    // Not unit tested: talks to a real ssh process, e2e tests.
    #[cfg_attr(test, mutants::skip)]
    fn read(&mut self) -> Result<Vec<u8>> {
        match read_frame(&mut self.stdout, MAX_FRAME) {
            Ok(Some(f)) => Ok(f),
            Ok(None) | Err(parity_proto::Error::Truncated) => Err(self.ended_early()),
            Err(parity_proto::Error::Io(e)) if e.kind() == ErrorKind::TimedOut => {
                Err(silence_error(&self.hostname))
            }
            Err(e) => bail!("cannot read from {}: {e}", self.hostname),
        }
    }

    // Not unit tested: talks to a real ssh process, e2e tests.
    #[cfg_attr(test, mutants::skip)]
    fn write(&mut self, frame: &[u8]) -> Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            bail!("connection to {} is closed", self.hostname)
        };
        if write_frame(stdin, frame).is_err() {
            return Err(self.ended_early());
        }
        Ok(())
    }

    // Ends the session cleanly. ssh that does not end is killed.
    // Not unit tested: talks to a real ssh process, e2e tests.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn close(mut self) -> Result<()> {
        self.end()?;
        drop(self.stdin.take());
        self.ssh.end(&self.hostname, &mut self.stderr);
        Ok(())
    }
}

// Not unit tested: talks to a real ssh process, e2e tests.
#[cfg_attr(test, mutants::skip)]
impl Client for Connection {
    fn hostname(&self) -> &str {
        &self.hostname
    }

    fn send(&mut self, r: &Request) -> Result<()> {
        self.write(&r.encode())
    }

    fn recv_any(&mut self) -> Result<Response> {
        let frame = self.read()?;
        Response::decode(&frame)
            .map_err(|e| Error(format!("invalid answer from {}: {e}", self.hostname)))
    }

    fn signs_of_life(&mut self) -> &mut SignsOfLife {
        &mut self.signs
    }
}

// Not unit tested: ends a real ssh process, e2e tests.
#[cfg_attr(test, mutants::skip)]
impl Drop for Connection {
    fn drop(&mut self) {
        if self.stdin.is_some() {
            // Not closed cleanly: closing stdin ends collect mode on the
            // target, killing ssh makes sure nothing is left behind.
            drop(self.stdin.take());
            self.ssh.kill();
        }
    }
}

// What the remote terminal of the escalation session prints, the prompt included, comes on ssh's stdout. It goes to the terminal, so a
// prompt stays visible with stderr in a file, and to stderr without one; never into the CLI's stdout, which holds the report.
// Not unit tested: the terminal of a real process, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn terminal_or_stderr() -> Stdio {
    match OpenOptions::new().write(true).open("/dev/tty") {
        Ok(tty) => Stdio::from(tty),
        Err(_) => Stdio::from(std::io::stderr()),
    }
}

// The error for an escalation session that ended with CODE, None if a signal killed it.
pub(crate) fn escalation_failure(b: Become, hostname: &str, code: Option<i32>) -> Error {
    let status = code.map_or("killed by a signal".to_string(), |c| {
        format!("exit status {c}")
    });
    match code {
        Some(255) => Error(format!(
            "ssh to {hostname} failed during privilege escalation ({status}); see ssh's message above"
        )),
        Some(3) => unsafe_binary(hostname),
        _ => Error(format!(
            "privilege escalation with {} on {hostname} failed ({status}): wrong password, not allowed, or {} not available; see the message above",
            b.name(),
            b.name()
        )),
    }
}

// Exit code 3: the CLI's check or parity-collect refused the binary run as root, docs/collect-mode.md, The binary run as root.
fn unsafe_binary(hostname: &str) -> Error {
    Error(format!(
        "parity-collect on {hostname} is not safe to run as root; see the messages above"
    ))
}

pub(crate) fn ssh_failed(hostname: &str) -> Error {
    Error(format!(
        "ssh to {hostname} failed (exit status 255); see ssh's message above"
    ))
}

// The error, with a hint, for an ssh session that ended too early.
pub(crate) fn classify_exit(
    hostname: &str,
    parity_collect_path: &str,
    status: Option<ExitStatus>,
    stderr: &[String],
) -> Error {
    match status.and_then(|s| s.code()) {
        Some(255) => ssh_failed(hostname),
        Some(126 | 127) => Error(format!(
            "parity-collect not found or not executable on {hostname} as '{parity_collect_path}'; install the parity-collect package there, or point to it with --parity-collect-path"
        )),
        Some(3) => unsafe_binary(hostname),
        Some(1) if stderr.iter().any(|l| l.contains("must run as root")) => Error(format!(
            "collect mode on {hostname} is not running as root; use --become sudo or --become su, or log in as root"
        )),
        Some(code) => Error(format!(
            "parity-collect on {hostname} ended with exit status {code}; see the messages above"
        )),
        None => Error(format!("parity-collect on {hostname} ended unexpectedly")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_option_like_targets() {
        for t in ["-oProxyCommand=evil", "-p", "", "host name", "a\nb"] {
            assert!(validate_target(t).is_err(), "{t:?}");
        }
        for t in [
            "host",
            "user@host",
            "ssh://user@host:2222",
            "ssh://[fe80::1]:2222",
            "alias-1",
        ] {
            assert!(validate_target(t).is_ok(), "{t:?}");
        }
    }

    #[test]
    fn invalid_target_messages_hide_the_user() {
        for (t, want) in [
            (
                "-oProxyCommand=x",
                "invalid target '-oProxyCommand=x': a target must not start with '-'",
            ),
            (
                "-alice@host",
                "invalid target 'host' (user name not shown): a target must not start with '-'",
            ),
            (
                "alice@host x",
                r#"invalid target "host x" (user name not shown): contains whitespace or control characters"#,
            ),
            (
                "my user@host",
                r#"invalid target "host" (user name not shown): contains whitespace or control characters"#,
            ),
            (
                "ssh://alice@host\x1b[2J",
                r#"invalid target "ssh://host\u{1b}[2J" (user name not shown): contains whitespace or control characters"#,
            ),
            (
                "-x\x1b[2J",
                r#"invalid target "-x\u{1b}[2J": contains whitespace or control characters"#,
            ),
        ] {
            assert_eq!(validate_target(t).unwrap_err().to_string(), want, "{t:?}");
        }
    }

    #[test]
    fn hostname_hides_the_user() {
        for (t, want) in [
            ("host", "host"),
            ("alias-1", "alias-1"),
            ("user@host", "host"),
            ("a@b@host", "host"),
            ("ssh://host:2222", "ssh://host:2222"),
            ("ssh://user@host:2222", "ssh://host:2222"),
            ("ssh://user@[fe80::1]:2222", "ssh://[fe80::1]:2222"),
        ] {
            assert_eq!(hostname(t), want, "{t:?}");
        }
    }

    #[test]
    fn target_comes_after_double_dash() {
        let opts = SshArgs {
            ssh_config: Some("/x/config".into()),
            ssh_options: vec!["BatchMode=yes".into()],
        };
        let a = ssh_args(&opts, &[OsStr::new("-T")], "user@host", "parity-collect");
        let a: Vec<_> = a.iter().map(|x| x.to_str().unwrap()).collect();
        assert_eq!(
            a,
            [
                "-F",
                "/x/config",
                "-o",
                "BatchMode=yes",
                "-T",
                "--",
                "user@host",
                "parity-collect"
            ]
        );
    }

    // ssh takes the first value: an option of the user wins on a connection for one session, but not where the private socket is used.
    #[test]
    fn no_session_is_a_shared_master() {
        let opts = SshArgs {
            ssh_config: None,
            ssh_options: vec!["ControlMaster=ask".into()],
        };
        let ctl = OsStr::new("/run/c");
        assert_eq!(
            plain_args(&opts, "root@host", "cmd"),
            [
                "-o",
                "ControlMaster=ask",
                "-T",
                "-o",
                "ControlMaster=no",
                "--",
                "root@host",
                "cmd"
            ]
        );
        assert_eq!(
            master_args(&opts, ctl, "root@host", "cmd"),
            [
                "-T",
                "-M",
                "-S",
                "/run/c",
                "-o",
                "ControlPersist=no",
                "-o",
                "ControlMaster=ask",
                "--",
                "root@host",
                "cmd"
            ]
        );
        assert_eq!(
            further_args(&opts, ctl, "-tt", "root@host", "cmd"),
            [
                "-o",
                "ProxyCommand=false",
                "-tt",
                "-S",
                "/run/c",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlMaster=ask",
                "--",
                "root@host",
                "cmd"
            ]
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("/usr/bin/parity"), "/usr/bin/parity");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("$(x)"), "'$(x)'");
        assert_eq!(sh_quote("X=/opt/pc"), "'X=/opt/pc'");
    }

    #[test]
    fn escalation_commands() {
        // A real nonce, as the CLI generates one for every session.
        let nonce = random_token(32).unwrap();
        assert_eq!(
            escalation_command(Become::Sudo, "/usr/bin/parity-collect", 42, &nonce),
            format!("sudo -- /usr/bin/parity-collect attach 42 {nonce}")
        );
        assert_eq!(
            escalation_command(Become::Su, "/opt/my parity", 42, &nonce),
            format!(r"su -c ''\''/opt/my parity'\'' attach 42 {nonce}' root")
        );
    }

    #[test]
    fn holder_or_error() {
        let ours = |rest: &str| {
            let p = PROTOCOL;
            format!("PARITY-HOLD {} {} 0.1.0 {rest}\n", p.major, p.minor)
        };
        let holder = hold_line("h", &ours("7 2f78")).unwrap();
        assert_eq!(
            holder,
            Some(Holder {
                pid: 7,
                exe: "/x".into()
            })
        );
        assert_eq!(hold_line("h", "Welcome\n").unwrap(), None);
        assert!(hold_line("h", &ours("7 7368")).is_err());
        assert_eq!(
            hold_line("h", &ours("7")).unwrap_err().to_string(),
            format!(
                "unrecognised answer from parity-collect on h: {}",
                ours("7").trim_end()
            )
        );
        assert_eq!(
            hold_line("h", "PARITY-HOLD 1\n").unwrap_err().to_string(),
            "unrecognised answer from parity-collect on h: PARITY-HOLD 1"
        );
        assert_eq!(
            hold_line("h", "PARITY-HOLD 1\r\x1b[2Jparity: fake\n")
                .unwrap_err()
                .to_string(),
            r#"unrecognised answer from parity-collect on h: "PARITY-HOLD 1\r\033[2Jparity: fake""#
        );
        // Another protocol is reported, whatever follows its version.
        let other = format!("PARITY-HOLD {} 0 9.9.9 other fields\n", PROTOCOL.major + 1);
        let e = hold_line("h", &other).unwrap_err().to_string();
        assert!(
            e.starts_with("parity-collect 9.9.9 on h speaks protocol"),
            "{e}"
        );
        let other = format!("PARITY-HOLD {} 0 9\x1b[2J\n", PROTOCOL.major + 1);
        let e = hold_line("h", &other).unwrap_err().to_string();
        assert!(
            e.starts_with(r#"parity-collect "9\033[2J" on h speaks protocol"#),
            "{e}"
        );
    }

    #[test]
    fn protocols() {
        let p = |major, minor| Protocol { major, minor };
        let needed = p(2, 3);
        let check = |protocol| check_protocol("h", needed, protocol, "9.9.9");
        assert!(check(p(2, 3)).is_ok());
        assert!(check(p(2, 4)).is_ok());
        let error = |protocol, fix: &str| {
            format!(
                "parity-collect 9.9.9 on h speaks protocol {protocol}, but parity {} needs protocol 2.3 or a later 2.x; {fix}",
                env!("CARGO_PKG_VERSION")
            )
        };
        let upgrade_parity = "upgrade parity on this machine";
        let install = "install or upgrade the parity-collect package on h";
        for (protocol, fix) in [
            (p(3, 0), upgrade_parity),
            (p(2, 2), install),
            (p(1, 9), install),
        ] {
            assert_eq!(
                check(protocol).unwrap_err().to_string(),
                error(protocol, fix)
            );
        }
        let e = check_protocol("h", needed, p(1, 0), "9\nparity: \x1b[31mfake").unwrap_err();
        assert!(
            e.0.starts_with(
                r#"parity-collect "9\nparity: \033[31mfake" on h speaks protocol 1.0,"#
            ),
            "{e}"
        );
    }

    #[test]
    fn what_is_left_has_to_end() {
        struct Fails(ErrorKind);
        impl Read for Fails {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }
        }
        let error = |output: &mut dyn Read| drain(output, "web2").map(|e| e.0);
        assert_eq!(error(&mut &b"answers"[..]), None);
        assert_eq!(error(&mut std::io::repeat(0).take(MAX_LEFT)), None);
        assert!(error(&mut std::io::repeat(0).take(MAX_LEFT + 1)).is_some());
        assert_eq!(
            error(&mut std::io::repeat(0)).unwrap(),
            "web2 takes no more requests, but goes on sending"
        );
        assert_eq!(error(&mut Fails(ErrorKind::ConnectionReset)), None);
        let silence = error(&mut Fails(ErrorKind::TimedOut));
        assert_eq!(silence.unwrap(), silence_error("web2").0);
    }

    #[test]
    fn waits_for_an_end_up_to_the_limit() {
        let long = Duration::from_secs(60);
        let mut asked = 0;
        let third = || {
            asked += 1;
            asked == 3
        };
        assert!(ends_within(long, third));
        assert_eq!(asked, 3);
        assert!(!ends_within(Duration::from_millis(20), || false));
        // It asks once, also without any time.
        assert!(ends_within(Duration::ZERO, || true));
    }

    #[test]
    fn silence_texts() {
        assert_eq!(
            silence_line("web2", 1),
            "no answer from web2 for 1 minute, giving up after 10 minutes"
        );
        assert_eq!(
            silence_line("web2", 2),
            "no answer from web2 for 2 minutes, giving up after 10 minutes"
        );
        assert_eq!(
            silence_line("web2", 10),
            "no answer from web2 for 10 minutes, giving up"
        );
        assert_eq!(
            silence_error("web2").0,
            "no answer from web2 for 10 minutes: the connection is dead, or parity-collect was killed or hangs there, for example on a network \
             mount whose server is gone. If it hangs, it stays on web2 until the kernel lets it go."
        );
    }

    #[test]
    fn stderr_keeps_the_last_lines() {
        let text = (0..25)
            .map(|i| format!("line {i}  \n"))
            .collect::<Vec<_>>()
            .concat();
        let r = std::io::Cursor::new(text.into_bytes());
        let mut f = StderrForward::start("t", r, std::io::sink());
        let want: Vec<String> = (5..25).map(|i| format!("line {i}")).collect();
        assert_eq!(f.finish(), want);
        assert_eq!(f.finish(), [""; 0]);
    }

    // A process that outlives ssh holds stderr open, and writes a line after the end.
    #[test]
    fn stderr_shows_nothing_after_the_end() {
        let (r, mut w) = std::io::pipe().unwrap();
        let (mut shown, out) = std::io::pipe().unwrap();
        w.write_all(b"before\n").unwrap();
        let mut f = StderrForward::start("t", r, out);
        assert_eq!(f.finish(), ["before"]);
        w.write_all(b"after\n").unwrap();
        // The thread ends and closes `out`.
        drop(w);
        let mut text = String::new();
        shown.read_to_string(&mut text).unwrap();
        assert_eq!(text, "[t] before\n");
    }

    #[test]
    fn become_names() {
        let names = [Become::Sudo, Become::Su, Become::None].map(Become::name);
        assert_eq!(names, ["sudo", "su", "none"]);
    }

    #[test]
    fn parity_collect_paths() {
        for p in ["parity", "/usr/bin/parity", "/opt/my parity"] {
            assert!(validate_parity_collect_path(p).is_ok(), "{p:?}");
        }
        for p in ["", "-x", "/bin/a\nb"] {
            assert!(validate_parity_collect_path(p).is_err(), "{p:?}");
        }
    }

    #[test]
    fn tokens() {
        let t = random_token(32).unwrap();
        assert_eq!(t.len(), 32);
        assert!(t.bytes().all(|b| b.is_ascii_alphanumeric()));
    }

    #[test]
    fn nonces_differ() {
        assert_ne!(random_nonce().unwrap(), random_nonce().unwrap());
    }

    #[test]
    fn commands_check_the_binary_first() {
        let check = sh_quote(CHECK_BINARY);
        assert!(check.starts_with("'# shellcheck shell=sh"), "{check}");
        assert_eq!(
            run_command("parity-collect", &[]),
            format!("sh -c {check} parity run parity-collect")
        );
        assert_eq!(
            run_command("/opt/my parity", &["hold", "abc"]),
            format!("sh -c {check} parity run '/opt/my parity' hold abc")
        );
        assert_eq!(
            check_command("/usr/bin/parity-collect"),
            format!("sh -c {check} parity check /usr/bin/parity-collect")
        );
    }

    #[test]
    fn refused_session_runs_once_more() {
        let run = |codes: &[i32]| {
            let mut left = codes.iter();
            let mut runs = 0;
            let last = once_more_if_refused(
                || {
                    runs += 1;
                    Ok(*left.next().expect("no third run"))
                },
                |code| *code == 255,
            );
            (runs, last.unwrap())
        };
        assert_eq!(run(&[0]), (1, 0));
        assert_eq!(run(&[1, 0]), (1, 1));
        assert_eq!(run(&[255, 0]), (2, 0));
        assert_eq!(run(&[255, 255]), (2, 255));

        let mut runs = 0;
        let failed: Result<i32> = once_more_if_refused(
            || {
                runs += 1;
                Err(Error("cannot run ssh".to_string()))
            },
            |_| true,
        );
        assert_eq!(failed.unwrap_err().0, "cannot run ssh");
        assert_eq!(runs, 1);
    }

    #[test]
    fn refused_only_with_the_message_of_ssh() {
        use std::os::unix::process::ExitStatusExt;
        let said =
            "mux_client_request_session: session request failed: Session open refused by peer\r\n";
        let refused = |raw: Option<i32>, text: &str| {
            let r = std::io::Cursor::new(text.to_string().into_bytes());
            let mut stderr = StderrForward::start("t", r, std::io::sink());
            stderr.finish();
            session_refused(raw.map(ExitStatus::from_raw), &stderr)
        };
        assert!(refused(Some(255 << 8), said));
        // ssh goes on after the message, with LogLevel DEBUG for more lines than the ones kept.
        assert!(refused(
            Some(255 << 8),
            &format!("{said}{}", "debug1: more\r\n".repeat(30))
        ));
        // Ctrl-C at the prompt of su ends ssh with 255 too: its command ran.
        assert!(!refused(Some(255 << 8), ""));
        assert!(!refused(Some(255 << 8), "Connection closed\r\n"));
        assert!(!refused(Some(1 << 8), said));
        assert!(!refused(Some(0), said));
        // Killed by a signal.
        assert!(!refused(Some(15), said));
        assert!(!refused(None, said));
    }

    // Su without a terminal asks on stderr, and its prompt ends without a line break.
    #[test]
    fn stderr_unchanged() {
        let (r, mut w) = std::io::pipe().unwrap();
        let (mut shown, out) = std::io::pipe().unwrap();
        let mut f = StderrForward::start_unchanged(r, out);
        let mut show = |text: &str| {
            w.write_all(text.as_bytes()).unwrap();
            let mut got = vec![0; text.len()];
            shown.read_exact(&mut got).unwrap();
            assert_eq!(String::from_utf8(got).unwrap(), text);
        };
        show("Password: ");
        // The message in two parts.
        show("\r\nSession open refu");
        show("sed by peer\r\n");
        show(&"more ".repeat(100));
        drop(w);
        f.finish();
        assert!(f.refused());

        for text in [
            "",
            "Password: ",
            "Session open refused by pee",
            "Shared connection to web2 closed.\r\n",
        ] {
            let r = std::io::Cursor::new(text);
            let mut f = StderrForward::start_unchanged(r, std::io::sink());
            f.finish();
            assert!(!f.refused(), "{text:?}");
        }
    }

    #[test]
    fn stderr_unchanged_shows_nothing_after_the_end() {
        let (r, mut w) = std::io::pipe().unwrap();
        let (mut shown, out) = std::io::pipe().unwrap();
        w.write_all(b"before").unwrap();
        let mut f = StderrForward::start_unchanged(r, out);
        f.finish();
        w.write_all(b"after").unwrap();
        drop(w);
        let mut text = String::new();
        shown.read_to_string(&mut text).unwrap();
        assert_eq!(text, "before");
    }

    #[test]
    fn check_that_does_not_end() {
        assert_eq!(CHECK_LIMIT, Duration::from_mins(1));
        assert_eq!(
            check_hangs("web2").0,
            "the check of parity-collect on web2 did not end within 60 seconds: the connection is dead, or the check hangs there, for example on a \
             network mount whose server is gone. If it hangs, it stays on web2 until the kernel lets it go."
        );
    }

    #[test]
    fn escalation_failures() {
        assert_eq!(
            escalation_failure(Become::Sudo, "h", Some(1)).to_string(),
            "privilege escalation with sudo on h failed (exit status 1): wrong password, not allowed, or sudo not available; see the message above"
        );
        assert_eq!(
            escalation_failure(Become::Su, "h", None).to_string(),
            "privilege escalation with su on h failed (killed by a signal): wrong password, not allowed, or su not available; see the message above"
        );
        assert_eq!(
            escalation_failure(Become::Sudo, "h", Some(3)).to_string(),
            "parity-collect on h is not safe to run as root; see the messages above"
        );
        assert_eq!(
            escalation_failure(Become::Sudo, "h", Some(255)).to_string(),
            "ssh to h failed during privilege escalation (exit status 255); see ssh's message above"
        );
    }

    #[test]
    fn exit_classification() {
        use std::os::unix::process::ExitStatusExt;
        let classify = |code: i32, stderr: &[String]| {
            classify_exit(
                "h",
                "parity-collect",
                Some(ExitStatus::from_raw(code << 8)),
                stderr,
            )
        };
        assert_eq!(
            classify(127, &[]).to_string(),
            "parity-collect not found or not executable on h as 'parity-collect'; install the parity-collect package there, or point to it with --parity-collect-path"
        );
        assert!(classify(255, &[]).0.contains("ssh to h failed"));
        let root = vec!["parity-collect: must run as root".to_string()];
        assert!(classify(1, &root).0.contains("--become"));
        assert_eq!(
            classify(3, &[]).to_string(),
            "parity-collect on h is not safe to run as root; see the messages above"
        );
        let other = vec!["parity-collect: something else".to_string()];
        assert_eq!(
            classify(1, &other).to_string(),
            "parity-collect on h ended with exit status 1; see the messages above"
        );
    }
}
