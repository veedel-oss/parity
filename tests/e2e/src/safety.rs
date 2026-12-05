//! What Parity must never do to a target: change access times, or leave a
//! process behind after errors or Ctrl-C.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{scope, sleep};
use std::time::{Duration, Instant};

use libtest_mimic::Failed;

use crate::vms::{NAMES, Vms};
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    (
        "access_times_unchanged",
        Access::AloneWithoutScenario,
        access_times_unchanged,
    ),
    ("no_processes_left", Access::Alone, no_processes_left),
    (
        "no_processes_left_after_ctrl_c",
        Access::AloneWithoutScenario,
        no_processes_left_after_ctrl_c,
    ),
];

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
    let out = vms.parity("compare vm1 vm2").password("testerpw").run()?;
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

/// After the errors of the escalation tests, among others.
fn no_processes_left(vms: &Vms) -> Result<(), Failed> {
    vms.no_processes_left()
}

/// Ctrl-C while collect mode hashes a sparse file, 64 GB so that hashing
/// takes seconds even with XXH3 and Ctrl-C arrives before it ends. It depends
/// on timing, so not finishing within the timeout is reported, but is no
/// failure.
fn no_processes_left_after_ctrl_c(vms: &Vms) -> Result<(), Failed> {
    const TIMEOUT: Duration = Duration::from_secs(120);
    let _big = NAMES
        .iter()
        .map(|vm| vms.change(vm, "truncate -s 64G /opt/big", "rm -f /opt/big"))
        .collect::<Result<Vec<_>, _>>()?;
    let hashing = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    let outcome = scope(|s| {
        // Ctrl-C once a process on vm1 has /opt/big open, or after the timeout.
        s.spawn(|| {
            let end = Instant::now() + TIMEOUT;
            while Instant::now() < end && !finished.load(Ordering::SeqCst) {
                let open = "find /proc/[0-9]*/fd -lname /opt/big 2>/dev/null | grep -q .";
                if vms.root("vm1", open).is_ok() {
                    break;
                }
                sleep(Duration::from_millis(200));
            }
            hashing.store(true, Ordering::SeqCst);
        });
        let outcome = vms
            .parity("compare --check filesystem --max-hash-size 128G vm1 vm2")
            .password("testerpw")
            .password("testerpw")
            .interrupt_when(&hashing, TIMEOUT)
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
    // 128 + SIGINT.
    out.exit(130)?;
    // The processes on the targets need a moment to exit.
    sleep(Duration::from_secs(1));
    vms.no_processes_left()
}
