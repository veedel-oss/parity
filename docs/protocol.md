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
| `Walk` | the metadata of one directory and of everything below it, in batches of at most 1000 entries, errors per path, then an end marker |
| `ReadFile` | the content of one regular file in chunks of 256 KiB, at most 64 MiB, or an error |
| `End` | `Bye`, and the session ends |

While it works on a request, collect mode sends `Working` when 10 seconds pass without a frame. It sends it only where the work progresses (after every `stat` and entry of a walk, after the open and every chunk of a hash, between names of a directory and of the scan for sensitive files), never from a timer, so a target that hangs, for example in a `stat` on a network mount whose server is gone, sends nothing.

From the hello on, the CLI fails a run after 60 seconds in which no byte arrives from a target; it counts only the time in which it runs itself. Work between two of these points that takes longer fails the run too, mostly a single system call and at most a few, also when they would return, such as a `stat` on a soft NFS mount whose server is gone, which reports its error only after minutes: the CLI cannot tell it from one that hangs.

When a request to one target fails, the CLI stops its wait for the other target at once.

A request that cannot be decoded ends the session. The fields of every message are in [message.rs](../crates/parity-proto/src/message.rs).
