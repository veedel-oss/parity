//! CLI side: SSH, privilege escalation, comparison and reports, without
//! special privileges. The command line: `docs/architecture.md`, Command line.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::{ErrorKind, Write};
use std::time::Duration;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use parity_proto::{Hello, SensitivePolicy};

mod client;
mod color;
mod default;
mod error;
mod files;
mod max_time;
pub mod packages;
mod query;
mod report;
mod ssh;
mod watched;

use client::{Client, on_both};
use color::{Colors, Style, When};
use error::{Error, Result};
use files::{FileOptions, FileReport};
use max_time::within;
use packages::{Package, PackageDiff};
use query::PackageQuery;
use report::{Outcome, Report};
use ssh::{Become, ConnArgs, Connection, Ssh, SshArgs, hostname, validate_target};

use default::DEFAULT_FS_EXCLUDES;

const EXIT_CODES_HELP: &str =
    "Exit codes of 'parity compare targets': 0 identical, 1 differences found, 2 error.";

#[derive(Parser)]
#[command(
    name = "parity",
    version,
    about = "Compare two Linux machines (targets) and show where they differ",
    after_help = EXIT_CODES_HELP
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum CompareCmd {
    /// Compare two targets
    #[command(after_help = EXIT_CODES_HELP)]
    Targets(CompareArgs),
}

#[derive(Subcommand)]
enum Cmd {
    /// Compare targets
    Compare {
        #[command(subcommand)]
        cmd: CompareCmd,
    },
    /// List the installed Debian packages of one target
    Packages {
        /// How to become root on the target if its package manager needs root, which dpkg-query does not
        #[arg(long = "become", value_enum, default_value = "sudo")]
        become_: Become,
        #[command(flatten)]
        ssh: SshArgs,
        /// Output format
        #[arg(long, value_enum, default_value = "text")]
        format: Format,
        /// Give up when the run takes longer than this, at least 10m, not counting the start with its password prompts (suffixes s, m, h)
        #[arg(long, value_name = "TIME", default_value = max_time::DEFAULT, value_parser = parse_time)]
        max_time: Duration,
        /// When to colour the list and the error messages
        #[arg(long, value_enum, value_name = "WHEN", default_value = "auto")]
        color: When,
        /// ssh destination: host, user@host or ssh://[user@]host[:port]
        target: String,
    },
    /// Check that collect mode starts on a target and answers
    Ping {
        #[command(flatten)]
        conn: ConnArgs,
        /// ssh destination: host, user@host or ssh://[user@]host[:port]
        target: String,
    },
    /// Print the completion script for a shell
    #[command(after_help = COMPLETION_HELP)]
    Completion {
        /// Shell to complete for
        #[arg(value_enum)]
        shell: Shell,
    },
}

const COMPLETION_HELP: &str = "\
Load the completion in the current shell:

  bash:  source <(parity completion bash)
  fish:  parity completion fish | source
  zsh:   source <(parity completion zsh)

Add that line to ~/.bashrc, ~/.config/fish/config.fish or ~/.zshrc to load it \
in every new shell.";

/// The shells that `parity completion` prints a script for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Shell {
    Bash,
    Fish,
    Zsh,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    /// Report for people
    Text,
    /// JSON for scripts
    Json,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Check {
    /// Installed Debian packages
    Packages,
    /// The whole file system, except the default excludes
    Filesystem,
}

