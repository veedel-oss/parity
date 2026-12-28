//! The whole report, as text and as JSON, for one of each kind of difference
//! (`scenario.sh`), against the files in `expected/`. Everything but one
//! directory of /scenario is excluded, so the reports are the same on every
//! OS. `SNAPSHOTS=overwrite` writes the reports into the files instead.

use libtest_mimic::Failed;
use snapbox::file;

use crate::parity::Outcome;
use crate::vms::Vms;
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    ("text", Access::ReadsScenario, text),
    ("json", Access::ReadsScenario, json),
    ("reverse", Access::ReadsScenario, reverse),
    ("mtime", Access::ReadsScenario, mtime),
    ("max_hash_size", Access::ReadsScenario, max_hash_size),
    ("patterns", Access::ReadsScenario, patterns),
    ("diff_paths", Access::ReadsScenario, diff_paths),
    (
        "packages_as_dpkg_query_lists_them",
        Access::ReadsScenario,
        packages_as_dpkg_query_lists_them,
    ),
];

/// The top-level directories the default excludes leave, apart from
/// /scenario.
pub(crate) const OUTSIDE: &str = "--exclude /bin --exclude /etc --exclude /home --exclude /lib* \
    --exclude /opt --exclude /root --exclude /sbin --exclude /srv --exclude /usr --exclude /var";

/// /scenario/main only.
const MAIN: &str = "--exclude /scenario/hash --exclude /scenario/mtime \
    --exclude /scenario/patterns --max-diff-size 1024";

/// `compare targets` with ARGS, as root without escalation, so without a terminal,
/// everything outside of /scenario excluded and diffs in /scenario.
fn report(vms: &Vms, args: &str) -> Result<Outcome, Failed> {
    vms.parity(&format!(
        "compare targets --become none {OUTSIDE} --diff-path /scenario {args}"
    ))
    .piped()
}

fn text(vms: &Vms) -> Result<(), Failed> {
    report(vms, &format!("{MAIN} root@vm1 root@vm2"))?
        .exit(1)?
        .is(file!["../expected/report.txt": Text])?;
    Ok(())
}

fn json(vms: &Vms) -> Result<(), Failed> {
    report(vms, &format!("{MAIN} --format json root@vm1 root@vm2"))?
        .exit(1)?
        .is(file!["../expected/report.json": Text])?;
    Ok(())
}

/// Every difference flips.
fn reverse(vms: &Vms) -> Result<(), Failed> {
    report(vms, &format!("{MAIN} root@vm2 root@vm1"))?
        .exit(1)?
        .is(file!["../expected/report-reverse.txt": Text])?;
    Ok(())
}

fn mtime(vms: &Vms) -> Result<(), Failed> {
    report(
        vms,
        "--check filesystem --with-mtime \
            --exclude /scenario/hash --exclude /scenario/main --exclude /scenario/patterns \
            root@vm1 root@vm2",
    )?
    .exit(1)?
    .is(file!["../expected/report-mtime.txt": Text])?;
    Ok(())
}

/// Files above the size differ only by their metadata.
fn max_hash_size(vms: &Vms) -> Result<(), Failed> {
    report(
        vms,
        "--check filesystem --max-hash-size 100 \
            --exclude /scenario/main --exclude /scenario/mtime --exclude /scenario/patterns \
            root@vm1 root@vm2",
    )?
    .exit(1)?
    .is(file!["../expected/report-max-hash-size.txt": Text])?;
    Ok(())
}

/// Everything in /scenario/patterns differs, so only what the patterns leave
/// out is missing.
fn patterns(vms: &Vms) -> Result<(), Failed> {
    report(
        vms,
        "--check filesystem \
            --exclude /scenario/hash --exclude /scenario/main --exclude /scenario/mtime \
            --exclude /scenario/patterns/*.tmp --exclude !/scenario/patterns/a.tmp \
            --exclude /scenario/patterns/**/cache \
            --exclude /scenario/patterns/log-20[0-9][0-9]-old \
            root@vm1 root@vm2",
    )?
    .exit(1)?
    .is(file!["../expected/report-patterns.txt": Text])?;
    Ok(())
}

/// Only the files that the diff paths cover get a diff: by default those below
/// /etc, which the reports exclude.
fn diff_paths(vms: &Vms) -> Result<(), Failed> {
    vms.parity(&format!(
        "compare targets --become none --check filesystem {OUTSIDE} \
            --exclude /scenario/hash --exclude /scenario/main --exclude /scenario/mtime \
            --diff-path /scenario/patterns/keep --diff-path /scenario/patterns/log-* \
            --diff-path !/scenario/patterns/log-2020-old root@vm1 root@vm2"
    ))
    .piped()?
    .exit(1)?
    .is(file!["../expected/report-diff-paths.txt": Text])?;
    Ok(())
}

/// The whole package list, while the scenario's packages on hold,
/// half-configured and removed (rc) are on vm2. The columns are joined with
/// single spaces, since their widths depend on the OS.
fn packages_as_dpkg_query_lists_them(vms: &Vms) -> Result<(), Failed> {
    let packages = vms.parity("packages vm2").piped()?;
    packages
        .exit(0)?
        .line_matching(r"^ *hi +parity-scenario-hold +all +1\.0( |$)")?
        .line_matching(r"^ *iF +parity-scenario-half +all +1\.0( |$)")?
        .line_matching(r"^ *rc +parity-scenario-rc +all +1\.0( |$)")?;
    let listed = columns(packages.text.lines().skip(1));
    let dpkg = vms.root(
        "vm2",
        r#"dpkg-query -W -f '${db:Status-Abbrev} ${Package} ${Architecture} ${Version}\n'"#,
    )?;
    let installed = columns(
        dpkg.lines()
            .filter(|line| line.as_bytes().get(1) != Some(&b'n')),
    );
    snapbox::Assert::new()
        .try_eq(Some(&"parity packages"), listed.into(), installed.into())
        .map_err(|e| Failed::from(e.to_string()))?;
    Ok(())
}

fn columns<'s>(lines: impl Iterator<Item = &'s str>) -> String {
    let mut rows: Vec<String> = lines
        .map(|line| {
            line.split_whitespace()
                .take(4)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    rows.sort();
    rows.iter().map(|row| row.clone() + "\n").collect()
}
