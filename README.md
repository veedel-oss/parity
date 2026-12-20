# Parity

<img alt="Parity logo" width="128" src="./assets/logo.svg">

Parity compares two Linux machines (targets) and shows where they differ, from files and config to packages. Two static binaries, the CLI and a read-only collector for the targets.

Kölsche Aussprache: *Ob jleich oder nit, Parity weiß et.*

## Why Parity?

Clusters drift. Two nodes that should be identical slowly diverge: a changed config file here, a different package version there. Parity finds these differences quickly, so you can see at a glance whether two targets are really the same.

It also helps with infrastructure as code: compare a legacy or manually set up target with a fresh install of the same release (for example Debian 11) and see exactly what was added or changed on top.

## Features

- Compares installed package versions
- Compares the file systems of two targets (paths, permissions, ownership, size and checksums), configuration such as `/etc` included
- Shows a diff for every text file below `/etc` whose content differs, and below further paths with `--diff-path`
- Gives a fast overview of whether two targets differ, and where
- Read-only: Parity reports differences and never changes a target, apart from the access times of its package database
- Runs on any Linux you can reach over SSH, old or new: fully static binaries written in Rust, no libraries or runtimes needed on the targets

## Status

Parity is in early development. It runs on x86_64 Linux, and its package comparison supports Debian-based targets only. It is tested on Debian 10 to 13, on the workstation as well as on the targets.

## How it works

Parity comes as two programs. On your workstation, `parity` is the CLI. For each target you want to compare, the CLI connects over SSH and starts the collector `parity-collect` there, with sudo (or su, if you prefer). The collector runs as root to read the whole file system, but it only ever reads. It answers the CLI's requests and exits when the run is over. The CLI compares the results locally.

Each target only needs `parity-collect`, a running SSH server and sudo or su. No SSH port forwarding is needed.

**Design principle:** the collector stays minimal. It only collects raw data and sends it back, read-only. All analysis, from the comparison itself to evaluating the results, lives in the CLI, which needs no special privileges.

**Connection:** the CLI uses your system's `ssh` client and your existing SSH setup (keys, agent, password, ssh config). Encryption and host verification come from SSH. If sudo or su asks for a password, you type it into your terminal; it never passes through Parity.

**Access:** only users who can become root on a target can inspect it with Parity. Parity adds no access of its own. Secrets such as `/etc/shadow` or SSH host keys are left out of reports by default.

**Content:** the collector hashes the files that have the same size on both targets with XXH3-128, a fast hash that is not cryptographic, and the CLI compares the hashes of the same path. A file of another size differs anyway, and a file on one target only is never read. That finds every accidental change, but it is no proof against tampering: someone who can write a file on one target could shape it to hash like the file on the other. Parity is not an integrity checker.

## Installation

