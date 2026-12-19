//! What collect mode writes: the answers, as frames on stdout.

use std::io::{self, Write};

use parity_proto::{Response, write_frame};

pub(crate) struct Output<'a> {
    writer: &'a mut dyn Write,
    closed: fn() -> bool,
}

impl<'a> Output<'a> {
    // `closed`: whether nobody reads `writer` any more.
    pub(crate) fn new(writer: &'a mut dyn Write, closed: fn() -> bool) -> Self {
        Output { writer, closed }
    }

    // Writes one payload as a frame.
    pub(crate) fn write(&mut self, payload: &[u8]) -> io::Result<()> {
        write_frame(self.writer, payload).map_err(|e| match e {
            parity_proto::Error::Io(e) => e,
            e => io::Error::other(e.to_string()),
        })
    }

    pub(crate) fn send(&mut self, r: &Response) -> io::Result<()> {
        self.write(&r.encode())
    }

    // Every long loop calls this, so that collect mode exits soon after the session ends, not only at its next write.
    pub(crate) fn checkpoint(&mut self) -> io::Result<()> {
        if (self.closed)() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "session closed"));
        }
        Ok(())
    }
}
