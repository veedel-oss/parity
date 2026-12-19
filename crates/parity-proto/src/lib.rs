//! Protocol shared by collect mode and the CLI side: `docs/protocol.md`.

#![forbid(unsafe_code)]

pub mod codec;
mod frame;
mod hold;
mod message;
pub mod pattern;

pub use frame::{read_frame, write_frame};
pub use hold::{HoldLine, Holder, Unrecognised, format_hold_line, parse_hold_line};
pub use message::*;

use std::fmt::Write as _;
use std::time::Duration;

// The protocol this build speaks: docs/protocol.md, Session.
pub const PROTOCOL: Protocol = Protocol { major: 1, minor: 0 };

// A protocol version. The major rises with every incompatible change of a message, the minor with every addition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Protocol {
    pub major: u32,
    pub minor: u32,
}

impl Protocol {
    // Whether a collector of this protocol serves a CLI that needs `needed`: the same major, and at least its minor.
    pub fn serves(self, needed: Protocol) -> bool {
        self.major == needed.major && self.minor >= needed.minor
    }
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

// Marker at the start of every hello, so a peer that is not Parity (or a shell
// printing a banner) is recognised as such.
pub const MAGIC: [u8; 4] = *b"PRTY";

// Largest frame either side accepts.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

// Largest frame collect mode accepts from the CLI. Requests are small.
pub const MAX_REQUEST_FRAME: usize = 1024 * 1024;

// Size of the chunks file contents are sent in.
pub const CHUNK_SIZE: usize = 256 * 1024;

// Largest file content sent for a [`Request::ReadFile`].
pub const MAX_READ: u64 = 64 * 1024 * 1024;

// Largest dpkg status database sent for a [`Request::DpkgStatus`].
pub const MAX_DPKG_STATUS: u64 = 256 * 1024 * 1024;

// Entries in one message.
pub const MAX_ENTRIES: usize = 1000;

// Hashes in one message.
pub const MAX_HASHES: usize = 500;

// Longest path, and longest target of a symlink: PATH_MAX of Linux.
pub const MAX_PATH: usize = 4096;

// Longest path of an error: a name in a directory whose path is as long as it can be.
pub const MAX_ERROR_PATH: usize = 2 * MAX_PATH;

// Longest text, such as an error message. One can quote a path, with three bytes for each that is not UTF-8.
pub const MAX_TEXT: usize = 16 * 1024;

// Age of its last message at which collect mode sends [`Response::Alive`], so never more often: the CLI counts on that.
pub const ALIVE_AFTER: Duration = Duration::from_secs(10);

// Errors while reading, writing or decoding messages.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    // The stream ended in the middle of a frame.
    Truncated,
    FrameTooLarge(usize),
    // A path, text or batch is longer than the sender may make it.
    OverLimit { what: &'static str, n: usize },
    // The payload ended before the message was complete.
    ShortMessage,
    TrailingBytes,
    UnknownTag { what: &'static str, tag: u8 },
    InvalidUtf8,
    BadMagic,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Truncated => write!(f, "stream ended in the middle of a frame"),
            Error::FrameTooLarge(n) => write!(f, "frame of {n} bytes exceeds the limit"),
            Error::OverLimit { what, n } => write!(f, "{what} exceeds the limit: {n}"),
            Error::ShortMessage => write!(f, "message is incomplete"),
            Error::TrailingBytes => write!(f, "message has trailing bytes"),
            Error::UnknownTag { what, tag } => write!(f, "unknown {what} tag {tag}"),
            Error::InvalidUtf8 => write!(f, "string is not valid UTF-8"),
            Error::BadMagic => write!(f, "peer does not speak the Parity protocol"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

// Two lowercase hex digits per byte.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_digits() {
        assert_eq!(hex(&[0x00, 0x0a, 0xff]), "000aff");
        assert_eq!(hex(&[]), "");
    }

    // The limits are part of the protocol: docs/protocol.md.
    #[test]
    fn limits() {
        assert_eq!(MAX_FRAME, 16 << 20);
        assert_eq!(MAX_REQUEST_FRAME, 1 << 20);
        assert_eq!(CHUNK_SIZE, 256 << 10);
        assert_eq!(MAX_READ, 64 << 20);
        assert_eq!(MAX_DPKG_STATUS, 256 << 20);
        assert_eq!(MAX_ENTRIES, 1000);
        assert_eq!(MAX_HASHES, 500);
        assert_eq!(MAX_PATH, 4096);
        assert_eq!(MAX_ERROR_PATH, 8192);
        assert_eq!(MAX_TEXT, 16 << 10);
        assert_eq!(ALIVE_AFTER, Duration::from_secs(10));
    }

    #[test]
    fn minor_versions() {
        let p = |major, minor| Protocol { major, minor };
        assert!(p(2, 3).serves(p(2, 0)));
        assert!(p(2, 3).serves(p(2, 3)));
        assert!(!p(2, 3).serves(p(2, 4)));
        assert!(!p(2, 3).serves(p(1, 0)));
        assert!(!p(2, 3).serves(p(3, 0)));
        assert_eq!(p(2, 3).to_string(), "2.3");
    }

    #[test]
    fn display() {
        assert_eq!(
            Error::FrameTooLarge(5).to_string(),
            "frame of 5 bytes exceeds the limit"
        );
    }
}