#[derive(Args)]
struct CompareArgs {
    #[command(flatten)]
    conn: ConnArgs,
    /// What to compare, comma separated [default: packages,filesystem]
    // Empty by default: whether the user names the packages decides in compare_packages.
    #[arg(long, value_enum, value_delimiter = ',')]
    check: Vec<Check>,
    /// Path to leave out, with everything below it, as a gitignore pattern that starts with '/' ('!/…' lifts an earlier one), may be repeated
    #[arg(long = "exclude", value_name = "PATTERN")]
    excludes: Vec<String>,
    /// Further sensitive path, as a gitignore pattern that starts with '/', may be repeated
    #[arg(long = "sensitive", value_name = "PATTERN")]
    sensitive: Vec<String>,
    /// Also report size, modification time and link target of sensitive paths (never their hash or content)
    #[arg(long)]
    reveal_sensitive_metadata: bool,
    /// Files larger than this are compared by metadata only (suffixes K, M, G)
    #[arg(long, value_name = "SIZE", default_value = "64M", value_parser = parse_size)]
    max_hash_size: u64,
    /// Files larger than this get no content diff, at most 64M (suffixes K, M, G)
    #[arg(long, value_name = "SIZE", default_value = "1M", value_parser = parse_size)]
    max_diff_size: u64,
    /// Do not fetch file contents for diffs
    #[arg(long)]
    no_diff: bool,
    /// Also report differing modification times
    #[arg(long)]
    with_mtime: bool,
    /// Output format
    #[arg(long, value_enum, default_value = "text")]
    format: Format,
    /// Give up when the run takes longer than this, at least 10m, not counting the start with its password prompts (suffixes s, m, h)
    #[arg(long, value_name = "TIME", default_value = max_time::DEFAULT, value_parser = parse_time)]
    max_time: Duration,
    /// When to colour the report and the error messages
    #[arg(long, value_enum, value_name = "WHEN", default_value = "auto")]
    color: When,
    /// First target, an ssh destination: host, user@host or ssh://[user@]host[:port]
    target_a: String,
    /// Second target, an ssh destination
    target_b: String,
}

impl CompareArgs {
    fn checks(&self, check: Check) -> bool {
        self.check.is_empty() || self.check.contains(&check)
    }
}

fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let (num, mul) = match s.chars().last() {
        Some('K' | 'k') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M' | 'm') => (&s[..s.len() - 1], 1 << 20),
        Some('G' | 'g') => (&s[..s.len() - 1], 1 << 30),
        _ => (s, 1),
    };
    num.parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mul))
        .ok_or_else(|| format!("invalid size '{s}'"))
}

fn parse_time(s: &str) -> std::result::Result<Duration, String> {
    [("s", 1), ("m", 60), ("h", 3600)]
        .iter()
        .find_map(|(suffix, seconds)| {
            let n: u64 = s.strip_suffix(suffix)?.parse().ok()?;
            n.checked_mul(*seconds)
        })
        .map(Duration::from_secs)
        .filter(|&time| time >= max_time::LOWEST)
        .ok_or_else(|| {
            format!("invalid time '{s}': a whole number with the suffix s, m or h, at least 10m")
        })
}

impl Cmd {
    // Only compare targets and packages have --color; the errors of the others are
    // coloured as with --color auto.
    fn color(&self) -> When {
        match self {
            Cmd::Compare {
                cmd: CompareCmd::Targets(a),
            } => a.color,
            Cmd::Packages { color, .. } => *color,
            Cmd::Ping { .. } | Cmd::Completion { .. } => When::Auto,
        }
    }
}

fn error_line(e: &Error, c: Colors) -> String {
    format!("{} {e}", c.paint(Style::BoldRed, "parity:"))
}

fn ping_line(hostname: &str, remote: &Hello) -> String {
    format!(
        "{hostname}: collect mode running, parity-collect {} (protocol {})",
        files::show(remote.version.as_bytes()),
        remote.protocol
    )
}

// See docs/architecture.md, Command line.
fn completion(shell: Shell) -> Vec<u8> {
    let generator = match shell {
        Shell::Bash => clap_complete::Shell::Bash,
        Shell::Fish => clap_complete::Shell::Fish,
        Shell::Zsh => clap_complete::Shell::Zsh,
    };
    // Into a buffer: clap_complete panics if writing fails, for example
    // into a closed pipe.
    let mut script = Vec::new();
    clap_complete::generate(generator, &mut Cli::command(), "parity", &mut script);
    script
}

// Not print!: it panics if writing fails, for example into a closed pipe. A closed pipe (`| head`) ends the output quietly, with
// the command's normal exit code.
fn write_out(out: &mut impl Write, what: &str, text: &[u8]) -> Result<()> {
    match out.write_all(text).and_then(|()| out.flush()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => {
            Err(Error(format!("cannot write {what}: {e}")))
        }
        _ => Ok(()),
    }
}

// Not unit tested: the exit code of a real process, e2e tests.
#[cfg_attr(test, mutants::skip)]
pub fn main(args: impl Iterator<Item = OsString>) -> u8 {
    let cli = match Cli::try_parse_from(std::iter::once(OsString::from("parity")).chain(args)) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() {
                Outcome::Error as u8
            } else {
                0
            };
        }
    };
    let color = cli.cmd.color();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(
                std::io::stderr(),
                "{}",
                error_line(&e, color::of(color, &std::io::stderr()))
            );
            Outcome::Error as u8
        }
    }
}

