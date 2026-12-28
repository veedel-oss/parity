//! Messages and their encoding.

use crate::codec::{Decoder, Encoder};
use crate::{
    Error, MAGIC, MAX_ENTRIES, MAX_ERROR_PATH, MAX_HASHES, MAX_PATH, MAX_READ, PROTOCOL, Protocol,
};

// First message in each direction of a session.
//
// The encoding is fixed for all protocol versions: magic, u32 major and u32 minor of the protocol, then the program version as a string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub protocol: Protocol,
    // Version of the program, for error messages.
    pub version: String,
}

impl Hello {
    // The hello of this build, from the program of `version`.
    pub fn new(version: &str) -> Self {
        Hello {
            protocol: PROTOCOL,
            version: version.to_string(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.raw(&MAGIC);
        e.u32(self.protocol.major);
        e.u32(self.protocol.minor);
        e.str(&self.version);
        e.finish()
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        let mut d = Decoder::new(buf);
        if d.raw(MAGIC.len()).map_err(|_| Error::BadMagic)? != MAGIC {
            return Err(Error::BadMagic);
        }
        let major = d.u32()?;
        let minor = d.u32()?;
        let version = d.str()?;
        d.finish()?;
        Ok(Hello {
            protocol: Protocol { major, minor },
            version,
        })
    }
}

// Requests from the CLI to collect mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    // Answered with [`Response::Pong`] carrying the same nonce.
    Ping { nonce: u64 },
    // Ends the session. Answered with [`Response::Bye`].
    End,
    // File metadata of a path and everything below it, as batches of
    // [`Response::Entries`] and [`Response::WalkError`], then
    // [`Response::WalkEnd`].
    Walk(WalkRequest),
    // Content of one regular file, as [`Response::Chunk`]s followed by
    // [`Response::ChunkEnd`], or an error.
    ReadFile(ReadFileRequest),
    // Content hashes of regular files, as batches of [`Response::Hashes`]: one for each path, in their order.
    HashFiles(HashFilesRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WalkRequest {
    // Absolute path of the directory to walk.
    pub path: Vec<u8>,
    // Patterns in gitignore syntax, in order: docs/collect-mode.md, Patterns.
    pub excludes: Vec<Vec<u8>>,
    // Hash regular files up to `max_hash_size` bytes.
    pub hash: bool,
    pub max_hash_size: u64,
    // Number of entries per [`Response::Entries`] message.
    pub batch_size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadFileRequest {
    pub path: Vec<u8>,
    pub max_size: u64,
}

impl ReadFileRequest {
    // What collect mode sends at most, whatever `max_size` asks for.
    pub fn limit(&self) -> u64 {
        self.max_size.min(MAX_READ)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashFilesRequest {
    pub paths: Vec<Vec<u8>>,
    // Larger files are not hashed.
    pub max_size: u64,
}

// Answers from collect mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    Pong { nonce: u64 },
    Bye,
    Chunk(Vec<u8>),
    ChunkEnd,
    Entries(Vec<Entry>),
    WalkError { path: Vec<u8>, message: String },
    WalkEnd,
    Error { kind: ErrorKind, message: String },
    Hashes(Vec<HashResult>),
    // Collect mode is still working on the request. Comes before or between the messages of an answer, but never for `Ping` and `End`.
    Alive,
}

// XXH3-128 as in [`HashState::Xxh3`] and the state of the file after it was read, or why there is no hash.
pub type HashResult = Result<([u8; 16], FileState), (ErrorKind, String)>;

// What shows that a file was changed or replaced. The change time also moves when a tool sets the modification time back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileState {
    pub size: u64,
    // Seconds and nanoseconds since the epoch, as `ctime`.
    pub mtime: (i64, u32),
    pub ctime: (i64, u32),
    pub ino: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ErrorKind {
    // The request could not be decoded or makes no sense.
    InvalidRequest = 1,
    NotFound = 2,
    TooLarge = 3,
    // The path is not a regular file, or a path component is a symlink.
    NotRegular = 4,
    Io = 5,
    // On a pseudo file system such as proc or sysfs, never read.
    PseudoFs = 6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FileKind {
    Regular = 1,
    Directory = 2,
    Symlink = 3,
    CharDevice = 4,
    BlockDevice = 5,
    Fifo = 6,
    Socket = 7,
    Unknown = 8,
}

// Content hash of a regular file, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashState {
    // Not requested, or not a regular file.
    None,
    // XXH3-128 of the content, in its canonical byte order (as `xxhsum -H2`
    // prints it). Not a cryptographic hash (see docs/architecture.md).
    Xxh3([u8; 16]),
    TooLarge,
    Error(String),
    // On a pseudo file system such as proc or sysfs, never read.
    PseudoFs,
}

// Metadata of one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: Vec<u8>,
    pub kind: FileKind,
    // Permission bits including setuid, setgid and sticky (`st_mode & 0o7777`).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    // Seconds and nanoseconds since the epoch.
    pub mtime: (i64, u32),
    pub ctime: (i64, u32),
    pub ino: u64,
    pub link_target: Option<Vec<u8>>,
    // Device number for character and block devices.
    pub rdev: Option<u64>,
    pub hash: HashState,
}

impl Entry {
    pub fn state(&self) -> FileState {
        FileState {
            size: self.size,
            mtime: self.mtime,
            ctime: self.ctime,
            ino: self.ino,
        }
    }
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        match self {
            Request::Ping { nonce } => {
                e.u8(1);
                e.u64(*nonce);
            }
            Request::End => e.u8(2),
            Request::Walk(w) => {
                e.u8(4);
                e.bytes(&w.path);
                e.list(&w.excludes, |e, p| e.bytes(p));
                e.bool(w.hash);
                e.u64(w.max_hash_size);
                e.u32(w.batch_size);
            }
            Request::ReadFile(r) => {
                e.u8(5);
                e.bytes(&r.path);
                e.u64(r.max_size);
            }
            Request::HashFiles(r) => {
                e.u8(6);
                e.list(&r.paths, |e, p| e.bytes(p));
                e.u64(r.max_size);
            }
        }
        e.finish()
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        let mut d = Decoder::new(buf);
        let r = match d.u8()? {
            1 => Request::Ping { nonce: d.u64()? },
            2 => Request::End,
            4 => Request::Walk(WalkRequest {
                path: d.bytes()?,
                excludes: d.list(Decoder::bytes)?,
                hash: d.bool()?,
                max_hash_size: d.u64()?,
                batch_size: d.u32()?,
            }),
            5 => Request::ReadFile(ReadFileRequest {
                path: d.bytes()?,
                max_size: d.u64()?,
            }),
            6 => Request::HashFiles(HashFilesRequest {
                paths: d.list(Decoder::bytes)?,
                max_size: d.u64()?,
            }),
            tag => {
                return Err(Error::UnknownTag {
                    what: "request",
                    tag,
                });
            }
        };
        d.finish()?;
        Ok(r)
    }
}

impl Response {
    // `Chunk(data.to_vec()).encode()` without the copy into a `Response`, in one allocation.
    pub fn encode_chunk(data: &[u8]) -> Vec<u8> {
        let mut e = Encoder::with_capacity(5 + data.len());
        e.u8(3);
        e.bytes(data);
        e.finish()
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        match self {
            Response::Pong { nonce } => {
                e.u8(1);
                e.u64(*nonce);
            }
            Response::Bye => e.u8(2),
            Response::Chunk(b) => return Self::encode_chunk(b),
            Response::ChunkEnd => e.u8(4),
            Response::Entries(v) => {
                e.u8(5);
                e.list(v, encode_entry);
            }
            Response::WalkError { path, message } => {
                e.u8(6);
                e.bytes(path);
                e.str(message);
            }
            Response::WalkEnd => e.u8(7),
            Response::Error { kind, message } => {
                e.u8(8);
                e.u8(*kind as u8);
                e.str(message);
            }
            Response::Hashes(v) => {
                e.u8(9);
                e.list(v, encode_hash);
            }
            Response::Alive => e.u8(10),
        }
        e.finish()
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        let mut d = Decoder::new(buf);
        let r = match d.u8()? {
            1 => Response::Pong { nonce: d.u64()? },
            2 => Response::Bye,
            3 => Response::Chunk(d.bytes()?),
            4 => Response::ChunkEnd,
            5 => Response::Entries(d.list_up_to("batch", MAX_ENTRIES, decode_entry)?),
            6 => Response::WalkError {
                path: d.bytes_up_to("path", MAX_ERROR_PATH)?,
                message: d.str()?,
            },
            7 => Response::WalkEnd,
            8 => Response::Error {
                kind: error_kind_from_tag(d.u8()?)?,
                message: d.str()?,
            },
            9 => Response::Hashes(d.list_up_to("batch", MAX_HASHES, decode_hash)?),
            10 => Response::Alive,
            tag => {
                return Err(Error::UnknownTag {
                    what: "response",
                    tag,
                });
            }
        };
        d.finish()?;
        Ok(r)
    }
}

fn error_kind_from_tag(tag: u8) -> Result<ErrorKind, Error> {
    Ok(match tag {
        1 => ErrorKind::InvalidRequest,
        2 => ErrorKind::NotFound,
        3 => ErrorKind::TooLarge,
        4 => ErrorKind::NotRegular,
        5 => ErrorKind::Io,
        6 => ErrorKind::PseudoFs,
        tag => {
            return Err(Error::UnknownTag {
                what: "error kind",
                tag,
            });
        }
    })
}

fn kind_from_tag(tag: u8) -> Result<FileKind, Error> {
    Ok(match tag {
        1 => FileKind::Regular,
        2 => FileKind::Directory,
        3 => FileKind::Symlink,
        4 => FileKind::CharDevice,
        5 => FileKind::BlockDevice,
        6 => FileKind::Fifo,
        7 => FileKind::Socket,
        8 => FileKind::Unknown,
        tag => {
            return Err(Error::UnknownTag {
                what: "file kind",
                tag,
            });
        }
    })
}

fn encode_time(e: &mut Encoder, (s, ns): &(i64, u32)) {
    e.i64(*s);
    e.u32(*ns);
}

fn decode_time(d: &mut Decoder<'_>) -> Result<(i64, u32), Error> {
    Ok((d.i64()?, d.u32()?))
}

fn encode_hash(e: &mut Encoder, r: &HashResult) {
    match r {
        Ok((hash, state)) => {
            e.u8(0);
            e.raw(hash);
            e.u64(state.size);
            encode_time(e, &state.mtime);
            encode_time(e, &state.ctime);
            e.u64(state.ino);
        }
        Err((kind, message)) => {
            e.u8(1);
            e.u8(*kind as u8);
            e.str(message);
        }
    }
}

fn decode_hash(d: &mut Decoder<'_>) -> Result<HashResult, Error> {
    Ok(match d.u8()? {
        0 => {
            let state = |d: &mut Decoder<'_>| {
                Ok::<_, Error>(FileState {
                    size: d.u64()?,
                    mtime: decode_time(d)?,
                    ctime: decode_time(d)?,
                    ino: d.u64()?,
                })
            };
            Ok((d.array()?, state(d)?))
        }
        1 => Err((error_kind_from_tag(d.u8()?)?, d.str()?)),
        tag => {
            return Err(Error::UnknownTag {
                what: "hash result",
                tag,
            });
        }
    })
}

fn encode_entry(e: &mut Encoder, x: &Entry) {
    e.bytes(&x.path);
    e.u8(x.kind as u8);
    e.u32(x.mode);
    e.u32(x.uid);
    e.u32(x.gid);
    e.u64(x.size);
    encode_time(e, &x.mtime);
    encode_time(e, &x.ctime);
    e.u64(x.ino);
    e.opt(&x.link_target, |e, v| e.bytes(v));
    e.opt(&x.rdev, |e, v| e.u64(*v));
    match &x.hash {
        HashState::None => e.u8(0),
        HashState::Xxh3(h) => {
            e.u8(1);
            e.raw(h);
        }
        HashState::TooLarge => e.u8(2),
        HashState::Error(m) => {
            e.u8(3);
            e.str(m);
        }
        HashState::PseudoFs => e.u8(4),
    }
}

fn decode_entry(d: &mut Decoder<'_>) -> Result<Entry, Error> {
    Ok(Entry {
        path: d.bytes_up_to("path", MAX_PATH)?,
        kind: kind_from_tag(d.u8()?)?,
        mode: d.u32()?,
        uid: d.u32()?,
        gid: d.u32()?,
        size: d.u64()?,
        mtime: decode_time(d)?,
        ctime: decode_time(d)?,
        ino: d.u64()?,
        link_target: d.opt(|d| d.bytes_up_to("link target", MAX_PATH))?,
        rdev: d.opt(Decoder::u64)?,
        hash: match d.u8()? {
            0 => HashState::None,
            1 => HashState::Xxh3(d.array()?),
            2 => HashState::TooLarge,
            3 => HashState::Error(d.str()?),
            4 => HashState::PseudoFs,
            tag => return Err(Error::UnknownTag { what: "hash", tag }),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Entry {
        Entry {
            path: b"/etc/\xffpasswd".to_vec(),
            kind: FileKind::Regular,
            mode: 0o4755,
            uid: 0,
            gid: 42,
            size: 1234,
            mtime: (-1, 999_999_999),
            ctime: (5, 6),
            ino: 8,
            link_target: None,
            rdev: Some(7),
            hash: HashState::Xxh3([9; 16]),
        }
    }

    #[test]
    fn hello_round_trip() {
        let h = Hello::new("1.2.3");
        assert_eq!(h.protocol, PROTOCOL);
        assert_eq!(h.version, "1.2.3");
        assert_eq!(Hello::decode(&h.encode()).unwrap(), h);
    }

    #[test]
    fn hello_rejects_foreign_data() {
        assert!(matches!(
            Hello::decode(b"Welcome to Debian"),
            Err(Error::BadMagic)
        ));
        assert!(matches!(Hello::decode(b"PR"), Err(Error::BadMagic)));
    }

    #[test]
    fn hello_encoding_is_stable() {
        let h = Hello {
            protocol: Protocol { major: 1, minor: 2 },
            version: "0.1.0".into(),
        };
        assert_eq!(h.encode(), b"PRTY\0\0\0\x01\0\0\0\x02\0\0\0\x050.1.0");
    }

    #[test]
    fn requests_round_trip() {
        let all = [
            Request::Ping { nonce: 42 },
            Request::End,
            Request::Walk(WalkRequest {
                path: b"/etc".to_vec(),
                excludes: vec![b"/etc/x".to_vec(), b"/proc".to_vec()],
                hash: true,
                max_hash_size: 1 << 30,
                batch_size: 512,
            }),
            Request::ReadFile(ReadFileRequest {
                path: b"/etc/hosts".to_vec(),
                max_size: 100,
            }),
            Request::HashFiles(HashFilesRequest {
                paths: vec![b"/etc/hosts".to_vec(), b"/etc/\xff".to_vec()],
                max_size: 1 << 40,
            }),
        ];
        for r in all {
            assert_eq!(Request::decode(&r.encode()).unwrap(), r);
        }
    }

    #[test]
    fn responses_round_trip() {
        let mut other = entry();
        other.kind = FileKind::Symlink;
        other.link_target = Some(b"../target".to_vec());
        other.rdev = None;
        other.hash = HashState::Error("denied".into());
        let mut hashes = vec![entry(), other];
        for h in [HashState::None, HashState::TooLarge, HashState::PseudoFs] {
            let mut x = entry();
            x.hash = h;
            hashes.push(x);
        }
        let all = [
            Response::Pong { nonce: 1 },
            Response::Bye,
            Response::Chunk(vec![0, 1, 2]),
            Response::ChunkEnd,
            Response::Entries(hashes),
            Response::Entries(vec![]),
            Response::WalkError {
                path: b"/x".to_vec(),
                message: "permission denied".into(),
            },
            Response::WalkEnd,
            Response::Error {
                kind: ErrorKind::TooLarge,
                message: "no".into(),
            },
            Response::Hashes(vec![
                Ok((
                    [7; 16],
                    FileState {
                        size: 1,
                        mtime: (-2, 3),
                        ctime: (4, 5),
                        ino: 6,
                    },
                )),
                Err((ErrorKind::PseudoFs, "proc".into())),
            ]),
            Response::Alive,
        ];
        for r in all {
            assert_eq!(Response::decode(&r.encode()).unwrap(), r);
        }
    }

    #[test]
    fn chunk_is_encoded_in_one_allocation() {
        let payload = Response::encode_chunk(&[7; 10]);
        assert_eq!(
            Response::decode(&payload).unwrap(),
            Response::Chunk(vec![7; 10])
        );
        assert_eq!(payload.capacity(), payload.len());
    }

    #[test]
    fn read_limit() {
        let limit = |max_size| {
            ReadFileRequest {
                path: Vec::new(),
                max_size,
            }
            .limit()
        };
        assert_eq!(limit(5), 5);
        assert_eq!(limit(u64::MAX), MAX_READ);
    }

    #[test]
    fn all_kinds_round_trip() {
        for k in [
            FileKind::Regular,
            FileKind::Directory,
            FileKind::Symlink,
            FileKind::CharDevice,
            FileKind::BlockDevice,
            FileKind::Fifo,
            FileKind::Socket,
            FileKind::Unknown,
        ] {
            assert_eq!(kind_from_tag(k as u8).unwrap(), k);
        }
        for k in [
            ErrorKind::InvalidRequest,
            ErrorKind::NotFound,
            ErrorKind::TooLarge,
            ErrorKind::NotRegular,
            ErrorKind::Io,
            ErrorKind::PseudoFs,
        ] {
            assert_eq!(error_kind_from_tag(k as u8).unwrap(), k);
        }
    }

    #[test]
    fn state_of_an_entry() {
        let state = FileState {
            size: 1234,
            mtime: (-1, 999_999_999),
            ctime: (5, 6),
            ino: 8,
        };
        assert_eq!(entry().state(), state);
    }

    #[test]
    fn unknown_tags_and_trailing_bytes() {
        assert!(Request::decode(&[99]).is_err());
        // Between two requests.
        assert!(Request::decode(&[3]).is_err());
        assert!(Response::decode(&[99]).is_err());
        // One hash with an unknown result.
        assert!(Response::decode(&[9, 0, 0, 0, 1, 2]).is_err());
        assert!(Request::decode(&[2, 0]).is_err());
        assert!(Request::decode(&[]).is_err());
    }

    // What the CLI refuses, as no collector sends it: docs/protocol.md, Session.
    #[test]
    fn responses_over_a_limit_are_refused() {
        let refused = |r: &Response| match Response::decode(&r.encode()) {
            Ok(decoded) => {
                assert_eq!(&decoded, r);
                None
            }
            Err(e) => Some(e.to_string()),
        };
        let over = |what: &str, n: usize| Some(format!("{what} exceeds the limit: {n}"));
        let with = |change: &dyn Fn(&mut Entry)| {
            let mut e = entry();
            change(&mut e);
            Response::Entries(vec![e])
        };

        let path = |n| with(&|e| e.path = vec![b'a'; n]);
        assert_eq!(refused(&path(4096)), None);
        assert_eq!(refused(&path(4097)), over("path", 4097));
        let link = |n| with(&|e| e.link_target = Some(vec![b'a'; n]));
        assert_eq!(refused(&link(4096)), None);
        assert_eq!(refused(&link(4097)), over("link target", 4097));
        let error = |path, text| Response::WalkError {
            path: vec![b'a'; path],
            message: "a".repeat(text),
        };
        assert_eq!(refused(&error(8192, 16_384)), None);
        assert_eq!(refused(&error(8193, 1)), over("path", 8193));

        let entries = |n| Response::Entries(vec![entry(); n]);
        assert_eq!(refused(&entries(1000)), None);
        assert_eq!(refused(&entries(1001)), over("batch", 1001));
        let failed = |text| Err((ErrorKind::Io, "a".repeat(text)));
        let hashes = |n| Response::Hashes(vec![failed(1); n]);
        assert_eq!(refused(&hashes(500)), None);
        assert_eq!(refused(&hashes(501)), over("batch", 501));

        // Every text has the same limit.
        let text = over("text", 16_385);
        assert_eq!(refused(&error(1, 16_385)), text);
        assert_eq!(refused(&Response::Hashes(vec![failed(16_385)])), text);
    }

    #[test]
    fn truncated_messages_never_panic() {
        let full = Response::Entries(vec![entry(), entry()]).encode();
        for n in 0..full.len() {
            assert!(Response::decode(&full[..n]).is_err());
        }
        let full = Request::Walk(WalkRequest {
            path: b"/".to_vec(),
            ..Default::default()
        })
        .encode();
        for n in 0..full.len() {
            assert!(Request::decode(&full[..n]).is_err());
        }
    }
}
