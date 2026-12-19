//! Requests over an open connection.

use std::collections::VecDeque;
use std::time::Instant;

use parity_proto::{
    ALIVE_AFTER, Entry, ErrorKind, FileKind, HashFilesRequest, HashResult, MAX_DPKG_STATUS,
    MAX_READ, ReadFileRequest, Request, Response, SensitivePolicy, WalkRequest,
};

use crate::error::{Result, bail};
use crate::files;
use crate::packages::{self, Package};
use crate::ssh::random_nonce;

// File content, or the error collect mode reported for it.
pub(crate) type FileResult = std::result::Result<Vec<u8>, (ErrorKind, String)>;

#[derive(Debug)]
pub(crate) enum WalkItem {
    Entries(Vec<Entry>),
    Error { path: Vec<u8>, message: String },
}

// More signs of life than the time allows. The clock of this machine stands still while it sleeps, and those that the target sent meanwhile
// arrive at once. It can also be slower than the clock of the target.
const SPARE_SIGNS: u64 = 1000;

// Counts the signs of life in a session. Not the time between two of them: after a pause in the network, several arrive at once.
#[derive(Debug)]
pub(crate) struct SignsOfLife {
    since: Instant,
    count: u64,
}

impl SignsOfLife {
    // `since`: a time before collect mode started.
    pub(crate) fn new(since: Instant) -> Self {
        SignsOfLife { since, count: 0 }
    }

    // Whether collect mode can have sent one more.
    fn count(&mut self, now: Instant) -> bool {
        self.count += 1;
        self.count <= SPARE_SIGNS + (now - self.since).as_secs() / ALIVE_AFTER.as_secs()
    }
}

// The last path of a walk, and whether it came with an error.
#[derive(Default)]
struct Position(Option<(Vec<u8>, bool)>);

impl Position {
    // Goes on to `path` if it comes later in the walk. The error of a directory that cannot be read comes after its entry.
    fn advance(&mut self, path: &[u8], error: bool) -> bool {
        if let Some((last, last_error)) = &self.0
            && files::path_cmp(last, path)
                .then(last_error.cmp(&error))
                .is_ge()
        {
            return false;
        }
        let (last, last_error) = self.0.get_or_insert_default();
        last.clear();
        last.extend_from_slice(path);
        *last_error = error;
        true
    }
}

// A session with collect mode: its connection passes one message at a time, the requests are built on that.
pub(crate) trait Client {
    fn hostname(&self) -> &str;
    fn send(&mut self, r: &Request) -> Result<()>;
    // The next message, also a sign of life.
    fn recv_any(&mut self) -> Result<Response>;
    fn signs_of_life(&mut self) -> &mut SignsOfLife;

    // The next message of an answer that can take long.
    fn recv(&mut self) -> Result<Response> {
        loop {
            match self.recv_any()? {
                Response::Alive if self.signs_of_life().count(Instant::now()) => {}
                Response::Alive => bail!("{} sent too many signs of life", self.hostname()),
                answer => return Ok(answer),
            }
        }
    }

    fn ping(&mut self) -> Result<()> {
        let nonce = random_nonce()?;
        self.send(&Request::Ping { nonce })?;
        match self.recv_any()? {
            Response::Pong { nonce: n } if n == nonce => Ok(()),
            other => bail!(
                "unexpected answer from {} to ping: {}",
                self.hostname(),
                kind(&other)
            ),
        }
    }

    // Asks collect mode to end the session.
    fn end(&mut self) -> Result<()> {
        self.send(&Request::End)?;
        match self.recv_any()? {
            Response::Bye => Ok(()),
            other => bail!(
                "unexpected answer from {} to the end request: {}",
                self.hostname(),
                kind(&other)
            ),
        }
    }

