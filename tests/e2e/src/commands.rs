//! `packages` and `compare targets` with sudo, and `parity-collect` run by hand.

use libtest_mimic::Failed;

use crate::vms::Vms;
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    ("packages", Access::Reads, packages),
    ("packages_json", Access::Reads, packages_json),
    ("compare_with_itself", Access::Alone, compare_with_itself),
    (
        "collector_unknown_argument",
        Access::Reads,
        collector_unknown_argument,
    ),
];

fn packages(vms: &Vms) -> Result<(), Failed> {
    vms.parity("packages vm1")
        .password("testerpw")
        .run()?
        .exit(0)?
        .line_matching(r"^ *ii +bash +amd64")?;
    Ok(())
}

fn packages_json(vms: &Vms) -> Result<(), Failed> {
    vms.parity("packages --format json vm1")
        .password("testerpw")
        .run()?
        .exit(0)?
        .line("  \"version\": 1,")?
        .line("  \"target\": \"vm1\",")?;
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
