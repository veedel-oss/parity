# AGENTS.md

Guidance for automated coding agents and contributors working in this repository.

## Project

Parity compares two Linux machines (targets) and reports differences in files, configuration and installed packages. Written in Rust, statically linked against musl, runs on every Linux system reachable over SSH. AGPL-3.0-or-later. Part of the GitHub organisation veedel-oss. Read `docs/architecture.md` first.

## Core principles

- Parity is two binaries: `parity`, the CLI on the workstation, and `parity-collect`, collect mode on the targets, which the CLI starts over SSH for one run.
- Collect mode stays minimal: it runs as root, is read-only, reads requests from stdin, answers on stdout and exits. It only collects and sends raw data. Never add analysis logic, writing, or configuration changes to it.
- All analysis lives in the CLI side, which runs without special privileges.
- All communication runs over the SSH session (stdin and stdout). Do not require SSH port forwarding.
- Privilege escalation on the target uses sudo by default or su. The password never passes through Parity: no password option, never read, stored or relayed by Parity. The prompt runs over the terminal.
- Parity never changes the targets it inspects. One exception: the query command of the package manager can change the access times of its database (`docs/decisions.md`, Reading the target).
- The packages come from the query command of the package manager, run as the SSH user, never from its files. Collect mode runs no programs.
- Collect mode never sends the content or hash of a sensitive path, whatever the user opts in to (`docs/decisions.md`, Reading the target).
- Reports, as text and as JSON, and Parity's own messages name a target without the SSH user name that was typed with it. It can show in an error about a rejected command line or target, and in the messages of ssh, sudo and su, which stay as they are (`docs/decisions.md`, Output, name and distribution).

## Workspace layout

Two binaries: `parity`, with the CLI commands `compare targets`, `packages`, `ping` and `completion`, and `parity-collect`, with collect mode and its unprivileged helper on the target (`hold`), which only the CLI starts. The other crates are libraries linked into them, not separate programs.

- `crates/parity`: the binary `parity`, the CLI
- `crates/parity-collect`: collect mode and the binary `parity-collect`, runs as root on the target
- `crates/parity-analyze`: CLI side: SSH, escalation, comparison, reports
- `crates/parity-proto`: shared protocol types
- `fuzz/`: the fuzz targets, a workspace of their own, never part of a binary (`docs/maintaining.md`, Fuzzing)
- `tests/e2e`: the e2e tests on VMs, a workspace of their own, never part of a binary (`tests/e2e/README.md`)
- `tests/gitignore-comparison`: the comparison of the pattern matcher with `git check-ignore`, a workspace of its own that calls git, never part of a binary

`parity-collect` and `parity-analyze` never depend on each other, and `parity` does not depend on `parity-collect`: no CLI code is in the binary that runs as root.

## Conventions

- Keep the dependency list of `parity-collect` short. Every dependency that runs as root needs a reason.
- Collect mode must run on old kernels (down to the Rust minimum, currently 3.2): use newer system calls only with a fallback.
- Collect mode does no name lookups. It sends UIDs and GIDs as numbers.
- Prefer calling the system `ssh` binary over embedding an SSH library, so the user's ssh config and agent apply.
- No company-specific data, host names, IPs or configuration anywhere in the repository, including tests and git history.
- All code is written from scratch for this repository.
- Keep comments minimal: only what the code does not show, such as a reason that is not obvious. No long explanations or examples, and no repeating what is described elsewhere: link to it instead (a file, or a section of a document in `docs/`).
- Docs describe the current state, one topic per paragraph or bullet: no dates of decisions, no approaches that were replaced and no open points, which belong in a GitHub issue. The git log and `CHANGELOG.md` keep the history.
- Never implement hashing, cryptography, random number generation or other security-relevant algorithms yourself: use well-known, maintained libraries (content hashes from `xxhash-rust`, random tokens from `rand`). This outweighs keeping the dependency list short. The pattern matcher is the one exception (`docs/decisions.md`, Protocol and dependencies).
- Tests never depend on the system that runs them. Unit tests are pure: pass in what they need (paths, UIDs, metadata, file system types) or mock it. Integration tests in `crates/*/tests` only touch fixtures they create; collect mode takes what it reads on its own (built-in sensitive list, start of the scan for hard links) from `session::Config`. What only a real system can show (kernel behaviour, access times, `/proc`) belongs in the e2e tests in `tests/e2e`.
- Tests catch every mutant of `make mutants` (cargo-mutants, `docs/maintaining.md`). A function that only the e2e tests can exercise gets `#[cfg_attr(test, mutants::skip)]`, with the reason in a comment above it.
- Shell scripts pass `shellcheck` without findings, with all optional checks (`.shellcheckrc`); CI checks every `*.sh` file. Fix what it reports; disable a check only where the code is intended, on that line, with the reason (`# shellcheck disable=SC2016 # expands on the VM`).
- e2e tests are written as `tests/e2e/README.md` describes (How they are written): declare in `TESTS` whether a test only reads the VMs and which state of the scenario it needs, change a VM only through `vms.change`, which undoes it, so that every test passes alone and next to the others. Update expectations with `SNAPSHOTS=overwrite` and check their diff.
- Dockerfiles pass `hadolint` with strict settings (`.hadolint.yaml`): no findings down to style, base images only from Docker Hub, no labels. Use the version the hadolint action in CI pins (`.github/workflows/ci.yml`); CI checks every file named `Dockerfile`. Disable a rule only where the code is intended, on the line before the instruction, with the reason (`# hadolint ignore=DL3008 # the archive keeps only the current versions`). Base images are pinned by digest; Dependabot proposes new digests for every Dockerfile (`.github/dependabot.yml`).
- Command and option names are fixed for the first release (`docs/architecture.md`, Command line). Ask before renaming, removing or adding one, and keep the README, the help texts and the docs in step.

## Status

The first release supports Debian-based targets on x86_64 only. The architecture, the protocol, privilege escalation and the command line are decided and described in `docs/architecture.md` and the documents it lists.