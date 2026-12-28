//! One protocol session: hello exchange, then requests until the end.

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::time::Instant;

use parity_proto::{
    ErrorKind, HashFilesRequest, Hello, MAX_HASHES, MAX_REQUEST_FRAME, PROTOCOL, ReadFileRequest,
    Request, Response, read_frame,
};

use crate::fs::{self, LastDir, OpenError};
use crate::output::Output;
use crate::{path, sys, walk};

// What a session asks the system besides the requests. Fixed on a target
// ([`Config::target`]); tests pass their own.
#[derive(Debug)]
pub struct Config {
    // Whether nobody reads the output any more.
    pub output_closed: fn() -> bool,
    pub now: fn() -> Instant,
}

impl Config {
    pub fn target() -> Config {
        Config {
            output_closed: sys::output_closed,
            now: Instant::now,
        }
    }
}

// How a session ended without error.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    // The CLI sent the end request.
    Request,
    // The input ended.
    Eof,
}

pub fn run(input: &mut dyn Read, output: &mut dyn Write, config: &Config) -> Result<End, String> {
    let werr = |e: io::Error| format!("cannot write to stdout: {e}");
    let mut out = Output::new(output, config.output_closed, config.now);
    out.write(&Hello::new(env!("CARGO_PKG_VERSION")).encode())
        .map_err(werr)?;
    let hello = match read_frame(input, MAX_REQUEST_FRAME) {
        Ok(Some(f)) => Hello::decode(&f).map_err(|e| format!("invalid hello: {e}"))?,
        Ok(None) => return Ok(End::Eof),
        Err(e) => return Err(format!("cannot read hello: {e}")),
    };
    if !PROTOCOL.serves(hello.protocol) {
        return Err(format!(
            "parity {} needs protocol {}, this parity-collect {} speaks protocol {PROTOCOL}",
            hello.version,
            hello.protocol,
            env!("CARGO_PKG_VERSION"),
        ));
    }

    loop {
        let frame = match read_frame(input, MAX_REQUEST_FRAME) {
            Ok(Some(f)) => f,
            Ok(None) => return Ok(End::Eof),
            Err(e) => return Err(format!("cannot read request: {e}")),
        };
        let req = match Request::decode(&frame) {
            Ok(r) => r,
            Err(e) => {
                let message = format!("invalid request: {e}");
                out.send(&error(ErrorKind::InvalidRequest, message.clone()))
                    .map_err(werr)?;
                return Err(message);
            }
        };
        match req {
            Request::Ping { nonce } => out.send(&Response::Pong { nonce }),
            Request::End => {
                out.send(&Response::Bye).map_err(werr)?;
                return Ok(End::Request);
            }
            Request::Walk(w) => match walk::check(&w) {
                Ok(excludes) => walk::walk(&w, excludes, &mut out),
                Err(e) => out.send(&error(ErrorKind::InvalidRequest, e)),
            },
            Request::ReadFile(r) => match path::validate(&r.path) {
                Ok(()) => send_file(&r, &mut out),
                Err(e) => out.send(&error(ErrorKind::InvalidRequest, e)),
            },
            Request::HashFiles(r) => match r.paths.iter().try_for_each(|p| path::validate(p)) {
                Ok(()) => hash_files(&r, &mut out),
                Err(e) => out.send(&error(ErrorKind::InvalidRequest, e)),
            },
        }
        .map_err(werr)?;
    }
}

fn error(kind: ErrorKind, message: impl Into<String>) -> Response {
    Response::Error {
        kind,
        message: message.into(),
    }
}

// Why a file was not opened or read, as the answers give it.
type Reason = (ErrorKind, String);

// `r` has validated paths.
fn hash_files(r: &HashFilesRequest, out: &mut Output<'_>) -> io::Result<()> {
    let mut buf = vec![0; fs::HASH_BUF];
    let mut dir = LastDir::default();
    for paths in r.paths.chunks(MAX_HASHES) {
        let mut answers = Vec::with_capacity(paths.len());
        for p in paths {
            let answer = match dir.open_regular(p, r.max_size) {
                Ok((mut file, _)) => {
                    let hash = fs::hash(&mut file, r.max_size, &mut buf, out)?;
                    // Only now, so that it shows a change while the file was read.
                    let state = sys::fstat(file.as_fd()).map(|st| sys::file_state(&st));
                    hash.and_then(|h| Ok((h, state?))).map_err(reason)
                }
                Err(e) => Err(reason(e)),
            };
            answers.push(answer);
            // As the walk: reading a batch of files can take long.
            out.checkpoint()?;
        }
        out.send(&Response::Hashes(answers))?;
    }
    Ok(())
}

// Sends the content of a file, or why it was not opened or read. `r` has a validated path.
fn send_file(r: &ReadFileRequest, out: &mut Output<'_>) -> io::Result<()> {
    let failed = |e| {
        let (kind, message) = reason(e);
        error(kind, message)
    };
    let max = r.limit();
    let mut file = match fs::open_regular(&r.path, max) {
        Ok((file, _)) => file,
        Err(e) => return out.send(&failed(e)),
    };
    let mut buf = vec![0u8; parity_proto::CHUNK_SIZE];
    match fs::read_chunks(&mut file, max, &mut buf, |b| {
        out.write(&Response::encode_chunk(b))
    })? {
        Ok(()) => out.send(&Response::ChunkEnd),
        Err(e) => out.send(&failed(e)),
    }
}

fn reason(e: OpenError) -> Reason {
    match e {
        OpenError::NotRegular => (
            ErrorKind::NotRegular,
            "not a regular file, or a path component is a symlink".into(),
        ),
        OpenError::TooLarge(n) => (ErrorKind::TooLarge, format!("file has {n} bytes")),
        OpenError::PseudoFs => (
            ErrorKind::PseudoFs,
            "file on a pseudo file system (proc, sysfs, ...), never read".into(),
        ),
        OpenError::Io(e) if e.kind() == io::ErrorKind::NotFound => {
            (ErrorKind::NotFound, "no such file".into())
        }
        OpenError::Io(e) => (ErrorKind::Io, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pseudo_file_systems_have_their_own_error() {
        assert_eq!(reason(OpenError::PseudoFs).0, ErrorKind::PseudoFs);
    }

    // A chunk and its message header fit in one frame.
    #[test]
    fn chunk_fits_in_a_frame() {
        let (chunk, frame) = (parity_proto::CHUNK_SIZE, parity_proto::MAX_FRAME);
        assert!(chunk + 64 <= frame);
    }
}
