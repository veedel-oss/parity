//! Where the packages come from: `dpkg-query`, run as the SSH user.

use std::fs;
use std::process::Command;
use std::time::Duration;

use libtest_mimic::Failed;

use crate::parity::Outcome;
use crate::reports::OUTSIDE;
use crate::vms::{Change, Vms, run};
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    (
        "without_sudo_and_collector",
        Access::Alone,
        without_sudo_and_collector,
    ),
    ("lost_database", Access::Alone, lost_database),
    ("first_error", Access::Alone, first_error),
    ("without_dpkg_query", Access::Alone, without_dpkg_query),
    ("dpkg_tools_elsewhere", Access::Alone, dpkg_tools_elsewhere),
    (
        "startup_file_with_text",
        Access::Alone,
        startup_file_with_text,
    ),
    ("forced_command", Access::Alone, forced_command),
    ("no_further_session", Access::Alone, no_further_session),
    ("one_login", Access::AloneWithoutScenario, one_login),
];

fn without_sudo_and_collector(vms: &Vms) -> Result<(), Failed> {
    let _collector = vms.change(
        "vm1",
        "mv /usr/bin/parity-collect /root/",
        "mv /root/parity-collect /usr/bin/",
    )?;
    vms.parity("packages nosudo@vm1")
        .piped()?
        .exit(0)?
        .line_matching(r"^ *ii +bash +amd64")?;
    vms.parity("compare targets --check packages nosudo@vm1 vm1")
        .piped()?
        .exit(0)?
        .line("Result: identical")?;
    Ok(())
}

/// Up to Debian 10 `dpkg-query` fails, since Debian 11 it lists nothing.
fn lost_database(vms: &Vms) -> Result<(), Failed> {
    let _status = vms.change(
        "vm2",
        "mv /var/lib/dpkg/status /root/",
        "mv /root/status /var/lib/dpkg/",
    )?;
    for args in [
        "packages vm2",
        "compare targets --check packages vm1 vm2",
        "compare targets --check packages vm2 vm1",
    ] {
        vms.parity(args)
            .run()?
            .exit(2)?
            .line_starting("parity: cannot list the packages on vm2: dpkg-query ")?;
    }
    Ok(())
}

/// The error of vm2 ends the run, although `dpkg-query` still runs on vm1.
fn first_error(vms: &Vms) -> Result<(), Failed> {
    let query = |command| {
        format!(
            r"mv /usr/bin/dpkg-query /root/ && printf '#!/bin/sh\n{command}\n' >/usr/bin/dpkg-query && chmod 755 /usr/bin/dpkg-query"
        )
    };
    let undo = "mv /root/dpkg-query /usr/bin/";
    let _slow = vms.change("vm1", &query("exec sleep 90"), undo)?;
    let _fails = vms.change("vm2", &query("exit 3"), undo)?;
    for args in [
        "compare targets --check packages vm1 vm2",
        "compare targets --become none root@vm1 root@vm2",
    ] {
        vms.parity(args)
            .timeout(Duration::from_secs(60))
            .run()?
            .exit(2)?
            .line_starting("parity: cannot list the packages on vm2: dpkg-query ")?;
    }
    Ok(())
}

fn without_dpkg_query(vms: &Vms) -> Result<(), Failed> {
    let _query = vms.change(
        "vm2",
        "mv /usr/bin/dpkg-query /root/",
        "mv /root/dpkg-query /usr/bin/",
    )?;
    no_packages_on_vm2(vms)
}

/// Another distribution, with the tools of dpkg as a package.
fn dpkg_tools_elsewhere(vms: &Vms) -> Result<(), Failed> {
    let _system = vms.change(
        "vm2",
        "mv /var/lib/dpkg/status /etc/debian_version /root/",
        "mv /root/status /var/lib/dpkg/ && mv /root/debian_version /etc/",
    )?;
    no_packages_on_vm2(vms)
}

fn no_packages_on_vm2(vms: &Vms) -> Result<(), Failed> {
    let why = "package collection supports Debian-based systems only";
    let one = format!("parity: vm2 has no dpkg packages; {why}");
    let both = format!("parity: vm2 and vm2 have no dpkg packages; {why}");
    let hint = "; '--check filesystem' leaves the packages out";
    let all = format!("compare targets --become none {OUTSIDE}");
    for (args, error) in [
        ("packages vm2", one.clone()),
        ("compare targets --check packages vm1 vm2", one.clone()),
        ("compare targets --check packages vm2 vm2", both.clone()),
        (&format!("{all} root@vm2 root@vm1"), one + hint),
        (&format!("{all} root@vm2 root@vm2"), both + hint),
    ] {
        vms.parity(args).run()?.exit(2)?.line(&error)?;
    }
    // As the error says.
    vms.parity(&format!("{all} --check filesystem root@vm2 root@vm2"))
        .run()?
        .exit(0)?
        .line("Result: identical")?;
    Ok(())
}

