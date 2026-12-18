//! One protocol session: hello exchange, then requests until the end.

use std::io::{self, Read, Write};

use parity_proto::{
    ErrorKind, Hello, MAX_DPKG_STATUS, MAX_REQUEST_FRAME, PROTOCOL, ReadFileRequest, Request,
    Response, read_frame, write_frame,
};

use crate::fs::{self, OpenError};
use crate::sensitive::{self, Sensitive};
use crate::{path, sys, walk};

pub const DPKG_STATUS: &[u8] = b"/var/lib/dpkg/status";

// What collect mode reads that no request names. Fixed on a target
// ([`Config::target`]); tests pass their own.
#[derive(Debug)]
pub struct Config {
    pub dpkg_status: Vec<u8>,
    pub sensitive: Vec<Vec<u8>>,
    // Where the scan for hard links to sensitive files starts.
    pub scan_root: Vec<u8>,
    // Whether nobody reads the output any more. Checked during long
    // requests, so collect mode exits soon after the session ends, not only
    // at its next write.
    pub output_closed: fn() -> bool,
}

impl Config {
    pub fn target() -> Config {
        Config {
            dpkg_status: DPKG_STATUS.to_vec(),
            sensitive: sensitive::builtin(),
            scan_root: b"/".to_vec(),
            output_closed: sys::output_closed,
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
    let mut write = |payload: &[u8]| -> io::Result<()> {
        write_frame(output, payload).map_err(|e| match e {
            parity_proto::Error::Io(e) => e,
            e => io::Error::other(e.to_string()),
        })
    };
    write(&Hello::new(env!("CARGO_PKG_VERSION")).encode()).map_err(werr)?;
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
                send(
                    &mut write,
                    &error(ErrorKind::InvalidRequest, message.clone()),
                )
                .map_err(werr)?;
                return Err(message);
            }
        };
        match req {
            Request::Ping { nonce } => send(&mut write, &Response::Pong { nonce }),
            Request::End => {
                send(&mut write, &Response::Bye).map_err(werr)?;
                return Ok(End::Request);
            }
            Request::DpkgStatus => send_opened(
                fs::open_regular(&config.dpkg_status, MAX_DPKG_STATUS),
                MAX_DPKG_STATUS,
                &mut write,
            ),
            Request::Walk(w) => match cache.get(config, &w.sensitive.extra, || walk::check(&w)) {
                Ok((s, excludes)) => walk::walk(&w, excludes, s, config.output_closed, &mut |r| {
                    send(&mut write, &r)
                }),
                Err(e) => send(&mut write, &error(ErrorKind::InvalidRequest, e)),
            },
            Request::ReadFile(r) => {
                match cache.get(config, &r.sensitive.extra, || path::validate(&r.path)) {
                    Ok((s, ())) => read_file(&r, s, &mut write),
                    Err(e) => send(&mut write, &error(ErrorKind::InvalidRequest, e)),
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
    fn get<T>(
        &mut self,
        config: &Config,
        extra: &[Vec<u8>],
        check: impl FnOnce() -> Result<T, String>,
    ) -> Result<(&Sensitive, T), String> {
        let checked = if self.current.as_ref().is_none_or(|(e, _)| e != extra) {
            let mut s = Sensitive::from_patterns(&config.sensitive, extra)?;
            let checked = check()?;
            s.scan_links(&config.scan_root, config.output_closed)?;
            self.current = Some((extra.to_vec(), s));
            checked
        } else {
            check()?
        };
        Ok((&self.current.as_ref().expect("just set").1, checked))
    }
}

// Writes one payload as a frame.
type Payloads<'a> = dyn FnMut(&[u8]) -> io::Result<()> + 'a;

fn send(write: &mut Payloads<'_>, r: &Response) -> io::Result<()> {
    write(&r.encode())
}

fn error(kind: ErrorKind, message: impl Into<String>) -> Response {
    Response::Error {
        kind,
        message: message.into(),
    }
}

const SENSITIVE: &str = "the content of sensitive paths is never sent";

// `r` has a validated path.
fn read_file(
    r: &ReadFileRequest,
    sensitive: &Sensitive,
    write: &mut Payloads<'_>,
) -> io::Result<()> {
    if sensitive.matches(&r.path, false) {
        return send(write, &error(ErrorKind::Sensitive, SENSITIVE));
    }
    let opened = fs::open_regular(&r.path, r.limit());
    if let Ok((_, st)) = &opened
        && sensitive.is_link_of_sensitive(st)
    {
        return send(write, &error(ErrorKind::Sensitive, SENSITIVE));
    }
    send_opened(opened, r.limit(), write)
}

// Sends the content of a file that was opened with the limit `max`, or why it was not opened.
fn send_opened(
    opened: Result<(std::fs::File, libc::stat), OpenError>,
    max: u64,
    write: &mut Payloads<'_>,
) -> io::Result<()> {
    let mut file = match opened {
        Ok((file, _)) => file,
        Err(e) => return send(write, &open_error(e)),
    };
    let mut buf = vec![0u8; parity_proto::CHUNK_SIZE];
    match fs::read_chunks(&mut file, max, &mut buf, |b| {
        write(&Response::encode_chunk(b))
    })? {
        Ok(()) => send(write, &Response::ChunkEnd),
        Err(e) => send(write, &open_error(e)),
    }
}

fn open_error(e: OpenError) -> Response {
    match e {
        OpenError::NotRegular => error(
            ErrorKind::NotRegular,
            "not a regular file, or a path component is a symlink",
        ),
        OpenError::TooLarge(n) => error(ErrorKind::TooLarge, format!("file has {n} bytes")),
        OpenError::PseudoFs => error(
            ErrorKind::NotRegular,
            "file on a pseudo file system (proc, sysfs, ...), never read",
        ),
        OpenError::Io(e) if e.kind() == io::ErrorKind::NotFound => {
            error(ErrorKind::NotFound, "no such file")
        }
        OpenError::Io(e) => error(ErrorKind::Io, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    // A chunk and its message header fit in one frame.
    #[test]
    fn chunk_fits_in_a_frame() {
        let (chunk, frame) = (parity_proto::CHUNK_SIZE, parity_proto::MAX_FRAME);
        assert!(chunk + 64 <= frame);
    }
}