Install `parity` on your workstation and `parity-collect` on every target you want to compare. Each has [releases](https://github.com/veedel-oss/parity/releases) of its own, with two files to install from:

- `parity_<version>_amd64.deb` and `parity-collect_<version>_amd64.deb`, the Debian packages for Debian and its derivatives. They install `/usr/bin/parity` and `/usr/bin/parity-collect`:

  ```bash
  sudo apt install ./parity_<version>_amd64.deb           # on your workstation
  sudo apt install ./parity-collect_<version>_amd64.deb   # on each target to compare
  ```

- `parity-<version>-x86_64-unknown-linux-musl` and `parity-collect-<version>-x86_64-unknown-linux-musl`, the same static binaries on their own, for any other Linux:

  ```bash
  sudo install -o root -g root -m 0755 parity-<version>-x86_64-unknown-linux-musl /usr/local/bin/parity
  sudo install -o root -g root -m 0755 parity-collect-<version>-x86_64-unknown-linux-musl /usr/bin/parity-collect
  ```

  Keep the release's `LICENSES` with the binary: it holds the license notices of Parity and of everything linked into the binary, which the package installs as `/usr/share/doc/<package>/copyright`.

Use the latest release of each, and the same version of `parity-collect` on the targets you compare, so that its own files compare as identical. `parity` checks the collector on each target before it asks for that target's password, and if it cannot use it, it says what to install or upgrade. `parity-collect` refuses to run as root if its binary or a directory above it does not belong to root, is writable by others (except a sticky directory) or has a POSIX ACL entry that lets a named user or group write, whatever the mask allows, or if the binary is writable by its group. It also refuses if it cannot read or parse the POSIX ACL of one of them ([details](docs/collect-mode.md#the-binary-run-as-root)). `parity` checks the same in the target's shell before it starts the collector, and refuses any ACL there. So install it as above, owned by root with mode 0755, in `/usr/bin`. Any other place, such as `/usr/local/bin`, needs `--parity-collect-path`, and must be the same on both targets. [Verifying a release](SECURITY.md#verifying-a-release) shows how to check a download.

## Usage

```bash
# on your workstation; parity-collect is installed on both targets
parity compare targets host-a ssh://user@host-b:2222
```

Targets are ssh destinations (`host`, `user@host` or `ssh://[user@]host[:port]`), so host aliases, users, ports and jump hosts from your `~/.ssh/config` apply.

By default, `parity compare targets` compares the installed packages and the whole file system, apart from the [default excludes](crates/parity-analyze/src/default.rs), with a diff for every text file below `/etc` whose content differs. `--check` selects what to compare:

```bash
# only the installed packages
parity compare targets --check packages host-a host-b

# only the file system
parity compare targets --check filesystem host-a host-b

# leave out paths that always differ
parity compare targets --exclude /etc/hostname --exclude /etc/machine-id host-a host-b

# su instead of sudo on the targets
parity compare targets --become su host-a host-b
```

| Option | Meaning |
| --- | --- |
| `--check LIST` | What to compare, comma separated: `packages`, `filesystem`. Default: `packages,filesystem`. `filesystem` leaves out the [default excludes](crates/parity-analyze/src/default.rs) |
| `--exclude PATTERN` | Path to leave out, with everything below it, as a gitignore pattern that starts with '/' ('!/…' lifts an earlier one), may be repeated |
| `--sensitive PATTERN` | Further sensitive path, as a gitignore pattern that starts with '/', may be repeated |
| `--reveal-sensitive-metadata` | Also report size, modification time and link target of sensitive paths. Their hash and content are never sent |
| `--max-hash-size SIZE` | Larger files are compared by metadata only. Default: `64M` |
| `--diff-path PATTERN` | Path whose changed files get a content diff, besides `/etc`, as a gitignore pattern that starts with '/' ('!/…' lifts one), may be repeated |
| `--max-diff-size SIZE` | Larger files get no content diff, at most `64M`. Default: `1M` |
| `--no-diff` | No content diffs |
| `--with-mtime` | Also report differing modification times |
| `--max-time TIME` | Give up when the run takes longer, at least `10m`. The start with its password prompts does not count. A slow or very large target can need more than the default, for example `4h`. Default: `20m` |
| `--format json` | JSON for scripts instead of the report, an object that starts with `version` |
| `--color WHEN` | Colours: `auto` (default) colours the report and error messages on a terminal, unless `NO_COLOR` is set; `always` also into a pipe, for example for `less -R`; `never` |
| `--become METHOD` | How to become root on the targets: `sudo` (default), `su`, or `none` if you log in as root |
| `--parity-collect-path PATH` | Absolute path of `parity-collect` on the targets, without symlinks. Default: `/usr/bin/parity-collect` |
| `--ssh-config FILE`, `--ssh-option OPTION` | Passed on to ssh as `-F` and `-o` |

`--exclude`, `--sensitive` and `--diff-path` take gitignore patterns, read as a `.gitignore` in the root directory of the target would be, each starting with `/`: `/**/.cache` is `.cache` at any depth, and the last pattern that matches decides, so `--exclude '!/var/log'` compares the logs the default excludes leave out. Below a path that a pattern covers, a `!` lifts nothing: `--diff-path '!/etc'` turns off the diffs of `/etc`, while `--diff-path '!/etc/ssl'` changes nothing. A `!` never lifts a built-in sensitive path. [Patterns](docs/collect-mode.md#patterns-and-sensitive-paths) lists the syntax and the patterns Parity refuses.

Exit codes of `parity compare targets`, as with `diff`: 0 identical, 1 differences found, 2 error (the comparison could not be completed).

`parity ping <target>` checks that `parity-collect` starts on a target and answers. `parity packages <target>` lists the installed packages of one target, and takes `--format`, `--color` and `--max-time` too. Both take `--become` and the ssh options, `ping` also `--parity-collect-path`. The packages come from `dpkg-query`, which needs neither root nor `parity-collect`: `parity packages` and `parity compare targets --check packages` ask for no password of sudo or su. `parity <command> --help` shows all options.

The [rules of the command line](docs/architecture.md#command-line) say what stays the same in every command.

`parity completion bash|fish|zsh` prints the completion script for your shell. Load it in your shell's startup file:

```bash
source <(parity completion bash)   # ~/.bashrc
source <(parity completion zsh)    # ~/.zshrc, after compinit
parity completion fish | source    # ~/.config/fish/config.fish
```

To find out what was added or changed on a target compared with a fresh install of its release, see [Comparing a target with a fresh install](docs/compare-with-base-install.md).

## Roadmap

- Support for more distributions
- Comparison against a saved snapshot instead of two live targets
- Export of differences as Ansible or Terraform code

## Contributing

Issues and pull requests are welcome. Please open an issue first for larger changes. See [CONTRIBUTING.md](CONTRIBUTING.md) for how to report bugs, set up a development environment, run the tests and prepare a pull request, [SECURITY.md](SECURITY.md) for how to report security issues privately, and the [code of conduct](CODE_OF_CONDUCT.md).

## License

Parity is licensed under the GNU Affero General Public License v3.0 or later. See the [LICENSE](LICENSE) file for the full text.

Parity is part of [veedel-oss](https://github.com/veedel-oss).