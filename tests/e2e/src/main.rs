//! The e2e tests on two VMs (README.md next to Cargo.toml):
//! `PARITY_E2E_OS=debian-12 cargo test --manifest-path tests/e2e/Cargo.toml`.
//! Filters and `--list` work as for any cargo test.

mod colours;
mod commands;
mod escalation;
mod fresh;
mod parity;
mod reports;
mod safety;
mod vms;
mod workspace;

use std::sync::{Arc, OnceLock};

use libtest_mimic::{Arguments, Failed, Trial};
use vms::Vms;

pub(crate) type Test = fn(&Vms) -> Result<(), Failed>;

fn main() {
    let mut args = Arguments::from_args();
    // The tests change the VMs, so one at a time.
    args.test_threads = Some(1);
    let os = std::env::var("PARITY_E2E_OS").unwrap_or_default();
    if !args.list
        && let Err(e) = vms::image_url(&os)
    {
        eprintln!("error: {e}");
        std::process::exit(2);
    }

    // Booted by the first test that runs, so --list or a filter that matches
    // nothing boots no VM.
    let vms: Arc<OnceLock<Result<Vms, String>>> = Arc::default();
    let trials = [
        ("workspace", workspace::TESTS),
        ("escalation", escalation::TESTS),
        ("commands", commands::TESTS),
        ("colours", colours::TESTS),
        ("fresh", fresh::TESTS),
        ("reports", reports::TESTS),
        ("safety", safety::TESTS),
    ]
    .into_iter()
    .flat_map(|(module, tests)| tests.iter().map(move |(name, test)| (module, *name, *test)))
    .map(|(module, name, test)| {
        let vms = Arc::clone(&vms);
        let os = os.clone();
        Trial::test(format!("{module}::{name}"), move || {
            match vms.get_or_init(|| Vms::boot(&os)) {
                Ok(vms) => test(vms),
                Err(e) => Err(format!("VMs did not come up: {e}").into()),
            }
        })
    })
    .collect();

    let conclusion = libtest_mimic::run(&args, trials);
    // exit() skips destructors: remove the containers first.
    drop(vms);
    conclusion.exit();
}
