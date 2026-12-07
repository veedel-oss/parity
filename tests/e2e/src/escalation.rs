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
    (
        "write_acl_above_binary",
        Access::Alone,
        write_acl_above_binary,
    ),
    (
        "read_acl_above_binary",
        Access::Alone,
        read_acl_above_binary,
    ),
    (
        "collect_mode_refuses_unsafe_binary",
        Access::Alone,
        collect_mode_refuses_unsafe_binary,
    ),
    (
        "attach_refuses_unsafe_binary",
        Access::Alone,
        attach_refuses_unsafe_binary,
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
[vm1] parity-collect hold: refusing to run /opt/open/parity-collect as root: /opt/open/parity-collect can be changed by other users: it does not belong to root
parity: parity-collect on vm1 ended with exit status 3; see the messages above

"#]])?;
    Ok(())
}

/// Makes /opt/acl with a copy of the binary and an access ACL that gives nosudo PERM, an octal digit. The VMs have no setfacl, so
/// python3 writes the ACL in the kernel's xattr format (`linux/posix_acl_xattr.h`), which the kernel checks; it sets the group bits of
/// the mode to the ACL's mask.
fn acl_above_binary(perm: u8) -> String {
    let entries =
        format!("[(1, 7, n), (2, {perm}, u), (4, 5, n), (16, {perm} | 5, n), (32, 5, n)]");
    format!(
        "mkdir -m 755 /opt/acl && cp /usr/bin/parity-collect /opt/acl/ && python3 -c 'import os, pwd, struct; \
         u = pwd.getpwnam(\"nosudo\").pw_uid; n = 0xffffffff; os.setxattr(\"/opt/acl\", \"system.posix_acl_access\", \
         struct.pack(\"<I\", 2) + b\"\".join(struct.pack(\"<HHI\", *e) for e in {entries}))'"
    )
}

/// A real ACL, which the unit tests of the holder only imitate. Its mask makes the mode 0775, and a directory may be writable by its
/// group, so only the ACL refuses.
fn write_acl_above_binary(vms: &Vms) -> Result<(), Failed> {
    let _acl = vms.change("vm1", &acl_above_binary(7), "rm -rf /opt/acl")?;
    vms.parity("ping --parity-collect-path /opt/acl/parity-collect vm1").run()?.exit(2)?.own_lines(str![[r#"
[vm1] parity-collect hold: refusing to run /opt/acl/parity-collect as root: /opt/acl can be changed by other users: its ACL gives a named user or group write access
parity: parity-collect on vm1 ended with exit status 3; see the messages above

"#]])?;
    Ok(())
}

fn read_acl_above_binary(vms: &Vms) -> Result<(), Failed> {
    let _acl = vms.change("vm1", &acl_above_binary(5), "rm -rf /opt/acl")?;
    vms.parity("ping --parity-collect-path /opt/acl/parity-collect vm1")
        .password("testerpw")
        .run()?
        .exit(0)?
        .own_lines(str![[r#"
vm1: collect mode running, parity-collect VERSION (protocol 1.0)

"#]])?;
    Ok(())
}

// A directory above the binary that everyone can write to, for collect mode and attach, which run as root without the holder.
const OPEN_DIR: (&str, &str) = (
    "mkdir -m 777 /opt/open && cp /usr/bin/parity-collect /opt/open/",
    "rm -rf /opt/open",
);

/// With --become none no holder runs: collect mode checks its binary itself.
fn collect_mode_refuses_unsafe_binary(vms: &Vms) -> Result<(), Failed> {
    let _open = vms.change("vm1", OPEN_DIR.0, OPEN_DIR.1)?;
    vms.parity("ping --become none --parity-collect-path /opt/open/parity-collect root@vm1")
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
[vm1] parity-collect: refusing to run /opt/open/parity-collect as root: /opt/open can be changed by other users: it is writable by others (mode 0777)
parity: parity-collect on vm1 ended with exit status 3; see the messages above

"#]])?;
    Ok(())
}

/// attach checks its binary before it reads its arguments, also when started as root without the CLI.
fn attach_refuses_unsafe_binary(vms: &Vms) -> Result<(), Failed> {
    let _open = vms.change("vm1", OPEN_DIR.0, OPEN_DIR.1)?;
    let out = vms.root(
        "vm1",
        r#"/opt/open/parity-collect attach 2 0123456789abcdef 2>&1; echo "exit $?""#,
    )?;
    let want = "parity-collect: refusing to run /opt/open/parity-collect as root: /opt/open can be changed by other users: \
                it is writable by others (mode 0777)\nexit 3\n";
    if out != want {
        return Err(format!("parity-collect attach: {out:?}, want {want:?}").into());
    }
    Ok(())
}
