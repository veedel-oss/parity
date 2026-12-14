# Changelog of parity-collect

The collector that the parity CLI starts on each target. The changelog of the CLI is [CHANGELOG.md](../../CHANGELOG.md).

## 1.0.0 (unreleased)

First release.

- Collect mode of Parity: the parity CLI starts it over SSH on a target, with sudo, su or as root, for one run. It reads the CLI's requests from stdin, answers on stdout and exits when the run is over. The password goes to sudo or su directly, never through Parity.
- Sends the raw data the CLI compares: the dpkg database with its pending journal entries, and the metadata and XXH3-128 content hash of every file, and the content of files whose hashes differ.
- Read-only: Parity writes no files on the target; ssh, sudo and su leave their usual records there, such as login records, sudo's timestamp and their logs. Access times stay unchanged, symlinks are never followed and pseudo file systems never read.
- Sends a sign of life every 10 seconds while long work makes progress, such as hashing a large file, so the CLI can tell a target that works from one that hangs.
- Sensitive paths such as `/etc/shadow` and SSH host keys are sent with type, mode, owner and group only; their content and hash are never sent.
- Excludes and sensitive paths are gitignore patterns that start with `/`, checked again in collect mode: the last pattern that matches decides, a `!` never lifts a built-in sensitive path, and an excluded directory is never opened.
- Refuses to run as root if its binary or a directory above it does not belong to root, is writable by others (except a sticky directory) or has a POSIX ACL entry that lets a named user or group write, whatever the mask allows, or if the binary is writable by its group. It also refuses if it cannot read or parse the POSIX ACL of one of them.
- A static binary for x86_64 Linux, built against musl. Supported and tested on Debian 10, 11, 12 and 13 (Linux 4.19 to 6.12).
- A Debian package installs it as `/usr/bin/parity-collect`.
- The package's copyright file holds the license notices of everything linked into the binary; each release has the same file next to the binary as `LICENSES`.
