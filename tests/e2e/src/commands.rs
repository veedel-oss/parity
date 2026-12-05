//! `packages` and `compare` with sudo.

use libtest_mimic::Failed;

use crate::vms::Vms;
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    ("packages", Access::Reads, packages),
    ("compare_with_itself", Access::Alone, compare_with_itself),
];

fn packages(vms: &Vms) -> Result<(), Failed> {
    vms.parity("packages vm1")
        .password("testerpw")
        .run()?
        .exit(0)?
        .line_matching(r"^ *ii +bash +amd64")?;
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
    vms.parity("compare vm1 vm1")
        .password("testerpw")
        .run()?
        .exit(0)?
        .line("Result: identical")?
        .line_starting("  /opt/kmsg: on a pseudo file system")?;
    Ok(())
}
