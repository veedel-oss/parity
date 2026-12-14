//! Answers of collect mode, read on a thread of their own so the CLI waits for each at most a fixed time (docs/protocol.md, Session).

use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::Duration;

use parity_proto::{MAX_FRAME, Response, read_frame};

// How long a wait takes before it looks at its `Stop` and at what the reader has read.
const POLL: Duration = Duration::from_millis(100);
// How many polls in a row without a byte the CLI waits for a frame.
const POLLS: u32 = 600;
// What these polls add up to; collect mode sends `Working` well within it while it works.
pub(crate) const LIMIT: Duration = POLL.saturating_mul(POLLS);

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

struct Counted<R> {
    r: R,
    bytes: Arc<AtomicU64>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.r.read(out)?;
        self.bytes.fetch_add(n as u64, Ordering::SeqCst);
        Ok(n)
    }
}

#[derive(Debug)]
pub(crate) struct Frames {
    rx: Receiver<Next>,
    // What the reader has read so far: a frame that takes long to arrive is no silence.
    bytes: Arc<AtomicU64>,
    poll: Duration,
    polls: u32,
}

impl Frames {
    pub(crate) fn start(r: impl Read + Send + 'static) -> Frames {
        Frames::with(r, POLL, POLLS)
    }

    fn with(r: impl Read + Send + 'static, poll: Duration, polls: u32) -> Frames {
        let bytes = Arc::new(AtomicU64::new(0));
        let mut r = Counted {
            r,
            bytes: Arc::clone(&bytes),
        };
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
        Frames {
            rx,
            bytes,
            poll,
            polls,
        }
    }

    // The next answer other than `Working`. Whatever else ends the wait sets the stop.
    pub(crate) fn next(&self, stop: &Stop) -> Next {
        self.wait(stop, || self.rx.recv_timeout(self.poll))
    }

