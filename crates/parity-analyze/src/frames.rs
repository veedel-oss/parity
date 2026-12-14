//! Answers of collect mode, read on a thread of their own so the CLI waits for each at most a fixed time (docs/protocol.md, Session).

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

use parity_proto::{MAX_FRAME, Response, read_frame};

// How long the CLI waits for a frame; collect mode sends `Working` well within it while it works.
pub(crate) const LIMIT: Duration = Duration::from_secs(60);
// How often a wait looks at its `Stop`.
const STOP_POLL: Duration = Duration::from_millis(100);

// Shared by the connections of one run: set when one of them fails, so the others stop waiting.
#[derive(Clone, Debug, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Next {
    Response(Response),
    // The stream ended, also in the middle of a frame.
    End,
    // Nothing came within the limit.
    Silent,
    // The `Stop` was set.
    Stopped,
    // What the decoder says about a frame that is no answer.
    Invalid(String),
    // What the read failed with.
    Failed(String),
}

#[derive(Debug)]
pub(crate) struct Frames {
    rx: Receiver<Next>,
    limit: Duration,
}

impl Frames {
    pub(crate) fn start(mut r: impl Read + Send + 'static, limit: Duration) -> Frames {
        // Small, so a slow CLI still holds collect mode back and few frames of up to 16 MiB wait in memory.
        let (tx, rx) = sync_channel(4);
        std::thread::spawn(move || {
            loop {
                let next = match read_frame(&mut r, MAX_FRAME) {
                    Ok(Some(f)) => match Response::decode(&f) {
                        Ok(x) => Next::Response(x),
                        Err(e) => Next::Invalid(e.to_string()),
                    },
                    Ok(None) | Err(parity_proto::Error::Truncated) => Next::End,
                    Err(e) => Next::Failed(e.to_string()),
                };
                let last = !matches!(next, Next::Response(_));
                if tx.send(next).is_err() || last {
                    break;
                }
            }
        });
        Frames { rx, limit }
    }

    // The next answer other than `Working`, which only restarts the wait.
    pub(crate) fn next(&self, stop: &Stop) -> Next {
        let mut deadline = Instant::now() + self.limit;
        loop {
            if stop.is_set() {
                return Next::Stopped;
            }
            let now = Instant::now();
            if now >= deadline {
                return Next::Silent;
            }
            match self.rx.recv_timeout(STOP_POLL.min(deadline - now)) {
                Ok(Next::Response(Response::Working)) => deadline = Instant::now() + self.limit,
                Ok(n) => return n,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Next::End,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Sender, channel};
    use std::time::Instant;

    use parity_proto::write_frame;

    use super::*;

    // Wide margins, so a busy machine does not turn a `Working` into `Silent`.
    const LIMIT: Duration = Duration::from_millis(500);

    // A stream that blocks until the test sends bytes, and ends when the test drops the sender.
    struct Feed {
        rx: Receiver<Vec<u8>>,
        buf: Vec<u8>,
    }

    impl Read for Feed {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.buf.is_empty() {
                match self.rx.recv() {
                    Ok(b) => self.buf = b,
                    Err(_) => return Ok(0),
                }
            }
            let n = out.len().min(self.buf.len());
            out[..n].copy_from_slice(&self.buf[..n]);
            self.buf.drain(..n);
            Ok(n)
        }
    }

    fn feed() -> (Sender<Vec<u8>>, Frames) {
        let (tx, rx) = channel();
        (
            tx,
            Frames::start(
                Feed {
                    rx,
                    buf: Vec::new(),
                },
                LIMIT,
            ),
        )
    }

    fn frame(r: &Response) -> Vec<u8> {
        let mut b = Vec::new();
        write_frame(&mut b, &r.encode()).unwrap();
        b
    }

    #[test]
    fn silent_stream() {
        let (_tx, f) = feed();
        let start = Instant::now();
        assert_eq!(f.next(&Stop::default()), Next::Silent);
        assert!(start.elapsed() >= LIMIT);
    }

    #[test]
    fn working_is_skipped() {
        let (tx, f) = feed();
        std::thread::spawn(move || {
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(150));
                tx.send(frame(&Response::Working)).unwrap();
            }
            tx.send(frame(&Response::Pong { nonce: 1 })).unwrap();
        });
        assert_eq!(
            f.next(&Stop::default()),
            Next::Response(Response::Pong { nonce: 1 })
        );
    }

    #[test]
    fn stopped() {
        let (tx, rx) = channel();
        // Short enough that a stop that does not work fails the test as `Silent`.
        let f = Frames::start(
            Feed {
                rx,
                buf: Vec::new(),
            },
            Duration::from_secs(2),
        );
        let stop = Stop::default();
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            s.set();
        });
        let start = Instant::now();
        assert_eq!(f.next(&stop), Next::Stopped);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(stop.is_set());
        drop(tx);
    }

    #[test]
    fn reading_stops_at_the_end() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        struct Counting(Feed);
        impl Read for Counting {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                READS.fetch_add(1, Ordering::SeqCst);
                self.0.read(out)
            }
        }
        let (tx, rx) = channel::<Vec<u8>>();
        drop(tx);
        let f = Frames::start(
            Counting(Feed {
                rx,
                buf: Vec::new(),
            }),
            LIMIT,
        );
        assert_eq!(f.next(&Stop::default()), Next::End);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(READS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn end_of_stream() {
        let (tx, f) = feed();
        drop(tx);
        assert_eq!(f.next(&Stop::default()), Next::End);
        let (tx, f) = feed();
        tx.send(vec![0, 0, 0, 10, 1, 2]).unwrap();
        drop(tx);
        assert_eq!(f.next(&Stop::default()), Next::End);
    }

    #[test]
    fn invalid_answer() {
        let (tx, f) = feed();
        let mut b = Vec::new();
        write_frame(&mut b, &[200]).unwrap();
        tx.send(b).unwrap();
        assert!(matches!(f.next(&Stop::default()), Next::Invalid(_)));
    }
}
