//! The workspace tests, run as root on each VM: what only a real system can
//! show to them.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use libtest_mimic::Failed;
use serde_json::Value;

use crate::vms::{NAMES, TARGET, Vms, both, message, prebuilt, repository, run};
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[("as_root", Access::Alone, as_root)];

fn as_root(vms: &Vms) -> Result<(), Failed> {
    let tests = test_executables()?;
    let _copied = NAMES
        .iter()
        .map(|vm| {
            // Not install -d: root runs every file in it, so it must not be one that another user of the VM made first.
            vms.change(
                vm,
                "mkdir /tmp/parity-tests && chown tester /tmp/parity-tests",
                "rm -rf /tmp/parity-tests /tmp/parity-tests.log",
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    both(|vm| {
        vms.copy(vm, &tests, "/tmp/parity-tests/")?;
        vms.root(
            vm,
            r#"cd /tmp || exit 1
            for t in /tmp/parity-tests/*; do
                "$t" -q --test-threads=1 >/tmp/parity-tests.log 2>&1 || {
                    tail -40 /tmp/parity-tests.log >&2
                    exit 1
                }
            done"#,
        )
        .map_err(|e| format!("on {vm}: {}", message(&e)).into())
    })?;
    Ok(())
}

fn test_executables() -> Result<Vec<PathBuf>, Failed> {
    if let Some(dir) = prebuilt("PARITY_E2E_TESTS") {
        let mut executables = Vec::new();
        for entry in fs::read_dir(dir)? {
            executables.push(entry?.path());
        }
        return Ok(executables);
    }
    let messages = run(Command::new("cargo")
        .args(["test", "--workspace", "--locked", "--target", TARGET])
        .args(["--no-run", "--message-format=json"])
        .current_dir(repository()))?;
    let mut executables = Vec::new();
    for line in messages.lines() {
        let message: Value = serde_json::from_str(line)?;
        if message["reason"] == "compiler-artifact"
            && message["profile"]["test"] == true
            && let Some(executable) = message["executable"].as_str()
        {
            executables.push(PathBuf::from(executable));
        }
    }
    Ok(executables)
}