// Not unit tested: runs the commands over real ssh, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn run(cli: Cli) -> Result<u8> {
    match cli.cmd {
        Cmd::Ping { conn, target } => {
            let mut c = Connection::open(&target, &conn)?;
            c.ping()?;
            let line = ping_line(&c.hostname, &c.remote) + "\n";
            write_out(&mut std::io::stdout().lock(), "the result", line.as_bytes())?;
            c.close()?;
            Ok(0)
        }
        Cmd::Packages {
            become_: _,
            ssh,
            format,
            max_time,
            color,
            target,
        } => {
            let mut q = PackageQuery::open(&target, &ssh)?;
            let (hostname, ssh) = (q.hostname.clone(), q.ssh.clone());
            let list = within(max_time, || ssh.kill(), move || q.read())?;
            let Some(list) = list else {
                return Err(Error(no_packages(&[&hostname])));
            };
            let text = match format {
                Format::Text => report::packages_text(&list, color::of(color, &std::io::stdout())),
                Format::Json => report::packages_json(&hostname, &list),
            };
            write_out(
                &mut std::io::stdout().lock(),
                "the package list",
                text.as_bytes(),
            )?;
            Ok(0)
        }
        Cmd::Compare {
            cmd: CompareCmd::Targets(a),
        } => compare_targets(a),
        Cmd::Completion { shell } => {
            write_out(
                &mut std::io::stdout().lock(),
                "the completion script",
                &completion(shell),
            )?;
            Ok(0)
        }
    }
}

fn file_options(a: &CompareArgs) -> Result<Option<FileOptions>> {
    if !a.checks(Check::Filesystem) {
        return Ok(None);
    }
    let excludes = DEFAULT_FS_EXCLUDES
        .iter()
        .copied()
        .chain(a.excludes.iter().map(String::as_str))
        .map(files::check_pattern)
        .collect::<Result<_>>()?;
    let extra = a
        .sensitive
        .iter()
        .map(|r| files::check_pattern(r))
        .collect::<Result<_>>()?;
    Ok(Some(FileOptions {
        excludes,
        max_hash_size: a.max_hash_size,
        sensitive: SensitivePolicy {
            extra,
            metadata: a.reveal_sensitive_metadata,
        },
        compare_mtime: a.with_mtime,
        content: !a.no_diff,
        max_content_size: a.max_diff_size,
    }))
}

const DEBIAN_ONLY: &str = "package collection supports Debian-based systems only";

// The packages of a target, None if it has no dpkg packages.
type PackageList = Option<Vec<Package>>;

// The packages of both targets alone need neither root nor parity-collect.
// Not unit tested: runs over real ssh, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn collect_packages(a: &CompareArgs) -> Result<[PackageList; 2]> {
    // One after the other, so password prompts do not mix.
    let mut qa = PackageQuery::open(&a.target_a, &a.conn.ssh)?;
    let mut qb = PackageQuery::open(&a.target_b, &a.conn.ssh)?;
    let ssh = [qa.ssh.clone(), qb.ssh.clone()];
    within(
        a.max_time,
        || ssh.iter().for_each(Ssh::kill),
        move || on_both(&mut [&mut qa, &mut qb], PackageQuery::read),
    )
}

// Not unit tested: runs over real ssh, e2e tests.
#[cfg_attr(test, mutants::skip)]
fn collect(a: CompareArgs, file_opts: FileOptions) -> Result<(PackageResult, FileReport)> {
    let max_time = a.max_time;
    // One after the other, so password prompts do not mix.
    let mut ca = Connection::open(&a.target_a, &a.conn)?;
    let mut cb = Connection::open(&a.target_b, &a.conn)?;
    let ssh = [ca.ssh.clone(), cb.ssh.clone()];
    within(
        max_time,
        // Ends the sessions over their connections too.
        || ssh.iter().for_each(Ssh::kill),
        move || {
            let packages = if a.checks(Check::Packages) {
                let lists = on_both(&mut [&mut ca, &mut cb], Connection::packages)?;
                // Before the file systems, which can take long.
                compare_packages(&a, &lists)?
            } else {
                (None, Vec::new())
            };
            let filesystem = files::compare([&mut ca, &mut cb], &file_opts)?;
            ca.close()?;
            cb.close()?;
            Ok((packages, filesystem))
        },
    )
}

