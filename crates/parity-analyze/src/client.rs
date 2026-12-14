//! Requests over an open connection.

use parity_proto::{
    Entry, ErrorKind, FileKind, MAX_DPKG_STATUS, MAX_READ, ReadFileRequest, Request, Response,
    SensitivePolicy, WalkRequest,
};

use crate::error::{Result, bail};
use crate::files;
use crate::packages::{self, Package};
use crate::ssh::random_nonce;

// File content, or the error collect mode reported for it.
pub type FileResult = std::result::Result<Vec<u8>, (ErrorKind, String)>;

#[derive(Debug)]
pub enum WalkItem {
    Entries(Vec<Entry>),
    Error { path: Vec<u8>, message: String },
}

// One message at a time over a session with collect mode.
pub trait Transport {
    fn hostname(&self) -> &str;
    fn send(&mut self, r: &Request) -> Result<()>;
    fn recv(&mut self) -> Result<Response>;
    // Called when a request failed.
    fn failed(&mut self);
}

pub trait Client: Transport {
    // Runs one request. Its failure ends the run, so the other target must not work on to its end: also for an answer that the
    // transport passed and the request refuses.
    fn request<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let r = f(self);
        if r.is_err() {
            self.failed();
        }
        r
    }

    fn ping(&mut self) -> Result<()> {
        let nonce = random_nonce()?;
        self.request(|c| {
            c.send(&Request::Ping { nonce })?;
            match c.recv()? {
                Response::Pong { nonce: n } if n == nonce => Ok(()),
                other => bail!("unexpected answer from {} to ping: {other:?}", c.hostname()),
            }
        })
    }

    // Collects chunks until the end marker. `Ok(Err(..))` is an error
    // reported by collect mode for this request.
    fn chunks(&mut self, max: u64) -> Result<FileResult> {
        let mut data = Vec::new();
        loop {
            match self.recv()? {
                Response::Chunk(b) => {
                    if data.len() as u64 + b.len() as u64 > max {
                        bail!("{} sent more data than requested", self.hostname());
                    }
                    data.extend_from_slice(&b);
                }
                Response::ChunkEnd => return Ok(Ok(data)),
                Response::Error { kind, message } => return Ok(Err((kind, message))),
                other => bail!("unexpected answer from {}: {other:?}", self.hostname()),
            }
        }
    }

    // `None` if the target has no dpkg database.
    fn dpkg_packages(&mut self) -> Result<Option<Vec<Package>>> {
        self.request(|c| c.dpkg_packages_up_to(MAX_DPKG_STATUS))
    }

    // dpkg_packages with the limit of the status database as an argument, so that a test can use a small one.
    fn dpkg_packages_up_to(&mut self, max_status: u64) -> Result<Option<Vec<Package>>> {
        self.send(&Request::DpkgStatus)?;
        let status = match self.chunks(max_status)? {
            Ok(d) => d,
            Err((ErrorKind::NotFound, _)) => return Ok(None),
            Err((_, m)) => bail!(
                "cannot read the dpkg database on {}: {}",
                self.hostname(),
                files::show(m.as_bytes())
            ),
        };

        let mut names = Vec::new();
        let mut error = None;
        let req = WalkRequest {
            path: packages::UPDATES_DIR.to_vec(),
            excludes: Vec::new(),
            hash: false,
            max_hash_size: 0,
            sensitive: SensitivePolicy::default(),
            batch_size: 500,
        };
        self.walk(req, |item| match item {
            WalkItem::Entries(v) => names.extend(v.into_iter().filter_map(|e| {
                let name = e
                    .path
                    .strip_prefix(packages::UPDATES_DIR)?
                    .strip_prefix(b"/")?;
                (e.kind == FileKind::Regular && packages::is_journal_entry(name))
                    .then(|| e.path.clone())
            })),
            WalkItem::Error { path, message } => {
                error.get_or_insert(format!(
                    "{}: {}",
                    files::show(&path),
                    files::show(message.as_bytes())
                ));
            }
        })?;
        if let Some(e) = error {
            bail!("cannot read the dpkg journal on {}: {e}", self.hostname());
        }
        names.sort();

        let mut updates = Vec::new();
        for path in names {
            let req = ReadFileRequest {
                path: path.clone(),
                max_size: MAX_READ,
                sensitive: SensitivePolicy::default(),
            };
            match self.read_file(req)? {
                Ok(d) => updates.push(d),
                // dpkg folded it into the status database meanwhile.
                Err((ErrorKind::NotFound, _)) => {}
                Err((_, m)) => bail!(
                    "cannot read the dpkg journal entry {} on {}: {}",
                    files::show(&path),
                    self.hostname(),
                    files::show(m.as_bytes())
                ),
            }
        }
        Ok(Some(packages::parse_database(&status, &updates)))
    }

    fn read_file(&mut self, req: ReadFileRequest) -> Result<FileResult> {
        // Collect mode sends at most MAX_READ, whatever was asked for.
        let max = req.max_size.min(MAX_READ);
        self.request(|c| {
            c.send(&Request::ReadFile(req))?;
            c.chunks(max)
        })
    }

    // Streams the walk to `sink` batch by batch.
    fn walk(&mut self, req: WalkRequest, mut sink: impl FnMut(WalkItem)) -> Result<()> {
        self.request(|c| {
            c.send(&Request::Walk(req))?;
            loop {
                match c.recv()? {
                    Response::Entries(v) => sink(WalkItem::Entries(v)),
                    Response::WalkError { path, message } => {
                        sink(WalkItem::Error { path, message });
                    }
                    Response::WalkEnd => return Ok(()),
                    Response::Error { message, .. } => {
                        bail!(
                            "{} refused the request: {}",
                            c.hostname(),
                            files::show(message.as_bytes())
                        )
                    }
                    other => bail!("unexpected answer from {}: {other:?}", c.hostname()),
                }
            }
        })
    }
}

