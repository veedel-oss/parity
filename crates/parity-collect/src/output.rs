//! What collect mode writes: the answers, as frames on stdout.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use parity_proto::{Response, write_frame};

const ALIVE_AFTER: Duration = Duration::from_secs(10);

pub(crate) struct Output<'a> {
    writer: &'a mut dyn Write,
    closed: fn() -> bool,
    now: fn() -> Instant,
    // When the last message was written.
    written: Instant,
}

impl<'a> Output<'a> {
    // `closed`: whether nobody reads `writer` any more.
    pub(crate) fn new(
        writer: &'a mut dyn Write,
        closed: fn() -> bool,
        now: fn() -> Instant,
    ) -> Self {
        Output {
            writer,
            closed,
            now,
            written: now(),
        }
    }

    // Writes one payload as a frame.
    pub(crate) fn write(&mut self, payload: &[u8]) -> io::Result<()> {
        write_frame(self.writer, payload).map_err(|e| match e {
            parity_proto::Error::Io(e) => e,
            e => io::Error::other(e.to_string()),
        })?;
        self.written = (self.now)();
        Ok(())
    }

    pub(crate) fn send(&mut self, r: &Response) -> io::Result<()> {
        self.write(&r.encode())
    }

    // Every long loop calls this or `step`: collect mode exits soon after the session ends, not only at its next write, and shows that
    // it is alive, but only while its work goes on (docs/collect-mode.md, Signs of life).
    pub(crate) fn checkpoint(&mut self) -> io::Result<()> {
        if (self.closed)() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "session closed"));
        }
        if self.alive_due() {
            self.send(&Response::Alive)?;
        }
        Ok(())
    }

    // After step `n` of a loop whose steps mostly cost less than the system call of a checkpoint, but can each take long: a checkpoint
    // at every `every`-th step, and whenever a sign of life is due.
    pub(crate) fn step(&mut self, n: usize, every: usize) -> io::Result<()> {
        if n.is_multiple_of(every) || self.alive_due() {
            self.checkpoint()?;
        }
        Ok(())
    }

    fn alive_due(&self) -> bool {
        (self.now)() - self.written >= ALIVE_AFTER
    }
}
