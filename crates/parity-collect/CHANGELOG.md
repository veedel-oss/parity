# Changelog of parity-collect

The collector that the parity CLI starts on each target. The changelog of the CLI is [CHANGELOG.md](../../CHANGELOG.md).

## 1.0.0 (unreleased)

First release.

- Collect mode of Parity: the parity CLI starts it over SSH on a target, with sudo, su or as root, for one run. It reads the CLI's requests from stdin, answers on stdout and exits when the run is over. The password goes to sudo or su directly, never through Parity.
- Sends the raw data the CLI compares: the dpkg database with its pending journal entries, and the metadata and XXH3-128 content hash of every file, and the content of files whose hashes differ.
- Read-only: no files written, access times unchanged, symlinks never followed, pseudo file systems never read.
- Sensitive paths such as `/etc/shadow` and SSH host keys are sent with type, mode, owner and group only; their content and hash are never sent.
- Refuses to run as root from a binary or directory that users other than root and the SSH user could change.
- A static binary for x86_64 Linux, built against musl. Supported and tested on Debian 10, 11, 12 and 13 (Linux 4.19 to 6.12).
- A Debian package installs it as `/usr/bin/parity-collect`.
