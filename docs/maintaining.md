# Maintaining Parity

Toolchain, builds, releases and the settings on GitHub, for the maintainer. How Parity works is in [architecture.md](architecture.md).

## Toolchain

`rust-toolchain.toml` pins one Rust version, with rustfmt, clippy and the musl target, for every build: CI, the e2e tests, releases and local development. It is the only supported Rust version.
It changes only with a commit, and Dependabot proposes updates after a 7-day wait. So the release binaries are built with the toolchain the e2e tests ran with.
CI installs it with `.github/actions/rust-toolchain`, which caches it under a key made from `rust-toolchain.toml`; the release installs it without a cache.

Only mutation testing and the fuzz targets use the current nightly. 

## Static release builds

The release binaries are built for `x86_64-unknown-linux-musl` and are fully static. No C code is compiled: `rust-lld` from the pinned toolchain links them against the musl of Rust's target, not the system's linker (`.cargo/config.toml`).

| Flag | Why |
| --- | --- |
| `-C target-feature=+crt-static` | static even once Rust makes dynamic linking the default for musl ([rust-lang/compiler-team#422](https://github.com/rust-lang/compiler-team/issues/422)) |
| `-C link-self-contained=yes` | the musl and start files of the pinned toolchain, never a musl installed on the build machine |

A `RUSTFLAGS` from the environment replaces these flags without an error. CI therefore denies warnings with `CARGO_BUILD_WARNINGS=deny` (Cargo's `build.warnings`), not with `RUSTFLAGS=-D warnings`.

Everything built for the build machine itself is linked with its `cc`: development builds and tests, and the build scripts and proc macros of the dependencies. So building needs a C compiler.

Each binary is built on its own, with `cargo build -p parity` and `cargo build -p parity-collect`. Built together, Cargo would unify the features of the crates both use, so `parity` would come out with other bytes than when built alone; and building the collector runs no build script or proc macro of the CLI's crates. CI, the e2e tests and the release build them the same way, so the release holds the tested bytes. CI checks that each binary is static and smaller than 5 MB.

## Releases

`parity` and `parity-collect` are released on their own, each with its own version and changelog: `CHANGELOG.md` for `parity`, `crates/parity-collect/CHANGELOG.md` for `parity-collect` (see [decisions.md](decisions.md#versions-and-releases)). Pushing a signed tag runs `.github/workflows/release.yml` for the package the tag names:

```bash
git tag -s parity-v<version> -m "Release parity <version>"
git tag -s parity-collect-v<version> -m "Release parity-collect <version>"
```

Tag only a commit on `main` on which `ci.yml` and `e2e.yml` passed: the release workflow does not run the tests. A tag of `parity` also needs the e2e job against the latest released `parity-collect` to have run its tests and passed: it fails while the CLI needs a collector not released yet, and runs no tests while there is no release. Release `parity-collect` first then, and start `e2e.yml` on `main` by hand afterwards. A tag of `parity-collect` does not wait for that job, as its release is what makes it pass. Until the release, the section of the version in the package's changelog is headed `## <version> (unreleased)`, without a date. The tagged commit drops the marker, otherwise the build job stops.

| Job | What it does | Access |
| --- | --- | --- |
| build | builds the package's binary, checks that it is static, that its `--version` matches the tag and the changelog heading, generates its copyright file and builds the Debian package | read only, no OIDC token, no stored credentials, as it runs the build scripts of the dependencies |
| release | after the maintainer's approval in the environment `release`: attests the build provenance of the binary, the package and `LICENSES`, and creates a draft release | write, but runs no code of the project |

The draft release, titled `<package> <version>`, holds:

| File | Content |
| --- | --- |
| `<package>-<version>-x86_64-unknown-linux-musl` | the static binary |
| `<package>_<version>_amd64.deb` | the Debian package |
| `LICENSES` | the license notices of the binary: the package's copyright file, byte for byte, which the build job checks |
| `SHA256SUMS` | the checksums of these three |
| release notes | the section of the package's changelog for the version |

The maintainer publishes the draft. GitHub marks one release of the repository as the latest, and that is always one of `parity`, which users install first: publish a draft of `parity-collect` with `gh release edit parity-collect-v<version> --draft=false --latest=false`, or with "Set as the latest release" unticked. The checksums and the provenance can be checked as [SECURITY.md](../SECURITY.md#verifying-a-release) describes.

## Debian packages

There are two packages, one for each binary: `parity` for the workstation and `parity-collect` for the targets. `packaging/deb/build.sh BINARY COPYRIGHT OUTDIR` packages a static binary as it is, with `dpkg-deb`: the package the binary names in `--version`, with the control file from `packaging/deb/<package>/`, the copyright file COPYRIGHT that `packaging/deb/copyright.sh` generated for that package ([License notices](#license-notices)), and the binary's changelog. It needs no cargo, so the copyright file is generated before. The release builds the package from the binary it built and checked, and checks that the binary in the package is byte-identical to it, so the package holds the tested bytes, and that its copyright file is byte-identical to the release's `LICENSES`. The script works the same locally; `make build-deb` generates the copyright files on the host and runs the script in a container from `packaging/deb/Dockerfile`, for hosts without dpkg-deb. dpkg-deb comes with dpkg on every Debian and Ubuntu system, so the release installs no packaging tool.

| Each package | Why |
| --- | --- |
| installs its binary in `/usr/bin`, `changelog.gz`, `copyright` and an `md5sums` file for `dpkg --verify`, nothing else | a package must not install into `/usr/local`; `/usr/bin` passes the holder's ownership checks and is the default of `--parity-collect-path` |
| has no completions and no man pages | `parity completion` prints the completions, `--help` is the reference |
| has no maintainer scripts, conffiles or services | installing configures nothing, removing leaves nothing behind |
| `parity` depends on `openssh-client`, `parity-collect` recommends `openssh-server` or another `ssh-server` | the CLI runs OpenSSH's `ssh`, with its connection multiplexing; a target needs an SSH server, and sudo or su, of which su comes with `util-linux`, which every Debian system has |
| has the version the binary reports, without a Debian revision | releases are immutable |
| is compressed with xz | dpkg before 1.21.18 (Debian 10 and 11) cannot unpack zstd |
| has `SOURCE_DATE_EPOCH` as every file time, by default the time of the commit | the same commit gives the same package |

## License notices

The copyright file of each package lists everything linked statically into its binary, with its copyright holders and license, and each release has the same file next to the binary as `LICENSES` ([decisions.md](decisions.md#output-name-and-distribution)). `packaging/deb/copyright.sh PACKAGE OUT` generates it in Debian's machine-readable format, from the template `packaging/deb/copyright.hbs`, rendered with [cargo-about](https://embarkstudios.github.io/cargo-about/) and `packaging/deb/about.toml`:

- Parity's own copyright and license, AGPL-3.0-or-later with the full text from `LICENSE`, which `/usr/share/common-licenses` does not have.
- A paragraph for each crate from crates.io that `cargo tree -p <package> --target x86_64-unknown-linux-musl -e normal,no-proc-macro` names, with the text of the crate's own license file and its version. The `Copyright` field holds the copyright lines of that file, or else the authors from the crate's `Cargo.toml`, or else "The authors of <crate>". Where a crate offers a choice of licenses, the first that `about.toml` lists applies: MIT, a short text that asks only to keep its notice, and the file that holds a crate's copyright line if the crate has one.
- Fixed paragraphs from the template for what is linked in without being a crate: the Rust standard library, the Unicode tables of `core`, compiler-builtins, LLVM's libunwind and musl, and the full texts of their licenses.

cargo-about runs offline after `cargo fetch`, so it reads only the files of the crates, never their repositories. Its graph also holds the proc macros and the crates only they use, which are not linked; the script keeps only the crates of cargo tree. It fails if a crate has no license file of its own for the license that applies, or if Apache-2.0 applies to a crate with a NOTICE file, whose content that license asks to pass on and cargo-about leaves out, and it checks that the file lists exactly the crates of cargo tree. CI checks both files on every push and pull request, and so does `make lint-deps`. `make copyright` writes them next to the binaries, as `target/x86_64-unknown-linux-musl/release/<package>.copyright`, where `make build-deb` and the e2e tests take them from. `cargo deny` checks that every crate has a license that `deny.toml` allows; `about.toml` accepts the same licenses.

## Lints

CI runs clippy with `-D warnings`, so every warning fails. The lints are set in `[workspace.lints]` of `Cargo.toml` and apply to every crate:

- clippy's pedantic group, except the lints for API documentation and `#[must_use]`: nothing outside the workspace uses these crates.
- rustc lints for unreachable `pub`, missing `Debug`, trivial casts, unused qualifications and lifetimes, and an `unsafe` operation in an `unsafe fn` outside an `unsafe` block.
- `todo!`, `unimplemented!` and `dbg!`, an `unsafe` block without a `// SAFETY:` comment, and `#[allow]`: an exception is `#[expect(lint, reason = "...")]`, which fails once it is no longer needed.

The crate roots add their own:

- parity-analyze, parity-proto and the `main.rs` of both binaries forbid unsafe code, so all of it is in the library of parity-collect.
- parity-collect denies `unwrap`, `std::process::exit` and printing to stdout, which carries the protocol, and allows only one unsafe operation per `unsafe` block, each with its own reason: a panic or an early exit as root ends the session without an answer. `expect` stays allowed, with a message that names the invariant. `clippy.toml` allows `unwrap` in tests.

A cast that can lose information is a conversion with `try_from` instead. Clippy runs for the build machine's target in CI; the lints also pass for the musl target, where some libc types differ.

## Tools

The cargo tools that `make` runs, cargo-about, cargo-deny, cargo-fuzz and cargo-mutants, are pinned to exact versions in `tests/tools/Cargo.toml`, a manifest that is never built, so that Dependabot proposes updates. `make` installs each into `target/tools` on first use with `cargo install --locked`, which builds it with the `Cargo.lock` published with that version. CI installs them the same way with `.github/actions/cargo-testing-tool` and caches `target/tools`. cargo-about has a binary only with the feature `cli`, which the action cannot pass, so the workflows install it with the action's steps written out, and the release without a cache.

## Dependencies

`make deny` runs [cargo-deny](https://embarkstudios.github.io/cargo-deny/) with `deny.toml`, in CI on every push and pull request. It fails on a RustSec advisory, including unmaintained crates, on a yanked release, on a license not compatible with AGPL-3.0-or-later, on two versions of one crate, and on a crate from anywhere but crates.io. It checks the dependencies of the musl target and of the build machine. A new advisory can make CI fail without a change in the repository.

The e2e tests in `tests/e2e` are never shipped, so `make deny` checks their dependencies only for advisories and sources, with `tests/e2e/deny.toml`; in CI `e2e.yml` does. It ignores an unmaintained crate only when no maintained release exists, with the reason.

## Cloud images

`tests/e2e/images.txt` pins the cloud image of each OS of the e2e tests to one build, with its SHA512, from a server that keeps old builds, so a pinned image stays available. `tests/e2e/update-images.sh` pins the newest build of each OS, with a function per kind of OS; it fails for an OS it has none for. For Debian, it takes the newest dated folder of the release on cloud.debian.org and the SHA512 from the folder's `SHA512SUMS`.

`.github/workflows/e2e-images.yml` runs the script every night. When it pins a newer image, it commits the change on top of `main` to the branch `e2e-images` and opens a pull request, so the e2e tests run on the new images before they reach `main`. A pull request opened with the default `GITHUB_TOKEN` starts no workflow, so the job commits and opens it as a GitHub App of the organisation, with a token that `actions/create-github-app-token` makes for the run. The app may only write contents and pull requests, and is installed on this repository only. Its App ID and private key are the secrets `E2E_IMAGES_APP_ID` and `E2E_IMAGES_APP_KEY` of the environment `e2e-images`, which only `main` may use.

`main` takes only signed commits, so the job makes its commit through the GitHub API as the app, without `git push`: GitHub signs such a commit as long as it has no author or committer of its own. The job fails if GitHub did not sign it. When `main` moved past the branch, the job makes the commit again on top of `main`, so the pull request stays up to date, as `main` requires. It is merged by hand, with rebase: on a branch that is up to date with `main`, GitHub adds the commit as it is, with its signature.

`e2e.yml` caches each image under a key made from its line in `images.txt`, without a request to the image's server, so the tests run from the cache while that server is down. Without a cache entry, a download that fails after its retries fails the job, and an image whose SHA512 does not match always does. A cache entry not used for 7 days expires: `e2e-images.yml` also restores the entries of `main` every night.

## Code scanning

`.github/workflows/codeql.yml` runs CodeQL on the Rust code and the workflows with the `security-extended` queries, on every push to `main`, every pull request and once a week. `.github/codeql/codeql-config.yml` leaves out `tests/e2e`: the e2e tests are never shipped, and the fixed passwords of their VMs and the paths they pass to curl and ssh are no findings. CodeQL's default setup on GitHub is off, since it cannot leave out a path.

## Mutation testing

`make mutants` runs [cargo-mutants](https://mutants.rs) over the workspace. It changes the code in small ways, one change at a time, and runs all tests for each. A change that no test notices, a missed mutant, is a gap in the tests. It builds and tests with the current nightly, as fuzzing does: `RUSTUP_TOOLCHAIN=nightly` selects it over `rust-toolchain.toml`. The settings are in `.cargo/mutants.toml`, the report goes to `target/mutants.out`.

`.github/workflows/weekly.yml` runs it every Monday and keeps the report as an artifact. A full run takes too long for every pull request. A new nightly can make the run fail without a change in the repository.

A function that only the e2e tests can exercise is marked `#[cfg_attr(test, mutants::skip)]`, with the reason in a comment above it. The attribute exists only in test builds, so `mutants` is a dev-dependency and not part of the binaries.

## Fuzzing

`fuzz/` holds [cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html) targets for what Parity reads from the other side: the requests, responses, hellos and frames of `docs/protocol.md`, and on the CLI side the holder's line and the package list. A message or frame that decodes, and a holder's line whose holder parses, must encode back to one that decodes or parses the same; no target may panic, and the package list target checks only that. Two targets fuzz the pattern matcher: `pattern` with any pattern and path, which must not panic or hang, and `pattern_git` with patterns made of the bytes that matter to the matcher, whose answers over a small tree must be those of `git check-ignore`. `pattern_git` needs `git`; `make fuzz` gives it a private temporary directory and removes only that after the run. `fuzz/` is a workspace of its own with its own `Cargo.lock`, so no other build compiles libFuzzer, `make deny` does not check it, and it is never part of a release. Dependabot proposes updates to `fuzz/Cargo.lock` with the same waits as for the workspace. `make lint` and CI check the formatting of the fuzz targets, but run no clippy on them.

libFuzzer needs a nightly compiler, so fuzzing uses the current nightly, selected with `RUSTUP_TOOLCHAIN=nightly` as for mutation testing. `make fuzz` and `make mutants` install or update it first; offline, they use the installed one.

`make fuzz` runs each target for `FUZZ_TIME` seconds. `.github/workflows/weekly.yml` runs each for five minutes every Monday. It keeps the corpus as an artifact, which the next run starts from, and any crash input as an artifact; GitHub keeps artifacts for 90 days. A new nightly can make the run fail without a change in the repository. A crash input is saved in `fuzz/artifacts/<target>/`; `RUSTUP_TOOLCHAIN=nightly target/tools/cargo-fuzz-<version>/bin/cargo-fuzz fuzz run <target> <file>` runs it again.

## Comparison with Git

`tests/gitignore-comparison` checks that the pattern matcher gives the answers of `git check-ignore`, for each kind of pattern and for sets that mix rules and negations, over a small tree of files and directories ([decisions.md](decisions.md#protocol-and-dependencies)). It calls `git`, without the user's and the system's git configuration, and fails with a clear message if `git` is not installed. It is a workspace of its own, as `fuzz/` and `tests/e2e` are, since the workspace tests never depend on the system that runs them. `make gitignore-comparison` runs it, and `make check` includes it; in CI the job `gitignore comparison` checks its formatting, runs clippy on it and runs it. The e2e tests do not run it: the matcher is pure code and gives the same answers on every system.

## Settings on GitHub

The maintainer sets these on GitHub, not in the repository, so that only the maintainer can publish a release:

- Organisation: the maintainer is the only owner, the base permission gives members no write access, and two-factor authentication is required.
- Repository: nobody else has write, maintain or admin access. Releases are immutable.
- Rulesets: only organisation owners can push `parity-v*` and `parity-collect-v*` tags. The CI jobs are required status checks, so renaming a job needs a change of the ruleset.
- Actions: only the actions the workflows use are allowed, those of GitHub and `hadolint/hadolint-action`, each pinned to a full-length commit SHA. The default `GITHUB_TOKEN` is read-only and cannot create or approve pull requests, and workflows from fork pull requests of external contributors need approval. Only the release job has write access, and the update job of `e2e-images.yml`, as a GitHub App that may only write contents and pull requests ([Cloud images](#cloud-images)).
- Security: Dependabot alerts and security updates, Secret Protection (secret scanning and push protection) and private vulnerability reporting are enabled.
