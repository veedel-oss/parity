//! Runs the parity that `Vms::boot` built, with the VMs' ssh config, and
//! checks what it printed.

use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use expectrl::process::unix::{Signal, WaitStatus};
use expectrl::{Any, ControlCode, Eof, Expect, Regex};
use libtest_mimic::Failed;
use snapbox::{Data, IntoData};
use tempfile::NamedTempFile;

use crate::vms::Vms;

/// A prompt of sudo, su or ssh, as the last thing on the terminal.
pub(crate) const PROMPT: &str = r"(?i)password[^\n]*:\s*$";
static PROMPT_BYTES: LazyLock<regex::bytes::Regex> =
    LazyLock::new(|| regex::bytes::Regex::new(PROMPT).expect("valid"));

/// Parity's own lines: those of sudo, su, ssh and the shell on the target
/// differ between OSes.
static OWN_LINE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"^(parity: |\[[^]]+\] parity(-collect)?( [a-z]+)?: |[^ ]+: collect mode running)",
    )
    .expect("valid")
});

/// What the sensitive files of the scenario hold (`scenario.sh`): sensitive
/// by the built-in list, or by the options of the tests that keep it.
const SECRET: &str = "SECRET";

impl Vms {
    /// Parity with the arguments of a command line, split at whitespace: no
    /// argument of the tests has a space. `--ssh-config` follows the command
    /// (`compare` and its subcommand), before the other arguments.
    pub(crate) fn parity(&self, command_line: &str) -> Run<'_> {
        self.parity_with(&self.ssh_config, command_line)
    }

    /// As `parity`, with another ssh config.
    pub(crate) fn parity_with(&self, ssh_config: &Path, command_line: &str) -> Run<'_> {
        let mut args = command_line.split_whitespace();
        let mut command = Command::new(&self.bin);
        let first = args.next().expect("a command");
        command.arg(first);
        if first == "compare"
            && let Some(subcommand) = args.next()
        {
            command.arg(subcommand);
        }
        command.arg("--ssh-config").arg(ssh_config).args(args);
        // Checks of colours set them themselves.
        command.env("NO_COLOR", "1");
        Run {
            vms: self,
            command,
            passwords: Vec::new(),
            interrupt: None,
            timeout: Duration::from_secs(600),
        }
    }
}

pub(crate) struct Run<'a> {
    vms: &'a Vms,
    command: Command,
    passwords: Vec<String>,
    interrupt: Option<&'a AtomicBool>,
    timeout: Duration,
}