    // Collects chunks until the end marker. `Ok(Err(..))` is an error
    // reported by collect mode for this request.
    fn chunks(&mut self, max: u64) -> Result<FileResult> {
        let mut data = Vec::new();
        loop {
            match self.recv()? {
                Response::Chunk(b) => {
                    // Else a target could answer forever.
                    if b.is_empty() {
                        bail!("{} sent an empty chunk", self.hostname());
                    }
                    if data.len() as u64 + b.len() as u64 > max {
                        bail!("{} sent more data than requested", self.hostname());
                    }
                    data.extend_from_slice(&b);
                }
                Response::ChunkEnd => return Ok(Ok(data)),
                Response::Error { kind, message } => return Ok(Err((kind, message))),
                other => bail!(
                    "unexpected answer from {}: {}",
                    self.hostname(),
                    kind(&other)
                ),
            }
        }
    }

    // `None` if the target has no dpkg database.
    fn dpkg_packages(&mut self) -> Result<Option<Vec<Package>>> {
        self.dpkg_packages_up_to(MAX_DPKG_STATUS)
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
            batch_size: 500,
            ..WalkRequest::default()
        };
        self.walk(req, |item| match item {
            WalkItem::Entries(v) => names.extend(v.into_iter().filter_map(|e| {
                let name = e
                    .path
                    .strip_prefix(packages::UPDATES_DIR)?
                    .strip_prefix(b"/")?;
                (e.kind == FileKind::Regular && packages::is_journal_entry(name)).then_some(e.path)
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
        let max = req.limit();
        self.send(&Request::ReadFile(req))?;
        self.chunks(max)
    }

    // Reads files in the order of `reqs`, each into `sink`, without a round trip for each: requests go out before the answers to
    // earlier ones are read, up to `ahead` bytes of them. These must fit in the pipes to collect mode: it reads no request while it
    // writes an answer, and nobody reads that answer while this side is stuck in a write.
    fn read_files(
        &mut self,
        reqs: impl IntoIterator<Item = ReadFileRequest>,
        ahead: usize,
        mut sink: impl FnMut(FileResult) -> Result<()>,
    ) -> Result<()> {
        let mut reqs = reqs
            .into_iter()
            .map(|r| {
                let limit = r.limit();
                let req = Request::ReadFile(r);
                (limit, req.encode().len(), req)
            })
            .peekable();
        // Limit and size of each request whose answer is not read yet, and the size of all.
        let mut open = VecDeque::new();
        let mut bytes = 0;
        loop {
            // One request may always go out, whatever its size: collect mode is waiting for it.
            while let Some((limit, size, req)) =
                reqs.next_if(|(_, size, _)| bytes == 0 || bytes + size <= ahead)
            {
                self.send(&req)?;
                open.push_back((limit, size));
                bytes += size;
            }
            let Some((limit, size)) = open.pop_front() else {
                return Ok(());
            };
            sink(self.chunks(limit)?)?;
            bytes -= size;
        }
    }

    // Hashes the files of `req`, each into `sink`, in their order.
    fn hash_files(
        &mut self,
        req: HashFilesRequest,
        mut sink: impl FnMut(HashResult) -> Result<()>,
    ) -> Result<()> {
        let mut open = req.paths.len();
        self.send(&Request::HashFiles(req))?;
        while open > 0 {
            match self.recv()? {
                Response::Hashes(v) => {
                    open = match open.checked_sub(v.len()) {
                        Some(n) if !v.is_empty() => n,
                        _ => bail!("{} sent hashes nobody asked for", self.hostname()),
                    };
                    v.into_iter().try_for_each(&mut sink)?;
                }
                Response::Error { message, .. } => {
                    bail!("{}", refused(self.hostname(), &message))
                }
                other => bail!(
                    "unexpected answer from {}: {}",
                    self.hostname(),
                    kind(&other)
                ),
            }
        }
        Ok(())
    }

    // Streams the walk to `sink` batch by batch. Each message has to go on in the order of the walk: the comparison relies on it, and else a
    // target could answer forever.
    fn walk(&mut self, req: WalkRequest, mut sink: impl FnMut(WalkItem)) -> Result<()> {
        self.send(&Request::Walk(req))?;
        let mut position = Position::default();
        loop {
            let (item, in_order) = match self.recv()? {
                Response::Entries(v) if v.is_empty() => {
                    bail!("{} sent an empty batch of entries", self.hostname())
                }
                Response::Entries(v) => {
                    let in_order = v.iter().all(|e| position.advance(&e.path, false));
                    (WalkItem::Entries(v), in_order)
                }
                Response::WalkError { path, message } => {
                    let in_order = position.advance(&path, true);
                    (WalkItem::Error { path, message }, in_order)
                }
                Response::WalkEnd => return Ok(()),
                Response::Error { message, .. } => {
                    bail!("{}", refused(self.hostname(), &message))
                }
                other => bail!(
                    "unexpected answer from {}: {}",
                    self.hostname(),
                    kind(&other)
                ),
            };
            if !in_order {
                bail!("{} sent a walk that is not in order", self.hostname());
            }
            sink(item);
        }
    }
}

fn refused(hostname: &str, message: &str) -> String {
    format!(
        "{hostname} refused the request: {}",
        files::show(message.as_bytes())
    )
}

// What an error shows of an unexpected answer: never its content, which can be megabytes.
fn kind(answer: &Response) -> &'static str {
    match answer {
        Response::Pong { .. } => "Pong",
        Response::Bye => "Bye",
        Response::Chunk(_) => "Chunk",
        Response::ChunkEnd => "ChunkEnd",
        Response::Entries(_) => "Entries",
        Response::WalkError { .. } => "WalkError",
        Response::WalkEnd => "WalkEnd",
        Response::Error { .. } => "Error",
        Response::Hashes(_) => "Hashes",
        Response::Alive => "Alive",
    }
}

// Runs `f` on both connections at once.
pub(crate) fn on_both<C: Send, T: Send>(
    [a, b]: &mut [&mut C; 2],
    f: impl Fn(&mut C) -> Result<T> + Sync,
) -> Result<[T; 2]> {
    let (ra, rb) = std::thread::scope(|s| {
        let h = s.spawn(|| f(a));
        let rb = f(b);
        (h.join().expect("thread panicked"), rb)
    });
    Ok([ra?, rb?])
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::VecDeque;
    use std::time::Instant;

    use parity_proto::{Entry, FileKind, HashState, Request, Response};

    use super::{Client, SignsOfLife};
    use crate::error::{Error, Result};

    pub(crate) fn entry(path: &[u8], kind: FileKind) -> Entry {
        Entry {
            path: path.to_vec(),
            kind,
            mode: 0o644,
            uid: 0,
            gid: 0,
            size: Some(1),
            mtime: Some((1, 0)),
            ctime: Some((1, 0)),
            ino: Some(1),
            link_target: None,
            rdev: None,
            hash: HashState::None,
            sensitive: false,
        }
    }

    type Answer = Box<dyn FnMut(&Request) -> Vec<Response> + Send>;

    // Answers each request with what `answer` returns and keeps the requests.
    pub(crate) struct FakeConnection {
        hostname: String,
        answer: Answer,
        queue: VecDeque<Response>,
        signs: SignsOfLife,
        pub sent: Vec<Request>,
        pub received: usize,
        // `received` at the time of each request in `sent`.
        pub sent_after: Vec<usize>,
    }

    impl FakeConnection {
        pub(crate) fn new(
            hostname: &str,
            answer: impl FnMut(&Request) -> Vec<Response> + Send + 'static,
        ) -> FakeConnection {
            FakeConnection {
                hostname: hostname.to_string(),
                answer: Box::new(answer),
                queue: VecDeque::new(),
                signs: SignsOfLife::new(Instant::now()),
                sent: Vec::new(),
                received: 0,
                sent_after: Vec::new(),
            }
        }
    }

    impl Client for FakeConnection {
        fn hostname(&self) -> &str {
            &self.hostname
        }

        fn send(&mut self, r: &Request) -> Result<()> {
            self.queue.extend((self.answer)(r));
            self.sent.push(r.clone());
            self.sent_after.push(self.received);
            Ok(())
        }

        fn recv_any(&mut self) -> Result<Response> {
            self.received += 1;
            self.queue
                .pop_front()
                .ok_or_else(|| Error("the fake has no answer left".into()))
        }

        fn signs_of_life(&mut self) -> &mut SignsOfLife {
            &mut self.signs
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeConnection, entry};
    use super::*;
    use std::time::Duration;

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

    // Three answers in two batches.
    fn hashes() -> [HashResult; 3] {
        let state = entry(b"/f", FileKind::Regular).state().unwrap();
        let gone = (ErrorKind::NotFound, "gone".to_string());
        [Ok(([1; 16], state)), Err(gone), Ok(([2; 16], state))]
    }

    fn batches() -> Vec<Response> {
        let [a, b, c] = hashes();
        vec![
            Response::Hashes(vec![a, b]),
            Response::Hashes(vec![c]),
            Response::Bye,
        ]
    }

    #[test]
    fn a_sign_of_life_is_no_answer() {
        let mut c = FakeConnection::new("a", |r| match r {
            Request::ReadFile(_) => vec![
                Response::Alive,
                Response::Alive,
                Response::Chunk(b"ab".to_vec()),
                Response::Alive,
                Response::ChunkEnd,
            ],
            Request::Walk(_) => vec![
                Response::Alive,
                Response::Entries(vec![entry(b"/f", FileKind::Regular)]),
                Response::Alive,
                Response::WalkEnd,
            ],
            _ => vec![],
        });
        assert_eq!(c.read_file(read(4)).unwrap().unwrap(), b"ab");
        let mut items = 0;
        c.walk(WalkRequest::default(), |_| items += 1).unwrap();
        assert_eq!(items, 1);
    }

    // Else a target could answer forever: it sends each of these again and again.
    #[test]
    fn answers_that_never_end_are_refused() {
        let endless = |answer: Response, request: &dyn Fn(&mut FakeConnection) -> Result<()>| {
            let mut c = FakeConnection::new("a", move |_| vec![answer.clone(); 100_000]);
            request(&mut c).map_err(|e| e.0)
        };
        let walk = |c: &mut FakeConnection| c.walk(WalkRequest::default(), |_| {});
        let read_file = |c: &mut FakeConnection| c.read_file(read(4)).map(|_| ());
        let packages = |c: &mut FakeConnection| c.dpkg_packages().map(|_| ());
        let hash = |c: &mut FakeConnection| {
            let req = HashFilesRequest {
                paths: vec![b"/f".to_vec()],
                max_size: 4,
                sensitive: SensitivePolicy::default(),
            };
            c.hash_files(req, |_| Ok(()))
        };

        let alive = Err("a sent too many signs of life".to_string());
        assert_eq!(endless(Response::Alive, &walk), alive);
        assert_eq!(endless(Response::Alive, &read_file), alive);
        assert_eq!(endless(Response::Alive, &packages), alive);
        assert_eq!(endless(Response::Alive, &hash), alive);

        let chunk = Err("a sent an empty chunk".to_string());
        assert_eq!(endless(Response::Chunk(vec![]), &read_file), chunk);
        assert_eq!(endless(Response::Chunk(vec![]), &packages), chunk);

        let batch = Err("a sent an empty batch of entries".to_string());
        assert_eq!(endless(Response::Entries(vec![]), &walk), batch);

        let order = Err("a sent a walk that is not in order".to_string());
        let same_entry = Response::Entries(vec![entry(b"/f", FileKind::Regular)]);
        assert_eq!(endless(same_entry, &walk), order);
        let same_error = Response::WalkError {
            path: b"/f".to_vec(),
            message: "denied".into(),
        };
        assert_eq!(endless(same_error, &walk), order);
    }

    #[test]
    fn a_walk_comes_in_order() {
        let entries = |paths: &[&str]| {
            let entry = |p: &&str| entry(p.as_bytes(), FileKind::Directory);
            Response::Entries(paths.iter().map(entry).collect())
        };
        let error = |path: &str| Response::WalkError {
            path: path.into(),
            message: "denied".into(),
        };
        // How many messages reach the sink, and whether the walk ends well.
        let walk = |answers: &[Response]| {
            let mut answers = answers.to_vec();
            answers.push(Response::WalkEnd);
            let mut c = FakeConnection::new("a", move |_| answers.clone());
            let mut items = 0;
            let r = c.walk(WalkRequest::default(), |_| items += 1);
            (items, r.is_ok())
        };

        // By component: `/a/b` comes before `/a.b`, although `.` is the smaller byte.
        let all = ["/", "/a", "/a/b", "/a.b", "/b"];
        assert_eq!(walk(&[entries(&all)]), (1, true));
        assert_eq!(walk(&all.map(|p| entries(&[p]))), (5, true));
        assert_eq!(walk(&all.map(error)), (5, true));
        // A directory that cannot be read: its error comes after its entry.
        let unreadable = [entries(&["/", "/a"]), error("/a"), entries(&["/b"])];
        assert_eq!(walk(&unreadable), (3, true));

        assert_eq!(walk(&[entries(&["/a", "/a"])]), (0, false));
        assert_eq!(walk(&[entries(&["/b", "/a"])]), (0, false));
        assert_eq!(walk(&[entries(&["/b"]), entries(&["/a"])]), (1, false));
        assert_eq!(walk(&[entries(&["/a", "/b"]), error("/a")]), (1, false));
        assert_eq!(walk(&[error("/a"), entries(&["/a"])]), (1, false));
        assert_eq!(walk(&[error("/b"), entries(&["/a"])]), (1, false));
        // Compared with the last path of the batch before, not with its first.
        assert_eq!(
            walk(&[entries(&["/a", "/c"]), entries(&["/b"])]),
            (1, false)
        );
    }

    #[test]
    fn signs_of_life_up_to_what_the_time_allows() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut signs = SignsOfLife::new(start);
        // Many can arrive at once, for example after this machine slept.
        for _ in 0..1000 {
            assert!(signs.count(start));
        }
        assert!(!signs.count(after(9)));
        // The refused one counts too.
        assert!(signs.count(after(20)));
        assert!(!signs.count(after(29)));
        // A target that is busy for a day and sends nothing else.
        let mut signs = SignsOfLife::new(start);
        for n in 1..=8640 {
            assert!(signs.count(after(n * 10)));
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
        assert_eq!(e.0, "unexpected answer from a to ping: Pong");
    }

    #[test]
    fn end_wants_only_a_bye() {
        let end = |answers: Vec<Response>| {
            let mut c = FakeConnection::new("a", move |r| match r {
                Request::End => answers.clone(),
                other => panic!("unexpected request {other:?}"),
            });
            c.end().map_err(|e| e.0)
        };
        assert_eq!(end(vec![Response::Bye]), Ok(()));
        // Else a target could answer forever.
        assert_eq!(
            end(vec![Response::Alive, Response::Bye]),
            Err("unexpected answer from a to the end request: Alive".into())
        );
    }

    #[test]
    fn unexpected_answers_show_their_kind_only() {
        let text = || "content".to_string();
        let entries = || Response::Entries(vec![entry(b"/content", FileKind::Regular)]);
        let walk_error = Response::WalkError {
            path: b"/content".to_vec(),
            message: text(),
        };
        let error = Response::Error {
            kind: ErrorKind::Io,
            message: text(),
        };
        for (answer, kind) in [
            (Response::Bye, "Bye"),
            (Response::Chunk(text().into()), "Chunk"),
            (Response::ChunkEnd, "ChunkEnd"),
            (entries(), "Entries"),
            (walk_error, "WalkError"),
            (Response::WalkEnd, "WalkEnd"),
            (error, "Error"),
            (Response::Hashes(vec![]), "Hashes"),
            (Response::Alive, "Alive"),
        ] {
            let mut c = FakeConnection::new("a", move |_| vec![answer.clone()]);
            let e = c.ping().unwrap_err();
            assert_eq!(e.0, format!("unexpected answer from a to ping: {kind}"));
        }

        let mut c = FakeConnection::new("a", move |_| vec![entries()]);
        let e = c.read_file(read(4)).unwrap_err();
        assert_eq!(e.0, "unexpected answer from a: Entries");

        let mut c = FakeConnection::new("a", move |_| vec![Response::Chunk(text().into())]);
        let e = c.walk(WalkRequest::default(), |_| {}).unwrap_err();
        assert_eq!(e.0, "unexpected answer from a: Chunk");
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
    fn read_files_sends_requests_ahead() {
        let size = Request::ReadFile(read(4)).encode().len();
        // How many messages came before each of 4 requests, with 2 messages per answer.
        let sent_after = |ahead| {
            let mut c = FakeConnection::new("a", |_| {
                vec![Response::Chunk(b"ab".to_vec()), Response::ChunkEnd]
            });
            let mut files = Vec::new();
            c.read_files(vec![read(4); 4], ahead, |f| {
                files.push(f.unwrap());
                Ok(())
            })
            .unwrap();
            assert_eq!(files, vec![b"ab"; 4]);
            c.sent_after
        };
        assert_eq!(sent_after(2 * size), [0, 0, 2, 4]);
        assert_eq!(sent_after(3 * size), [0, 0, 0, 2]);
        // Larger than what may go ahead: one after the other.
        assert_eq!(sent_after(2 * size - 1), [0, 2, 4, 6]);
        assert_eq!(sent_after(0), [0, 2, 4, 6]);
    }

    #[test]
    fn read_files_keeps_answers_and_limits_in_step() {
        let reqs = [read(1), read(4), read(2)];
        let answers = |sizes: [usize; 2]| {
            let mut sizes = sizes.into_iter();
            FakeConnection::new("a", move |_| match sizes.next() {
                Some(n) => vec![Response::Chunk(vec![0; n]), Response::ChunkEnd],
                None => vec![not_found()],
            })
        };
        let mut got = Vec::new();
        answers([1, 4])
            .read_files(reqs.clone(), 1 << 10, |f| {
                got.push(f.map(|d| d.len()));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            got,
            [Ok(1), Ok(4), Err((ErrorKind::NotFound, "gone".into()))]
        );
        let e = answers([1, 5]).read_files(reqs, 1 << 10, |_| Ok(()));
        assert_eq!(e.unwrap_err().0, "a sent more data than requested");
    }

    #[test]
    fn read_files_ends_when_the_sink_refuses() {
        let mut c = FakeConnection::new("a", |_| vec![Response::ChunkEnd]);
        let e = c.read_files(vec![read(4); 3], 1 << 10, |_| bail!("enough"));
        assert_eq!(e.unwrap_err().0, "enough");
        assert_eq!(c.received, 1);
    }

    #[test]
    fn hash_files_takes_one_answer_for_each_path() {
        let req = |files| HashFilesRequest {
            paths: vec![b"/f".to_vec(); files],
            max_size: 4,
            sensitive: SensitivePolicy::default(),
        };
        let hashed = |files, answers: Vec<Response>| {
            let mut c = FakeConnection::new("a", move |_| answers.clone());
            let mut got = Vec::new();
            let r = c.hash_files(req(files), |h| {
                got.push(h);
                Ok(())
            });
            (r.map_err(|e| e.0), got, c.received)
        };
        assert_eq!(hashed(3, batches()), (Ok(()), hashes().to_vec(), 2));
        assert_eq!(hashed(0, batches()), (Ok(()), vec![], 0));

        let (r, got, _) = hashed(4, batches());
        assert_eq!(r, Err("unexpected answer from a: Bye".into()));
        assert_eq!(got, hashes());
        let unasked = || Err("a sent hashes nobody asked for".to_string());
        let (r, got, _) = hashed(1, batches());
        assert_eq!((r, got), (unasked(), vec![]));
        // Else a target could answer forever.
        let (r, ..) = hashed(1, vec![Response::Hashes(vec![])]);
        assert_eq!(r, unasked());

        let (r, ..) = hashed(1, vec![not_found()]);
        assert_eq!(r, Err("a refused the request: gone".into()));

        let mut c = FakeConnection::new("a", |_| batches());
        let mut taken = 0;
        let e = c.hash_files(req(3), |_| {
            taken += 1;
            bail!("enough")
        });
        assert_eq!(e.unwrap_err().0, "enough");
        assert_eq!((taken, c.received), (1, 1));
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
                assert_eq!((&w.path[..], w.batch_size), (packages::UPDATES_DIR, 500));
                vec![
                    Response::Entries(vec![
                        entry(&in_updates("0001"), FileKind::Regular),
                        entry(&in_updates("0002"), FileKind::Regular),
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
