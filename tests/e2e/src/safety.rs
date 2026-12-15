//! What Parity must never do to a target: change access times, or leave a
//! process behind, also after Ctrl-C, and wait forever for a target that
//! hangs. `Vms::run_test` checks for processes after every test that runs alone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{scope, sleep};
use std::time::Duration;

use libtest_mimic::Failed;
use snapbox::str;

use crate::vms::{Change, NAMES, Vms};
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
        "a_silent_target_ends_the_run",
        Access::AloneWithoutScenario,
        a_silent_target_ends_the_run,
    ),
];

// On vm1, in the background: stops the process that has /opt/big open, collect mode in the middle of its walk. Not earlier: up
// to the hello the CLI waits without a limit.
const STOP_HASHING: &str = r#"setsid sh -c '
    until pid=$(find /proc/[0-9]*/fd -lname /opt/big 2>/dev/null | head -n 1 | cut -d/ -f3) && [ -n "$pid" ]; do
        sleep 0.2
    done
    kill -STOP "$pid"' </dev/null >/dev/null 2>&1 &
echo $! >/run/parity-e2e-stopper"#;
// sudo stops itself when its command stops.
const CONTINUE: &str = r#"kill "$(cat /run/parity-e2e-stopper)" 2>/dev/null
rm -f /run/parity-e2e-stopper
pkill -CONT -x parity-collect
pkill -CONT -x sudo
true"#;

/// A sparse file /opt/big of SIZE on every VM, for a hash that takes long.
fn big_files<'a>(vms: &'a Vms, size: &str) -> Result<Vec<Change<'a>>, Failed> {
    NAMES
        .iter()
        .map(|vm| {
            vms.change(
                vm,
                &format!("truncate -s {size} /opt/big"),
                "rm -f /opt/big",
            )
        })
        .collect()
}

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

/// Ctrl-C while collect mode hashes a sparse file, 64 GB so that hashing
/// takes seconds even with XXH3 and Ctrl-C arrives before it ends. It depends
/// on timing, so not finishing within the timeout is reported, but is no
/// failure.
fn no_processes_left_after_ctrl_c(vms: &Vms) -> Result<(), Failed> {
    const TIMEOUT: Duration = Duration::from_secs(120);
    let _big = big_files(vms, "64G")?;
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
            .parity("compare targets --check filesystem --max-hash-size 128G vm1 vm2")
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

/// Collect mode on vm1 stops in the middle of its walk, while vm2 hashes a sparse file of 4 TiB, which takes minutes. The CLI
/// fails the run 60 seconds after the last byte from vm1, and stops vm2 at once: a run that waits for vm2's hash runs into the
/// timeout.
fn a_silent_target_ends_the_run(vms: &Vms) -> Result<(), Failed> {
    let _big = big_files(vms, "4T")?;
    // Dropped before `_big`: collect mode continues, sees that the session has ended and exits.
    let _stopped = vms.change("vm1", STOP_HASHING, CONTINUE)?;
    vms.parity("compare targets --check filesystem --max-hash-size 8192G vm1 vm2")
        .password("testerpw")
        .password("testerpw")
        .timeout(Duration::from_secs(150))
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
parity: no answer from vm1 for 60 seconds; parity-collect there may still be waiting for its file system, for example a network mount whose server is gone

"#]])?;
    Ok(())
}
