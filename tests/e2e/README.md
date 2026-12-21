# e2e tests

The e2e tests test what only a real system can show: an own kernel, real ssh, sudo and su. They are a Rust crate in a workspace of its own, like `fuzz/`, never part of a build or release. `PARITY_E2E_OS` names the OS, one of those in [images.txt](images.txt): `debian-10`, `debian-11`, `debian-12` or `debian-13`; nothing else is tested. CI runs all four, one job per OS (`.github/workflows/e2e.yml`), and on `main` one more against the latest released `parity-collect` (see [How they run](#how-they-run)). How to run them locally is in [CONTRIBUTING.md](../../CONTRIBUTING.md#tests).

## How they run

The first test that runs boots two VMs, `vm1` and `vm2`, from the cloud image of the OS that [images.txt](images.txt) pins: one build, with its SHA512. The image is cached in `~/.cache/parity-vm` and kept while its SHA512 matches; otherwise it is downloaded again, with retries, and a download that does not match fails the test. [update-images.sh](update-images.sh) pins the newest builds ([docs/maintaining.md](../../docs/maintaining.md#cloud-images)). qemu runs as an unprivileged user in a container built from the [Dockerfile](Dockerfile) here, started with testcontainers: the disk and the cloud-init seed stay in the container, the VM's ssh port is published on the loopback only, and the containers are removed after the last test and on Ctrl-C. The systemd timers of both VMs are stopped, as their services change files at times of their own. The harness's own commands as root then share one ssh connection per VM, so they do not log in again; Parity's runs and the commands as `tester` open their own.

The tests take the static binaries built before: `PARITY_E2E_BIN` names the CLI, `PARITY_E2E_COLLECT_BIN` the collector, with the copyright file of its package `<binary>.copyright` next to it as `make copyright` generates it. The package `parity-collect` is built from the binary and that file with `packaging/deb/build.sh` and installed on both VMs, and `parity` is tested against them over real ssh, with sudo, with su and as root. `PARITY_E2E_COLLECT_DEB` names a package of `parity-collect` to install in place of the collector's binary, such as a release's, `PARITY_E2E_TESTS` a folder with the executables of the workspace tests (these four relative to the repository's root, unless absolute), and `PARITY_E2E_IMAGE` a runner image already in docker: CI builds them and the e2e tests once and runs them on every OS. `make e2e` does the same locally: it builds them once and runs every OS at the same time with [run.sh](run.sh), each with two VMs of its own and its output in `target/e2e/<OS>.log`, or one OS with its output on the terminal (`make e2e OS=debian-12`); the eight VMs of all four OSes need 8 GB of memory. On `main`, and when started by hand, CI also runs the CLI of the commit against the latest released `parity-collect`, after checking its checksum and attestation, on the newest version of each distribution: a release of `parity` must work with the collector installed on the targets ([docs/maintaining.md](../../docs/maintaining.md#releases)). Pull requests skip that run, as one may need a collector not released yet. The tests that only read the VMs run at the same time, four by default, and so do those that wait for a limit of the CLI, apart from the others; the rest run alone. After the summary, the output lists the time of each test, the longest first: its own run with the checks after it, without the wait for its turn. `make e2e FILTER=reports` runs only the tests whose name contains `reports`. Run with the variables set, `cargo test` takes `--list`, `--test-threads` and a filter as for any cargo test, but only one filter, such as `reports` or `reports::text`.

## How they are written

- One test is one function in a module of [src/](src/), listed in the module's `TESTS` with what it needs of the VMs (`Access` in [src/main.rs](src/main.rs)): `Reads` if it only reads them, `Alone` if it changes them or no other test may run meanwhile, as for comparing whole file systems or looking for processes, `Together` if it mostly waits for a limit of the CLI and changes the VMs only with files of its own, which no other test of its kind uses: these run at the same time as each other, never next to a test of another kind.
- `vms.parity("compare targets --check packages vm1 vm2")` runs parity with the arguments of a command line, split at whitespace. `.password(...)` and `.run()` run it on a terminal and type the passwords when asked, as a person would; `.run_stdout_apart()` and `.run_stderr_apart()` do the same with stdout or stderr in a file, as `parity ... >file` or `parity ... 2>file` on a terminal, and return what each got; `.piped()` runs it without a terminal.
- Parity's own lines of an output are compared with an expectation in the test, `.own_lines(str![...])`; a whole report with a file in [expected/](expected/), `.is(file![...])`. `SNAPSHOTS=overwrite` writes what parity printed into them instead; check the diff before committing it.
- A change to a VM is made with `vms.change(vm, setup, undo)`, which undoes it when the test ends, also when it fails; only in a test that runs alone or together. If it cannot be undone, the test fails, and so does every test after it.
- After a test that runs alone, and after the last of the tests that run together, also one that failed, no `parity-collect` process, collect mode or holder, may be left on either VM, neither its own nor one of a test before it; the test fails otherwise.
- The scenario of the expected reports ([scenario.sh](scenario.sh)) is a state a test asks for with its access: `ReadsScenario` builds it on both VMs, `AloneWithoutScenario` removes it. So the tests pass in any order and with any filter. If it cannot be built or removed, the test fails, and so does every test after it.
- No output of parity may contain `SECRET`, what the sensitive files of the scenario hold; every run checks it.

## What they cover

- the workspace tests, run as root on each VM
- the package `parity-collect`: it installs, and its binary is found without `--parity-collect-path` and passes the checks of the binary run as root
- `parity-collect` run by hand with an argument it does not know, with the exact message and exit code
- `ping` with sudo, with su and as root, `compare targets` with sudo and as root
- the whole package list of `packages`, against `dpkg-query`
- packages without root and without `parity-collect`, with a lost dpkg database, without `dpkg-query`, with the tools of dpkg on another distribution, with a startup file that prints text, and with an SSH key that has a forced command
- one login for each target, for the file systems and the packages together, also with `ControlMaster` and `ControlPersist` of the user, and no second one if the target allows one session for each connection: an error with sudo, with su and for the packages, while the files alone still compare as root; a second try only for the packages; one login also on a slow target that allows two sessions
- the JSON of `packages`: the whole output is one object with `version`, the target without its user name and the packages
- with stdout in a file, sudo's prompt on the terminal and nothing but the JSON in the file
- with stderr in a file, sudo's prompt still on the terminal and not in the file
- escalation and connection errors, and the checks of the installed `parity-collect`, the CLI's not again before sudo, with the exact messages and output of `ping` ([src/escalation.rs](src/escalation.rs))
- colours on a terminal, none with `NO_COLOR`, a dumb `TERM` or `--color never`, and into a pipe with `--color always`
- a target compared with itself is identical, and `/proc/kmsg`, bound to another path, is never read
- two fresh installs compare as identical, and changes made to one show up
- the whole report, as text and as JSON, and with the two targets swapped, against the files in [expected/](expected/), for a scenario ([scenario.sh](scenario.sh)) with:
  - one of each kind of difference
  - packages:
    - installed on one side
    - in another version on each side
    - removed on one side with its conffile kept (`rc`)
    - on hold
    - half-configured
    - with a conffile changed by hand
  - modification times, compared with `--with-mtime`
  - files above `--max-hash-size`, compared by metadata only
  - `--exclude` patterns with `*`, `**`, `[...]` and `!`, `--sensitive` patterns with `*`, and a sensitive directory
  - content diffs only for the files that `--diff-path` covers, with `*` and `!`
- no report shows the content of a sensitive path, built in or added, or of a hard link to one, also with `--reveal-sensitive-metadata`
- dpkg's journal
- access times on ext4
- the error of one target, which ends the run although the walk or `dpkg-query` goes on on the other
- a target that keeps the session open, after its last answer and after it closed its output, one that never confirms the end, one that sends an answer too many, and one that sends no hello after sudo or no answer to a ping
- no process left behind after errors, also behind a proxy that outlives ssh, and after Ctrl-C while hashing a 64 GB file

Older kernels down to Linux 3.2 are kept working by using only their system calls ([collect-mode.md](../../docs/collect-mode.md#minimum-kernel)), not by tests. There are no container tests: containers share the host kernel, so VMs cover everything they would.
