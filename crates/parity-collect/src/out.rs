//! The frames collect mode sends, and the sign of life during long work (docs/protocol.md, Session).

use std::io;
use std::time::{Duration, Instant};

use parity_proto::Response;

// How many names pass between two calls of `progress` where each name costs little.
pub(crate) const NAMES_PER_PROGRESS: usize = 1000;

pub(crate) struct Out<'a> {
    write: &'a mut dyn FnMut(Response) -> io::Result<()>,
    closed: fn() -> bool,
    interval: Duration,
    now: fn() -> Instant,
    last: Instant,
    skipped: usize,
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
            skipped: 0,
        }
    }

    // A request starts: the time the session was idle before it is no work.
    pub(crate) fn request(&mut self) {
        self.last = (self.now)();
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

    // Called for a name that needs no system call; `progress` for every `NAMES_PER_PROGRESS`th.
    pub(crate) fn skipped(&mut self) -> io::Result<()> {
        self.skipped = self.skipped.wrapping_add(1);
        if self.skipped.is_multiple_of(NAMES_PER_PROGRESS) {
            self.progress()?;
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
    fn a_request_restarts_the_interval() {
        // A clock of its own: the tests run at the same time.
        static MS: AtomicU64 = AtomicU64::new(0);
        fn clock() -> Instant {
            static BASE: OnceLock<Instant> = OnceLock::new();
            *BASE.get_or_init(Instant::now) + Duration::from_millis(MS.load(Ordering::SeqCst))
        }
        let mut sent = Vec::new();
        let mut write = |r: Response| {
            sent.push(r);
            Ok(())
        };
        let mut out = Out::new(&mut write, || false, Duration::from_secs(10), clock);
        MS.store(30_000, Ordering::SeqCst);
        out.request();
        out.progress().unwrap();
        MS.store(40_000, Ordering::SeqCst);
        out.progress().unwrap();
        assert_eq!(sent, [Response::Working]);
    }

    #[test]
    fn skipped_names_make_progress_every_thousand() {
        let mut sent = Vec::new();
        let mut write = |r: Response| {
            sent.push(r);
            Ok(())
        };
        let mut out = Out::new(&mut write, || false, Duration::ZERO, Instant::now);
        for _ in 0..NAMES_PER_PROGRESS - 1 {
            out.skipped().unwrap();
        }
        out.send(Response::Bye).unwrap();
        out.skipped().unwrap();
        for _ in 0..NAMES_PER_PROGRESS {
            out.skipped().unwrap();
        }
        assert_eq!(sent, [Response::Bye, Response::Working, Response::Working]);

        let mut write = |_: Response| Ok(());
        let mut out = Out::new(&mut write, || true, Duration::ZERO, Instant::now);
        for _ in 0..NAMES_PER_PROGRESS - 1 {
            out.skipped().unwrap();
        }
        assert_eq!(out.skipped().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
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