pub(crate) struct Outcome {
    pub(crate) code: i32,
    /// On a terminal, what it showed: stdout and stderr together, or the one that `run_stdout_apart` or `run_stderr_apart` left there; otherwise stdout.
    pub(crate) text: String,
    /// Each binary's name with its version, as `Vms` found them.
    versions: [(&'static str, String); 2],
}

#[derive(Debug)]
pub(crate) struct TimedOut;

impl<'a> Run<'a> {
    /// Typed at the next password prompt; the last one is repeated.
    pub(crate) fn password(mut self, password: &str) -> Self {
        self.passwords.push(password.to_owned());
        self
    }

    pub(crate) fn env(mut self, name: &str, value: &str) -> Self {
        self.command.env(name, value);
        self
    }

    /// Types Ctrl-C once FLAG is set and every password has been typed, so
    /// the test decides when it comes, not a delay.
    pub(crate) fn interrupt_when(mut self, flag: &'a AtomicBool) -> Self {
        self.interrupt = Some(flag);
        self
    }

    /// In place of the default of 600 s.
    pub(crate) fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// On a terminal, as a person would run it: the password goes to the
    /// terminal, never to Parity.
    pub(crate) fn run(self) -> Result<Outcome, Failed> {
        let timeout = self.timeout;
        self.run_until_timeout()?
            .map_err(|TimedOut| format!("not finished after {timeout:?}").into())
    }

    /// As `run`, with stdout in a file and not on the terminal, as for `parity ... >file`: what the terminal showed, and what the file got.
    pub(crate) fn run_stdout_apart(self) -> Result<(Outcome, String), Failed> {
        self.run_apart(r#"out=$1; shift; exec "$@" >"$out""#, "stdout")
    }

    /// As `run_stdout_apart`, with stderr in the file, as for `parity ... 2>file`.
    pub(crate) fn run_stderr_apart(self) -> Result<(Outcome, String), Failed> {
        self.run_apart(r#"out=$1; shift; exec "$@" 2>"$out""#, "stderr")
    }

    /// Runs SCRIPT, which starts the command with one stream in the file it gets first, named NAME in errors.
    fn run_apart(mut self, script: &str, name: &str) -> Result<(Outcome, String), Failed> {
        let file = NamedTempFile::new()?;
        // The child on the terminal keeps none of the files open here, so a shell opens this one by its name.
        self.command = in_shell(script, Some(file.path()), &self.command);
        let timeout = self.timeout;
        let terminal = self.run_until_timeout()?;
        let apart = String::from_utf8_lossy(&fs::read(file.path())?).into_owned();
        no_secret(&apart)?;
        match terminal {
            Ok(terminal) => Ok((terminal, apart)),
            // A prompt that went into the file is never answered.
            Err(TimedOut) => {
                Err(format!("not finished after {timeout:?}, with {name}:\n{apart}").into())
            }
        }
    }

    pub(crate) fn run_until_timeout(self) -> Result<Result<Outcome, TimedOut>, Failed> {
        // expectrl switches echo off. With it, as on a real terminal, a password that nothing hides shows up in the output. Not `set_echo`: while
        // other tests start processes, `spawn` can return only after ssh has changed the terminal.
        let command = in_shell(r#"stty echo; exec "$@""#, None, &self.command);
        let mut session = expectrl::Session::spawn(command)?;
        let deadline = Instant::now() + self.timeout;
        let mut out = Vec::new();
        let mut asked = 0;
        let mut interrupted = false;
        loop {
            if Instant::now() > deadline {
                session.get_process_mut().kill(Signal::SIGKILL)?;
                return Ok(Err(TimedOut));
            }
            let found = session.check(Any::boxed(vec![Box::new(Regex(PROMPT)), Box::new(Eof)]))?;
            let matched: Vec<u8> = found.matches().flatten().copied().collect();
            out.extend_from_slice(found.before());
            out.extend_from_slice(&matched);
            if found.is_empty() {
                let all_typed = asked >= self.passwords.len();
                if !interrupted
                    && all_typed
                    && self.interrupt.is_some_and(|f| f.load(Ordering::SeqCst))
                {
                    // Ctrl-C on the terminal: SIGINT to the foreground process group.
                    session.send(ControlCode::EndOfText)?;
                    interrupted = true;
                }
                sleep(Duration::from_millis(50));
                continue;
            }
            if !PROMPT_BYTES.is_match(&matched) {
                break;
            }
            let password = self
                .passwords
                .get(asked)
                .or(self.passwords.last())
                .map_or("", String::as_str);
            asked += 1;
            // sudo flushes the terminal's input after its prompt.
            sleep(Duration::from_millis(200));
            session.send_line(password)?;
        }
        let code = match session.get_process().wait()? {
            WaitStatus::Exited(_, code) => code,
            WaitStatus::Signaled(_, signal, _) => 128 + signal as i32,
            status => return Err(format!("unexpected status {status:?}").into()),
        };
        let text = String::from_utf8_lossy(&out).replace("\r\n", "\n");
        Outcome::new(code, text, self.vms).map(Ok)
    }

    /// Without a terminal, so only for commands that ask for no password.
    pub(crate) fn piped(mut self) -> Result<Outcome, Failed> {
        let deadline = Instant::now() + self.timeout;
        let timed_out = || Failed::from(format!("not finished after {:?}", self.timeout));
        let mut child = self
            .command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = read_to_end(child.stdout.take().expect("piped"));
        let stderr = read_to_end(child.stderr.take().expect("piped"));
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() > deadline {
                child.kill()?;
                child.wait()?;
                return Err(timed_out());
            }
            sleep(Duration::from_millis(50));
        };
        // Until the deadline: what parity started may keep the pipes open.
        let read = |output: &Receiver<io::Result<Vec<u8>>>| {
            let left = deadline.saturating_duration_since(Instant::now());
            let bytes = output.recv_timeout(left).map_err(|_| timed_out())??;
            Ok::<_, Failed>(String::from_utf8_lossy(&bytes).into_owned())
        };
        no_secret(&read(&stderr)?)?;
        Outcome::new(status.code().unwrap_or(-1), read(&stdout)?, self.vms)
    }
}

/// SCRIPT in a shell, with FILE, if any, and then the words of COMMAND as its arguments.
fn in_shell(script: &str, file: Option<&Path>, command: &Command) -> Command {
    let mut shell = Command::new("sh");
    shell
        .args(["-c", script, "sh"])
        .args(file)
        .arg(command.get_program())
        .args(command.get_args())
        .envs(
            command
                .get_envs()
                .filter_map(|(name, value)| Some((name, value?))),
        );
    shell
}

fn read_to_end(mut pipe: impl Read + Send + 'static) -> Receiver<io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        // Nobody receives after a timeout.
        let _ = send.send(pipe.read_to_end(&mut bytes).map(|_| bytes));
    });
    receive
}

/// No report may show the content of a sensitive file, and no terminal a password of the VMs.
fn no_secret(text: &str) -> Result<(), Failed> {
    if [SECRET, "testerpw", "rootpw"]
        .iter()
        .any(|s| text.contains(s))
    {
        return Err(format!("sensitive content in the output:\n{text}").into());
    }
    Ok(())
}

impl Outcome {
    fn new(code: i32, text: String, vms: &Vms) -> Result<Self, Failed> {
        no_secret(&text)?;
        Ok(Self {
            code,
            text,
            versions: [
                ("parity", vms.version.clone()),
                ("parity-collect", vms.collect_version.clone()),
            ],
        })
    }

    pub(crate) fn exit(&self, want: i32) -> Result<&Self, Failed> {
        if self.code == want {
            Ok(self)
        } else {
            Err(format!("exit {} (want {want}), output:\n{}", self.code, self.text).into())
        }
    }

    /// Parity's own lines are EXPECTED, with the versions of parity and
    /// parity-collect as VERSION. `SNAPSHOTS=overwrite` writes them into the
    /// test instead.
    pub(crate) fn own_lines(&self, expected: impl IntoData) -> Result<&Self, Failed> {
        let mut own = String::new();
        let mut text = self.text.clone();
        for (name, version) in &self.versions {
            text = text.replace(&format!("{name} {version}"), &format!("{name} VERSION"));
        }
        for line in text.lines().filter(|line| OWN_LINE.is_match(line)) {
            own.push_str(line);
            own.push('\n');
        }
        self.matches(own, expected)
    }

    /// The whole output is EXPECTED, with a single newline at its end.
    /// `SNAPSHOTS=overwrite` writes it there instead.
    pub(crate) fn is(&self, expected: impl IntoData) -> Result<&Self, Failed> {
        let text = format!("{}\n", self.text.trim_end_matches('\n'));
        self.matches(text, expected)
    }

    pub(crate) fn line(&self, line: &str) -> Result<&Self, Failed> {
        self.any_line(&format!("line {line:?}"), |l| l == line)
    }

    pub(crate) fn line_starting(&self, start: &str) -> Result<&Self, Failed> {
        self.any_line(&format!("line starting with {start:?}"), |l| {
            l.starts_with(start)
        })
    }

    pub(crate) fn line_matching(&self, pattern: &str) -> Result<&Self, Failed> {
        let re = regex::Regex::new(pattern)?;
        self.any_line(&format!("line matching {pattern:?}"), |l| re.is_match(l))
    }

    fn any_line(&self, what: &str, test: impl Fn(&str) -> bool) -> Result<&Self, Failed> {
        if self.text.lines().any(test) {
            Ok(self)
        } else {
            Err(format!("no {what} in:\n{}", self.text.escape_debug()).into())
        }
    }

    fn matches(&self, actual: String, expected: impl IntoData) -> Result<&Self, Failed> {
        let expected: Data = expected.into_data().raw();
        snapbox::Assert::new()
            .action_env(snapbox::assert::DEFAULT_ACTION_ENV)
            .try_eq(None, actual.into_data(), expected)
            .map_err(|e| Failed::from(e.to_string()))?;
        Ok(self)
    }
}