impl<T: Transport> Client for T {}

#[cfg(test)]
pub mod fake {
    use std::collections::VecDeque;

    use parity_proto::{Request, Response};

    use super::Transport;
    use crate::error::{Error, Result};

    type Answer = Box<dyn FnMut(&Request) -> Vec<Response> + Send>;

    // Answers each request with what `answer` returns and keeps the requests.
    #[expect(missing_debug_implementations, reason = "holds a closure")]
    pub struct FakeConnection {
        hostname: String,
        answer: Answer,
        queue: VecDeque<Response>,
        pub sent: Vec<Request>,
        pub failed: bool,
    }

    impl FakeConnection {
        pub fn new(
            hostname: &str,
            answer: impl FnMut(&Request) -> Vec<Response> + Send + 'static,
        ) -> FakeConnection {
            FakeConnection {
                hostname: hostname.to_string(),
                answer: Box::new(answer),
                queue: VecDeque::new(),
                sent: Vec::new(),
                failed: false,
            }
        }
    }

    impl Transport for FakeConnection {
        fn hostname(&self) -> &str {
            &self.hostname
        }

        fn send(&mut self, r: &Request) -> Result<()> {
            self.queue.extend((self.answer)(r));
            self.sent.push(r.clone());
            Ok(())
        }

        fn recv(&mut self) -> Result<Response> {
            self.queue
                .pop_front()
                .ok_or_else(|| Error("the fake has no answer left".into()))
        }

