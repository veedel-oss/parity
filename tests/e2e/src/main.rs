//! The e2e tests on two VMs (README.md next to Cargo.toml).

mod colours;
mod commands;
mod escalation;
mod fresh;
mod packages;
mod parity;
mod reports;
mod safety;
mod vms;
mod workspace;

use std::sync::{Arc, OnceLock};

use libtest_mimic::{Arguments, Failed, Trial};
use vms::{Vms, message};

pub(crate) type Test = fn(&Vms) -> Result<(), Failed>;

/// What a test needs of the VMs (README.md, How they are written). Tests
/// that only read run at the same time, the others alone; in this order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Access {
    /// Only reads, with or without the scenario.
    Reads,
    /// Only reads, with the scenario.
    ReadsScenario,
    /// Changes a VM only with files of its own and waits for a limit of the CLI: runs at the same time as the other tests of its kind,
    /// never next to a test of another kind.
    Together,
    /// Changes a VM, or needs no other test to run.
    Alone,
    /// As `Alone`, without the scenario.
    AloneWithoutScenario,
}

fn main() {
    let mut args = Arguments::from_args();
    args.test_threads.get_or_insert(4);
    let os = std::env::var("PARITY_E2E_OS").unwrap_or_default();
    if !args.list
        && let Err(e) = vms::Image::of(&os)
    {
        eprintln!("error: {e}");
        std::process::exit(2);
    }

    // Booted by the first test that runs, so --list or a filter that matches
    // nothing boots no VM.
    let vms: Arc<OnceLock<Result<Vms, Failed>>> = Arc::default();
    let mut trials = [
        ("workspace", workspace::TESTS),
        ("escalation", escalation::TESTS),
        ("commands", commands::TESTS),
        ("colours", colours::TESTS),
        ("fresh", fresh::TESTS),
        ("packages", packages::TESTS),
        ("reports", reports::TESTS),
        ("safety", safety::TESTS),
    ]
    .into_iter()
    .flat_map(|(module, tests)| {
        tests
            .iter()
            .map(move |(name, access, test)| (module, *name, *access, *test))
    })
    .collect::<Vec<_>>();
    // Each state of the scenario once, and no test that runs alone between
    // those that read.
    trials.sort_by_key(|(_, _, access, _)| *access);
    let trials = trials
        .into_iter()
        .map(|(module, name, access, test)| {
            let vms = Arc::clone(&vms);
            let os = os.clone();
            let name = format!("{module}::{name}");
            Trial::test(name.clone(), move || {
                match vms.get_or_init(|| Vms::boot(&os)) {
                    Ok(vms) => vms.run_test(&name, access, test),
                    Err(e) => Err(format!("VMs did not come up: {}", message(e)).into()),
                }
            })
        })
        .collect();

    let conclusion = libtest_mimic::run(&args, trials);
    if let Some(Ok(vms)) = vms.get() {
        let times = vms.times();
        if !times.is_empty() {
            println!("times of the tests, the longest first:");
            for (name, took) in times {
                println!("{:>7.1} s  {name}", took.as_secs_f64());
            }
        }
    }
    // exit() skips destructors: remove the containers first.
    drop(vms);
    conclusion.exit();
}
