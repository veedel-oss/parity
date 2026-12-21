# Changelog

The changelog of `parity`, the CLI. The collector `parity-collect` has its own, [crates/parity-collect/CHANGELOG.md](crates/parity-collect/CHANGELOG.md).

## 0.0.1 (unreleased)

First release.

- `parity compare targets <a> <b>` compares two targets over SSH: the installed Debian packages and the whole file system, with unified diffs of changed text files below `/etc`, and of further paths with `--diff-path`. The diffs use the histogram algorithm. `--check` limits it to one of them, `--exclude` leaves out paths, and a list of default excludes leaves out `/proc`, caches, logs and the like. When the packages differ too, the report suggests making them equal first, since many file differences can be their files.
- Reports list each difference with its full path and the changes below it, and end with a summary: the packages and files only on each target or changed, and the file errors, or come as JSON with `--format json`; `compare targets` and `packages` print JSON as objects that start with `"version": 1`. Exit codes: 0 identical, 1 different, 2 error. A closed pipe, for example into `head`, ends the output quietly with the normal exit code.
- Only files with the same size on both targets are hashed, so large data on one target does not slow the comparison down.
- A file that changes, vanishes or becomes another type before it is hashed is listed as such, in the report and in JSON, and counts as a difference.
- A target that sends nothing for 10 minutes after `parity-collect` started there ends the run with an error, with a line on stderr after each minute. A target that is slow, but works, is not silent.
- `parity-collect` that does not answer within 10 seconds after sudo or su started it, or to the question of `parity ping`, ends the run with an error that names the target.
- The first error of a target ends the run, also while the other target still works.
- A target whose answer repeats itself, comes out of order or is over a limit of the protocol ends the run with an error that names it.
- A line of more than 4096 bytes on the stderr of a target is shown in parts, so that it cannot fill the memory.
- A run of `compare targets` or `packages` ends with an error after 20 minutes, the password prompts not counted. `--max-time` sets another limit, at least 10 minutes: a slow or very large target can need more, for example `--max-time 4h`.
- A target that does not end the session, or ends it too early after its last answer, does not hold the report back: the CLI ends ssh after 10 seconds at the latest, with a line on stderr.
- Packages come from `dpkg-query`, which runs on the target as the SSH user; version, architecture and the full status (for example a package on hold) are compared. `parity packages` and `compare targets --check packages` need neither root nor `parity-collect` on the target. A list that is empty or incomplete is an error, and so is a target without dpkg packages; `--check filesystem` leaves the packages out.
- Before asking for a target's password, the CLI checks that `parity-collect` on that target speaks a protocol it can use, and says what to install or upgrade otherwise.
- The CLI starts `/usr/bin/parity-collect` on the targets, or the absolute path given with `--parity-collect-path`. It never takes the path from the target, and refuses one with a symlink in it.
- Before it starts `parity-collect` on a target, the CLI checks in the target's shell that only root can change the binary and the directories above it, and refuses any ACL there. This comes before the password prompt.
- `parity packages <target>` lists installed Debian packages with their status as `dpkg -l` abbreviates it, `parity ping <target>` checks that collect mode starts.
- Colours on a terminal, as in `git diff`, for the report, the package list and error messages. `--color always|never` overrides the detection, and `NO_COLOR` turns them off.
- `parity completion bash|fish|zsh` prints the shell completion script, for example for `source <(parity completion bash)` in `~/.bashrc`.
- Privilege escalation on the targets with sudo (default), su or none (`--become`). The password is typed on your terminal and goes to sudo or su directly; Parity never sees it. The prompt appears there too, never on stdout, so stdout holds only the report or the JSON. On a target that allows no terminal (`PermitTTY no` in sshd_config(5)), nothing asks for a password, so only sudo without a password or `--become none` works there.
- A run logs in once on each target, and all its sessions use that SSH connection. A target that allows one session for each connection (`MaxSessions 1` in sshd_config(5)) is an error where a run needs more: with sudo or su, and when `compare targets` checks the packages together with the file systems. No run needs more than two.
- Read-only on the targets: Parity writes no files there; ssh, sudo and su leave their usual records, such as login records, sudo's timestamp and their logs. Access times stay unchanged, apart from those of the package database, which `dpkg-query` reads, symlinks are never followed and pseudo file systems never read.
- Sensitive paths such as `/etc/shadow` and SSH host keys are compared by type, mode, owner and group only; their content is never sent. Add paths with `--sensitive`.
- `--exclude` and `--sensitive` take gitignore patterns that start with `/`, such as `/var/lib/*/tmp` or `/**/.cache`. The last pattern that matches decides, and `!/…` lifts an earlier one, also a default exclude, but never a built-in sensitive path. An invalid pattern, for example one that does not start with `/` or has an empty name as in `/a//b`, is refused before connecting.
- Two static binaries for x86_64 Linux, built against musl: `parity`, the CLI, and `parity-collect`, the collector it starts on the targets. Supported and tested targets: Debian 10, 11, 12 and 13 (Linux 4.19 to 6.12).
- Debian packages install `parity` as `/usr/bin/parity` and `parity-collect` as `/usr/bin/parity-collect`.
- Each package's copyright file holds the license notices of everything linked into its binary; each release has the same file next to the binary as `LICENSES`.
