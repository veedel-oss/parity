//! Requests over an open connection.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::Instant;

use parity_proto::{
    ALIVE_AFTER, Entry, ErrorKind, HashFilesRequest, HashResult, ReadFileRequest, Request,
    Response, WalkRequest,
};

use crate::error::{Error, Result, bail};
use crate::files;
use crate::ssh::random_nonce;

// File content, or the error collect mode reported for it.
pub(crate) type FileResult = std::result::Result<Vec<u8>, (ErrorKind, String)>;

#[derive(Debug)]
pub(crate) enum WalkItem {
    Entries(Vec<Entry>),
    Error { path: Vec<u8>, message: String },
}

// More signs of life than the time allows: docs/protocol.md, Session.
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

// How far a walk has come.
struct Position {
    start: Vec<u8>,
    // The last path, and whether it came with an error.
    last: Option<(Vec<u8>, bool)>,
}

impl Position {
    fn new(start: &[u8]) -> Self {
        Position {
            start: start.to_vec(),
            last: None,
        }
    }

    // Goes on to `path` if the walk can come there next.
    fn advance(&mut self, path: &[u8], error: bool) -> bool {
        let next = match &self.last {
            None => path == self.start,
            // The error of a directory that cannot be read comes after its entry.
            Some((last, last_error)) if last == path => error && !last_error,
            Some((last, _)) => follows(last, path, &self.start),
        };
        let (last, last_error) = self.last.get_or_insert_default();
        last.clear();
        last.extend_from_slice(path);
        *last_error = error;
        next
    }
}

// Whether a walk from `start` can come from `last` to `path`: to a name in `last` or in a directory above it. So each directory comes before
// what is below it, and the report cannot take far more memory than the messages (`files::add_parents`).
fn follows(last: &[u8], path: &[u8], start: &[u8]) -> bool {
    let Some(slash) = path.iter().rposition(|&c| c == b'/') else {
        return false;
    };
    // Without the slash after it, so `/` is empty here.
    let (parent, name) = (&path[..slash], &path[slash + 1..]);
    parent != b"/"
        && name != b"."
        && name != b".."
        && !name.contains(&0)
        && files::is_within(path, start)
        && files::is_within(last, parent)
        && files::path_cmp(last, path).is_lt()
}

// Whether FRAME, the answer to the end request, is a `Bye`. Any other is one too many: contents carry no path, so the ones before can belong to
// other files than the CLI took them for.
pub(crate) fn only_bye(hostname: &str, frame: &[u8]) -> Result<()> {
    match decode(hostname, frame)? {
        Response::Bye => Ok(()),
        other => bail!(
            "unexpected answer from {hostname} to the end request: {}",
            kind(&other)
        ),
    }
}

pub(crate) fn decode(hostname: &str, frame: &[u8]) -> Result<Response> {
    Response::decode(frame).map_err(|e| Error(format!("invalid answer from {hostname}: {e}")))
}

// A session with collect mode: its connection passes one message at a time, the requests are built on that.
pub(crate) trait Client: Stop {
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

