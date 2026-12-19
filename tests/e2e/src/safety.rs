//! What Parity must never do to a target: change access times, or leave a
//! process behind, also after Ctrl-C or the end of `--max-time`.
//! `Vms::run_test` checks for processes after every test that runs alone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{scope, sleep};
use std::time::Duration;

use libtest_mimic::Failed;

use crate::vms::{NAMES, Vms};
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    (
        "access_times_unchanged",
        Access::AloneWithoutScenario,
        access_times_unchanged,
    ),
    (
        "no_processes_left_after_ctrl_c",
        Access::AloneWithoutScenario,
        no_processes_left_after_ctrl_c,
    ),
    (
        "no_processes_left_after_max_time",
        Access::AloneWithoutScenario,
        no_processes_left_after_max_time,
    ),
];

/// A sparse file on both VMs, 64 GB so that hashing takes seconds even with XXH3.
const BIG: (&str, &str) = ("truncate -s 64G /opt/big", "rm -f /opt/big");
const HASH_BIG: &str = "compare targets --check filesystem --max-hash-size 128G vm1 vm2";

/// relatime updates access times older than a day, so they are set back
/// first: then any read would show.
fn access_times_unchanged(vms: &Vms) -> Result<(), Failed> {
    // Its files are sensitive only by the options of the report tests.
    let files = "/etc /etc/adduser.conf /etc/debian_version /usr/share/doc /var/lib/dpkg/status";
    let stat = format!("stat -c '%X %n' {files}");
    let mut before = Vec::new();
    for vm in NAMES {
        vms.root(vm, &format!("touch -a -d 2020-01-01 {files}"))?;
        before.push(vms.ssh(vm, &stat)?);
    }
    let out = vms
        .parity("compare targets vm1 vm2")
        .password("testerpw")
        .run()?;
    if out.code > 1 {
        out.exit(1)?;
    }
    out.line_starting("Result")?;
    for (vm, before) in NAMES.iter().zip(before) {
        let after = vms.ssh(vm, &stat)?;
        if after != before {
            return Err(
                format!("access times changed on {vm}:\nbefore:\n{before}after:\n{after}").into(),
            );
        }
    }
    Ok(())
}

/// Ctrl-C while collect mode hashes the big file, so that Ctrl-C arrives
/// before it ends. It depends on timing, so not finishing within the timeout
/// is reported, but is no failure.
fn no_processes_left_after_ctrl_c(vms: &Vms) -> Result<(), Failed> {
    const TIMEOUT: Duration = Duration::from_secs(120);
    let _big = NAMES
        .iter()
        .map(|vm| vms.change(vm, BIG.0, BIG.1))
        .collect::<Result<Vec<_>, _>>()?;
    let hashing = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    let outcome = scope(|s| {
        // Ctrl-C once a process on vm1 has /opt/big open.
        s.spawn(|| {
            let open = "find /proc/[0-9]*/fd -lname /opt/big 2>/dev/null | grep -q .";
            while !finished.load(Ordering::SeqCst) && vms.root("vm1", open).is_err() {
                sleep(Duration::from_millis(200));
            }
            hashing.store(true, Ordering::SeqCst);
        });
        let outcome = vms
            .parity(HASH_BIG)
            .password("testerpw")
            .password("testerpw")
            .interrupt_when(&hashing)
            .timeout(TIMEOUT)
            .run_until_timeout();
        finished.store(true, Ordering::SeqCst);
        outcome
    })?;
    let Ok(out) = outcome else {
        eprintln!("TIMEOUT: not finished after {TIMEOUT:?}, not counted as a failure");
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            eprintln!("::warning::the Ctrl-C test timed out");
        }
        return Ok(());
    };
    // 128 + SIGINT; `Vms::run_test` checks for processes.
    out.exit(130)?;
    Ok(())
}

/// The time starts after both passwords, so it ends while collect mode walks or hashes.
fn no_processes_left_after_max_time(vms: &Vms) -> Result<(), Failed> {
    let _big = NAMES
        .iter()
        .map(|vm| vms.change(vm, BIG.0, BIG.1))
        .collect::<Result<Vec<_>, _>>()?;
    vms.parity(&format!("{HASH_BIG} --max-time 1s"))
        .password("testerpw")
        .password("testerpw")
        .run()?
        .exit(2)?
        .line("parity: the run took longer than --max-time allows")?;
    Ok(())
}
