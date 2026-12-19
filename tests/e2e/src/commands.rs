//! `packages`, `compare targets` with sudo, the JSON of `packages`, and `parity-collect` run by hand.

use std::time::Duration;

use libtest_mimic::Failed;
use serde_json::Value;

use crate::parity::PROMPT;
use crate::reports::OUTSIDE;
use crate::vms::Vms;
use crate::{Access, Test};

/// A prompt that does not reach the terminal is never answered: the run ends only at its timeout.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    ("packages", Access::Reads, packages),
    ("packages_json", Access::Reads, packages_json),
    (
        "sudo_prompt_not_on_stdout",
        Access::Reads,
        sudo_prompt_not_on_stdout,
    ),
    (
        "sudo_prompt_with_stderr_apart",
        Access::Reads,
        sudo_prompt_with_stderr_apart,
    ),
    ("compare_with_itself", Access::Alone, compare_with_itself),
    (
        "collector_unknown_argument",
        Access::Reads,
        collector_unknown_argument,
    ),
];

fn packages(vms: &Vms) -> Result<(), Failed> {
    vms.parity("packages vm1")
        .run()?
        .exit(0)?
        .line_matching(r"^ *ii +bash +amd64")?;
    Ok(())
}

/// The whole output is one JSON document, and the user name of the target is not in it.
fn packages_json(vms: &Vms) -> Result<(), Failed> {
    let out = vms.parity("packages --format json root@vm1").piped()?;
    let text = &out.exit(0)?.text;
    let json: Value =
        serde_json::from_str(text).map_err(|e| format!("not one JSON document ({e}):\n{text}"))?;
    let packages = json["packages"].as_array().map_or(0, Vec::len);
    if json["version"] != 1 || json["target"] != "vm1" || packages == 0 {
        return Err(format!(
            "version {}, target {} and {packages} packages, want version 1, target \"vm1\" and some packages",
            json["version"], json["target"]
        )
        .into());
    }
    Ok(())
}

/// As `parity compare targets --format json vm1 vm1 >file` on a terminal: the terminal shows sudo's prompt, and the file holds the JSON alone.
fn sudo_prompt_not_on_stdout(vms: &Vms) -> Result<(), Failed> {
    let (terminal, stdout) = vms
        .parity(&format!(
            "compare targets --check filesystem {OUTSIDE} --format json vm1 vm1"
        ))
        .password("testerpw")
        .timeout(PROMPT_TIMEOUT)
        .run_stdout_apart()?;
    let wrong = |what: &str| Failed::from(format!("stdout {what}:\n{}", stdout.escape_debug()));
    let prompt = regex::Regex::new(PROMPT)?;
    if stdout.lines().any(|line| prompt.is_match(line)) {
        return Err(wrong("holds a prompt"));
    }
    terminal.exit(0)?.line_matching(PROMPT)?;
    if !stdout.starts_with("{\n  \"version\": 1,") {
        return Err(wrong("does not start with the version"));
    }
    if let Err(e) = serde_json::from_str::<Value>(&stdout) {
        return Err(wrong(&format!("is not one JSON document ({e})")));
    }
    Ok(())
}

/// As `parity compare targets vm1 vm1 2>file` on a terminal: sudo's prompt still reaches the terminal, and the file holds none.
fn sudo_prompt_with_stderr_apart(vms: &Vms) -> Result<(), Failed> {
    let (terminal, stderr) = vms
        .parity(&format!(
            "compare targets --check filesystem {OUTSIDE} vm1 vm1"
        ))
        .password("testerpw")
        .timeout(PROMPT_TIMEOUT)
        .run_stderr_apart()?;
    let prompt = regex::Regex::new(PROMPT)?;
    if stderr.lines().any(|line| prompt.is_match(line)) {
        return Err(format!("stderr holds a prompt:\n{}", stderr.escape_debug()).into());
    }
    terminal
        .exit(0)?
        .line_matching(PROMPT)?
        .line("Result: identical")?;
    Ok(())
}

/// The whole file system, without /proc, /sys, /dev and /run by default.
/// Reading /proc/kmsg, bound to a path that is walked, would block until the
/// kernel logs something.
fn compare_with_itself(vms: &Vms) -> Result<(), Failed> {
    let _kmsg = vms.change(
        "vm1",
        "touch /opt/kmsg && mount --bind /proc/kmsg /opt/kmsg",
        "umount /opt/kmsg; rm -f /opt/kmsg",
    )?;
    vms.parity("compare targets vm1 vm1")
        .password("testerpw")
        .run()?
        .exit(0)?
        .line("Result: identical")?
        .line_starting("  /opt/kmsg: on a pseudo file system")?;
    Ok(())
}

/// As the SSH user, without sudo. The script prints the exit code, as `vms.ssh` fails on any other than 0.
fn collector_unknown_argument(vms: &Vms) -> Result<(), Failed> {
    let out = vms.ssh(
        "vm1",
        r#"parity-collect --help 2>&1 >/dev/null; echo "exit $?""#,
    )?;
    let want =
        "parity-collect: started by the parity CLI over SSH, not meant to be run by hand\nexit 2\n";
    if out != want {
        return Err(format!("parity-collect --help: {out:?}, want {want:?}").into());
    }
    Ok(())
}