    // Reads files in the order of `reqs`, each into `sink`, without a round trip for each: requests go out before the answers to
    // earlier ones are read, up to `ahead` bytes of them. These must fit in the pipes to collect mode: it reads no request while it
    // writes an answer, and nobody reads that answer while this side is stuck in a write.
    fn read_files(
        &mut self,
        reqs: impl IntoIterator<Item = ReadFileRequest>,
        ahead: usize,
        mut sink: impl FnMut(FileResult),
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
            sink(self.chunks(limit)?);
            bytes -= size;
        }
    }

    // Hashes the files of `req`, each into `sink`, in their order.
    fn hash_files(
        &mut self,
        req: HashFilesRequest,
        mut sink: impl FnMut(HashResult),
    ) -> Result<()> {
        let mut open = req.paths.len();
        self.send(&Request::HashFiles(req))?;
        while open > 0 {
            match self.recv()? {
                Response::Hashes(v) if v.is_empty() => {
                    bail!("{} sent an empty batch of hashes", self.hostname())
                }
                Response::Hashes(v) => {
                    open = match open.checked_sub(v.len()) {
                        Some(n) => n,
                        None => bail!("{} sent hashes nobody asked for", self.hostname()),
                    };
                    v.into_iter().for_each(&mut sink);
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

    // Streams the walk to `sink` batch by batch. Each message has to go on in the order of the walk: the comparison relies on it, and
    // else a target could answer forever.
    fn walk(&mut self, req: WalkRequest, mut sink: impl FnMut(WalkItem)) -> Result<()> {
        let mut position = Position::new(&req.path);
        self.send(&Request::Walk(req))?;
        loop {
            let item = match self.recv()? {
                Response::Entries(v) if v.is_empty() => {
                    bail!("{} sent an empty batch of entries", self.hostname())
                }
                Response::Entries(v) => {
                    if let Some(e) = v.iter().find(|e| !position.advance(&e.path, false)) {
                        bail!("{}", not_in_order(self.hostname(), &e.path));
                    }
                    WalkItem::Entries(v)
                }
                Response::WalkError { path, message } => {
                    if !position.advance(&path, true) {
                        bail!("{}", not_in_order(self.hostname(), &path));
                    }
                    WalkItem::Error { path, message }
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
            sink(item);
        }
    }
}

fn not_in_order(hostname: &str, path: &[u8]) -> String {
    format!(
        "{hostname} sent a walk that is not in order, at {}",
        files::show(path)
    )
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

// A connection that another thread can end.
pub(crate) trait Stop {
    // Ends it, so that whatever waits for the target fails.
    fn stopper(&self) -> Box<dyn FnOnce() + Send>;
}

// Runs `f` on both connections at once, each with its one of `args`. The first error ends the other connection, as the run cannot succeed any
// more, and is the one returned.
pub(crate) fn on_both<C: Stop + Send, A: Send, T: Send>(
    [a, b]: [&mut C; 2],
    [arg_a, arg_b]: [A; 2],
    f: impl Fn(&mut C, A) -> Result<T> + Sync,
) -> Result<[T; 2]> {
    let (stop_a, stop_b) = (a.stopper(), b.stopper());
    let first = OnceLock::new();
    let run = |c: &mut C, arg: A, stop_other: Box<dyn FnOnce() + Send>| {
        f(c, arg)
            .map_err(|e| {
                if first.set(e).is_ok() {
                    stop_other();
                }
            })
            .ok()
    };
    let got = std::thread::scope(|s| {
        let h = s.spawn(|| run(a, arg_a, stop_b));
        let got_b = run(b, arg_b, stop_a);
        (h.join().expect("thread panicked"), got_b)
    });
    match (got, first.into_inner()) {
        ((Some(a), Some(b)), None) => Ok([a, b]),
        (_, e) => Err(e.expect("one of them failed")),
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::VecDeque;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::{Duration, Instant};

    use parity_proto::{Entry, FileKind, HashState, Request, Response};

    use super::{Client, SignsOfLife, Stop};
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
        // Without an answer it waits until it is stopped, like a slow target.
        pub slow: bool,
        stop: (Sender<()>, Receiver<()>),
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
                slow: false,
                stop: channel(),
            }
        }
    }

    impl Stop for FakeConnection {
        fn stopper(&self) -> Box<dyn FnOnce() + Send> {
            let stop = self.stop.0.clone();
            Box::new(move || stop.send(()).unwrap())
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
            if self.slow && self.queue.is_empty() {
                let stopped = self.stop.1.recv_timeout(Duration::from_secs(10));
                stopped.expect("nobody stopped the slow target");
                return Err(Error(format!("{} was stopped", self.hostname)));
            }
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
    use std::time::Duration;

    use parity_proto::{FileKind, MAX_READ, SensitivePolicy};

    use super::fake::{FakeConnection, entry};
    use super::*;

    fn read(max_size: u64) -> ReadFileRequest {
        ReadFileRequest {
            path: b"/f".to_vec(),
            max_size,
            sensitive: SensitivePolicy::default(),
        }
    }

    // One file.
    fn read_file(c: &mut FakeConnection, max_size: u64) -> Result<FileResult> {
        let mut result = None;
        c.read_files([read(max_size)], 0, |r| result = Some(r))?;
        Ok(result.expect("one answer"))
    }

    fn not_found() -> Response {
        Response::Error {
            kind: ErrorKind::NotFound,
            message: "gone".into(),
        }
    }

    fn walk_from(start: &str) -> WalkRequest {
        WalkRequest {
            path: start.into(),
            ..WalkRequest::default()
        }
    }

    fn entries(paths: &[&str]) -> Response {
        let entry = |p: &&str| entry(p.as_bytes(), FileKind::Directory);
        Response::Entries(paths.iter().map(entry).collect())
    }

    fn walk_error(path: &str) -> Response {
        Response::WalkError {
            path: path.into(),
            message: "denied".into(),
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
                entries(&["/"]),
                Response::Alive,
                Response::WalkEnd,
            ],
            _ => vec![],
        });
        assert_eq!(read_file(&mut c, 4).unwrap().unwrap(), b"ab");
        let mut items = 0;
        c.walk(walk_from("/"), |_| items += 1).unwrap();
        assert_eq!(items, 1);
    }

    // Else a target could answer forever: it sends each of these again and again.
    #[test]
    fn answers_that_never_end_are_refused() {
        let endless = |answer: Response, request: &dyn Fn(&mut FakeConnection) -> Result<()>| {
            let mut c = FakeConnection::new("a", move |_| vec![answer.clone(); 100_000]);
            request(&mut c).map_err(|e| e.0)
        };
        let walk = |c: &mut FakeConnection| c.walk(walk_from("/"), |_| {});
        let file = |c: &mut FakeConnection| read_file(c, 4).map(|_| ());
        let hash = |c: &mut FakeConnection| {
            let req = HashFilesRequest {
                paths: vec![b"/f".to_vec()],
                max_size: 4,
                sensitive: SensitivePolicy::default(),
            };
            c.hash_files(req, |_| {})
        };

        let alive = Err("a sent too many signs of life".to_string());
        assert_eq!(endless(Response::Alive, &walk), alive);
        assert_eq!(endless(Response::Alive, &file), alive);
        assert_eq!(endless(Response::Alive, &hash), alive);

        let chunk = Err("a sent an empty chunk".to_string());
        assert_eq!(endless(Response::Chunk(vec![]), &file), chunk);

        let batch = Err("a sent an empty batch of entries".to_string());
        assert_eq!(endless(Response::Entries(vec![]), &walk), batch);

        let hashes = Err("a sent an empty batch of hashes".to_string());
        assert_eq!(endless(Response::Hashes(vec![]), &hash), hashes);

        let order = Err("a sent a walk that is not in order, at /".to_string());
        assert_eq!(endless(entries(&["/"]), &walk), order);
        assert_eq!(endless(walk_error("/"), &walk), order);
    }

    #[test]
    fn a_walk_comes_in_order() {
        // How many messages reach the sink, and the path that ends the walk.
        let walk = |start: &str, answers: &[Response]| {
            let mut answers = answers.to_vec();
            answers.push(Response::WalkEnd);
            let mut c = FakeConnection::new("a", move |_| answers.clone());
            let mut items = 0;
            let r = c.walk(walk_from(start), |_| items += 1);
            let refused = "a sent a walk that is not in order, at ";
            let path = r
                .err()
                .map(|e| e.0.strip_prefix(refused).unwrap().to_string());
            (items, path)
        };
        let refused = |items, path: &str| (items, Some(path.to_string()));

        // By component: `/a/b` comes before `/a.b`, although `.` is the smaller byte.
        let all = ["/", "/a", "/a/b", "/a.b", "/b"];
        assert_eq!(walk("/", &[entries(&all)]), (1, None));
        assert_eq!(walk("/", &all.map(|p| entries(&[p]))), (5, None));
        assert_eq!(walk("/", &all.map(walk_error)), (5, None));
        // A directory that cannot be read: its error comes after its entry.
        let unreadable = [entries(&["/", "/a"]), walk_error("/a"), entries(&["/b"])];
        assert_eq!(walk("/", &unreadable), (3, None));
        // A start that is missing, or that cannot be opened.
        assert_eq!(walk("/v/x", &[]), (0, None));
        assert_eq!(walk("/v/x", &[walk_error("/v/x")]), (1, None));
        // Back up over several directories at once.
        let up = ["/v/x", "/v/x/1", "/v/x/1/2", "/v/x/1/2/3", "/v/x/4"];
        assert_eq!(walk("/v/x", &[entries(&up)]), (1, None));

        for (paths, path) in [
            (&["/", "/a", "/a"][..], "/a"),
            (&["/", "/b", "/a"], "/a"),
            (&["/", "/a", "/a/b", "/a"], "/a"),
            // Without the directory above it.
            (&["/", "/a/b"], "/a/b"),
            (&["/", "/a", "/b/c"], "/b/c"),
            (&["/", "/a", "/a/b/c"], "/a/b/c"),
            // Not at the start.
            (&["/a"], "/a"),
            (&[""], ""),
            // Not normalised.
            (&["/", "a"], "a"),
            (&["/", "//a"], "//a"),
            (&["/", "/a", "/a//b"], "/a//b"),
            (&["/", "/a/"], "/a/"),
            (&["/", "/a", "/a/"], "/a/"),
            (&["/", "/."], "/."),
            (&["/", "/a", "/a/.."], "/a/.."),
            (&["/", "/a\0"], r#""/a\000""#),
        ] {
            assert_eq!(walk("/", &[entries(paths)]), refused(0, path), "{paths:?}");
        }
        for (paths, path) in [
            (&["/"][..], "/"),
            (&["/v"], "/v"),
            (&["/v/x/1"], "/v/x/1"),
            (&["/v/x", "/v/y"], "/v/y"),
            (&["/v/x", "/v/x.d"], "/v/x.d"),
            (&["/v/x", "/w"], "/w"),
        ] {
            let got = walk("/v/x", &[entries(paths)]);
            assert_eq!(got, refused(0, path), "{paths:?}");
        }

        let root = || entries(&["/"]);
        // Compared with the last path of the batch before, not with its first.
        let batches = [entries(&["/", "/a", "/c"]), entries(&["/b"])];
        assert_eq!(walk("/", &batches), refused(1, "/b"));
        let error_again = [root(), walk_error("/a"), walk_error("/a")];
        assert_eq!(walk("/", &error_again), refused(2, "/a"));
        let error_too_late = [entries(&["/", "/a", "/b"]), walk_error("/a")];
        assert_eq!(walk("/", &error_too_late), refused(1, "/a"));
        let entry_after_error = [root(), walk_error("/a"), entries(&["/a"])];
        assert_eq!(walk("/", &entry_after_error), refused(2, "/a"));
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
        let end = |frame: &[u8]| only_bye("a", frame).map_err(|e| e.0);
        assert_eq!(end(&Response::Bye.encode()), Ok(()));
        for (answer, kind) in [
            // Else a target could answer forever.
            (Response::Alive, "Alive"),
            (Response::ChunkEnd, "ChunkEnd"),
        ] {
            assert_eq!(
                end(&answer.encode()),
                Err(format!(
                    "unexpected answer from a to the end request: {kind}"
                ))
            );
        }
        assert_eq!(
            end(&[]),
            Err("invalid answer from a: message is incomplete".into())
        );
    }

    #[test]
    fn unexpected_answers_show_their_kind_only() {
        let text = || "content".to_string();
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
            (entries(&["/content"]), "Entries"),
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

        let mut c = FakeConnection::new("a", |_| vec![entries(&["/content"])]);
        let e = read_file(&mut c, 4).unwrap_err();
        assert_eq!(e.0, "unexpected answer from a: Entries");

        let mut c = FakeConnection::new("a", move |_| vec![Response::Chunk(text().into())]);
        let e = c.walk(walk_from("/"), |_| {}).unwrap_err();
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
        assert_eq!(read_file(&mut c, 4).unwrap().unwrap(), b"abcd");

        let mut c = FakeConnection::new("a", |_| vec![Response::Chunk(b"abcde".to_vec())]);
        let e = read_file(&mut c, 4).unwrap_err();
        assert_eq!(e.0, "a sent more data than requested");

        let mut c = FakeConnection::new("a", |_| vec![not_found()]);
        let e = read_file(&mut c, 4).unwrap().unwrap_err();
        assert_eq!(e, (ErrorKind::NotFound, "gone".to_string()));
    }

    #[test]
    fn read_file_never_takes_more_than_collect_mode_sends() {
        let over = usize::try_from(MAX_READ).unwrap() + 1;
        let mut c = FakeConnection::new("a", move |_| {
            vec![Response::Chunk(vec![0; over]), Response::ChunkEnd]
        });
        let e = read_file(&mut c, u64::MAX).unwrap_err();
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
            })
            .unwrap();
        assert_eq!(
            got,
            [Ok(1), Ok(4), Err((ErrorKind::NotFound, "gone".into()))]
        );
        let e = answers([1, 5]).read_files(reqs, 1 << 10, |_| {});
        assert_eq!(e.unwrap_err().0, "a sent more data than requested");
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
            let r = c.hash_files(req(files), |h| got.push(h));
            (r.map_err(|e| e.0), got, c.received)
        };
        assert_eq!(hashed(3, batches()), (Ok(()), hashes().to_vec(), 2));
        assert_eq!(hashed(0, batches()), (Ok(()), vec![], 0));

        let (r, got, _) = hashed(4, batches());
        assert_eq!(r, Err("unexpected answer from a: Bye".into()));
        assert_eq!(got, hashes());
        let (r, got, _) = hashed(1, batches());
        assert_eq!(r, Err("a sent hashes nobody asked for".into()));
        assert_eq!(got, vec![]);

        let (r, ..) = hashed(1, vec![not_found()]);
        assert_eq!(r, Err("a refused the request: gone".into()));
    }

    #[test]
    fn the_first_error_stops_the_other_target() {
        let new = |name| FakeConnection::new(name, |_| vec![]);
        for failing in ["a", "b"] {
            let (mut a, mut b) = (new("a"), new("b"));
            (a.slow, b.slow) = (failing == "b", failing == "a");
            // The slow one fails too, as it is stopped.
            let e = on_both([&mut a, &mut b], [1, 2], |c, n: i32| {
                c.recv_any().map_err(|e| Error(format!("{n}: {}", e.0)))
            });
            let n = if failing == "a" { 1 } else { 2 };
            assert_eq!(
                e.unwrap_err().0,
                format!("{n}: the fake has no answer left")
            );
        }
        let names = on_both([&mut new("a"), &mut new("b")], [1, 2], |c, n| {
            Ok(format!("{}{n}", c.hostname()))
        });
        assert_eq!(names.unwrap(), ["a1", "b2"]);
    }

    #[test]
    fn walk_streams_until_the_end() {
        let mut c = FakeConnection::new("a", |_| {
            vec![entries(&["/", "/x"]), walk_error("/y"), Response::WalkEnd]
        });
        let mut got = Vec::new();
        c.walk(walk_from("/"), |item| {
            got.push(match item {
                WalkItem::Entries(v) => format!("{} entries", v.len()),
                WalkItem::Error { path, message } => {
                    format!("{}: {message}", files::show(&path))
                }
            });
        })
        .unwrap();
        assert_eq!(got, ["2 entries", "/y: denied"]);

        let mut c = FakeConnection::new("a", |_| vec![not_found()]);
        let e = c.walk(walk_from("/"), |_| {}).unwrap_err();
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
        let e = c.walk(walk_from("/"), |_| {}).unwrap_err();
        assert_eq!(e.0, format!("a refused the request: {quoted}"));
    }
}
