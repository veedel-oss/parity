# Plan

Working plan for the Rust implementation. Work on one or two steps per session, add tests, then tick the step off. Keep this file up to date after every step. The architecture is in `docs/architecture.md`, the decisions in `docs/decisions.md`.

Milestones 1 (end-to-end skeleton), 2 (comparison of packages), 3 (comparison of configuration directories), 4 (comparison of the whole file system) and 5 (release preparation, up to the first release with the static binary and the Debian package) are complete and removed; their decisions are in `docs/decisions.md`.

## Later

- Package collection for more distributions beyond Debian.
- Comparison against a saved snapshot instead of two live machines.
- Export of differences as Ansible or Terraform code.
- Smarter hashing on very large file systems (hash only files whose size matches on both sides, or in a second pass).
- aarch64: build it, run the e2e tests on an arm runner, then release it, as a binary and as an arm64 package.
- The needed minor of the protocol per command, with the first minor after 1.0: the CLI sends in its hello, and checks against the holder's line, the highest minor of the requests its command sends, not its own, so that only a command that uses a new request needs a newer collector (`docs/protocol.md`, Session). The collector already serves a lower minor.
- `--install-parity-collect`: the CLI installs its own `parity-collect` on a target, on request, as issue #15 describes.
- An APT repository, so that targets get new versions with `apt upgrade`. It needs a key that signs the repository's `Release` file, which the project does not have (releases are checked with `SHA256SUMS` and the attestation), and a place to host it.

## Open questions

- Whether the matching of path patterns for sensitive paths and excludes (`*` within one component, `crates/parity-collect/src/pattern.rs`) should also come from a well-known library such as `globset`, following the rule in `AGENTS.md` that security-relevant algorithms are never our own. It is the last such piece written here; against it speaks the size of that dependency in collect mode, which runs as root.
