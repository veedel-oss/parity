# Collect mode

The exact behaviour of collect mode, for reviewers. How it fits together is in [architecture.md](architecture.md), what was reviewed in [security-review.md](security-review.md), and the messages in [protocol.md](protocol.md).

## Requests and limits

Every path from the CLI must be absolute and normalised: no empty, `.` or `..` components, no trailing slash, no NUL byte (`crates/parity-collect/src/path.rs`). Excludes and sensitive patterns are checked as [Patterns and sensitive paths](#patterns-and-sensitive-paths) describes.

| Limit | At most |
| --- | --- |
| a path | 4096 bytes |
| a pattern, after the spaces and tabs in front and the unescaped spaces at its end are removed | 4096 bytes |
| a request frame | 1 MiB |
| excludes of a walk | 4096 |
| extra sensitive patterns | 256 |
| entries in a batch | 1000 |
| hashes in a batch | 500 |
| a link target | 4096 bytes, so a batch always fits in a frame |
| the path of an error | 8192 bytes, as a name can make a path too long |
| a text, such as an error message | 16 KiB |
| a file sent with `ReadFile` | 64 MiB |

## Opening files

Paths are opened step by step from `/` with `openat` and `O_NOFOLLOW`, so a symlink anywhere in a path is never followed. Directories that are only passed through are opened with `O_PATH` (Linux 2.6.39), which never changes an access time and, unlike `O_NOATIME`, does not need the caller to own the file. Directories and files that are read are opened with `O_NOATIME`. There is no fallback without it: a file that cannot be opened that way is reported as an error, rather than read with a changed access time.

Files are opened with `O_NONBLOCK` and checked with `fstat` after opening, so a FIFO swapped in after the `stat` cannot block the walk.

`HashFiles` and `ReadFile` make the same checks for each file: the path, the sensitive paths, the size limit, and that it is a regular file on no pseudo file system. `HashFiles` keeps the directory of the last file open, so that the files of one directory are opened without passing through the directories above it again. If opening a file there fails with a system error, for example because the file does not exist, it passes through them once more before it answers, since the directory may have been replaced.

Files on pseudo file systems are never read, since reading them can block (`/proc/kmsg`) or have side effects: proc, sysfs, debugfs, tracefs, securityfs, cgroup, bpf, pstore, configfs, efivarfs, devpts and similar, detected with `fstatfs`: once for the file system of the start of a walk and for each one the walk enters at a directory, which stays open so that its device number names no other file system meanwhile, and for every file that is on another file system than these. The walk still lists them, with the hash state "pseudo file system".

## Walk

The walk is depth first, with the names of each directory in byte order and one open descriptor per level. For this the soft limit of open files is raised to the hard limit, for collect mode only. A name that readdir(3) returns twice, as it was removed and created again meanwhile, counts once: the CLI refuses a walk that repeats a path ([protocol.md](protocol.md#session)). A name that is empty or contains a `/`, which only a broken file system returns, is an error for its directory: it could lead through a symlink.

A walk starts at one directory, `/` for the comparison. It is opened like any other path, so a symlink in it is never followed. If it is missing, the walk is empty. If it cannot be opened, for example because a component is a symlink or a file, the walk reports an error for it.

## Patterns and sensitive paths

Excludes and sensitive paths are patterns in gitignore syntax (`crates/parity-proto/src/pattern/`). The CLI checks each pattern with that code before it connects, and collect mode checks every pattern again. A list of patterns behaves like a `.gitignore` in the root directory of the target, with one rule of its own: every pattern starts with `/`, a negation with `!/`. Patterns and paths are matched as bytes, in time bounded by the length of the pattern times the length of the path.

| Pattern | Matches |
| --- | --- |
| `/a/b` | the path `/a/b` and everything below it |
| `/a/b/` | the same, if `/a/b` is a directory |
| `*` | any run of bytes within one name, a leading dot included |
| `?` | one byte, a leading dot included |
| `[...]` | one byte of the set, never `/`: bytes, ranges such as `a-z` and the POSIX classes such as `[:digit:]`, ASCII only; `!` or `^` first negates it |
| `**`, or more `*`, as a whole name | zero or more names, at the end one or more: `/**/.env` is `.env` at any depth, `/a/**` everything below `/a` |
| `**` within a name | the same as `*` |
| `\` | the next byte, literally: `/a\*b` matches only `/a*b` |
| `!/...` | lifts what an earlier pattern covers |

Spaces and tabs in front of a pattern are removed, which Git does not do, and so are the spaces at its end that no `\` escapes, as in Git. A tab at the end stays.

The patterns are rules in order: the last rule that matches a path decides, a rule with `!` lifts it, any other covers it. A path is covered if it is, or if a directory above it is: below a covered directory nothing is lifted, as in Git. So `/a` and `!/a/file` leave `/a/file` covered, while `/a/*` and `!/a/b` lift `/a/b` with everything below it. No rule matches `/` itself.

Some patterns that Git accepts are refused, so that a mistake shows as an error; most of them Git can never match. These are all of them, with the message the CLI shows as `invalid pattern '<pattern>': <message>`; collect mode answers `invalid exclude: <message>` or `invalid sensitive pattern: <message>`.

| Pattern | Message | What Git does |
| --- | --- | --- |
| `a`, `*.bak`, `!a`, an empty one | `does not start with '/' (any depth is '/**/name')` | matches at any depth |
| `/`, `!/` | `names no path` | matches nothing |
| longer than 4096 bytes | `longer than 4096 bytes` | accepts it |
| one with a NUL byte | `contains a NUL byte` | cannot be written in a `.gitignore` |
| one with a line feed | `contains a line feed` | reads two patterns |
| one that ends with a carriage return, after the spaces at its end are removed | `ends with a carriage return` | drops a carriage return at the end of a line, keeps one before a space |
| `//a`, `/a//file`, `/a//` | `has an empty name ('//')` | matches nothing |
| `/a/./file`, `/a/../b`, `/..` | `has a '.' or '..' name` | matches nothing |
| `/a[b`, `/a[`, `/a[]` | `has a '[' without ']' (a literal '[' is '\[')` | matches nothing |
| `/a[x/y]file` | `has a '/' inside '[...]'` | matches `/axfile` and `/ayfile`, the bracket never matches `/` |
| `/[[:bogus:]]` | `has an unknown class '[:...:]'` | matches nothing |
| `/a\/b`, `/a\/` | `has '\/' (write '/')` | reads it as `/` |
| `/a\` | `ends with a single '\'` | matches nothing |

A carriage return anywhere else in a pattern is a byte like any other.

The CLI sends the default excludes ([default.rs](../crates/parity-analyze/src/default.rs)) first, then those of `--exclude` in the order given, so `--exclude '!/var/log'` lifts a default. If the start of a walk is covered, the walk is empty. A covered directory is neither listed nor opened, a covered file never read, hashed or sent. A name the excludes cover both as a file and as a directory is skipped without a `stat`, so an excluded mount point whose server is gone cannot hang the walk. For any other name the excludes decide after the `stat`, so that a pattern with a trailing `/` matches only directories. If that `stat` fails, the walk reports an error for the name, also when the excludes cover it as a file: as a directory it would be walked.

A path is sensitive if the built-in list (`BUILTIN` in `crates/parity-collect/src/sensitive.rs`) or the patterns of `--sensitive` cover it. They are two sets of rules: a `!` in `--sensitive` lifts only the user's own patterns, never a built-in one, and the built-in list may hold no `!`.

Collect mode never hashes or sends the content of a sensitive file, whatever the request says. The ctime and inode number only show whether a file changed before it was hashed, so a sensitive path has neither, also with the opt-in to more metadata.

A hard link elsewhere to a sensitive file is sensitive too. At the first request that needs the sensitive paths, and again when a request brings other sensitive patterns, collect mode scans from `/` for the sensitive regular files and notes their device and inode, also of those with one link, so that a hard link made after the scan is found too, though not one to a file that only becomes sensitive after it. Every file is checked against them, also one with a single link: its sensitive name may have been replaced or removed since the scan. An ordinary file that gets the inode number of a noted file deleted during the session counts as sensitive too. The scan looks only at names that a pattern without `!` can reach: everything below a sensitive directory, and for a pattern with `**` as a name every directory below the names in front of it, so `/**/name` makes it read the whole file system. It has no limit and stops early only when the session is closed. A request that collect mode refuses as invalid starts no scan. It skips a directory it cannot open or read, a name it cannot stat and a path longer than 4096 bytes; a hard link to a sensitive file that lies only there is not recognised. The scan ignores the excludes, since a hard link outside an excluded directory to a sensitive file inside it must be found: an excluded mount point whose server is gone, which the walk skips without a stat, can make the scan hang.

## System calls

Collect mode makes these system calls itself, all present in Linux 3.2:

`openat`, `open`, `newfstatat`, `fstat`, `fstatfs`, `readlinkat`, `lgetxattr`, `getdents64`, `poll`, `clock_gettime` (mostly answered by the vDSO), `fcntl`, `ioctl` (from `isatty`), `getrlimit`/`setrlimit`, `geteuid`, `setresgid`/`setresuid`, `rt_sigaction` (from `signal`), `fork`, `setsid`, `dup2`, `close`, `exit_group` (from `_exit`).

## Minimum kernel

The Rust documentation states no separate minimum for the musl targets (musl 1.2.5 is linked in). The baseline of the Rust standard library is the one stated for the gnu target: Linux 3.2 for x86_64. Collect mode uses only system calls that exist there (see [System calls](#system-calls)).

## Attaching

With sudo or su, collect mode takes over the pipes of `parity-collect hold` (see [architecture.md](architecture.md#sessions-over-one-connection)). The holder prints one line, `PARITY-HOLD <major> <minor> <version> <pid> <path of the binary in hex>`, with the major and minor of the protocol and the version of `parity-collect`. Its fields up to the version never change, so the CLI recognises a collector of any protocol. The collector writes it and the CLI reads it with the code in `crates/parity-proto/src/hold.rs`. The holder then keeps stdin, stdout and stderr open without reading or writing them: it polls them with no requested events, which reports only a hangup.

Before collect mode takes over the holder's pipes, it checks (`crates/parity-collect/src/attach.rs`):

| Check | Why |
| --- | --- |
| All UIDs of the holder equal the user who escalated: `SUDO_UID`, or with su the owner of the terminal, which sshd sets to the login user | only that user's own session can be taken over |
| The holder's GIDs are uniform | as for the UIDs |
| The holder's command line is exactly `<path> hold <nonce>` | the nonce ties the two sessions together |
| `/proc/<pid>/fd/0`, `1` and `2` are opened with the holder's real and effective UID and GID, the saved IDs stay 0 | the kernel's same-user rule applies, so no `CAP_SYS_PTRACE` is needed (containers and hardened systems drop it); before Linux 4.5 the kernel checks the real IDs here, from 4.5 on the file system IDs |
| After switching back to root: the descriptors are pipes, and the holder is still the same process | nothing was swapped in between |

If switching back to root fails, collect mode exits. Otherwise it ignores SIGHUP, forks and detaches (`setsid`) with the pipes as stdin, stdout and stderr. The parent exits, so sudo or su return.

## The binary run as root

The holder refuses to start if the binary that is about to run as root or a directory above it does not belong to root, or is writable by others, except a directory with the sticky bit (`crates/parity-collect/src/hold.rs`). Not even the SSH user may own one: the owner of the binary can change it, and the owner of a directory above it can put another binary in its place.

The binary must not be writable by its group either. Directories may be: Debian ships `/usr/local/bin` as `root:staff` 2775, and sudo's `secure_path` trusts it the same way.

The holder also reads the POSIX access ACL of each (`system.posix_acl_access`) and refuses if it has an entry for a named user or group with write permission, whatever the ACL's mask allows. No ACL, or a file system without POSIX ACLs, adds nothing; an ACL that cannot be read or parsed refuses. Write access granted in other ways, such as by an NFSv4 ACL, is not seen.

Collect mode and `attach` run the same check on their own binary before anything else and exit with code 3 if it refuses, as the holder does. So it also holds with `--become none`, where no holder runs, and for a sudoers rule that allows only `attach`. A binary that someone has already replaced need not check itself: the check makes an unsafe install fail before that can happen, and the CLI's check covers the rest.

The CLI checks the binary itself, in the target's shell, before every session runs it ([check_binary.sh](../crates/parity-analyze/src/check_binary.sh)). It finds the binary as the shell would, resolves symlinks, checks the binary and every directory above it by the same rules with `stat`, and runs that real path. The shell shows an ACL only as the `+` of `ls -l`, so this check refuses any ACL, also one that only lets read. As it does not depend on the binary, one that someone has replaced cannot hide an unsafe install from it. It runs before the protocol session starts the holder, again on the path the holder reports before the escalation session (there it refuses a path that is not the real one, as a symlink could lead elsewhere after the check), and before collect mode with `--become none`; a key with a forced command skips it, as the command the CLI sends never runs. It needs a POSIX login shell and `stat`, `ls` and `readlink -f` of GNU coreutils on the target.

## End of a session

Collect mode exits on the end of its input and on a failed write. During long work it also polls stdout for a hangup and ends the session then: after every file it read for a hash and every 16 MiB of one, before every name that the scan for hard links looks at, after every 4096 names while it reads a directory, and after every 32 names a walk looks at otherwise, as the poll costs as much as an entry whose file is not read. It also polls before every sign of life.

## Signs of life

While collect mode works on a request, it sends `Alive` when its last message is 10 seconds old, so that the CLI can tell a slow target from one that hangs. It looks at the time in its loops, after every name and every 64 KiB of a file it hashes, so that work which goes on, however slowly, shows. If a step hangs in the kernel, for example a `stat` on a network mount whose server is gone, the signs of life stop too. A thread of its own would go on sending them.

The CLI gives up on a target that sends nothing for 10 minutes, also in the middle of a message, and the run ends with an error. The time starts with the hello and again with everything that comes, and it counts only while the CLI waits for this target. A password prompt comes before the hello, so it can wait as long as it needs. The error comes only when the other target has finished its walk, or its current batch of hashes, or is given up too. So it can take longer than 10 minutes, but never longer than `--max-time`, whose error names no target. The lines on stderr, one after each silent minute, name it in any case. Why both limits: [decisions.md](decisions.md#reading-the-target).