        fn failed(&mut self) {
            self.failed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use parity_proto::HashState;

    use super::fake::FakeConnection;
    use super::*;

    fn entry(path: &[u8], kind: FileKind) -> Entry {
        Entry {
            path: path.to_vec(),
            kind,
            mode: 0o644,
            uid: 0,
            gid: 0,
            size: Some(1),
            mtime: Some((1, 0)),
            link_target: None,
            rdev: None,
            hash: HashState::None,
            sensitive: false,
        }
    }

    fn read(max_size: u64) -> ReadFileRequest {
        ReadFileRequest {
            path: b"/f".to_vec(),
            max_size,
            sensitive: SensitivePolicy::default(),
        }
    }

    fn not_found() -> Response {
        Response::Error {
            kind: ErrorKind::NotFound,
            message: "gone".into(),
        }
    }

    #[test]
    fn ping_wants_its_nonce_back() {
        let mut echo = FakeConnection::new("a", |r| match r {
            Request::Ping { nonce } => vec![Response::Pong { nonce: *nonce }],
            _ => vec![],
        });
        echo.ping().unwrap();

        let mut other = FakeConnection::new("a", |r| match r {
            Request::Ping { nonce } => vec![Response::Pong { nonce: nonce ^ 1 }],
            _ => vec![],
        });
        let e = other.ping().unwrap_err();
        assert!(
            e.0.starts_with("unexpected answer from a to ping: Pong"),
            "{e}"
        );
    }

    #[test]
    fn read_file_up_to_its_limit() {
        let mut c = FakeConnection::new("a", |_| {
            vec![
                Response::Chunk(b"ab".to_vec()),
                Response::Chunk(b"cd".to_vec()),
                Response::ChunkEnd,
            ]
        });
        assert_eq!(c.read_file(read(4)).unwrap().unwrap(), b"abcd");

        let mut c = FakeConnection::new("a", |_| vec![Response::Chunk(b"abcde".to_vec())]);
        let e = c.read_file(read(4)).unwrap_err();
        assert_eq!(e.0, "a sent more data than requested");

        let mut c = FakeConnection::new("a", |_| vec![not_found()]);
        let e = c.read_file(read(4)).unwrap().unwrap_err();
        assert_eq!(e, (ErrorKind::NotFound, "gone".to_string()));
    }

    #[test]
    fn read_file_never_takes_more_than_collect_mode_sends() {
        let over = usize::try_from(MAX_READ).unwrap() + 1;
        let mut c = FakeConnection::new("a", move |_| {
            vec![Response::Chunk(vec![0; over]), Response::ChunkEnd]
        });
        let e = c.read_file(read(u64::MAX)).unwrap_err();
        assert_eq!(e.0, "a sent more data than requested");
    }

    #[test]
    fn walk_streams_until_the_end() {
        let mut c = FakeConnection::new("a", |_| {
            vec![
                Response::Entries(vec![entry(b"/x", FileKind::Regular)]),
                Response::WalkError {
                    path: b"/y".to_vec(),
                    message: "denied".into(),
                },
                Response::WalkEnd,
            ]
        });
        let mut got = Vec::new();
        c.walk(WalkRequest::default(), |item| {
            got.push(match item {
                WalkItem::Entries(v) => format!("{} entries", v.len()),
                WalkItem::Error { path, message } => {
                    format!("{}: {message}", files::show(&path))
                }
            });
        })
        .unwrap();
        assert_eq!(got, ["1 entries", "/y: denied"]);

        let mut c = FakeConnection::new("a", |_| vec![not_found()]);
        let e = c.walk(WalkRequest::default(), |_| {}).unwrap_err();
        assert_eq!(e.0, "a refused the request: gone");
    }

    #[test]
    fn a_failed_request_is_reported() {
        let pong = |r: &Request| match r {
            Request::Ping { nonce } => vec![Response::Pong { nonce: *nonce }],
            _ => vec![],
        };
        let mut c = FakeConnection::new("a", pong);
        c.ping().unwrap();
        assert!(!c.failed);
        let mut c = FakeConnection::new("a", |_| vec![Response::WalkEnd]);
        c.ping().unwrap_err();
        assert!(c.failed);

        let mut c = FakeConnection::new("a", |_| vec![Response::WalkEnd]);
        c.walk(WalkRequest::default(), |_| {}).unwrap();
        assert!(!c.failed);
        let mut c = FakeConnection::new("a", |_| vec![Response::ChunkEnd]);
        c.walk(WalkRequest::default(), |_| {}).unwrap_err();
        assert!(c.failed);

        // An error that collect mode reports for one file does not end the run.
        let mut c = FakeConnection::new("a", |_| vec![not_found()]);
        assert!(c.read_file(read(1)).unwrap().is_err());
        assert!(!c.failed);
        let mut c = FakeConnection::new("a", |_| vec![Response::Chunk(vec![0; 2])]);
        c.read_file(read(1)).unwrap_err();
        assert!(c.failed);

        let mut c = FakeConnection::new("a", |_| vec![not_found()]);
        assert!(c.dpkg_packages().unwrap().is_none());
        assert!(!c.failed);
        let mut c = FakeConnection::new("a", |_| vec![Response::WalkEnd]);
        c.dpkg_packages().unwrap_err();
        assert!(c.failed);
    }

    #[test]
    fn errors_quote_the_collectors_message() {
        let forged = || Response::Error {
            kind: ErrorKind::Io,
            message: "x\nparity: \x1b[31mfake".into(),
        };
        let quoted = r#""x\nparity: \033[31mfake""#;
        let mut c = FakeConnection::new("a", move |_| vec![forged()]);
        let e = c.walk(WalkRequest::default(), |_| {}).unwrap_err();
        assert_eq!(e.0, format!("a refused the request: {quoted}"));
        let e = c.dpkg_packages().unwrap_err();
        assert_eq!(e.0, format!("cannot read the dpkg database on a: {quoted}"));

        let entry_path = [packages::UPDATES_DIR, b"/0001"].concat();
        let journal = move |walk_error: bool| {
            let entry_path = entry_path.clone();
            FakeConnection::new("a", move |r| match r {
                Request::DpkgStatus => vec![Response::ChunkEnd],
                Request::Walk(_) if walk_error => vec![
                    Response::WalkError {
                        path: packages::UPDATES_DIR.to_vec(),
                        message: "x\nparity: \x1b[31mfake".into(),
                    },
                    Response::WalkEnd,
                ],
                Request::Walk(_) => vec![
                    Response::Entries(vec![entry(&entry_path, FileKind::Regular)]),
                    Response::WalkEnd,
                ],
                _ => vec![forged()],
            })
        };
        let e = journal(true).dpkg_packages().unwrap_err();
        assert_eq!(
            e.0,
            format!("cannot read the dpkg journal on a: /var/lib/dpkg/updates: {quoted}")
        );
        let e = journal(false).dpkg_packages().unwrap_err();
        assert_eq!(
            e.0,
            format!("cannot read the dpkg journal entry /var/lib/dpkg/updates/0001 on a: {quoted}")
        );
    }

    #[test]
    fn dpkg_status_up_to_its_limit() {
        let status = |size: usize| {
            FakeConnection::new("a", move |r| match r {
                Request::DpkgStatus => vec![Response::Chunk(vec![0; size]), Response::ChunkEnd],
                Request::Walk(_) => vec![Response::WalkEnd],
                other => panic!("unexpected request {other:?}"),
            })
        };
        // A limit of 64 bytes keeps the test fast: at MAX_DPKG_STATUS it copies and parses 256 MiB. parity-proto's test pins that value.
        assert!(status(64).dpkg_packages_up_to(64).unwrap().is_some());
        let e = status(65).dpkg_packages_up_to(64).unwrap_err();
        assert_eq!(e.0, "a sent more data than requested");
    }

    // Cheap at the real limit: the CLI refuses the chunk before it copies it.
    #[test]
    fn dpkg_status_over_the_limit_is_refused() {
        let over = usize::try_from(MAX_DPKG_STATUS).unwrap() + 1;
        let mut c = FakeConnection::new("a", move |r| match r {
            Request::DpkgStatus => vec![Response::Chunk(vec![0; over]), Response::ChunkEnd],
            other => panic!("unexpected request {other:?}"),
        });
        let e = c.dpkg_packages().unwrap_err();
        assert_eq!(e.0, "a sent more data than requested");
    }

    #[test]
    fn dpkg_packages_without_database() {
        let mut c = FakeConnection::new("a", |_| vec![not_found()]);
        assert_eq!(c.dpkg_packages().unwrap(), None);
    }

    #[test]
    fn dpkg_packages_apply_the_journal() {
        let record = |name: &str, version: &str| {
            format!(
                "Package: {name}\nArchitecture: amd64\nVersion: {version}\nStatus: install ok installed\n\n"
            )
            .into_bytes()
        };
        let status = [record("a", "1"), record("b", "1")].concat();
        let update = record("a", "2");
        let in_updates = |name: &str| [packages::UPDATES_DIR, b"/", name.as_bytes()].concat();
        let mut c = FakeConnection::new("a", move |r| match r {
            Request::DpkgStatus => vec![Response::Chunk(status.clone()), Response::ChunkEnd],
            Request::Walk(w) => {
                assert_eq!(w.path, packages::UPDATES_DIR);
                vec![
                    Response::Entries(vec![
                        entry(&in_updates("0002"), FileKind::Regular),
                        entry(&in_updates("0001"), FileKind::Regular),
                        entry(&in_updates("0003"), FileKind::Directory),
                        entry(&in_updates("tmp.i"), FileKind::Regular),
                    ]),
                    Response::WalkEnd,
                ]
            }
            Request::ReadFile(f) if f.path == in_updates("0001") => {
                vec![Response::Chunk(update.clone()), Response::ChunkEnd]
            }
            // Folded into the status database meanwhile.
            Request::ReadFile(f) if f.path == in_updates("0002") => vec![not_found()],
            other => panic!("unexpected request {other:?}"),
        });
        let got: Vec<_> = c
            .dpkg_packages()
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|p| (p.name, p.version))
            .collect();
        assert_eq!(got, [("a".into(), "2".into()), ("b".into(), "1".into())]);

        let reads: Vec<_> = c
            .sent
            .iter()
            .filter_map(|r| match r {
                Request::ReadFile(f) => Some((f.path.clone(), f.max_size)),
                _ => None,
            })
            .collect();
        let limit = 64 << 20;
        assert_eq!(
            reads,
            [(in_updates("0001"), limit), (in_updates("0002"), limit)]
        );
    }
}
