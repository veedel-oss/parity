# Contributing to Parity

Issues and pull requests are welcome. For anything larger than a small fix, please open an issue first, so we can agree on the approach before you spend time on it. This matters most for changes to collect mode, the protocol, or the command line.

Everyone taking part follows the [code of conduct](CODE_OF_CONDUCT.md).

## Reporting bugs

Please include:

- the versions: `parity --version`, and `parity-collect --version` on the targets
- the distribution and kernel of the workstation and of the targets
- the command you ran, its output and its exit code (0 identical, 1 differences found, 2 error)
- how privileges were escalated (`--become sudo`, `su` or `none`)

Make sure your report does not contain host names, user names, addresses, private paths or file contents.

## Reporting security issues

Do not open a public issue for a security problem. The [security policy](SECURITY.md) says how to report it privately, and what counts as a vulnerability.

## Before you start

Read [docs/architecture.md](docs/architecture.md). It explains how the CLI and collect mode work together; [docs/decisions.md](docs/decisions.md) lists the decisions made so far, with their reasons. [AGENTS.md](AGENTS.md) has the same rules in short form.

Some principles are fixed, and changes that break them will not be merged:

- Parity never changes the targets it inspects. Collect mode runs as root, is read-only, writes no files, leaves access times unchanged and exits when the session ends.
- Collect mode only collects raw data and sends it back. Parsing, comparison and reports belong in the CLI (`parity-analyze`), which runs without privileges.
- All communication runs over the stdin and stdout of the SSH session, using the system's `ssh`. No port forwarding, no embedded SSH library.
- Passwords for sudo or su never pass through Parity. They are typed on the user's terminal.

Open an issue first for:

- a new dependency of `parity-collect`. Everything there runs as root on the target, so every dependency needs a reason.
- a change to the protocol (`parity-proto`)
- a new, renamed or removed command or option. The names are fixed since the first release, and renaming one breaks the scripts that use it.
- support for a further distribution's package manager. The CLI runs its query command as the SSH user and parses the output, as with `dpkg-query` (`docs/architecture.md`, Packages).

Additions to the built-in list of sensitive paths (`crates/parity-collect/src/sensitive.rs`) and to the [default excludes](crates/parity-analyze/src/default.rs) are welcome as pull requests. Explain why the path holds secrets or always differs between targets.

## Development setup

