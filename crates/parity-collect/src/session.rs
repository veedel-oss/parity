//! One protocol session: hello exchange, then requests until the end.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::time::Instant;

use parity_proto::{
    ErrorKind, HashFilesRequest, Hello, MAX_DPKG_STATUS, MAX_REQUEST_FRAME, PROTOCOL, Request,
    Response, read_frame,
};

use crate::fs::{self, LastDir, OpenError};
use crate::output::Output;
use crate::sensitive::{self, Sensitive};
use crate::{path, sys, walk};

const DPKG_STATUS: &[u8] = b"/var/lib/dpkg/status";

// What collect mode reads that no request names. Fixed on a target
// ([`Config::target`]); tests pass their own.
#[derive(Debug)]
pub struct Config {
    pub dpkg_status: Vec<u8>,
    pub sensitive: Vec<Vec<u8>>,
    // Where the scan for hard links to sensitive files starts.
    pub scan_root: Vec<u8>,
    // Whether nobody reads the output any more.
    pub output_closed: fn() -> bool,
    pub now: fn() -> Instant,
}

impl Config {
    pub fn target() -> Config {
        Config {
            dpkg_status: DPKG_STATUS.to_vec(),
            sensitive: sensitive::builtin(),
            scan_root: b"/".to_vec(),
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

    let mut cache = SensitiveCache::default();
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
            Request::DpkgStatus => send_opened(
                fs::open_regular(&config.dpkg_status, MAX_DPKG_STATUS)
                    .map(|(file, _)| file)
                    .map_err(reason),
                MAX_DPKG_STATUS,
                &mut out,
            ),
            Request::Walk(w) => {
                let check = || walk::check(&w);
                match cache
                    .get(config, &w.sensitive.extra, &mut out, check)
                    .map_err(werr)?
                {
                    Ok((s, excludes)) => walk::walk(&w, excludes, s, &mut out),
                    Err(e) => out.send(&error(ErrorKind::InvalidRequest, e)),
                }
            }
            Request::ReadFile(r) => {
                let check = || path::validate(&r.path);
                match cache
                    .get(config, &r.sensitive.extra, &mut out, check)
                    .map_err(werr)?
                {
                    Ok((s, ())) => {
                        let opened =
                            open_allowed(&r.path, s, || fs::open_regular(&r.path, r.limit()));
                        send_opened(opened, r.limit(), &mut out)
                    }
                    Err(e) => out.send(&error(ErrorKind::InvalidRequest, e)),
                }
            }
            Request::HashFiles(r) => {
                let check = || r.paths.iter().try_for_each(|p| path::validate(p));
                match cache
                    .get(config, &r.sensitive.extra, &mut out, check)
                    .map_err(werr)?
                {
                    Ok((s, ())) => hash_files(&r, s, &mut out),
                    Err(e) => out.send(&error(ErrorKind::InvalidRequest, e)),
                }
            }
        }
        .map_err(werr)?;
    }
}

// The sensitive list of the last request, rebuilt only when the extra
// patterns change, since building it looks for hard links.
#[derive(Default)]
struct SensitiveCache {
    current: Option<(Vec<Vec<u8>>, Sensitive)>,
}

impl SensitiveCache {
    // The list with what `check` returns for the rest of the request. A request that the patterns or `check` refuse costs no scan.
    // The outer error comes from the checkpoints of the scan, the inner one says why the request is refused.
    fn get<T>(
        &mut self,
        config: &Config,
        extra: &[Vec<u8>],
        out: &mut Output<'_>,
        check: impl FnOnce() -> Result<T, String>,
    ) -> io::Result<Result<(&Sensitive, T), String>> {
        let checked = if self.current.as_ref().is_none_or(|(e, _)| e != extra) {
            let list = Sensitive::from_patterns(&config.sensitive, extra);
            let (mut s, checked) = match list.and_then(|s| Ok((s, check()?))) {
                Ok(x) => x,
                Err(e) => return Ok(Err(e)),
            };
            s.scan_links(&config.scan_root, out)?;
            self.current = Some((extra.to_vec(), s));
            Ok(checked)
        } else {
            check()
        };
        Ok(checked.map(|c| (&self.current.as_ref().expect("just set").1, c)))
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

// Hashes in one message.
const HASH_BATCH: usize = 500;

// Opens the regular file at the validated path `p` with `open`, unless it is sensitive.
fn open_allowed(
    p: &[u8],
    sensitive: &Sensitive,
    open: impl FnOnce() -> Result<(File, libc::stat), OpenError>,
) -> Result<File, Reason> {
    let refused = || {
        let message = "the content of sensitive paths is never sent";
        (ErrorKind::Sensitive, message.into())
    };
    if sensitive.matches(p, false) {
        return Err(refused());
    }
    let (file, st) = open().map_err(reason)?;
    if sensitive.is_link_of_sensitive(&st) {
        return Err(refused());
    }
    Ok(file)
}

// `r` has validated paths.
fn hash_files(r: &HashFilesRequest, sensitive: &Sensitive, out: &mut Output<'_>) -> io::Result<()> {
    let mut buf = vec![0; fs::HASH_BUF];
    let mut dir = LastDir::default();
    for paths in r.paths.chunks(HASH_BATCH) {
        let mut answers = Vec::with_capacity(paths.len());
        for p in paths {
            let answer = match open_allowed(p, sensitive, || dir.open_regular(p, r.max_size)) {
                Ok(mut file) => {
                    let hash = fs::hash(&mut file, r.max_size, &mut buf, out)?;
                    // Only now, so that it shows a change while the file was read.
                    let state = sys::fstat(file.as_fd()).map(|st| sys::file_state(&st));
                    hash.and_then(|h| Ok((h, state?))).map_err(reason)
                }
                Err(e) => Err(e),
            };
            answers.push(answer);
            // As the walk: reading a batch of files can take long.
            out.checkpoint()?;
        }
        out.send(&Response::Hashes(answers))?;
    }
    Ok(())
}

// Sends the content of a file that was opened with the limit `max`, or why it was not opened.
fn send_opened(opened: Result<File, Reason>, max: u64, out: &mut Output<'_>) -> io::Result<()> {
    let mut file = match opened {
        Ok(file) => file,
        Err((kind, message)) => return out.send(&error(kind, message)),
    };
    let mut buf = vec![0u8; parity_proto::CHUNK_SIZE];
    match fs::read_chunks(&mut file, max, &mut buf, |b| {
        out.write(&Response::encode_chunk(b))
    })? {
        Ok(()) => out.send(&Response::ChunkEnd),
        Err(e) => {
            let (kind, message) = reason(e);
            out.send(&error(kind, message))
        }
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
