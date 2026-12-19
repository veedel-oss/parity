//! A stream whose reader can stop waiting for it.

use std::io::{self, Cursor, ErrorKind, Read};
use std::sync::mpsc::{Receiver, sync_channel};

const CHUNK_SIZE: usize = 64 << 10;
// Chunks read ahead, so a fast target cannot fill the memory.
const CHUNKS_AHEAD: usize = 4;

// Reads a stream in a thread of its own, as a read of a pipe cannot be given up.
#[derive(Debug)]
pub(crate) struct Watched {
    chunks: Receiver<io::Result<Vec<u8>>>,
    chunk: Cursor<Vec<u8>>,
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
        }
    }
}

impl Read for Watched {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.chunk.position() == self.chunk.get_ref().len() as u64 {
            match self.chunks.recv() {
                Ok(chunk) => self.chunk = Cursor::new(chunk?),
                Err(_) => return Ok(0),
            }
        }
        self.chunk.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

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
}
