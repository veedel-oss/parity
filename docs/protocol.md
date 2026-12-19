# Protocol

How the CLI and collect mode talk over the SSH session. It is implemented in `crates/parity-proto`, without dependencies; how the sessions are set up is in [architecture.md](architecture.md#connection-model).

## Framing

Every message is a frame: a 4-byte big-endian length, then that many bytes of payload. The frames run over the stdin and stdout of collect mode.

| Frames | At most |
| --- | --- |
| requests, as collect mode accepts them | 1 MiB |
| answers, as the CLI accepts them | 16 MiB |

## Encoding

The payload is one message, in a compact binary format written for Parity:

| Value | Encoding |
| --- | --- |
| integer | big-endian, fixed width |
| byte string, list | u32 length, then the bytes or items |
| option, enum | u8 tag, then the value |

Decoders check every length against the bytes left, and reserve no more memory for a list than bytes are left, so a forged length cannot make them allocate more than its frame holds. Paths are byte strings, since Linux paths need not be UTF-8.

## Session

Both sides first send a hello: the magic `PRTY`, the major and the minor of the protocol, each as u32, and the version of the program. The encoding of the hello never changes, so two different versions can always detect a mismatch and report it.

The major rises with every incompatible change of a message, the minor with every addition, such as a new request. The collector's hello carries the minor it speaks, the CLI's hello the minor the CLI needs for the session, which is its own for every command. A collector serves a CLI whose major is its own and whose needed minor is not larger than its own: a collector of protocol 2.3 serves every CLI that needs 2.0 to 2.3. It sends a CLI nothing newer than the minor the CLI needs: an addition to an answer, such as a new error kind, goes only to a CLI that needs the minor that added it, as an older one cannot decode it. Each side checks the other's hello, and the CLI also the holder's line ([collect-mode.md](collect-mode.md#attaching)).

Then the CLI sends requests, and collect mode answers each in order:

| Request | Answer |
| --- | --- |
| `Ping` | `Pong` with the same nonce |
| `DpkgStatus` | the raw `/var/lib/dpkg/status` in chunks of 256 KiB, at most 256 MiB, which the CLI parses |
| `Walk` | the metadata of one directory and of everything below it, if asked with the hash of each file, in batches of 1 to 1000 entries, errors per path, then an end marker |
| `HashFiles` | for each of a list of files, in their order, the hash with the size, modification time, ctime and inode number the file has after it was read, or an error, in batches of at most 500 |
| `ReadFile` | the content of one regular file in chunks of 256 KiB, at most 64 MiB, or an error |
| `End` | `Bye`, and the session ends |

While collect mode works on a request, it also sends `Alive` at most every 10 seconds, before or between the messages of the answer ([collect-mode.md](collect-mode.md#signs-of-life)). The CLI skips it, unless it comes more often than that (below). Only `Ping` and `End` are answered at once: there, `Alive` is an unexpected answer.

Each path of a walk comes once, in the order of the walk ([collect-mode.md](collect-mode.md#walk)), as an entry or as an error; only a directory that cannot be read comes as both, first the entry, then the error. The first path is that of the request, and each directory comes before what is below it.

Every message has to bring the answer further, so that a target cannot keep a run going by repeating itself. The CLI ends the run with an error when a target sends:

- a batch without an entry or a hash, or a chunk without content
- a path of a walk that cannot come next, or that is not normalised
- more content or hashes than the request asked for
- a batch, a path, a link target or a text over its limit ([collect-mode.md](collect-mode.md#requests-and-limits))
- more `Alive` than one for every 10 seconds of the session, with 1000 to spare: the CLI's clock stands still while its machine sleeps, so from a correct collect mode too, many can come at once
- more than 16 MiB after it has stopped taking requests, which the CLI sees when a write fails

So a change of the collector that the CLI would refuse, such as larger batches or more `Alive`, needs a new major.

The CLI may send requests before it has read the answers to earlier ones, but only as many bytes as the pipes on the way hold: collect mode reads the next request only after it wrote the whole answer to the one before. A request that cannot be decoded ends the session. The fields of every message are in [message.rs](../crates/parity-proto/src/message.rs).