/// At the top of the file, since Debian's ends there for a shell that is not interactive.
fn startup_file_with_text(vms: &Vms) -> Result<(), Failed> {
    let list = || vms.parity("packages vm1").piped();
    let want = list()?;
    want.exit(0)?;
    let _bashrc = vms.change(
        "vm1",
        r#"cp -a /home/tester/.bashrc /root/bashrc &&
            sed -i "1i printf 'two lines\\\\nno line break'; export DPKG_ADMINDIR=/nonexistent" /home/tester/.bashrc"#,
        "cp -a /root/bashrc /home/tester/.bashrc && rm /root/bashrc",
    )?;
    let text = vms.ssh("vm1", r#"echo " $DPKG_ADMINDIR""#)?;
    if text != "two lines\nno line break /nonexistent\n" {
        return Err(format!("the startup file prints {text:?}").into());
    }
    let got = list()?;
    got.exit(0)?;
    if got.text != want.text {
        return Err(format!("another list:\n{}\nwant:\n{}", got.text, want.text).into());
    }
    Ok(())
}

/// docs/architecture.md, Escalation.
fn forced_command(vms: &Vms) -> Result<(), Failed> {
    let work = tempfile::tempdir()?;
    let key = work.path().join("key");
    run(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key))?;
    let public_key = fs::read_to_string(key.with_extension("pub"))?;
    let _key = vms.change(
        "vm1",
        &format!(
            r#"cp -a /root/.ssh/authorized_keys /root/keys &&
                echo 'restrict,command="/usr/bin/parity-collect" {}' >>/root/.ssh/authorized_keys"#,
            public_key.trim()
        ),
        "cp -a /root/keys /root/.ssh/authorized_keys && rm /root/keys",
    )?;
    let ssh_config = work.path().join("ssh_config");
    fs::write(
        &ssh_config,
        format!(
            "Host vm1\n  IdentityFile {}\n{}",
            key.display(),
            fs::read_to_string(&vms.ssh_config)?
        ),
    )?;

    for args in [
        "packages root@vm1",
        "compare targets --check packages root@vm1 root@vm1",
        "compare targets --become none root@vm1 root@vm1",
    ] {
        vms.parity_with(&ssh_config, args)
            .run()?
            .exit(2)?
            .line_starting("parity: vm1 did not run the command that lists its packages: ")?;
    }
    vms.parity_with(
        &ssh_config,
        &format!("compare targets --become none --check filesystem {OUTSIDE} root@vm1 root@vm1"),
    )
    .piped()?
    .exit(0)?;
    Ok(())
}

/// How often USER logged in on vm1.
pub(crate) fn logins(vms: &Vms, user: &str) -> Result<u32, Failed> {
    let count =
        format!("journalctl -u ssh -o cat | grep -c '^Accepted publickey for {user} ' || true");
    Ok(vms.root("vm1", &count)?.trim().parse()?)
}

/// All sessions run over one connection, whatever the user's options for shared connections are, and it ends with the run.
fn one_login(vms: &Vms) -> Result<(), Failed> {
    for options in [
        "",
        "--ssh-option ControlMaster=yes --ssh-option ControlPersist=yes",
    ] {
        let before = logins(vms, "tester")?;
        vms.parity(&format!("compare targets {OUTSIDE} {options} vm1 vm2"))
            .password("testerpw")
            .run()?
            .line_starting("Result")?;
        let new = logins(vms, "tester")? - before;
        if new != 1 {
            return Err(format!("{new} logins on vm1 with {options:?}, want 1").into());
        }
        let open = r"for _ in $(seq 10); do
                pgrep -f '[s]shd.*: tester' >/dev/null || exit 0
                sleep 0.5
            done
            echo open";
        if !vms.root("vm1", open)?.is_empty() {
            return Err(format!("a connection stays open with {options:?}").into());
        }
    }
    Ok(())
}

/// The sshd of vm1 runs with OPTION until the guard is dropped. Not reload: that returns before sshd listens again. Without reset-failed, systemd
/// refuses more than 5 starts in 10 seconds, and sshd stays off.
pub(crate) fn sshd_option<'a>(vms: &'a Vms, option: &str) -> Result<Change<'a>, Failed> {
    vms.change(
        "vm1",
        &format!(
            "cp -a /etc/ssh/sshd_config /root/ && sed -i '1i {option}' /etc/ssh/sshd_config && systemctl reset-failed ssh && systemctl restart ssh"
        ),
        "cp -a /root/sshd_config /etc/ssh/ && rm /root/sshd_config && systemctl reset-failed ssh && systemctl restart ssh",
    )
}

/// Whether sshd refused WANT sessions on the target, by what ssh says each time.
pub(crate) fn refusals(out: &Outcome, want: usize) -> Result<(), Failed> {
    let refused = out.text.matches("Session open refused by peer").count();
    if refused != want {
        return Err(format!("{refused} refused sessions, want {want} in:\n{}", out.text).into());
    }
    Ok(())
}

/// A target that allows one session for each connection: an error after the second try, no second login.
fn no_further_session(vms: &Vms) -> Result<(), Failed> {
    let _sshd = sshd_option(vms, "MaxSessions 1")?;
    let before = logins(vms, "root")?;
    let out = vms
        .parity(&format!(
            "compare targets --become none {OUTSIDE} root@vm1 root@vm2"
        ))
        .run()?;
    refusals(&out, 2)?;
    out.exit(2)?
        .line("parity: ssh to vm1 failed (exit status 255); see ssh's message above")?;
    // One of them counts.
    let new = logins(vms, "root")? - before - 1;
    if new != 1 {
        return Err(format!("{new} logins on vm1, want 1").into());
    }
    Ok(())
}
