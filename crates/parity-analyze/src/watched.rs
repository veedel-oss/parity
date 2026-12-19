//! A stream whose reader can stop waiting for it.

use std::io::{self, Cursor, ErrorKind, Read};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::Duration;

const CHUNK_SIZE: usize = 64 << 10;
// Chunks read ahead, so a fast target cannot fill the memory.
const CHUNKS_AHEAD: usize = 4;

// How long to wait for the next bytes: `steps` times `step`.
#[derive(Debug, Clone)]
pub(crate) struct Limit {
    pub step: Duration,
    pub steps: u32,
    pub hostname: String,
    // Called with the host and the number of silent steps, after each one but the last.
    pub silent: fn(&str, u32),
}

// Reads a stream in a thread of its own, as a read of a pipe cannot be given up.
#[derive(Debug)]
pub(crate) struct Watched {
    chunks: Receiver<io::Result<Vec<u8>>>,
    chunk: Cursor<Vec<u8>>,
    limit: Option<Limit>,
}

impl Watched {
    // The thread ends with the stream, after an error, or at the next chunk after this value is dropped.
    pub(crate) fn new(mut stream: impl Read + Send + 'static) -> Self {
        let (tx, chunks) = sync_channel(CHUNKS_AHEAD);
        std::thread::spawn(move || {
            let mut buf = vec![0; CHUNK_SIZE];
            loop {
                let chunk = match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => Ok(buf[..n].to_vec()),
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => Err(e),
                };
                let last = chunk.is_err();
                if tx.send(chunk).is_err() || last {
                    break;
                }
            }
        });
        Watched {
            chunks,
            chunk: Cursor::default(),
            limit: None,
        }
    }

    // Without a limit it waits forever. A read that reaches the limit fails with `TimedOut`.
    pub(crate) fn set_limit(&mut self, limit: Limit) {
        self.limit = Some(limit);
    }

    // None at the end of the stream.
    fn next_chunk(&self) -> Option<io::Result<Vec<u8>>> {
        let Some(limit) = &self.limit else {
            return self.chunks.recv().ok();
        };
        for n in 1..=limit.steps {
            match self.chunks.recv_timeout(limit.step) {
                Ok(chunk) => return Some(chunk),
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) if n < limit.steps => {
                    (limit.silent)(&limit.hostname, n);
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        Some(Err(ErrorKind::TimedOut.into()))
    }
}

impl Read for Watched {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.chunk.position() == self.chunk.get_ref().len() as u64 {
            match self.next_chunk() {
                Some(chunk) => self.chunk = Cursor::new(chunk?),
                None => return Ok(0),
            }
        }
        self.chunk.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::sync::mpsc::{Sender, channel};

    use parity_proto::{Error, read_frame};

    use super::*;

    #[test]
    fn passes_everything_on() {
        let sent: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut w = Watched::new(Cursor::new(sent.clone()));
        let (mut got, mut buf) = (Vec::new(), [0; 1000]);
        while got.len() <= sent.len() {
            match w.read(&mut buf).unwrap() {
                0 => break,
                n => got.extend_from_slice(&buf[..n]),
            }
        }
        assert!(got == sent);
        assert_eq!(w.read(&mut buf).unwrap(), 0);
    }

    // Gives one result for each read.
    struct Results(VecDeque<io::Result<&'static [u8]>>);

    impl Read for Results {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let b = self.0.pop_front().unwrap_or(Ok(b""))?;
            buf[..b.len()].copy_from_slice(b);
            Ok(b.len())
        }
    }

    #[test]
    fn passes_an_error_on() {
        let mut w = Watched::new(Results(VecDeque::from([
            Ok(&b"ab"[..]),
            Err(ErrorKind::Interrupted.into()),
            Ok(b"c"),
            Err(io::Error::other("gone")),
            Ok(b"never read"),
        ])));
        let mut got = [0; 3];
        w.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"abc");
        assert_eq!(w.read(&mut got).unwrap_err().to_string(), "gone");
        assert_eq!(w.read(&mut got).unwrap(), 0);
    }

    // Gives what comes over the channel, and is silent as long as nothing comes. It ends after a long time, so that a test without a limit
    // fails and does not hang.
    struct Fed(Receiver<&'static [u8]>);

    impl Read for Fed {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let b = self
                .0
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_default();
            buf[..b.len()].copy_from_slice(b);
            Ok(b.len())
        }
    }

    // A silent stream with a limit of steps of 1 ms.
    fn fed(steps: u32, silent: fn(&str, u32)) -> (Sender<&'static [u8]>, Watched) {
        let (tx, rx) = channel();
        let mut w = Watched::new(Fed(rx));
        w.set_limit(Limit {
            step: Duration::from_millis(1),
            steps,
            hostname: "web2".into(),
            silent,
        });
        (tx, w)
    }

    // `silent` runs in the thread that reads, so each test has its own.
    thread_local! {
        static CALLS: RefCell<Vec<(String, u32)>> = const { RefCell::new(Vec::new()) };
        static FEED: Cell<Option<Sender<&'static [u8]>>> = const { Cell::new(None) };
    }

    fn note(hostname: &str, n: u32) {
        CALLS.with_borrow_mut(|c| c.push((hostname.into(), n)));
    }

    fn calls() -> Vec<(String, u32)> {
        vec![("web2".into(), 1), ("web2".into(), 2)]
    }

    #[test]
    fn gives_up_after_the_last_step() {
        let (_tx, mut w) = fed(3, note);
        let e = w.read(&mut [0; 9]).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut);
        assert_eq!(CALLS.take(), calls());
    }

    // A byte comes in the third step of each read, or later on a slow system.
    #[test]
    fn bytes_start_the_steps_again() {
        let (tx, mut w) = fed(u32::MAX, |hostname, n| {
            note(hostname, n);
            if n == 2 {
                let tx = FEED.take().unwrap();
                tx.send(b"x").unwrap();
                FEED.set(Some(tx));
            }
        });
        FEED.set(Some(tx));
        for _ in 0..2 {
            assert_eq!(w.read(&mut [0; 9]).unwrap(), 1);
            assert_eq!(CALLS.take()[..2], calls());
        }
    }

    #[test]
    fn gives_up_in_the_middle_of_a_frame() {
        let (tx, mut w) = fed(3, |_, _| {});
        tx.send(b"\0\0\0\x0aabc").unwrap();
        let e = read_frame(&mut w, 100).unwrap_err();
        assert!(
            matches!(&e, Error::Io(e) if e.kind() == ErrorKind::TimedOut),
            "{e:?}"
        );
    }
}
