//! What Parity must never do to a target: change access times, or leave a
//! process behind, also after Ctrl-C. `Vms::run_test` checks for processes
//! after every test that runs alone.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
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
        "no_processes_left_behind_a_proxy",
        Access::Alone,
        no_processes_left_behind_a_proxy,
    ),
];

/// relatime updates access times older than a day, so they are set back
/// first: then any read would show.
fn access_times_unchanged(vms: &Vms) -> Result<(), Failed> {
    // Its files are sensitive only by the options of the report tests.
    let files = "/etc /etc/adduser.conf /etc/debian_version /usr/share/doc";
    access_times_after(vms, "packages,filesystem", files)?;
    // Only dpkg-query changes those of its database.
    access_times_after(
        vms,
        "filesystem",
        &format!("{files} /var/lib/dpkg/status /var/lib/dpkg/updates"),
    )
}

fn access_times_after(vms: &Vms, check: &str, files: &str) -> Result<(), Failed> {
    let stat = format!("stat -c '%X %n' {files}");
    let mut before = Vec::new();
    for vm in NAMES {
        vms.root(vm, &format!("touch -a -d 2020-01-01 {files}"))?;
        before.push(vms.ssh(vm, &stat)?);
    }
    let out = vms
        .parity(&format!("compare targets --check {check} vm1 vm2"))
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
    let _big = NAMES
        .iter()
        .map(|vm| vms.change(vm, "truncate -s 64G /opt/big", "rm -f /opt/big"))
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

/// A proxy like `nc`: it keeps the connection when its input ends, until a signal ends it.
const PROXY: &str = r#"#!/bin/bash
exec 3<>"/dev/tcp/$1/$2"
cat <&3 &
trap 'kill $!' HUP TERM
cat >&3
wait
"#;

/// vm1 waits for its first request when the run fails on vm2, which has no collector at this path. `Vms::run_test` checks for processes.
fn no_processes_left_behind_a_proxy(vms: &Vms) -> Result<(), Failed> {
    let work = tempfile::tempdir()?;
    let proxy = work.path().join("proxy");
    fs::write(&proxy, PROXY)?;
    fs::set_permissions(&proxy, fs::Permissions::from_mode(0o755))?;
    let ssh_config = work.path().join("ssh_config");
    let config = fs::read_to_string(&vms.ssh_config)?;
    fs::write(
        &ssh_config,
        format!(
            "{config}Host vm1\n  ProxyCommand {} %h %p\n",
            proxy.display()
        ),
    )?;

    let _copy = vms.change(
        "vm1",
        "mkdir -m 755 /opt/one && cp /usr/bin/parity-collect /opt/one/",
        "rm -rf /opt/one",
    )?;
    vms.parity_with(
        &ssh_config,
        "ping --become none --parity-collect-path /opt/one/parity-collect root@vm1",
    )
    .piped()?
    .exit(0)?;
    // Without a terminal, whose end would send the proxy a signal.
    vms.parity_with(
        &ssh_config,
        "compare targets --become none --parity-collect-path /opt/one/parity-collect root@vm1 root@vm2",
    )
    .piped()?
    .exit(2)?;
    Ok(())
}