You need Linux, [rustup](https://rustup.rs) and a C compiler such as `gcc`. Rust uses it as the linker for everything built for your machine itself: `cargo build`, `cargo test`, and the build scripts and proc macros of the dependencies. Only the musl release binaries are linked without it. `rust-toolchain.toml` pins the Rust version that every build uses, in CI, for releases and locally. rustup installs it together with rustfmt, clippy and the musl target the first time you run `cargo` in the repository, or ahead of time with:

```bash
rustup toolchain install
```

The Rust checks CI runs on every pull request:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --all-targets --locked
cargo test --workspace --locked
cargo build --release --locked --target x86_64-unknown-linux-musl -p parity
cargo build --release --locked --target x86_64-unknown-linux-musl -p parity-collect
```

`make check` runs all checks of CI, including shellcheck, hadolint, the dependency checks and the comparison of the pattern matcher with `git check-ignore`, which needs `git`, and fails on warnings as CI does. `make help` lists the single steps, such as `make fmt`, `make lint`, `make test` and `make static`.

## Tests

- Unit tests are pure. They get what they need (paths, UIDs, metadata, file system types) passed in or mocked, and never depend on the system that runs them.
- Integration tests in `crates/*/tests` only touch fixtures they create themselves.
- Whatever only a real system can show (kernel behaviour, access times, `/proc`, real ssh, sudo and su) belongs in the e2e tests in `tests/e2e`.
- Every mutant of `make mutants` is caught by a test, or skipped with the reason ([docs/maintaining.md](docs/maintaining.md#mutation-testing)). CI runs it once a week.

The e2e tests boot two virtual machines from the cloud image of an OS and test against them over real ssh ([tests/e2e/README.md](tests/e2e/README.md)):

```bash
make e2e                  # all OSes at the same time, the output of each in target/e2e/<OS>.log
make e2e OS=debian-12     # one, or several: OS="debian-12 debian-13"
# the same, here only the tests of the reports
PARITY_E2E_OS=debian-12 cargo test --locked --manifest-path tests/e2e/Cargo.toml -- reports
```

They need docker with access to `/dev/kvm`, plus `ssh`, `ssh-keygen`, `curl` and `sha512sum`, and `make` for the copyright file of the collector's package (`make copyright`), unless `PARITY_E2E_COLLECT_BIN` or `PARITY_E2E_COLLECT_DEB` names the collector. The images are downloaded once, checked against the SHA512 in `tests/e2e/images.txt` and cached in `~/.cache/parity-vm`. CI runs them for all four releases on every pull request. If you cannot run them locally, say so in the pull request.

A change to the output also changes the expected reports in `tests/e2e/expected/` or the expectations in the tests. Run them with `SNAPSHOTS=overwrite` to write what parity printed into them; check the diff before you commit it.

Shell scripts must pass `shellcheck` without findings, with all optional checks enabled (`.shellcheckrc`, which shellcheck reads by itself); CI checks every `*.sh` file in the repository, so give shell scripts that extension. Disable a check only where the code is intended, on that line and with the reason, for example `# shellcheck disable=SC2016 # expands on the VM`.

Dockerfiles must pass `hadolint` with the strict settings of `.hadolint.yaml`, which hadolint reads by itself: no findings down to style, base images only from Docker Hub, and no labels. Use the version that the hadolint action in `.github/workflows/ci.yml` pins. CI checks every file named `Dockerfile` in the repository, so give Dockerfiles that name. Disable a rule only where the code is intended, in a comment on the line before the instruction and with the reason, for example `# hadolint ignore=DL3008 # the archive keeps only the current versions`. Base images are pinned by digest, so a new one comes only with a reviewed change. Dependabot proposes new digests for every Dockerfile in the repository (`.github/dependabot.yml`).

## Debian packages

The release builds the Debian packages `parity` and `parity-collect` with `packaging/deb/build.sh` (`.github/workflows/release.yml`), from the binaries that CI and the e2e tests test; the e2e tests build `parity-collect` with the same script, to install it on the VMs ([tests/e2e/README.md](tests/e2e/README.md#how-they-run)). The script packages a static binary as it is, with its changelog, control file and copyright file, and needs `dpkg-deb`, which comes with dpkg (on Debian and Ubuntu always installed, elsewhere usually as the package `dpkg`). To build them locally as the release does:

```bash
cargo build --release --locked --target x86_64-unknown-linux-musl -p parity
cargo build --release --locked --target x86_64-unknown-linux-musl -p parity-collect
make copyright
for bin in target/x86_64-unknown-linux-musl/release/{parity,parity-collect}; do
  packaging/deb/build.sh "$bin" "$bin.copyright" target/
done
```

`make copyright` installs cargo-about and generates the copyright file of each package next to its binary, with `packaging/deb/copyright.sh`. The file lists the license notices of everything linked into the binary, and the script fails unless it lists exactly the crates linked into it ([docs/maintaining.md](docs/maintaining.md#license-notices)); CI checks it on every pull request, so one that adds or removes a dependency of a binary needs no other change for it.

`make build-deb` runs these steps without `dpkg-deb` on the host: it builds the binaries and the copyright files on the host and runs only `build.sh` in a Debian container (`packaging/deb/Dockerfile`), so it needs docker.

The script prints the path of the package, here `target/parity_<version>_amd64.deb` and `target/parity-collect_<version>_amd64.deb`. The version is the one the binary reports, and all file times are the time of the commit (or `SOURCE_DATE_EPOCH`), so the same commit gives the same package.

## Code guidelines

- Collect mode must keep working on old kernels, down to Linux 3.2. Use newer system calls only with a fallback. The system calls it uses are listed in `docs/collect-mode.md`.
- Collect mode does no name lookups. It sends UIDs and GIDs as numbers.
- Never implement hashing, cryptography, random number generation or other security-relevant algorithms yourself. Use well-known, maintained crates (content hashes from `xxhash-rust`, random tokens from `rand`).
- Write the code yourself for this repository. Do not copy code from other projects.
- No company-specific data anywhere: no real host names, IP addresses, user names or configuration, not in code, tests, examples or commit messages. Use names like `host-a` or `vm1`, and the documentation addresses `192.0.2.0/24` and `example.com`.
- Keep the documentation in step with the code: the README, the help texts of the CLI and `docs/architecture.md`. Describe user-visible changes in one line for the changelog, `CHANGELOG.md` for `parity` and `crates/parity-collect/CHANGELOG.md` for `parity-collect`, in the section of the next version, headed `## <version> (unreleased)`. The release drops the marker; there are no dates.

## Pull requests

- One topic per pull request. Small pull requests are reviewed faster.
- Branch from `main` and keep the history linear: rebase onto `main` instead of merging `main` into your branch.
- Commit messages have a short subject in the imperative ("Match excludes as patterns") and a body that explains what changed and why, wrapped at 72 characters.
- Describe how you tested the change, especially on real systems.
- All checks must pass: formatting, clippy, shellcheck, hadolint, the tests, the static builds and the e2e tests.

## License

Parity is licensed under the [GNU Affero General Public License v3.0 or later](LICENSE). By contributing, you agree that your contribution is licensed under the same terms.
