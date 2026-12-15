//! One protocol session: hello exchange, then requests until the end.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use parity_proto::{
    ErrorKind, Hello, MAX_DPKG_STATUS, MAX_READ, MAX_REQUEST_FRAME, PROTOCOL, ReadFileRequest,
    Request, Response, read_frame, write_frame,
};

use crate::fs::{self, OpenError};
use crate::out::Out;
use crate::sensitive::{self, Sensitive};
use crate::{path, sys, walk};

pub const DPKG_STATUS: &[u8] = b"/var/lib/dpkg/status";

// How long collect mode works without a frame before it sends `Working`, docs/protocol.md, Session.
pub const WORKING_INTERVAL: Duration = Duration::from_secs(10);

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
    pub working_interval: Duration,
}

impl Config {
    pub fn target() -> Config {
        Config {
            dpkg_status: DPKG_STATUS.to_vec(),
            sensitive: sensitive::builtin(),
            scan_root: b"/".to_vec(),
            output_closed: sys::output_closed,
            working_interval: WORKING_INTERVAL,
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
    write_frame(output, &Hello::new(env!("CARGO_PKG_VERSION")).encode())
        .map_err(|e| format!("cannot write to stdout: {e}"))?;
    let mut send = |r: Response| -> io::Result<()> {
        write_frame(output, &r.encode()).map_err(|e| match e {
            parity_proto::Error::Io(e) => e,
            e => io::Error::other(e.to_string()),
        })
    };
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

    let mut out = Out::new(
        &mut send,
        config.output_closed,
        config.working_interval,
        Instant::now,
    );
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
                out.send(Response::Error {
                    kind: ErrorKind::InvalidRequest,
                    message: message.clone(),
                })
                .map_err(werr)?;
                return Err(message);
            }
        };
        out.request();
        match req {
            Request::Ping { nonce } => out.send(Response::Pong { nonce }),
            Request::End => {
                out.send(Response::Bye).map_err(werr)?;
                return Ok(End::Request);
            }
            Request::DpkgStatus => send_file(&config.dpkg_status, MAX_DPKG_STATUS, None, &mut out),
            Request::Walk(w) => match cache
                .get(config, &w.sensitive.extra, &mut out)
                .map_err(werr)?
            {
                Ok(s) => walk::walk(&w, s, &mut out),
                Err(e) => out.send(error(ErrorKind::InvalidRequest, e)),
            },
            Request::ReadFile(r) => match cache
                .get(config, &r.sensitive.extra, &mut out)
                .map_err(werr)?
            {
                Ok(s) => read_file(&r, s, &mut out),
                Err(e) => out.send(error(ErrorKind::InvalidRequest, e)),
            },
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
    fn get(
        &mut self,
        config: &Config,
        extra: &[Vec<u8>],
        out: &mut Out<'_>,
    ) -> io::Result<Result<&Sensitive, String>> {
        if self.current.as_ref().is_none_or(|(e, _)| e != extra) {
            match Sensitive::new(&config.sensitive, extra, &config.scan_root, out)? {
                Ok(s) => self.current = Some((extra.to_vec(), s)),
                Err(e) => return Ok(Err(e)),
            }
        }
        Ok(Ok(&self.current.as_ref().expect("just set").1))
    }
}

fn error(kind: ErrorKind, message: impl Into<String>) -> Response {
    Response::Error {
        kind,
        message: message.into(),
    }
}

const SENSITIVE: &str = "the content of sensitive paths is never sent";

fn read_file(r: &ReadFileRequest, sensitive: &Sensitive, out: &mut Out<'_>) -> io::Result<()> {
    if let Err(e) = path::validate(&r.path) {
        return out.send(error(ErrorKind::InvalidRequest, e));
    }
    if sensitive.matches(&r.path, false) {
        return out.send(error(ErrorKind::Sensitive, SENSITIVE));
    }
    send_file(&r.path, r.max_size.min(MAX_READ), Some(sensitive), out)
}

fn send_file(
    p: &[u8],
    max: u64,
    sensitive: Option<&Sensitive>,
    out: &mut Out<'_>,
) -> io::Result<()> {
    let (mut file, st) = match fs::open_regular(p, max) {
        Ok(x) => x,
        Err(e) => return out.send(open_error(e)),
    };
    if sensitive.is_some_and(|s| s.is_link_of_sensitive(&st)) {
        return out.send(error(ErrorKind::Sensitive, SENSITIVE));
    }
    match fs::read_chunks(&mut file, max, parity_proto::CHUNK_SIZE, |b| {
        out.send(Response::Chunk(b.to_vec()))
    })? {
        Ok(()) => out.send(Response::ChunkEnd),
        Err(e) => out.send(open_error(e)),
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
