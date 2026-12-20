# Parity: Architecture

How Parity works, for anyone who wants to understand or change it. Why it works that way is in [decisions.md](decisions.md). The exact behaviour of collect mode, the protocol and how Parity is built and released are in the documents listed under [Other documents](#other-documents).

## Purpose

Parity compares two Linux machines (targets), their installed packages, configuration files and file system, and reports where they differ. Typical uses are finding configuration drift in a cluster, and comparing a legacy or manually set up target with a fresh install of the same release, for example Debian 12, to bring it under infrastructure as code.

It runs on every Linux system that can be reached over SSH. Package collection supports Debian first.

## Core design principle

Parity is two binaries, one for each role:

```
workstation                                   target a
parity compare targets a b  ─── ssh ───────▶  parity-collect, as root, read-only
no privileges,              ◀── raw data ────
compares, reports                             target b
                            ─── ssh ───────▶  parity-collect, as root, read-only
                            ◀── raw data ────
```

On the workstation `parity` is the CLI: it needs no special privileges, connects to the targets over SSH, compares and reports. On each target the CLI starts collect mode, `parity-collect`, for one run. Collect mode runs as root, is strictly read-only, and only collects raw data: package states, paths, metadata, hashes, and file contents where requested. All analysis lives in the CLI. This keeps the code that runs as root small, since none of the CLI's code and crates are in its binary, and lets the analysis grow without touching the collector.

## Components

The commands of the two binaries:

| Command | Run by | Runs on |
| --- | --- | --- |
| `parity compare targets`, `packages`, `ping`, `completion` | the user | the workstation, as the CLI |
| `parity-collect` | the CLI, over SSH, with `--become none` | a target, as root |
| `parity-collect hold <nonce>` | the CLI, over SSH, with sudo or su (see Connection model) | a target, as the SSH user |
| `parity-collect attach <pid> <nonce>` | the CLI, over SSH, with sudo or su | a target, as root |

`parity-collect` is not meant to be run by hand: it takes only these arguments and `--version`, and has no help. The commands and options of `parity` are under Command line.

The binaries are built from separate crates:

| Crate | What it does | Runs |
| --- | --- | --- |
| `parity` | the binary `parity`, which hands its arguments to `parity-analyze` | on the workstation |
| `parity-collect` | collect mode and the binary `parity-collect`: reads requests from stdin, answers on stdout, logs to stderr and exits; read-only, no network, no SSH, no analysis | on a target, as root |
| `parity-analyze` | the CLI: starts SSH, handles escalation, speaks the protocol, compares and reports | on the workstation |
| `parity-proto` | the protocol of both sides: messages, version, framing, errors, the holder's line | on both sides |

`parity-collect` and `parity-analyze` never depend on each other; both depend only on `parity-proto` for what they share. `parity` does not depend on `parity-collect`, so neither binary contains the other's code; CI checks both. `parity-collect` keeps its dependency list short, because it runs as root: every dependency there needs a reason.

## Connection model

The CLI runs the system's `ssh`, so the user's keys, agent, ssh config and jump hosts apply, and SSH provides authentication, encryption and host verification. Collect mode serves one session over the stdin and stdout of ssh and exits when it ends. No port forwarding is needed.

### Escalation

`--become` chooses how collect mode becomes root:

| `--become` | For |
| --- | --- |
| `sudo` (default) | an SSH user who may use sudo |
| `su` | targets without sudo; su asks for root's password |
| `none` | an SSH user who is root |

Packages alone need no root ([Packages](#packages)). `parity packages` still has the option, as the query of another package manager can need root.

The password never passes through Parity. There is no password option, and the prompt of sudo or su appears on the user's terminal, where the user types the password. With two targets the prompts come one after the other, then both are collected in parallel.

A key with a forced command can limit a root login to collect mode. With `--become none` the CLI runs `parity-collect` without arguments over `ssh -T`, so `restrict,command="/usr/bin/parity-collect"` before the key in root's `authorized_keys` (sshd(8)) can take its place: it runs collect mode whatever command the client sends, so `--parity-collect-path` has no effect. `restrict` is needed, as without it the key could still forward ports and sockets as root; it also forbids a terminal and `~/.ssh/rc`, which this session does not use. Such a key needs `--become none`: with sudo or su the CLI waits for the holder's line, which collect mode never sends, and hangs. The CLI's check of the binary does not run with such a key, collect mode's own does ([collect-mode.md](collect-mode.md#the-binary-run-as-root)). Nor does the query for the packages, which ends with an error, so a comparison needs `--check filesystem`.

With sudo, a sudoers rule can limit what an SSH user may do as root to collect mode. With sudo or su the CLI runs two commands with a new nonce each time, `parity-collect hold <nonce>` as the SSH user, then `sudo -- <path> attach <pid> <nonce>` or `su -c '<path> attach <pid> <nonce>' root`, so a fixed forced command cannot stand in for them. `<path>` is the one the CLI uses for every session (see Version and path), by default `/usr/bin/parity-collect`, where the package installs it. A rule with that path, such as `<user> ALL = /usr/bin/parity-collect attach *`, allows the user nothing else as root, unless another rule allows more, such as Debian's for the group `sudo`. The `*` matches any arguments, also across spaces (sudoers(5)); collect mode accepts only a PID and a nonce after `attach` and checks the holder ([collect-mode.md](collect-mode.md#attaching)).

Either way such a login can read as root what collect mode sends: the content of every regular file up to 64 MiB that is neither sensitive nor on a pseudo file system, such as `/etc/sudoers` or `/root/.bash_history`. For it the built-in sensitive list is the only boundary, while for a user who can become root it only keeps secrets out of reports ([decisions.md](decisions.md#reading-the-target)).

### Sessions over one connection

The CLI runs several sessions over one SSH connection, with OpenSSH connection multiplexing and a private control socket on the workstation, so a target asks only once for a login. No other ssh of the user finds that socket: its session would end with the run. The connection ends with the run too, whatever the user's options for shared connections are.

With `--become none`, one session runs `parity-collect`. With sudo or su, the prompt needs a terminal, but the protocol must not pass through one, so there are two:

```
workstation                           target
                 protocol session
CLI  ── ssh -T ─────────────────────▶ parity-collect hold <nonce>    SSH user
     ◀─────────── hold line ────────  keeps its pipes open
                 escalation session
     ── ssh -tt ────────────────────▶ sudo parity-collect attach     root
terminal ◀──── password prompt ─────  takes over the holder's pipes,
                                      detaches, sudo returns
CLI  ◀═══════════ protocol ════════▶  collect mode
```

1. The protocol session runs `parity-collect hold <nonce>` as the SSH user. It prints one line with its PID and the protocol version, and keeps its pipes open.
2. The escalation session, over the same connection, runs `sudo` or `su` with `parity-collect attach <pid> <nonce>` on a terminal, so the prompt reaches the user.
3. Collect mode, now root, checks that the holder is the user's own `parity-collect hold` with the same nonce, takes over its pipes and detaches. sudo or su return, and the escalation session ends.
4. The CLI speaks the protocol over the protocol session.

The checks of steps 1 and 3 are in [collect-mode.md](collect-mode.md#attaching).

The escalation session and the session that lists the packages ([Packages](#packages)) are further sessions over the connection. If the connection cannot carry one, for example because the target allows one session for each connection (`MaxSessions 1` in sshd_config(5)), that is an error, never a second login: its prompts would mix, and nothing would limit how long it waits for a password. A run needs further sessions only with sudo or su, or when `compare targets` checks the packages together with the file systems, and never more than one beside the protocol session: a target that allows two sessions for each connection is enough.

sshd frees the slot of a session only a moment after the session has ended, so it can refuse the one that follows at once, although the target allows it. The CLI therefore runs the session for the packages, which can follow the one of sudo or su, once more if sshd refused it: ssh ends with exit code 255 and says `Session open refused by peer`, and the command of the session did not run. That message of the first try stays on stderr. With `LogLevel` `QUIET` or `FATAL` ssh does not say so, and a refused session is an error at once. The session of sudo or su needs no second try, as no session ends before it.

Everything the escalation session prints, the prompt of sudo or su and their own messages, goes to the terminal, or to the CLI's stderr when there is none, never to its stdout. So stdout carries only the output of the `parity` command: with `--format json > file` the file holds nothing but the JSON document, and the prompt stays on the terminal, also with stderr in a file.

### Version and path

The hold line carries the protocol version, so a collector the CLI cannot use is reported before anyone is asked for that target's password. The first message of every session carries it too, in an encoding that never changes (see Protocol). The message says what to do: install or upgrade the package `parity-collect` on the target, or upgrade `parity` if the collector speaks a newer major of the protocol.

The CLI runs `/usr/bin/parity-collect`, or the absolute path given with `--parity-collect-path`. Root runs this path, so only the user chooses it: it never comes from the target, neither from a `PATH` there nor from the holder, which someone could have replaced. All sessions use the same path, so neither sudo's `secure_path` nor the `PATH` that su keeps chooses the binary, and a missing binary always shows up in the unprivileged session.

Before the CLI starts the binary, it checks it once in the target's shell, and refuses a path that is a symlink or goes through one ([collect-mode.md](collect-mode.md#the-binary-run-as-root)).

### End of a session

When the session ends or the CLI is interrupted, ssh closes the pipes. Collect mode sees the end of its input or a failed write and exits, also in the middle of a walk, and the holder sees the hangup and exits. No process stays behind, and Parity writes nothing on the target; ssh, sudo and su leave their usual records, such as login records, sudo's timestamp and their logs ([decisions.md](decisions.md#reading-the-target)).

Two cases take longer. A collector that hangs in the kernel, for example on a network mount whose server is gone, stays until the kernel lets it go; then it sees that the session has ended and exits. The same holds for a `dpkg-query` and for a check of the binary that hang. If the network between the two machines is gone, collect mode and the holder end when the target's sshd gives up the connection.

The end may take 10 seconds, from the CLI's `End` over collect mode's `Bye` to the end of ssh. After that the CLI ends ssh, says so on stderr and goes on with the report, since it has every answer. For the same reason a session that ends without a `Bye` is a line on stderr and no error. Another answer instead of the `Bye` is an error: the contents of files carry no path, so after one answer too many they can belong to other files. `--max-time` does not count this time.

The CLI ends ssh with SIGTERM, and with SIGKILL only if it is still there 2 seconds later. After SIGKILL, a proxy of ssh (`ProxyCommand`, `ProxyJump`) can go on and keep the connection open, and with it collect mode on the target.

### Targets and errors

A target is whatever `ssh` accepts as a destination, passed on unchanged: `host`, `user@host`, an alias from `~/.ssh/config`, or `ssh://[user@]host[:port]` for a port (IPv6 as `ssh://[fe80::1]:2222`). Parity has no address syntax of its own, which avoids the IPv6 ambiguity of `host:port`. A target starting with `-` is rejected, and the CLI always puts `--` before the target, so it is never read as an ssh option.

While both targets work, the first error of either one ends the run: the CLI ends ssh to the other target, as no report can come any more, and reports only that error. That a target has no dpkg packages is known only when both lists are there, as the message names both targets if neither has any.

Each failure gets its own message:

| Failure | Detected by |
| --- | --- |
| ssh failed | exit code 255 |
| `parity-collect` not found on the target | exit code 126 or 127; the message names the package `parity-collect` and `--parity-collect-path` |
| not root with `--become none` | collect mode refuses |
| a binary run as root that others could change | exit code 3; the CLI's check on the target, the holder, collect mode or `attach` names the path and why ([collect-mode.md](collect-mode.md#the-binary-run-as-root)) |
| sudo or su on a target that allows no terminal (`PermitTTY no` in sshd_config(5)) | exit code 4. Without a terminal, the password would show while it is typed, so nothing asks for it: su does not start, and sudo runs with `-n`, which works only if it needs no password ([escalate.sh](../crates/parity-analyze/src/escalate.sh)) |
| escalation refused or wrong password | the escalation session ends with an error; sudo's or su's own message is already on the terminal |
| a protocol the CLI cannot use | the hold line or the first message; both versions are named |
| output that is not the protocol | for example from shell startup files |
| no hello within 30 seconds after sudo or su, or no answer to a ping within 30 seconds | the CLI, which then ends ssh |
| a target that sends nothing for 10 minutes after its hello | the CLI, which writes a line to stderr after each silent minute ([collect-mode.md](collect-mode.md#signs-of-life)) |
| an answer that repeats itself, comes out of order or is over a limit | the CLI; what it refuses is in [protocol.md](protocol.md#session) |
| a target that closes its output, but does not end within 10 seconds | the CLI, which then ends ssh |
| a run that takes longer than `--max-time`, by default 20 minutes | the CLI, which then ends ssh; the message names no target, as with two the CLI cannot know which one is to blame |

## Protocol

The CLI and collect mode speak a compact binary protocol of their own, over the stdin and stdout of the SSH session. Each side first sends a hello with its protocol version, then the CLI sends requests and collect mode answers each in order. It is implemented in `parity-proto`, without dependencies. Framing, encoding and the requests are in [protocol.md](protocol.md), and how collect mode handles them in [collect-mode.md](collect-mode.md).

## Comparison

The CLI compares what collect mode sends from both targets. `--check` chooses what: packages, the whole file system, or both, the default.

### Packages

Packages come from `dpkg-query`, which the CLI runs on the target as the SSH user with a small script ([list_packages.sh](../crates/parity-analyze/src/list_packages.sh)), not through collect mode (see [decisions.md](decisions.md#reading-the-target)). `dpkg-query` has a fixed path and an empty environment, as `DPKG_ADMINDIR` would make it read another database. It applies the pending journal entries of an interrupted dpkg run itself.

With the file systems, the script runs in a further session over the open connection. Packages alone need neither root nor `parity-collect`: the CLI opens a plain session on each target, one after the other, as ssh can ask for a password. Its ssh can use a shared connection of the user, but never becomes one (`ControlMaster=no`).

The script's first line holds a nonce, so the CLI skips what shell startup files print before it. The last line holds the same nonce and the exit code of `dpkg-query`. A list that is cut off, empty or larger than 8 MiB, or has a line in another format, is an error. So is a session that never prints the first line, for example because the SSH key has a forced command. A target without `dpkg-query` has no packages to compare, and so has one of another distribution that has only the tools of dpkg: an empty list, and no `/etc/debian_version`. That is an error, which ends `compare targets` before it walks the file systems. The limits on silence and on the run apply as to collect mode.

Packages are matched by name and architecture. A package differs if it is on one side only, or has another version or `Status` field. The `Status` field holds want, error flag and state, so a package on hold on one side only is a difference. `dpkg-query` leaves out packages in state `not-installed`. `parity packages` abbreviates the status as `dpkg -l` does.

### Files

`--check filesystem` walks the whole file system from `/`. It leaves out the paths that the patterns of `DEFAULT_FS_EXCLUDES` in [default.rs](../crates/parity-analyze/src/default.rs) cover, followed by those of `--exclude`, so a `!` in `--exclude` can lift a default ([collect-mode.md](collect-mode.md#patterns-and-sensitive-paths)).

The comparison has three steps:

1. Both targets get the same walk, which reads no file content. The two entry streams arrive in the same order, which the CLI checks, and are merged like sorted lists, so the CLI holds neither tree in memory, only the differences and the files to hash.
2. Both targets hash the files that need it ([Content hash](#content-hash)).
3. The CLI fetches the contents it shows as a diff ([Content diffs](#content-diffs)).

Compared for each path:

| What | When |
| --- | --- |
| type, mode with setuid, setgid and sticky, UID, GID | always |
| link target | for symlinks, also against another type, so a symlink is shown with its target |
| device number (shown as major:minor) | for devices |
| size | for regular files; directory sizes never |
| content hash | for regular files of the same size on both targets, up to `--max-hash-size`; larger ones are compared by metadata and listed as skipped |
| modification time | only with `--with-mtime`, since it differs between any two installations |

A directory present on one side only is reported once, with the number of entries below it. A directory with differences below it is listed as changed, in the text report and in JSON, with the number of differences below it. A directory counts as a difference only when it has changes of its own.

### Content hash

Only a regular file that has the same size on both targets is hashed: of any other file the walk already shows that it differs. So a file on one target only is never read, however large it is. The same size alone never counts as the same content.

The CLI sends the paths in lists of up to 512 KiB, or less if long sensitive patterns leave less room in a request, so a file does not cost a round trip, and both targets hash at the same time.

The content hash is XXH3-128 (`xxhash-rust`), which is not a cryptographic hash. Parity compares the same path on two targets whose root it trusts anyway: whoever can change `/etc` or `/usr` can also change what collect mode reports. The chance that two different files at one path get the same 128-bit hash by accident is about 2⁻¹²⁸. XXH3 is much faster than SHA-256 and needs no further crates on the root side.

It does not resist deliberately crafted collisions: someone who can write a file on one target could shape it to hash like the file on the other, and Parity would report both as identical. Parity is therefore no integrity checker. Hashes of sensitive paths are never sent (see [decisions.md](decisions.md#reading-the-target)). For a file whose hashes differ, the report shows the first 6 bytes of both.

### Content diffs

Only regular files get a content diff: those whose sizes or hashes differ, that the patterns of `DEFAULT_DIFF_PATHS` in [default.rs](../crates/parity-analyze/src/default.rs) (`/etc`, where the configuration is) or of `--diff-path` cover, that are not sensitive and not larger than `--max-diff-size` or `--max-hash-size` on either side, and at most 64 MiB, the limit of `ReadFile`. The CLI fetches their contents from both targets in parallel. It sends up to 32 KiB of requests before it reads the answers, so a file does not cost a round trip, and compares each pair of files as soon as both arrived, so only a few are in memory. Text, that is valid UTF-8 without NUL bytes, gets a unified diff; anything else is reported as binary. Outside the diff paths, a file that differs in content shows only the change of its size or hash, without a reason for the missing diff: the report lists the diff paths once, after the excludes, and JSON has them in `diff_paths`.

### Files that change during the run

A file can change between its walk and its hash. Collect mode sends the size, modification time, ctime and inode number of a file with the walk, and again after it read the file for the hash. If they differ, the file changed or was replaced in between, also if its modification time was set back.

The report lists a file under "Changed during the run", and JSON in `changed_during_run`, with its target and what happened:

| Listed as | When |
| --- | --- |
| changed | it changed and the hashes differ, or it is now larger than `--max-hash-size` |
| vanished | it no longer exists |
| became another type | it is no longer a regular file |

A file whose hashes are equal is not listed, nor is one that vanished from both targets. Files that are not hashed, such as those with different sizes, are never listed: nothing shows that they changed. A listed file counts as a difference, never as an error: the exit code is 1.

### Errors and output

An error for a single path, for example while hashing, is listed and makes the exit code 2, since the comparison is then incomplete. Files that vanish during the walk are ignored. A content that cannot be fetched for a diff is no error: the file differs anyway, and the report gives the reason instead of the diff.

A reader that closes the pipe early, such as `head`, ends the output quietly: no message, and the command's normal exit code. Any other error while writing the output, such as a full disk, is an error with exit code 2.

Reports and Parity's own messages name a target without the user name that was typed with it (see [decisions.md](decisions.md#output-name-and-distribution)).

When the packages differ too, the report for people says under the heading of the files that many file differences can be the files of these packages: making the packages equal first, for example by installing the missing ones, leaves the differences that matter. JSON has no such hint, as a script sees the package differences itself.

The report for people explains its markers first, as in `diff`: `-` only on the first target, `+` only on the second, `~` changed. Then each entry follows in the order of the walk, with a blank line between entries: the marker, the full path and its type, and the changes indented below, without columns, so a long path or type never moves other lines. At the end it sums up what was compared in a table: for the packages and the files, how many are only on each target, with the targets named as in the package table, and how many changed, which for a package is another version or status. The number of files that changed during the run follows, and the number of file errors, those listed under the errors: a path that a target could not read or hash. Then, after a blank line, the result. `--format json` is for scripts, with the entries in the same order, in the section `filesystem` (with `filesystem_root`).

`parity packages --format json` prints an object with three fields: `version`, `target` (the target, named without its user name as in reports) and `packages` (the list of its packages).

Both JSON outputs are objects that start with `version`, the same number in both ([decisions.md](decisions.md#versions-and-releases)).

Paths from a target, and the names, versions, architectures and status words of its packages, are quoted as git quotes paths, in the report for people, in JSON and in messages. So is other text from `parity-collect`, in the report for people and in messages: its version, in the output of `ping` and in the message about a protocol the CLI cannot use, a holder's line the CLI does not recognise, and the error messages of collect mode, in the CLI's errors and in the report, under Errors and as the reason a content diff is missing. JSON keeps those error messages as they are, as a JSON string escapes line breaks and the other control characters below U+0020. A path stays as it is unless it contains a control character, `"`, `\`, bytes that are not UTF-8, or a mark that changes the direction of text (U+061C, U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069), or a name in it starts or ends with a space. Then it is put in double quotes, with `\a`, `\b`, `\t`, `\n`, `\v`, `\f`, `\r`, `\"` and `\\`, and octal `\NNN` for each byte of any other such character. Other UTF-8 is shown as it is, as with git's `core.quotePath=false`. Lines of content diffs, the stderr lines of collect mode and the lines of the protocol session before the holder's line, for example from shell startup files, are shown as they are, as `diff` shows content.

### Colours

The report of `compare targets`, the list of `packages` and the error messages of the CLI are coloured on a terminal. `--color` decides first: `always` colours also into a pipe or a file, `never` not at all. With `auto`, the default, a stream is coloured if it is a terminal and `TERM` is set and not `dumb`, as git decides, and `NO_COLOR` is unset or empty ([no-color.org](https://no-color.org)). stdout and stderr are decided each on their own. `ping` and `completion` have no `--color` and colour their errors as with `auto`. JSON is never coloured, and clap's help and errors stay plain.

The colours follow `git diff`: red for what is only on the first target, green for the second, yellow for a changed entry, bold headings. A change shows its old value red and its new one green, and so does a package in another version. Content diffs have bold file headers, cyan hunk headers and red and green lines. The result is green if identical, yellow with differences and red if incomplete, as is the heading of the errors. Of an error message only `parity:` is coloured, red; the stderr lines of collect mode stay as they are.

Colours never change the text: every coloured piece ends with a reset, columns are padded outside the colours, and without the escape codes the output is the plain one.

## Command line

The commands and options are fixed for the first release: renaming or removing one breaks the scripts that use it. They are the ones `parity --help` and `parity <command> --help` show, and the [README](../README.md#usage) lists them with examples. clap adds `-h`/`--help` to every command but `help`, `-V`/`--version` to `parity`, and the subcommand `help` to `parity` and `parity compare`; they are part of the command line.

### Rules

1. Positional arguments are only what a command acts on: the targets, and the shell of `completion`. Everything else is an option. An argument never changes its meaning later; something new gets a new subcommand or a new option. That is why comparing two targets is `compare targets`, not `compare`.
2. The top level has the commands that act on targets (`compare`, `packages`, `ping`), `completion` and clap's `help`. A new top-level word is for a new kind of thing only.
3. One name per meaning: an option has the same name in every command (`--color`, `--format` and `--become` have the same name in every command that has them), and "target" is the only word for a machine Parity inspects.
4. Options come after the command. There are no global options.
5. Exit codes are those of `diff`, in every command: 0 identical or done, 1 different (`compare targets`), 2 error.
6. Completion is loaded the same way for good: `source <(parity completion bash)` ([Completions](#completions)).

### Names

| Choice | Why |
| --- | --- |
| `--parity-collect-path` | follows rsync's `--rsync-path`, with the name of the binary it points to |
| `--with-mtime`, not `--compare-mtime` | the option does not repeat the command |
| `--reveal-sensitive-metadata` | says in its name that it discloses something, since a size can give away the length of a secret; it never includes the hash |
| `--color WHEN` | named and valued as in `ls`, `grep` and `git`: `auto`, `always`, `never`; the value is required, so `--color always` works as `--format json` does, where GNU tools need `--color=always` |
| `--diff-path`, not `--diff` | next to `--no-diff`, a `--diff` that takes a pattern would read as its opposite |
| `--max-time TIME` | named as in `curl`; the suffix `s`, `m` or `h` is required, since a number alone could mean seconds or minutes |

### Completions

`parity completion <shell>` works like `kubectl completion`: the shell, `bash`, `fish` or `zsh`, is an argument, and the script goes to stdout, for `source <(parity completion bash)` or `parity completion fish | source`. Its help says how to load it. More shells can be added later without breaking anything.

The scripts are rendered at run time from the clap definition with `clap_complete`, so they always match the help texts. clap_complete's fish script completes no positional arguments, so fish offers no shells after `parity completion`.

There are no man pages: `parity <command> --help` is the reference.

## Open points

- Further architectures (see [decisions.md](decisions.md#where-it-runs)), and how the right binary for a target is chosen once there is more than one.
- Package state collection beyond Debian.

## Other documents

- [decisions.md](decisions.md): the decisions behind Parity, each with its reason
- [collect-mode.md](collect-mode.md): the exact behaviour of collect mode, for reviewers
- [protocol.md](protocol.md): framing, encoding and the requests of the protocol
- [security-review.md](security-review.md): the review of collect mode
- [maintaining.md](maintaining.md): toolchain, builds, releases, the Debian packages and the settings on GitHub
- [tests/e2e/README.md](../tests/e2e/README.md): what the e2e tests cover
- [compare-with-base-install.md](compare-with-base-install.md): comparing a target with a fresh install of the same release
