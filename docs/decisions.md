# Decisions

The decisions behind Parity, each with its reason. How Parity works is in [architecture.md](architecture.md).

## Roles and privileges

- **Two binaries, one for each role:** `parity`, the CLI on the workstation, and `parity-collect`, collect mode on the targets. The CLI starts the collector over SSH for one run: root privileges exist only for that run, a target needs nothing set up apart from the collector, and authorisation comes from its existing sudo or su setup. The binary that runs as root contains none of the CLI's code and crates, by construction: a review of the crates it links covers all of it, and features of the CLI to come never reach the targets. One binary for both roles is ruled out: it would carry the CLI and its crates onto every target, and that none of their code runs as root would hold only by convention: as long as the binary hands over to collect mode before parsing its arguments, and no linked crate registers code that runs before `main`.
- **Collecting and analysing in separate crates** (see [architecture.md](architecture.md#components)), so the code that runs as root stays small and reviewable.
- **Collect mode runs only as root** (effective UID 0) and says so otherwise. The CLI needs no privileges.
- **Only users who can become root on a target can inspect it.** They can read the whole file system anyway, so Parity adds no access.
- **Escalation over two sessions of one SSH connection** (see [architecture.md](architecture.md#connection-model)). Ruled out:

  | Alternative | Why not |
  | --- | --- |
  | a terminal for the whole session | the protocol would pass through a line discipline, and the CLI would have to relay the password |
  | `sudo -S` | the password would pass through Parity |
  | `sudo -v` in a first session | the sudo timestamp is bound to the terminal, a second session does not share it, and su has no timestamp at all |
  | a socket or FIFO on the target | it would write to the target and open a local channel to a root process |

## Reading the target

- **No trace on the target, with one exception.** Collect mode writes no files, no state, cache or temporary files, and leaves access times unchanged, which with plain reads `relatime` would still update about once a day (see [collect-mode.md](collect-mode.md#opening-files)). Its logs go to stderr and reach the CLI. sudo and su log the escalation as usual: that is the target's own audit trail. The exception: the query command of the package manager reads its database as any program does, so the access times of these files can change.
- **Packages come from the query command of the package manager,** for dpkg `dpkg-query`, never from its files: their layout belongs to the package manager and can change, and Parity cannot reasonably parse the databases of all of them. The output has a fixed format, unlike that of `dpkg -l`, whose columns are made for people.
- **The query runs as the SSH user, not as root.** Everyone can read the dpkg database, so packages alone need no root, and collect mode runs no programs. The cost: whoever controls the account of the SSH user can falsify the list, which takes root for the file systems.
- **An empty package list of a Debian-based system is an error,** as a working one always lists at least dpkg itself. The exit code is not enough: since Debian 11, `dpkg-query` ends with 0 also if its database is missing.
- **Sensitive paths reveal nothing about their content by default.** For paths such as `/etc/shadow`, `/etc/ssh/ssh_host_*_key` or `/home/*/.ssh`, collect mode reports only existence, type, mode, owner and group. Size, modification time, ctime, inode number, link target, device number, hash and content are withheld: a size can reveal the length of a secret, and a hash can give away a short one, as the content hash is not cryptographic (see [architecture.md](architecture.md#comparison)).
- **The user can add sensitive paths and opt in to more metadata,** but the hash and content of a sensitive file are never sent. The built-in list keeps secrets out of reports and terminals; it is no boundary against the root-capable user.
- **Excludes and sensitive paths are patterns in gitignore syntax,** read as a `.gitignore` in the root directory of the target would be: a syntax people know, with ordered rules where the last one that matches decides and `!` lifts an earlier one (see [collect-mode.md](collect-mode.md#patterns-and-sensitive-paths)). Every pattern starts with `/`, so that it says where it applies and any depth is written out, as `/**/.env`. Most patterns that Git would accept but can never match, such as `//a` or `/a[b`, are refused, so that a mistake shows as an error instead of a path that is silently compared.
- **`!` never lifts a built-in sensitive path:** the patterns of `--sensitive` are rules of their own, and a `!` among them lifts only those, so the built-in list always applies. The built-in list holds no `!`.
- **`!` may lift a default exclude,** such as `!/var/log`: the CLI sends the default excludes first and those of `--exclude` after them.
- **The scan for hard links to sensitive files has no limit,** so the size of a file system never cuts it short. A sensitive pattern with `**` makes it look at every directory the pattern can reach, so the run takes longer. It stops early only when the session is closed.
- **Files are read only where the comparison needs it.** Collect mode hashes only the files that have the same size on both targets: most of the time of a run goes into reading files, and a file on one target only, or of another size, differs anyway.
- **File contents only on request,** for the diffs of text files: the CLI fetches only files whose sizes or hashes differ, within a size limit.
- **A file that changes between its walk and its hash is a difference, not an error,** and is listed as such: on a target in use some files always change, and the reader can tell them from lasting differences.
- **A limit on the silence of a target.** Only collect mode knows whether a slow target still works. So it sends signs of life, and the CLI gives up after 10 minutes without any (see [collect-mode.md](collect-mode.md#signs-of-life)) with an error that names the target. The limit is fixed, with no option, as it does not depend on the size or the speed of the target, and long enough for a single slow step, such as a `stat` on a busy disk.
- **An answer has to go on.** The CLI refuses messages that bring an answer no further ([protocol.md](protocol.md#session)), as each one starts the limit on the silence again. A target that sends signs of life forever, or an endless walk of invented paths in the right order, looks like one that is slow or very large: only `--max-time` ends it.
- **A limit on the run, 20 minutes by default,** so that no target can keep `compare targets` or `packages` going forever once the connections are open, also when nobody watches them. Parity cannot know how long a healthy target needs: a slow or very large one can need more, so `--max-time` raises the limit, and the error names the option. It is at least 10 minutes, as the limit on silence is. With exactly 10, it comes before that one, and only the lines on stderr name a silent target. The time starts when the connections are open: before that, the CLI cannot tell a target that hangs from a password prompt that waits.
- **UIDs and GIDs as numbers.** Collect mode does no name lookups: no NSS, no libc user database.
- **Symlinks are never followed, also not on the way to a path that is walked or read.** A symlink is reported with its target and compared with what the other target has at that path.
- **One file system check for all of `/`, on by default,** configuration directories included: each file is compared and listed once, in one section, and only the default excludes and `--exclude` leave a path out.

## Where it runs

- **Rust, statically linked against musl,** so that the same binaries run on every Linux system, old and new, and need no libraries. Supported and tested are Debian 10 to 13, as target and as workstation. A target needs `parity-collect`, an SSH server and sudo or su. What stays limited: the minimum kernel of the Rust target (Linux 3.2), one build per CPU architecture, and package collection, which needs support for each distribution.
- **Newer system calls only with a fallback,** so old kernels keep working: `statx` is from Linux 4.11, `openat2` from 5.6, and Debian 10 ships 4.19. Symlinks are not followed thanks to `openat` with `O_NOFOLLOW` step by step, not `openat2`.
- **x86_64 only,** the architecture the e2e tests run on. Another one is built, tested and released together, once CI can run the e2e tests on it.

## Protocol and dependencies

- **A compact binary protocol of its own,** not JSON lines, so collect mode needs no serialisation library (see [architecture.md](architecture.md#protocol)).
- **Collect mode depends only on `parity-proto`, `libc` and `xxhash-rust`** (XXH3-128 for content hashes, see [architecture.md](architecture.md#content-hash)). Hashes and other security-relevant algorithms come from well-known libraries, never from this repository, with one exception below. The CLI takes the nonces for attaching from `rand`, a ChaCha CSPRNG seeded from the system's random source.
- **The pattern matcher is Parity's own** (`crates/parity-proto/src/pattern/`): no maintained library fits into collect mode without new crates, and a crate from elsewhere may depend on a single developer. The condition is that it gives the answers of `git check-ignore`, checked in CI ([maintaining.md](maintaining.md#comparison-with-git)).
- **clap without its features `color` and `suggestions`.** Help and errors are plain text without "did you mean" hints, which keeps the seven crates for terminal colours and string similarity out of `parity`.

## Versions and releases

- **`parity` and `parity-collect` have versions of their own,** each by SemVer against its own public interface: for `parity` the command line, the output formats, the exit codes and the files it reads and writes; for `parity-collect` the protocol and its internal command line (no argument, `hold`, `attach`, `--version` and the holder's line). A change to the CLI alone brings no new collector, so targets that have it installed get no needless update.
- **The JSON output starts with a whole number `version`**.
- **Both JSON outputs, of `compare targets` and of `packages`, are objects,** so there is room for fields at the top level (see [architecture.md](architecture.md#errors-and-output)).
- **Both JSON outputs share one version,** so a break in either raises it for both. Both are part of the interface of `parity`, which has one version.
- **Adding a field does not raise the version;** whoever reads the JSON ignores fields it does not know. Removing or renaming a field, or changing its type or meaning, raises it, and is a new major version of `parity`.
- **The collector's major version is the protocol's major,** so an admin sees which collectors a CLI can use. A break of the protocol gives `parity-collect` a new major version, but not `parity`, since it breaks no user's script.
- **The protocol has a major and a minor** (see [protocol.md](protocol.md#session)). An addition, such as a new request, raises only the minor, so it does not force every target to upgrade: the major must match, and the collector's minor must be at least the one the CLI needs.
- **One repository, tags with a prefix:** `parity-v<version>` and `parity-collect-v<version>`, and the release workflow builds the package the prefix names. Separate repositories would need `parity-proto` published or pinned by git, a change of the protocol would take two commits in two repositories, and the e2e tests and the check of the crate boundaries would have to span both.
- **Two changelogs,** `CHANGELOG.md` for `parity` and `crates/parity-collect/CHANGELOG.md` for `parity-collect`, each checked against its tag.
- **The e2e tests also run the CLI against the latest released collector,** so that a release of `parity` works with the latest released collector, not only with the one of its own commit. Only on `main`, not in pull requests, which may need a collector not released yet, and only on the newest version of each distribution, as the protocol does not depend on the OS. The whole suite runs, so a collector change not released yet that alters what the tests see also holds back a release of `parity`.

## Output, name and distribution

- **Exit codes as with `diff` and `cmp`:** 0 identical, 1 differences found, 2 error, when the comparison could not be completed (a target unreachable, `parity-collect` not found on it, escalation failed, a protocol error). Files skipped on purpose (size limit, sensitive or excluded paths) are listed in the report but do not change the exit code.
- **A target without dpkg packages is an error,** in `compare targets` and in `packages`, also if neither target has any: the packages were not compared. `--check filesystem` leaves the packages out.
- **Targets are named without their SSH user name** in reports, messages and the stderr lines of collect mode: `user@host` appears as `host`, `ssh://user@host:2222` as `ssh://host:2222`. The user name is the operator's login, not a property of the target, and reports get shared. ssh is still started with the target as given.
- **An error about the command line itself shows the rejected argument as typed,** user name included: `parity compare user@host-a host-b` gives an error that names `user@host-a`, since `compare` needs a subcommand. The message is clap's own, and the argument it rejects was never read as a target, so Parity cannot rewrite it.
- **Paths from a target are quoted as git quotes them** (see [architecture.md](architecture.md#errors-and-output)), so that every path is one line and different paths never look the same. File names come from the target, which may be the one that is compromised: unquoted, a newline in a name could add lines to the report that look like Parity's own, and an escape sequence would reach the terminal of whoever reads it. git's form is the one people know from diffs. JSON uses it too, so a script sees the same path as a person and nothing is lost; a script undoes it as for `git status --porcelain`.
- **Package fields from the target are quoted as paths are,** for the same reason; a legitimate field never needs quoting.
- **Content diffs are shown raw,** as `diff` and `git diff` show them, and so are the stderr lines of collect mode.
- **File differences are listed without columns** (see [architecture.md](architecture.md#errors-and-output)): one entry per line with a marker as in `diff`, the full path and the type, the changes indented below, a blank line between entries. A long path or type never moves other lines, so the layout does not change with what a report contains, and each line found with `grep` names its full path. Ruled out:

  | Alternative | Why not |
  | --- | --- |
  | columns padded with spaces | one long name or type shifts every other line |
  | a heading per directory with the names below it | a path has to be put together from two places |
  | indenting entries by depth | entries would mix with the changes indented below them, and the markers would leave the first column |

- **A directory with differences below it is listed as changed,** in text and JSON, with their number, so a change deep in a tree shows at every level above it. It counts as a difference only with changes of its own, so the counts do not grow with the depth of a tree.
- **Package differences are a table whose columns fit their content, up to 80 characters:** a longer cell is cut to 79 and `…` in the text, so one field from a target cannot widen every row; JSON keeps the full value.
- **Colours on a terminal, decided as git and GNU tools do** (see [architecture.md](architecture.md#colours)): `--color` as `ls`, `grep` and `git` name it, and `NO_COLOR` as most command line tools honour it. `--color` wins over `NO_COLOR`, since an option is the more deliberate choice in a call. Colours never change the text: without the escape codes the output is the plain one, in the same layout.
- **The colours are a few escape codes of Parity's own,** with `std::io::IsTerminal` to detect a terminal, so no crate for terminal colours enters `parity`, as none does through clap (see [Protocol and dependencies](#protocol-and-dependencies)).
- **No rsync.** A comparison with rsync depends too much on the network setup: sudo on both targets, and SSH port forwarding between them for itemized changes.
- **The name stays `parity`, and the crates are not published on crates.io** (`publish = false`). There `parity` is taken by an unrelated crate, the `parity-` prefix is in practice that of Parity Technologies (`parity-scale-codec`, `parity-wasm`, `parity-db`), and `cargo install` would not build the static musl binary a target needs. Releases are on GitHub, each with a static binary, a Debian package made from it, the binary's license notices `LICENSES` and the checksums `SHA256SUMS` (see [maintaining.md](maintaining.md#releases)).
- **The Debian packages are called as their binaries, `parity` and `parity-collect`,** one for each role, so that targets get only the collector and each package declares the dependencies of its role. No distribution has a package of either name: Repology lists only `parity-git` in the AUR, the discontinued Parity Ethereum client, whose binary was also called `parity`, and Debian, Ubuntu, Arch, the AUR and Fedora have no `parity-collect`.
- **License:** AGPL-3.0-or-later.
- **Each package and release carries the license notices of everything its binary links:** the package's `copyright` file names Parity's AGPL-3.0-or-later with the full text, every crate linked into the binary with the text of its own license file, and the Rust standard library, LLVM's libunwind and musl. Each release has the same file next to the plain binary as `LICENSES`, so a download of the binary alone can keep the notices with it. A static binary holds the compiled code of every crate it links, and their licenses ask for their notices with every copy: MIT for the copyright and permission notice, Apache-2.0, which `similar` is under alone, for a copy of the license. The file is generated when the package is built ([maintaining.md](maintaining.md#license-notices)), so it lists exactly the crates of that binary, with their own copyright lines, and no list is kept in step with the dependencies by hand.
