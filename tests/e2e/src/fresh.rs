//! Two fresh installs compare as identical, and changes made to one show up.

use libtest_mimic::Failed;

use crate::parity::Run;
use crate::vms::Vms;
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    ("identical", Access::AloneWithoutScenario, identical),
    ("journal", Access::Alone, journal),
    (
        "changes_show_up",
        Access::AloneWithoutScenario,
        changes_show_up,
    ),
];

/// What any two installs differ in (docs/compare-with-base-install.md), the
/// DHCP lease up to Debian 11 and the sudo lecture records of other tests.
const EXCLUDES: &str = "--exclude /etc/machine-id --exclude /etc/ssh --exclude /var/lib/cloud \
    --exclude /var/lib/dhcp --exclude /var/lib/sudo";

fn compare(vms: &Vms) -> Run<'_> {
    vms.parity(&format!("compare targets {EXCLUDES} vm1 vm2"))
        .password("testerpw")
}

fn identical(vms: &Vms) -> Result<(), Failed> {
    compare(vms)
        .run()?
        .exit(0)?
        .line("Result: identical")?
        .line_starting("  /etc/shadow: sensitive path")?;
    Ok(())
}

/// A pending journal entry counts, as for dpkg-query: bash's record, on hold.
fn journal(vms: &Vms) -> Result<(), Failed> {
    let _journal = vms.change(
        "vm2",
        r#"mkdir -p /var/lib/dpkg/updates &&
            awk -v RS= -v ORS="\n\n" "/^Package: bash\n/" /var/lib/dpkg/status |
            sed "s/^Status: install ok installed/Status: hold ok installed/" \
            >/var/lib/dpkg/updates/0000"#,
        "rm -f /var/lib/dpkg/updates/0000",
    )?;
    vms.parity("packages vm2")
        .password("testerpw")
        .run()?
        .exit(0)?
        .line_matching(r"^ *hi +bash +amd64")?;
    vms.parity("compare targets --check packages vm1 vm2")
        .password("testerpw")
        .run()?
        .exit(1)?
        .line_matching(r"^ *bash +amd64 +[^ ]+ +[^ ]+ \(hold\)")?;
    Ok(())
}

fn changes_show_up(vms: &Vms) -> Result<(), Failed> {
    let _changes = vms.change(
        "vm2",
        "cp -a /etc/adduser.conf /run/adduser.conf &&
            echo extra >>/etc/adduser.conf &&
            chmod 4755 /usr/bin/ls &&
            mkdir -p /opt/app/lib && touch /opt/app/lib/x &&
            chown 1000 /var/lib/dpkg/info/bash.list",
        "mv /run/adduser.conf /etc/adduser.conf &&
            chmod 0755 /usr/bin/ls &&
            rm -rf /opt/app &&
            chown 0 /var/lib/dpkg/info/bash.list",
    )?;
    compare(vms)
        .run()?
        .exit(1)?
        .line_matching(r"^ +\+\+\+ vm2:/etc/adduser.conf")?
        .line_matching(r"^ +\+extra")?
        .line_matching("mode: 0755 -> 4755")?
        .line("+ /opt/app (directory, 2 entries below)")?
        .line_matching("uid: 0 -> 1000")?;
    Ok(())
}
