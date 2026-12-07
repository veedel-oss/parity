# Security policy

## Supported versions

Only the latest release of `parity` and of `parity-collect` gets security fixes. A fix comes as a new release, not as a backport to an older one.

## Reporting a vulnerability

Please do not report security problems in public issues, pull requests or discussions. Report them privately:

- with GitHub's private vulnerability reporting: [Report a vulnerability](https://github.com/veedel-oss/parity/security/advisories/new),
- or by email to veedel-oss@mailbox.org.

Please include:

- the affected version (`parity --version` or `parity-collect --version`)
- the distribution and kernel of the workstation and of the target
- how to reproduce the problem
- who the attacker is (another user on the target, the SSH user, someone on the network, the user running the CLI) and what they gain

You will get a confirmation that your report arrived. The problem is fixed in a new release, and an advisory is published together with it, crediting you if you wish. Please keep the problem private until then.

## Security model

This helps to judge whether something is a vulnerability. The details are in [docs/architecture.md](docs/architecture.md), the review of collect mode with its known limits in [docs/security-review.md](docs/security-review.md).

- Collect mode runs as root on the target, for one run, started through the target's own sudo or su. It only reads: it writes no files, leaves access times unchanged, never follows symlinks, never reads pseudo file systems such as `/proc`, and exits when the SSH session ends. Anything that makes it write, change the target, follow a symlink, block, or stay behind is a vulnerability.
- No code of the CLI runs as root.
- The password for sudo or su never passes through Parity: the user types it on their own terminal. Anything that exposes it to Parity is a vulnerability.
- Only a user who can become root on a target can inspect it. A way for anyone else to gain root, to take over a session, to replace the binary that is about to run as root, or to send requests to collect mode is a vulnerability.
- Authentication, encryption and host verification come from the system's `ssh` and the user's ssh configuration. Parity adds no network service and needs no port forwarding.
- The content and the hash of sensitive paths (for example `/etc/shadow` and SSH host keys) are never sent, and by default their size and modification time are withheld too. A way to get the content or the hash of a sensitive file out of collect mode is a vulnerability. The list protects reports and terminals. It is not a boundary against the user running Parity, who can become root on the target anyway.

Not vulnerabilities: what the user who can become root on the target can see by design, and the known limits listed in [docs/security-review.md](docs/security-review.md).

## Verifying a release

`parity` and `parity-collect` have releases of their own. Every release has a `SHA256SUMS` file, and its binary, its Debian package and its license notices `LICENSES` each have a build provenance attestation, which shows that the file was built from the tagged commit by the release workflow of this repository. The package contains exactly the binary released on its own, and `LICENSES` as its copyright file. Check each file you downloaded with the commands for it. For the binary of a release of `parity`:

```bash
grep -- '  parity-<version>-x86_64-unknown-linux-musl$' SHA256SUMS | sha256sum -c -
gh attestation verify parity-<version>-x86_64-unknown-linux-musl --repo veedel-oss/parity \
  --signer-workflow veedel-oss/parity/.github/workflows/release.yml --source-ref refs/tags/parity-v<version>
```

For its Debian package:

```bash
grep -- '  parity_<version>_amd64.deb$' SHA256SUMS | sha256sum -c -
gh attestation verify parity_<version>_amd64.deb --repo veedel-oss/parity \
  --signer-workflow veedel-oss/parity/.github/workflows/release.yml --source-ref refs/tags/parity-v<version>
```

For its license notices:

```bash
grep -- '  LICENSES$' SHA256SUMS | sha256sum -c -
gh attestation verify LICENSES --repo veedel-oss/parity \
  --signer-workflow veedel-oss/parity/.github/workflows/release.yml --source-ref refs/tags/parity-v<version>
```

For `parity-collect`, the same with `parity-collect-<version>-x86_64-unknown-linux-musl`, `parity-collect_<version>_amd64.deb` and `refs/tags/parity-collect-v<version>`; its `LICENSES` has the same name.