fn no_packages(hosts: &[&str]) -> String {
    format!(
        "{} {} no dpkg packages; {DEBIAN_ONLY}",
        hosts.join(" and "),
        if hosts.len() == 1 { "has" } else { "have" }
    )
}

// What the report says about the packages: the differences, and the notes.
type PackageResult = (Option<PackageDiff>, Vec<String>);

// If neither target has dpkg packages, the default checks leave them out: docs/decisions.md, Output, name and distribution.
fn compare_packages(a: &CompareArgs, lists: &[PackageList; 2]) -> Result<PackageResult> {
    if let [Some(a), Some(b)] = lists {
        return Ok((Some(packages::compare(a, b)), Vec::new()));
    }
    let hosts = [hostname(&a.target_a), hostname(&a.target_b)];
    let missing: Vec<&str> = lists
        .iter()
        .zip(&hosts)
        .filter(|(list, _)| list.is_none())
        .map(|(_, host)| host.as_str())
        .collect();
    if a.check.is_empty() && missing.len() == 2 {
        let note = format!(
            "packages not compared: no dpkg packages on {} ({DEBIAN_ONLY})",
            missing.join(" and ")
        );
        return Ok((None, vec![note]));
    }
    let hint = if a.checks(Check::Filesystem) {
        "; '--check filesystem' leaves the packages out"
    } else {
        ""
    };
    Err(Error(no_packages(&missing) + hint))
}

