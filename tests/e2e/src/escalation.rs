//! `ping` with sudo, with su and as root, and the errors of escalation, the
//! connection and the installed binary.

use libtest_mimic::Failed;
use snapbox::str;

use crate::vms::Vms;
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    ("ping_sudo", Access::Reads, ping_sudo),
    ("ping_su", Access::Reads, ping_su),
    (
        "ping_root_without_escalation",
        Access::Reads,
        ping_root_without_escalation,
    ),
    (
        "no_escalation_as_non_root",
        Access::Reads,
        no_escalation_as_non_root,
    ),
    ("wrong_password", Access::Reads, wrong_password),
    ("not_in_sudoers", Access::Reads, not_in_sudoers),
    ("wrong_su_password", Access::Reads, wrong_su_password),
    ("binary_not_found", Access::Reads, binary_not_found),
    ("ssh_failure", Access::Reads, ssh_failure),
    ("option_like_target", Access::Reads, option_like_target),
    (
        "version_mismatch_before_password",
        Access::Alone,
        version_mismatch_before_password,
    ),
    (
        "binary_writable_by_others",
        Access::Alone,
        binary_writable_by_others,
    ),
    (
        "binary_owned_by_another_user",
        Access::Alone,
        binary_owned_by_another_user,
    ),
];

fn ping_sudo(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping vm1")
        .password("testerpw")
        .run()?
        .exit(0)?
        .own_lines(str![[r#"
vm1: collect mode running, parity-collect VERSION (protocol 1.0)

"#]])?;
    Ok(())
}

fn ping_su(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --become su vm1")
        .password("rootpw")
        .run()?
        .exit(0)?
        .own_lines(str![[r#"
vm1: collect mode running, parity-collect VERSION (protocol 1.0)

"#]])?;
    Ok(())
}

/// The user name of the target is not shown.
fn ping_root_without_escalation(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --become none root@vm1")
        .run()?
        .exit(0)?
        .own_lines(str![[r#"
vm1: collect mode running, parity-collect VERSION (protocol 1.0)

"#]])?;
    Ok(())
}

fn no_escalation_as_non_root(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --become none vm1").run()?.exit(2)?.own_lines(str![[r#"
[vm1] parity-collect: must run as root (effective UID 0); the parity CLI starts it with sudo or su
parity: collect mode on vm1 is not running as root; use --become sudo or --become su, or log in as root

"#]])?;
    Ok(())
}

fn wrong_password(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping vm1").password("wrong").run()?.exit(2)?.own_lines(str![[r#"
parity: privilege escalation with sudo on vm1 failed (exit status 1): wrong password, not allowed, or sudo not available; see the message above

"#]])?;
    Ok(())
}

fn not_in_sudoers(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping nosudo@vm1").password("nosudopw").run()?.exit(2)?.own_lines(str![[r#"
parity: privilege escalation with sudo on vm1 failed (exit status 1): wrong password, not allowed, or sudo not available; see the message above

"#]])?;
    Ok(())
}

fn wrong_su_password(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --become su vm1").password("wrong").run()?.exit(2)?.own_lines(str![[r#"
parity: privilege escalation with su on vm1 failed (exit status 1): wrong password, not allowed, or su not available; see the message above

"#]])?;
    Ok(())
}

fn binary_not_found(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --parity-collect-path /opt/none/parity-collect vm1").run()?.exit(2)?.own_lines(str![[r#"
parity: parity-collect not found or not executable on vm1 as '/opt/none/parity-collect'; install the parity-collect package there, or point to it with --parity-collect-path

"#]])?;
    Ok(())
}

fn ssh_failure(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --ssh-option Port=1 vm1")
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
parity: ssh to vm1 failed (exit status 255); see ssh's message above

"#]])?;
    Ok(())
}

fn option_like_target(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping -- -oProxyCommand=x")
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
parity: invalid target '-oProxyCommand=x': a target must not start with '-'

"#]])?;
    Ok(())
}

/// Refused before the password prompt. The stand-in prints a hold line of
/// protocol 0.9, older than the CLI's (docs/collect-mode.md, Attaching).
fn version_mismatch_before_password(vms: &Vms) -> Result<(), Failed> {
    let _old = vms.change(
        "vm1",
        r#"printf '#!/bin/sh\necho "PARITY-HOLD 0 9 0.9.0 $$ 2f"\n' >/usr/local/bin/parity-collect-old &&
            chmod 755 /usr/local/bin/parity-collect-old"#,
        "rm -f /usr/local/bin/parity-collect-old",
    )?;
    vms.parity("ping --parity-collect-path /usr/local/bin/parity-collect-old vm1").run()?.exit(2)?.own_lines(str![[r#"
parity: parity-collect 0.9.0 on vm1 speaks protocol 0.9, but parity VERSION needs protocol 1.0 or a later 1.x; install or upgrade the parity-collect package on vm1

"#]])?;
    Ok(())
}

fn binary_writable_by_others(vms: &Vms) -> Result<(), Failed> {
    let _open = vms.change(
        "vm1",
        "mkdir -m 777 /opt/open && cp /usr/bin/parity-collect /opt/open/",
        "rm -rf /opt/open",
    )?;
    vms.parity("ping --parity-collect-path /opt/open/parity-collect vm1").run()?.exit(2)?.own_lines(str![[r#"
[vm1] parity-collect hold: refusing to run /opt/open/parity-collect as root: /opt/open can be changed by other users: it is writable by others (mode 0777)
parity: parity-collect on vm1 ended with exit status 3; see the messages above

"#]])?;
    Ok(())
}

fn binary_owned_by_another_user(vms: &Vms) -> Result<(), Failed> {
    let _foreign = vms.change(
        "vm1",
        "mkdir -m 755 /opt/open && cp /usr/bin/parity-collect /opt/open/ && chown 1001 /opt/open/parity-collect",
        "rm -rf /opt/open",
    )?;
    vms.parity("ping --parity-collect-path /opt/open/parity-collect vm1").run()?.exit(2)?.own_lines(str![[r#"
[vm1] parity-collect hold: refusing to run /opt/open/parity-collect as root: /opt/open/parity-collect can be changed by other users: it belongs to neither root nor you
parity: parity-collect on vm1 ended with exit status 3; see the messages above

"#]])?;
    Ok(())
}
