//! The frames collect mode sends, and the sign of life during long work (docs/protocol.md, Session).

use std::io;
use std::time::{Duration, Instant};

use parity_proto::Response;

pub(crate) struct Out<'a> {
    write: &'a mut dyn FnMut(Response) -> io::Result<()>,
    closed: fn() -> bool,
    interval: Duration,
    now: fn() -> Instant,
    last: Instant,
}

impl<'a> Out<'a> {
    pub(crate) fn new(
        write: &'a mut dyn FnMut(Response) -> io::Result<()>,
        closed: fn() -> bool,
        interval: Duration,
        now: fn() -> Instant,
    ) -> Self {
        Out {
            write,
            closed,
            interval,
            now,
            last: now(),
        }
    }

    pub(crate) fn send(&mut self, r: Response) -> io::Result<()> {
        (self.write)(r)?;
        self.last = (self.now)();
        Ok(())
    }

    // Called where long work progresses, never from a timer: a target that hangs sends nothing.
    pub(crate) fn progress(&mut self) -> io::Result<()> {
        if (self.closed)() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "session closed"));
        }
        if (self.now)().duration_since(self.last) >= self.interval {
            self.send(Response::Working)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static MS: AtomicU64 = AtomicU64::new(0);

    fn clock() -> Instant {
        static BASE: OnceLock<Instant> = OnceLock::new();
        *BASE.get_or_init(Instant::now) + Duration::from_millis(MS.load(Ordering::SeqCst))
    }

    #[test]
    fn progress_sends_working_at_the_interval() {
        let mut sent = Vec::new();
        let mut write = |r: Response| {
            sent.push(r);
            Ok(())
        };
        let mut out = Out::new(&mut write, || false, Duration::from_secs(10), clock);
        out.send(Response::Bye).unwrap();
        MS.store(9_999, Ordering::SeqCst);
        out.progress().unwrap();
        MS.store(10_000, Ordering::SeqCst);
        out.progress().unwrap();
        // The `Working` just sent starts the interval again.
        out.progress().unwrap();
        assert_eq!(sent, [Response::Bye, Response::Working]);
    }

    #[test]
    fn progress_fails_when_closed() {
        let mut sent = Vec::new();
        let mut write = |r: Response| {
            sent.push(r);
            Ok(())
        };
        let mut out = Out::new(&mut write, || true, Duration::ZERO, Instant::now);
        let e = out.progress().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(sent, []);
    }
}