    // Counts polls and not time: time in which the CLI did not run, as after Ctrl-Z, is no silence of the target.
    fn wait(&self, stop: &Stop, mut poll: impl FnMut() -> Result<Next, RecvTimeoutError>) -> Next {
        let mut polls = 0;
        let mut bytes = self.bytes.load(Ordering::SeqCst);
        let next = loop {
            if stop.is_set() {
                break Next::Stopped;
            }
            match poll() {
                Ok(Next::Response(Response::Working)) => polls = 0,
                Ok(n) => break n,
                Err(RecvTimeoutError::Disconnected) => break Next::End,
                Err(RecvTimeoutError::Timeout) => {
                    let now = self.bytes.load(Ordering::SeqCst);
                    if now == bytes {
                        polls += 1;
                        if polls >= self.polls {
                            break Next::Silent;
                        }
                    } else {
                        bytes = now;
                        polls = 0;
                    }
                }
            }
        };
        if !matches!(next, Next::Response(_)) {
            stop.set();
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Sender, channel};

    use parity_proto::write_frame;

    use super::*;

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

    // With the limit of a real run, so no machine is slow enough to turn an answer into `Silent`.
    fn feed() -> (Sender<Vec<u8>>, Frames) {
        let (tx, rx) = channel();
        (
            tx,
            Frames::start(Feed {
                rx,
                buf: Vec::new(),
            }),
        )
    }

    fn frame(r: &Response) -> Vec<u8> {
        let mut b = Vec::new();
        write_frame(&mut b, &r.encode()).unwrap();
        b
    }

    // Frames without a reader, for `wait` with polls that the test scripts.
    fn scripted(polls: u32) -> Frames {
        Frames {
            rx: sync_channel(1).1,
            bytes: Arc::default(),
            poll: POLL,
            polls,
        }
    }

    const TIMEOUT: Result<Next, RecvTimeoutError> = Err(RecvTimeoutError::Timeout);

    #[test]
    fn the_limit_is_a_minute() {
        assert_eq!(LIMIT, Duration::from_secs(60));
    }

    #[test]
    fn silent_at_the_limit_of_polls() {
        let f = scripted(3);
        let stop = Stop::default();
        let mut calls = 0;
        let n = f.wait(&stop, || {
            calls += 1;
            assert!(calls <= 3, "waits past its limit");
            TIMEOUT
        });
        assert_eq!((n, calls), (Next::Silent, 3));
        assert!(stop.is_set());
    }

    #[test]
    fn working_restarts_the_wait() {
        let f = scripted(3);
        let mut calls = 0;
        let n = f.wait(&Stop::default(), || {
            calls += 1;
            assert!(calls <= 6, "waits past its limit");
            if calls == 3 {
                Ok(Next::Response(Response::Working))
            } else {
                TIMEOUT
            }
        });
        assert_eq!((n, calls), (Next::Silent, 6));
    }

    #[test]
    fn bytes_restart_the_wait() {
        let f = scripted(3);
        let mut calls = 0;
        let n = f.wait(&Stop::default(), || {
            calls += 1;
            assert!(calls <= 6, "waits past its limit");
            if calls == 3 {
                f.bytes.fetch_add(1, Ordering::SeqCst);
            }
            TIMEOUT
        });
        assert_eq!((n, calls), (Next::Silent, 6));
    }

    #[test]
    fn a_stop_ends_the_wait() {
        let f = scripted(3);
        let stop = Stop::default();
        let mut calls = 0;
        let n = f.wait(&stop, || {
            calls += 1;
            stop.set();
            TIMEOUT
        });
        assert_eq!((n, calls), (Next::Stopped, 1));
    }

    #[test]
    fn only_an_answer_leaves_the_stop_unset() {
        let ends = |r: Result<Next, RecvTimeoutError>| {
            let stop = Stop::default();
            let mut r = Some(r);
            let n = scripted(3).wait(&stop, || r.take().expect("one poll"));
            (n, stop.is_set())
        };
        let pong = || Next::Response(Response::Pong { nonce: 1 });
        assert_eq!(ends(Ok(pong())), (pong(), false));
        assert_eq!(ends(Ok(Next::End)), (Next::End, true));
        assert_eq!(
            ends(Ok(Next::Invalid("x".into()))),
            (Next::Invalid("x".into()), true)
        );
        assert_eq!(
            ends(Ok(Next::Failed("x".into()))),
            (Next::Failed("x".into()), true)
        );
        assert_eq!(ends(Err(RecvTimeoutError::Disconnected)), (Next::End, true));
    }

    #[test]
    fn silent_stream() {
        let (_tx, rx) = channel();
        let f = Frames::with(
            Feed {
                rx,
                buf: Vec::new(),
            },
            Duration::from_millis(1),
            3,
        );
        assert_eq!(f.next(&Stop::default()), Next::Silent);
    }

    #[test]
    fn working_is_skipped() {
        let (tx, f) = feed();
        tx.send(frame(&Response::Working)).unwrap();
        tx.send(frame(&Response::Working)).unwrap();
        tx.send(frame(&Response::Pong { nonce: 1 })).unwrap();
        assert_eq!(
            f.next(&Stop::default()),
            Next::Response(Response::Pong { nonce: 1 })
        );
    }

    #[test]
    fn stopped() {
        let (_tx, f) = feed();
        let stop = Stop::default();
        stop.set();
        assert_eq!(f.next(&stop), Next::Stopped);
    }

    #[test]
    fn counts_what_it_reads() {
        let (tx, f) = feed();
        let b = frame(&Response::Pong { nonce: 1 });
        let len = b.len() as u64;
        tx.send(b).unwrap();
        assert_eq!(
            f.next(&Stop::default()),
            Next::Response(Response::Pong { nonce: 1 })
        );
        assert_eq!(f.bytes.load(Ordering::SeqCst), len);
    }

    #[test]
    fn reading_stops_at_the_end() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        // Tells the test when the reader has dropped it, so the reader has ended.
        struct Counting(Feed, Sender<()>);
        impl Read for Counting {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                READS.fetch_add(1, Ordering::SeqCst);
                self.0.read(out)
            }
        }
        impl Drop for Counting {
            fn drop(&mut self) {
                let _ = self.1.send(());
            }
        }
        let (tx, rx) = channel::<Vec<u8>>();
        drop(tx);
        let (ended, reader_ended) = channel();
        let f = Frames::start(Counting(
            Feed {
                rx,
                buf: Vec::new(),
            },
            ended,
        ));
        assert_eq!(f.next(&Stop::default()), Next::End);
        reader_ended.recv().unwrap();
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