fn compare_targets(a: CompareArgs) -> Result<u8> {
    let file_opts = file_options(&a)?;
    for t in [&a.target_a, &a.target_b] {
        validate_target(t)?;
    }
    let targets = [hostname(&a.target_a), hostname(&a.target_b)];
    let (format, color) = (a.format, a.color);
    let ((packages, notes), filesystem) = match file_opts {
        Some(o) => {
            let (packages, filesystem) = collect(a, o)?;
            (packages, Some(filesystem))
        }
        None => (compare_packages(&a, &collect_packages(&a)?)?, None),
    };
    let report = Report::new(targets, packages, filesystem, notes);
    let text = match format {
        Format::Text => report.text(color::of(color, &std::io::stdout())),
        Format::Json => report.json(),
    };
    write_out(&mut std::io::stdout().lock(), "the report", text.as_bytes())?;
    Ok(report.result as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("10"), Ok(10));
        assert_eq!(parse_size("2K"), Ok(2048));
        assert_eq!(parse_size("64M"), Ok(64 << 20));
        assert_eq!(parse_size("1g"), Ok(1 << 30));
        assert!(parse_size("x").is_err());
        assert!(parse_size("99999999999G").is_err());
    }

    #[test]
    fn times() {
        let seconds = |s| parse_time(s).map(|t| t.as_secs());
        assert_eq!(seconds("700s"), Ok(700));
        assert_eq!(seconds("90m"), Ok(5400));
        assert_eq!(seconds("4h"), Ok(14_400));
        assert_eq!(seconds("10m"), Ok(600));
        // Without a suffix, some would mean minutes.
        for s in [
            "599s",
            "9m",
            "0h",
            "90",
            "",
            "h",
            "-1h",
            "1.5h",
            "4d",
            "4ü",
            "99999999999999999h",
        ] {
            let e = format!(
                "invalid time '{s}': a whole number with the suffix s, m or h, at least 10m"
            );
            assert_eq!(seconds(s), Err(e));
        }
    }

    #[test]
    fn max_time_option() {
        let [default, hour] = [20, 60].map(Duration::from_mins);
        assert_eq!(compare_args(&["a", "b"]).max_time, default);
        assert_eq!(compare_args(&["--max-time", "1h", "a", "b"]).max_time, hour);
        let packages = |args: &[&str]| match parse(args).unwrap().cmd {
            Cmd::Packages { max_time, .. } => max_time,
            _ => panic!(),
        };
        assert_eq!(packages(&["packages", "a"]), default);
        assert_eq!(packages(&["packages", "--max-time", "60m", "a"]), hour);
        // Only for the commands that collect something.
        assert!(parse(&["ping", "--max-time", "1h", "a"]).is_err());
    }

    // Fails with the given error, on writing or only on flushing.
    #[derive(Default)]
    struct Out {
        fail_write: Option<ErrorKind>,
        fail_flush: Option<ErrorKind>,
        written: Vec<u8>,
        flushed: bool,
    }

    impl Write for Out {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Some(kind) = self.fail_write {
                return Err(kind.into());
            }
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if let Some(kind) = self.fail_flush {
                return Err(kind.into());
            }
            self.flushed = true;
            Ok(())
        }
    }

    #[test]
    fn output_is_written_and_flushed() {
        let mut out = Out::default();
        write_out(&mut out, "the report", b"a\nb").unwrap();
        assert_eq!(out.written, b"a\nb");
        assert!(out.flushed);
    }

    fn failing(kind: ErrorKind) -> [Out; 2] {
        [
            Out {
                fail_write: Some(kind),
                ..Out::default()
            },
            Out {
                fail_flush: Some(kind),
                ..Out::default()
            },
        ]
    }

    #[test]
    fn a_closed_pipe_ends_quietly() {
        for mut out in failing(ErrorKind::BrokenPipe) {
            write_out(&mut out, "the report", b"a\n").unwrap();
        }
    }

    #[test]
    fn other_write_errors_are_errors() {
        for mut out in failing(ErrorKind::StorageFull) {
            let e = write_out(&mut out, "the report", b"a\n").unwrap_err();
            assert_eq!(e.0, "cannot write the report: no storage space");
        }
    }

    fn parse(args: &[&str]) -> std::result::Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("parity").chain(args.iter().copied()))
    }

    // The arguments of `parity compare targets`.
    fn compare_args(args: &[&str]) -> CompareArgs {
        let args = [&["compare", "targets"], args].concat();
        let Cmd::Compare {
            cmd: CompareCmd::Targets(a),
        } = parse(&args).unwrap().cmd
        else {
            panic!()
        };
        a
    }

    #[test]
    fn option_like_targets_are_rejected() {
        // clap treats it as an unknown option ...
        assert!(parse(&["compare", "targets", "-oProxyCommand=x", "b"]).is_err());
        // ... and after `--` the target check rejects it.
        let a = compare_args(&["--", "-oProxyCommand=x", "b"]);
        assert!(
            compare_targets(a)
                .unwrap_err()
                .0
                .contains("must not start with '-'")
        );
    }

    fn options(args: &[&str]) -> Option<FileOptions> {
        let a = compare_args(&[args, &["a", "b"]].concat());
        file_options(&a).unwrap()
    }

    #[test]
    fn file_option_defaults() {
        let o = options(&[]).unwrap();
        let defaults: Vec<Vec<u8>> = DEFAULT_FS_EXCLUDES
            .iter()
            .map(|r| r.as_bytes().to_vec())
            .collect();
        assert_eq!(o.excludes, defaults);

        let o = options(&["--exclude", "/srv", "--exclude", "!/proc"]).unwrap();
        let mut expected = defaults.clone();
        expected.push(b"/srv".to_vec());
        expected.push(b"!/proc".to_vec());
        assert_eq!(o.excludes, expected);

        let o = options(&["--sensitive", "/b", "--sensitive", "!/a"]).unwrap();
        assert_eq!(o.sensitive.extra, [b"/b".to_vec(), b"!/a".to_vec()]);

        assert!(options(&["--check", "packages"]).is_none());
    }

    #[test]
    fn checks_by_default() {
        let checks = |args: &[&str]| {
            let a = compare_args(&[args, &["a", "b"]].concat());
            [Check::Packages, Check::Filesystem].map(|c| a.checks(c))
        };
        assert_eq!(checks(&[]), [true, true]);
        assert_eq!(checks(&["--check", "packages"]), [true, false]);
        assert_eq!(checks(&["--check", "filesystem"]), [false, true]);
        assert_eq!(checks(&["--check", "packages,filesystem"]), [true, true]);
    }

    #[test]
    fn collect_and_hold_are_not_commands() {
        let cmd = Cli::command();
        let names: Vec<&str> = cmd.get_subcommands().map(clap::Command::get_name).collect();
        assert_eq!(names, ["compare", "packages", "ping", "completion"]);
        let compare = cmd.find_subcommand("compare").unwrap();
        let names: Vec<&str> = compare
            .get_subcommands()
            .map(clap::Command::get_name)
            .collect();
        assert_eq!(names, ["targets"]);
    }

    #[test]
    fn completion_takes_one_of_three_shells() {
        for (arg, shell) in [
            ("bash", Shell::Bash),
            ("fish", Shell::Fish),
            ("zsh", Shell::Zsh),
        ] {
            let Cmd::Completion { shell: parsed } = parse(&["completion", arg]).unwrap().cmd else {
                panic!()
            };
            assert_eq!(parsed, shell);
        }
        for args in [
            &["completion"][..],
            &["completion", "powershell"],
            &["completion", "bash", "zsh"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn compare_needs_a_subcommand() {
        for args in [
            &["compare", "a", "b"][..],
            &["compare"],
            &["compare", "--check", "packages", "targets", "a", "b"],
        ] {
            assert!(parse(args).err().unwrap().use_stderr(), "{args:?}");
        }
    }

    #[test]
    fn help_shows_the_exit_codes() {
        let codes =
            "Exit codes of 'parity compare targets': 0 identical, 1 differences found, 2 error.";
        for args in [&["--help"][..], &["compare", "targets", "--help"]] {
            let help = parse(args).err().unwrap().to_string();
            assert!(help.contains(codes), "{args:?}: {help}");
        }
    }

    fn all_subcommands(cmd: &clap::Command) -> Vec<&clap::Command> {
        let mut all = Vec::new();
        for sub in cmd.get_subcommands() {
            all.push(sub);
            all.extend(all_subcommands(sub));
        }
        all
    }

    // docs/architecture.md, Command line, Rules.
    #[test]
    fn command_line_rules() {
        let cmd = Cli::command();
        let mut positional = Vec::new();
        // Not built: without the help subcommands, which clap adds, and a global option is only on the command that defines it.
        for c in std::iter::once(&cmd).chain(all_subcommands(&cmd)) {
            for a in c.get_arguments() {
                let name = format!("{} {}", c.get_name(), a.get_id());
                assert!(!a.is_global_set(), "{name} is global");
                if a.is_positional() {
                    positional.push(name);
                }
            }
        }
        assert_eq!(
            positional,
            [
                "targets target_a",
                "targets target_b",
                "packages target",
                "ping target",
                "completion shell"
            ]
        );
    }

    #[test]
    fn completions_have_every_command_and_option() {
        let cmd = Cli::command();
        let mut checked = 0;
        for shell in [Shell::Bash, Shell::Fish, Shell::Zsh] {
            let script = String::from_utf8(completion(shell)).unwrap();
            for sub in all_subcommands(&cmd) {
                let name = sub.get_name();
                // What only a command gives: the name alone is also in the help texts of fish and zsh.
                let command = match shell {
                    Shell::Bash => format!(",{name})"),
                    Shell::Fish => format!("-a \"{name}\""),
                    Shell::Zsh => format!("({name})"),
                };
                assert!(script.contains(&command), "{name} missing for {shell:?}");
                // Without those clap adds (--help, --version).
                for long in sub.get_arguments().filter_map(|a| a.get_long()) {
                    let option = if shell == Shell::Fish {
                        format!("-l {long}")
                    } else {
                        format!("--{long}")
                    };
                    assert!(script.contains(&option), "{option} missing for {shell:?}");
                    checked += 1;
                }
            }
            // clap_complete's fish script completes no positional arguments.
            if shell != Shell::Fish {
                assert!(script.contains("bash fish zsh"), "{shell:?}");
            }
        }
        // --become, --ssh-config and --ssh-option on three commands,
        // --parity-collect-path, --max-time, --format and --color on two and
        // 8 options of compare targets only, for each of the three shells.
        assert_eq!(checked, 3 * (3 * 3 + 4 * 2 + 8));
    }

    #[test]
    fn color_option() {
        let color = |args: &[&str]| parse(args).unwrap().cmd.color();
        assert_eq!(color(&["compare", "targets", "a", "b"]), When::Auto);
        assert_eq!(
            color(&["compare", "targets", "--color", "never", "a", "b"]),
            When::Never
        );
        assert_eq!(color(&["packages", "--color", "always", "a"]), When::Always);
        assert_eq!(color(&["packages", "a"]), When::Auto);
        assert_eq!(color(&["ping", "a"]), When::Auto);
        assert_eq!(color(&["completion", "bash"]), When::Auto);
        assert!(parse(&["compare", "targets", "--color", "sometimes", "a", "b"]).is_err());
        assert!(parse(&["ping", "--color", "never", "a"]).is_err());
    }

    #[test]
    fn error_lines() {
        let e = Error("no route".into());
        assert_eq!(error_line(&e, Colors(false)), "parity: no route");
        assert_eq!(
            error_line(&e, Colors(true)),
            "\x1b[1;31mparity:\x1b[0m no route"
        );
    }

    #[test]
    fn ping_lines() {
        let hello = |version: &str| Hello {
            protocol: parity_proto::Protocol { major: 1, minor: 2 },
            version: version.into(),
        };
        assert_eq!(
            ping_line("h", &hello("0.1.0")),
            "h: collect mode running, parity-collect 0.1.0 (protocol 1.2)"
        );
        assert_eq!(
            ping_line("h", &hello("0.1.0\nparity: \x1b[31mfake")),
            r#"h: collect mode running, parity-collect "0.1.0\nparity: \033[31mfake" (protocol 1.2)"#
        );
    }

    #[test]
    fn connection_options() {
        let a = compare_args(&[
            "--become",
            "su",
            "--parity-collect-path",
            "/opt/parity-collect",
            "--ssh-config",
            "/c",
            "--ssh-option",
            "A=b",
            "--no-diff",
            "a",
            "b",
        ]);
        let o = &a.conn;
        assert_eq!(o.become_, Become::Su);
        assert_eq!(o.parity_collect_path, "/opt/parity-collect");
        assert_eq!(o.ssh.ssh_config, Some("/c".into()));
        assert_eq!(o.ssh.ssh_options, ["A=b"]);
        assert!(!file_options(&a).unwrap().unwrap().content);
        let a = compare_args(&["--become", "none", "a", "b"]);
        assert_eq!(a.conn.become_, Become::None);
        assert!(file_options(&a).unwrap().unwrap().content);
    }

    #[test]
    fn packages_needs_no_collector() {
        let args = ["packages", "--become", "su", "--ssh-config", "/c", "a"];
        let Cmd::Packages { become_, ssh, .. } = parse(&args).unwrap().cmd else {
            panic!()
        };
        assert_eq!(become_, Become::Su);
        assert_eq!(ssh.ssh_config, Some("/c".into()));
        assert!(parse(&["packages", "--parity-collect-path", "/x", "a"]).is_err());
    }

    #[test]
    fn packages_of_two_targets() {
        let bash = || {
            let start = packages::start_line(&packages::test_nonce());
            let list = format!("bash\tamd64\t5.2\tinstall ok installed\n{start} 0\n");
            packages::parse_list(list.as_bytes(), &start).unwrap()
        };
        let compare = |args: &[&str], lists| {
            compare_packages(&compare_args(&[args, &["a", "b"]].concat()), &lists)
        };
        let why = "package collection supports Debian-based systems only";
        let hint = "; '--check filesystem' leaves the packages out";

        let checks: [(&[&str], &str); 3] = [
            (&[], hint),
            (&["--check", "packages"], ""),
            (&["--check", "filesystem,packages"], hint),
        ];
        for (args, hint) in checks {
            let (diff, notes) = compare(args, [bash(), bash()]).unwrap();
            assert!(diff.unwrap().is_empty() && notes.is_empty(), "{args:?}");
            let (diff, notes) = compare(args, [bash(), Some(vec![])]).unwrap();
            assert!(
                diff.unwrap().only_a.len() == 1 && notes.is_empty(),
                "{args:?}"
            );
            for (lists, host) in [([None, bash()], "a"), ([bash(), None], "b")] {
                assert_eq!(
                    compare(args, lists).err().unwrap().0,
                    format!("{host} has no dpkg packages; {why}{hint}"),
                    "{args:?}"
                );
            }
            if !args.is_empty() {
                assert_eq!(
                    compare(args, [None, None]).err().unwrap().0,
                    format!("a and b have no dpkg packages; {why}{hint}"),
                    "{args:?}"
                );
            }
        }
        // Both without packages are an error only if the user asks for the packages.
        let (diff, notes) = compare(&[], [None, None]).unwrap();
        assert!(diff.is_none());
        assert_eq!(
            notes,
            [format!(
                "packages not compared: no dpkg packages on a and b ({why})"
            )]
        );
    }
}
