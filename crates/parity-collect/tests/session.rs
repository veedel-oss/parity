//! Collect mode over byte streams. The root check is bypassed by calling the
//! session directly; everything else is the real code path.

use std::cell::Cell;
use std::io::{self, Cursor, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parity_collect::session::{self, Config, End};
use parity_proto::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        // Cargo's directory for integration tests, not TMPDIR from the
        // environment.
        let p = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("parity-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        // Canonical, so no symlink (for example /tmp on some systems) is in
        // the path.
        TempDir(p.canonicalize().unwrap())
    }
    // The fixture itself for an empty `rel`, without a `/` at the end.
    fn path(&self, rel: &str) -> PathBuf {
        if rel.is_empty() {
            self.0.clone()
        } else {
            self.0.join(rel)
        }
    }
    // A pattern for `rel` below the fixture, whose own path is escaped: a `*`, `?`, `[`, `\` or space in it is literal.
    fn pattern(&self, rel: &str) -> Vec<u8> {
        let mut p = escape(&self.bytes(""));
        p.push(b'/');
        p.extend_from_slice(rel.as_bytes());
        p
    }
    // `pattern`, lifted with a `!`.
    fn negated(&self, rel: &str) -> Vec<u8> {
        [b"!".as_slice(), &self.pattern(rel)].concat()
    }
    fn bytes(&self, rel: &str) -> Vec<u8> {
        use std::os::unix::ffi::OsStringExt;
        self.path(rel).into_os_string().into_vec()
    }
}

fn escape(p: &[u8]) -> Vec<u8> {
    let mut escaped = Vec::new();
    for &b in p {
        if b"*?[\\ ".contains(&b) {
            escaped.push(b'\\');
        }
        escaped.push(b);
    }
    escaped
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn frames(hello: Option<Hello>, reqs: &[Request]) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(h) = hello {
        write_frame(&mut buf, &h.encode()).unwrap();
    }
    for r in reqs {
        write_frame(&mut buf, &r.encode()).unwrap();
    }
    buf
}

fn hello() -> Hello {
    Hello::new(env!("CARGO_PKG_VERSION"))
}

// No built-in sensitive patterns, and a dpkg database and a start of the scan for hard links that do not exist: nothing outside the
// fixtures is read. Tests of these set their own.
fn config() -> Config {
    Config {
        dpkg_status: b"/nonexistent/parity-test/dpkg-status".to_vec(),
        sensitive: Vec::new(),
        scan_root: b"/nonexistent/parity-test/scan-root".to_vec(),
        output_closed: || false,
        now: || CLOCK.get(),
    }
}

// Stands still, except in `ticking` and `always_due`. A session runs in the thread of its test, so each test has its own.
thread_local!(static CLOCK: Cell<Instant> = Cell::new(Instant::now()));

// The clock goes on by 5 seconds with every check for the end of the session, and only then.
fn ticking(config: Config) -> Config {
    Config {
        output_closed: || {
            CLOCK.set(CLOCK.get() + Duration::from_secs(5));
            false
        },
        ..config
    }
}

// A sign of life is due every time collect mode looks at the clock.
fn always_due(config: Config) -> Config {
    Config {
        now: || {
            CLOCK.set(CLOCK.get() + Duration::from_secs(60));
            CLOCK.get()
        },
        ..config
    }
}

// The scan for hard links starts at the fixture.
fn scanning(t: &TempDir) -> Config {
    Config {
        scan_root: t.bytes(""),
        ..config()
    }
}

// Runs a session and returns its result, the collect hello and the responses.
fn session(reqs: &[Request]) -> (Result<End, String>, Hello, Vec<Response>) {
    session_in(&config(), reqs)
}

fn session_in(config: &Config, reqs: &[Request]) -> (Result<End, String>, Hello, Vec<Response>) {
    run(config, &mut Cursor::new(frames(Some(hello()), reqs)))
}

// As `session_in`, for an input that is not a list of requests.
fn run(config: &Config, input: &mut dyn io::Read) -> (Result<End, String>, Hello, Vec<Response>) {
    let mut output = Vec::new();
    let r = session::run(input, &mut output, config);
    let mut out = &output[..];
    let h = Hello::decode(&read_frame(&mut out, MAX_FRAME).unwrap().unwrap()).unwrap();
    let mut resp = Vec::new();
    while let Some(f) = read_frame(&mut out, MAX_FRAME).unwrap() {
        resp.push(Response::decode(&f).unwrap());
    }
    (r, h, resp)
}

#[test]
fn ping_and_end() {
    let (r, h, resp) = session(&[
        Request::Ping { nonce: 7 },
        Request::End,
        Request::Ping { nonce: 8 },
    ]);
    assert_eq!(r, Ok(End::Request));
    assert_eq!(h, hello());
    assert_eq!(resp, vec![Response::Pong { nonce: 7 }, Response::Bye]);
}

#[test]
fn end_of_input_ends_session() {
    let (r, _, resp) = session(&[Request::Ping { nonce: 1 }]);
    assert_eq!(r, Ok(End::Eof));
    assert_eq!(resp, vec![Response::Pong { nonce: 1 }]);
    let (r, _, resp) = run(&config(), &mut Cursor::new(frames(None, &[])));
    assert_eq!(r, Ok(End::Eof));
    assert_eq!(resp, Vec::<Response>::new());
}

#[test]
fn version_mismatch() {
    let h = |major, minor| Hello {
        protocol: Protocol { major, minor },
        version: "9.9.9".into(),
    };
    for (major, minor) in [
        (PROTOCOL.major + 1, 0),
        (PROTOCOL.major - 1, PROTOCOL.minor),
        (PROTOCOL.major, PROTOCOL.minor + 1),
    ] {
        let input = frames(Some(h(major, minor)), &[Request::Ping { nonce: 1 }]);
        let (r, _, resp) = run(&config(), &mut Cursor::new(input));
        assert_eq!(
            r.unwrap_err(),
            format!(
                "parity 9.9.9 needs protocol {major}.{minor}, this parity-collect {} speaks protocol {PROTOCOL}",
                env!("CARGO_PKG_VERSION")
            )
        );
        assert_eq!(resp, Vec::<Response>::new());
    }
}

#[test]
fn invalid_request_ends_session() {
    let mut buf = frames(Some(hello()), &[]);
    write_frame(&mut buf, &[200]).unwrap();
    write_frame(&mut buf, &Request::Ping { nonce: 1 }.encode()).unwrap();
    let (r, _, resp) = run(&config(), &mut Cursor::new(buf));
    assert!(r.is_err());
    assert!(matches!(
        resp[..],
        [Response::Error {
            kind: ErrorKind::InvalidRequest,
            ..
        }]
    ));
}

#[test]
fn oversized_request_is_rejected() {
    let mut buf = frames(Some(hello()), &[]);
    buf.extend_from_slice(&(u32::try_from(MAX_REQUEST_FRAME).unwrap() + 1).to_be_bytes());
    assert!(run(&config(), &mut Cursor::new(buf)).0.is_err());
}

struct Broken;
impl Write for Broken {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn write_error_ends_session() {
    let mut input = Cursor::new(frames(Some(hello()), &[Request::Ping { nonce: 1 }]));
    assert!(session::run(&mut input, &mut Broken, &config()).is_err());
}

type WalkErrors = Vec<(Vec<u8>, String)>;

fn walk(req: WalkRequest) -> (Vec<Entry>, WalkErrors, usize) {
    walk_in(&config(), req)
}

fn walk_in(config: &Config, req: WalkRequest) -> (Vec<Entry>, WalkErrors, usize) {
    let (r, _, resp) = session_in(config, &[Request::Walk(req), Request::End]);
    assert_eq!(r, Ok(End::Request));
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    let mut batches = 0;
    let mut ended = false;
    for x in resp {
        match x {
            Response::Entries(v) => {
                assert!(!ended);
                batches += 1;
                entries.extend(v);
            }
            Response::WalkError { path, message } => errors.push((path, message)),
            Response::WalkEnd => ended = true,
            Response::Bye => assert!(ended),
            other => panic!("unexpected {other:?}"),
        }
    }
    (entries, errors, batches)
}

fn find<'a>(entries: &'a [Entry], p: &[u8]) -> &'a Entry {
    entries
        .iter()
        .find(|e| e.path == p)
        .unwrap_or_else(|| panic!("{} missing", String::from_utf8_lossy(p)))
}

fn fixture(name: &str) -> TempDir {
    let t = TempDir::new(name);
    std::fs::create_dir(t.path("sub")).unwrap();
    std::fs::write(t.path("sub/a.conf"), b"abc").unwrap();
    std::fs::write(t.path("big"), vec![0u8; 5000]).unwrap();
    std::fs::create_dir(t.path("skip")).unwrap();
    std::fs::write(t.path("skip/x"), b"x").unwrap();
    std::fs::create_dir(t.path("secret")).unwrap();
    std::fs::write(t.path("secret/key"), b"hunter2").unwrap();
    symlink("sub", t.path("link")).unwrap();
    symlink("/nonexistent", t.path("dangling")).unwrap();
    t
}

#[test]
#[expect(clippy::unreadable_literal, reason = "as xxhsum -H2 prints it")]
fn walk_reports_metadata_hashes_and_links() {
    use std::os::unix::fs::MetadataExt;
    let t = fixture("walk");
    symlink("key", t.path("secret/to-key")).unwrap();
    let (entries, errors, _) = walk(WalkRequest {
        path: t.bytes(""),
        excludes: vec![t.pattern("skip")],
        hash: true,
        max_hash_size: 1000,
        sensitive: SensitivePolicy {
            extra: vec![t.pattern("secret/")],
            metadata: false,
        },
        batch_size: 2,
    });
    assert!(errors.is_empty(), "{errors:?}");

    let top = find(&entries, &t.bytes(""));
    assert_eq!(top.kind, FileKind::Directory);
    assert_eq!(entries[0].path, t.bytes(""), "pre-order, the path first");

    let a = find(&entries, &t.bytes("sub/a.conf"));
    assert_eq!(a.kind, FileKind::Regular);
    assert_eq!(a.size, Some(3));
    assert_eq!(
        a.hash,
        HashState::Xxh3(0x06b05ab6733a618578af5f94892f3950u128.to_be_bytes()),
        "XXH3-128 of abc, as xxhsum -H2 prints it"
    );
    assert_eq!(
        a.uid,
        std::fs::metadata(t.path("sub/a.conf")).unwrap().uid()
    );
    let m = std::fs::metadata(t.path("sub/a.conf")).unwrap();
    let time = |s, ns| (s, u32::try_from(ns).unwrap());
    let state = FileState {
        size: 3,
        mtime: time(m.mtime(), m.mtime_nsec()),
        ctime: time(m.ctime(), m.ctime_nsec()),
        ino: m.ino(),
    };
    assert_eq!(a.state(), Some(state));

    assert_eq!(find(&entries, &t.bytes("big")).hash, HashState::TooLarge);

    let link = find(&entries, &t.bytes("link"));
    assert_eq!(link.kind, FileKind::Symlink);
    assert_eq!(link.link_target.as_deref(), Some(&b"sub"[..]));
    assert!(
        !entries
            .iter()
            .any(|e| e.path.starts_with(&t.bytes("link/"))),
        "symlink not followed"
    );
    assert_eq!(
        find(&entries, &t.bytes("dangling")).link_target.as_deref(),
        Some(&b"/nonexistent"[..])
    );

    assert!(
        !entries.iter().any(|e| e.path.starts_with(&t.bytes("skip"))),
        "excluded"
    );

    for p in ["secret", "secret/key", "secret/to-key"] {
        let s = find(&entries, &t.bytes(p));
        assert!(s.sensitive);
        assert_eq!(
            (s.size, s.mtime, &s.link_target),
            (None, None, &None),
            "{p}"
        );
        assert_eq!((s.ctime, s.ino), (None, None), "{p}");
    }
    assert_eq!(
        find(&entries, &t.bytes("secret/key")).hash,
        HashState::Withheld
    );
}

#[test]
fn walk_excludes_patterns() {
    let t = TempDir::new("exclude-patterns");
    for d in ["lib/app/tmp", "lib/db/tmp", "lib/db/data", "lib/tmpfiles"] {
        std::fs::create_dir_all(t.path(d)).unwrap();
        std::fs::write(t.path(&format!("{d}/f")), b"").unwrap();
    }
    assert_eq!(
        walk_with(
            &t,
            "",
            vec![t.pattern("lib/*/tmp"), t.pattern("lib/d*/data/f")]
        ),
        [
            "",
            "/lib",
            "/lib/app",
            "/lib/db",
            "/lib/db/data",
            "/lib/tmpfiles",
            "/lib/tmpfiles/f"
        ]
    );
}

fn rel_paths(t: &TempDir, entries: &[Entry]) -> Vec<String> {
    let mut paths: Vec<String> = entries
        .iter()
        .map(|e| String::from_utf8_lossy(&e.path[t.bytes("").len()..]).into_owned())
        .collect();
    paths.sort();
    paths
}

fn walk_with(t: &TempDir, start: &str, excludes: Vec<Vec<u8>>) -> Vec<String> {
    let (entries, errors, _) = walk(WalkRequest {
        path: t.bytes(start),
        excludes,
        ..Default::default()
    });
    assert!(errors.is_empty(), "{errors:?}");
    rel_paths(t, &entries)
}

#[test]
fn walk_excludes_a_name_at_any_depth() {
    let t = TempDir::new("exclude-any-depth");
    for d in ["cache", "a/cache", "a/b/cache", "a/b/keep"] {
        std::fs::create_dir_all(t.path(d)).unwrap();
        std::fs::write(t.path(&format!("{d}/f")), b"").unwrap();
    }
    assert_eq!(
        walk_with(&t, "", vec![t.pattern("**/cache")]),
        ["", "/a", "/a/b", "/a/b/keep", "/a/b/keep/f"]
    );
}

#[test]
fn walk_excludes_only_directories_with_a_trailing_slash() {
    let t = TempDir::new("exclude-dirs-only");
    std::fs::create_dir_all(t.path("a/logs")).unwrap();
    std::fs::write(t.path("a/logs/f"), b"").unwrap();
    std::fs::create_dir_all(t.path("b")).unwrap();
    std::fs::write(t.path("b/logs"), b"").unwrap();
    assert_eq!(
        walk_with(&t, "", vec![t.pattern("a/logs/")]),
        ["", "/a", "/b", "/b/logs"]
    );
    assert_eq!(
        walk_with(&t, "", vec![t.pattern("b/logs/")]),
        ["", "/a", "/a/logs", "/a/logs/f", "/b", "/b/logs"]
    );
}

#[test]
fn walk_lifts_an_exclude_below_a_directory_that_is_not_excluded() {
    let t = TempDir::new("exclude-lifted");
    std::fs::create_dir_all(t.path("lib/keep")).unwrap();
    std::fs::write(t.path("lib/keep/f"), b"").unwrap();
    std::fs::create_dir_all(t.path("lib/drop")).unwrap();
    std::fs::write(t.path("lib/drop/f"), b"").unwrap();
    assert_eq!(
        walk_with(&t, "", vec![t.pattern("lib/*"), t.negated("lib/keep")]),
        ["", "/lib", "/lib/keep", "/lib/keep/f"]
    );
}

#[test]
fn walk_lifts_nothing_below_an_excluded_directory() {
    let t = TempDir::new("exclude-not-lifted");
    std::fs::create_dir_all(t.path("lib/keep")).unwrap();
    std::fs::write(t.path("lib/keep/f"), b"").unwrap();
    assert_eq!(
        walk_with(&t, "", vec![t.pattern("lib"), t.negated("lib/keep")]),
        [""]
    );
}

#[test]
fn walk_below_an_excluded_directory_is_empty() {
    let t = fixture("exclude-start");
    let (entries, errors, _) = walk(WalkRequest {
        path: t.bytes("sub"),
        excludes: vec![t.pattern("")],
        ..Default::default()
    });
    assert!(entries.is_empty() && errors.is_empty());
    assert_eq!(
        walk_with(&t, "sub", vec![t.pattern("sub")]),
        Vec::<String>::new()
    );
    assert_eq!(
        walk_with(&t, "sub", vec![t.pattern("sub/")]),
        Vec::<String>::new()
    );
    assert_eq!(walk_with(&t, "sub", vec![t.pattern("sub/**")]), ["/sub"]);
}

#[test]
fn walk_rejects_a_relative_exclude() {
    let (_, _, resp) = session(&[Request::Walk(WalkRequest {
        path: b"/".to_vec(),
        excludes: vec![b"relative".to_vec()],
        ..Default::default()
    })]);
    match &resp[..] {
        [
            Response::Error {
                kind: ErrorKind::InvalidRequest,
                message,
            },
        ] => assert!(message.starts_with("invalid exclude: "), "{message}"),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn walk_streams_in_batches() {
    let t = TempDir::new("batches");
    for i in 0..25 {
        std::fs::write(t.path(&format!("f{i:02}")), b"").unwrap();
    }
    let (entries, _, batches) = walk(WalkRequest {
        path: t.bytes(""),
        batch_size: 10,
        ..Default::default()
    });
    assert_eq!(entries.len(), 26);
    assert_eq!(batches, 3);
    let mut sorted = entries.clone();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(entries, sorted, "names are sorted");
}

#[test]
fn walk_stops_when_the_session_has_ended() {
    // The session ends before the second check, at the 64th entry: the batches of the first 60 are sent, nothing after them, and the
    // session ends with an error instead of walking on until the next write fails.
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("closed");
    for i in 0..99 {
        std::fs::write(t.path(&format!("f{i:02}")), b"").unwrap();
    }
    let closed = Config {
        output_closed: || CHECKS.fetch_add(1, Ordering::SeqCst) >= 1,
        ..config()
    };
    let req = WalkRequest {
        path: t.bytes(""),
        batch_size: 10,
        ..Default::default()
    };
    let (r, _, resp) = session_in(&closed, &[Request::Walk(req), Request::End]);
    assert!(r.is_err());
    assert_eq!(resp.len(), 6);
    for r in &resp {
        assert!(matches!(r, Response::Entries(v) if v.len() == 10), "{r:?}");
    }
}

#[test]
fn walk_without_hash_checks_the_session_every_32_entries() {
    // The path and 63 files: checked at the 32nd and at the 64th entry.
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("closedevery");
    for i in 0..63 {
        std::fs::write(t.path(&format!("f{i:02}")), b"").unwrap();
    }
    let counting = Config {
        output_closed: || {
            CHECKS.fetch_add(1, Ordering::SeqCst);
            false
        },
        ..config()
    };
    let (entries, _, _) = walk_in(
        &counting,
        WalkRequest {
            path: t.bytes(""),
            ..Default::default()
        },
    );
    assert_eq!(entries.len(), 64);
    assert_eq!(CHECKS.load(Ordering::SeqCst), 2);
}

// 64 directories, excluded by their kind, so after the stat, or before it: checked at the 32nd and at the 64th name with the path.
#[test]
fn walk_checks_the_session_for_names_it_leaves_out() {
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("closedexcluded");
    for i in 0..64 {
        std::fs::create_dir(t.path(&format!("x{i:02}"))).unwrap();
    }
    let counting = Config {
        output_closed: || {
            CHECKS.fetch_add(1, Ordering::SeqCst);
            false
        },
        ..config()
    };
    for pattern in ["x*/", "x*"] {
        CHECKS.store(0, Ordering::SeqCst);
        let (entries, _, _) = walk_in(
            &counting,
            WalkRequest {
                path: t.bytes(""),
                excludes: vec![t.pattern(pattern)],
                ..Default::default()
            },
        );
        assert_eq!(entries.len(), 1, "{pattern}");
        assert_eq!(CHECKS.load(Ordering::SeqCst), 2, "{pattern}");
    }
}

// The first check, at the 32nd name with the path, removes all 64 files. The second comes at the 64th name.
#[test]
fn walk_checks_the_session_for_names_that_vanished() {
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let t = TempDir::new("closedvanished");
    std::fs::create_dir(t.path("d")).unwrap();
    for i in 0..64 {
        std::fs::write(t.path(&format!("d/f{i:02}")), b"").unwrap();
    }
    DIR.set(t.path("d")).unwrap();
    let removing = Config {
        output_closed: || {
            if CHECKS.fetch_add(1, Ordering::SeqCst) == 0 {
                std::fs::remove_dir_all(DIR.get().unwrap()).unwrap();
            }
            false
        },
        ..config()
    };
    let (entries, errors, _) = walk_in(
        &removing,
        WalkRequest {
            path: t.bytes("d"),
            ..Default::default()
        },
    );
    assert_eq!(entries.len(), 32);
    assert_eq!(errors, vec![]);
    assert_eq!(CHECKS.load(Ordering::SeqCst), 2);
}

// Once for the 4096 names, and 128 times for the 4097 entries.
#[test]
fn walk_checks_the_session_every_4096_names_of_a_directory() {
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = large_directory("closednames");
    let counting = Config {
        output_closed: || {
            CHECKS.fetch_add(1, Ordering::SeqCst);
            false
        },
        ..config()
    };
    let (entries, _, _) = walk_in(
        &counting,
        WalkRequest {
            path: t.bytes(""),
            ..Default::default()
        },
    );
    assert_eq!(entries.len(), 4097);
    assert_eq!(CHECKS.load(Ordering::SeqCst), 129);
}

// The end of the session is no error of the directory.
#[test]
fn walk_ends_while_it_reads_a_large_directory() {
    let t = large_directory("closedlarge");
    let closed = Config {
        output_closed: || true,
        ..config()
    };
    let req = WalkRequest {
        path: t.bytes(""),
        ..Default::default()
    };
    let (r, _, resp) = session_in(&closed, &[Request::Walk(req), Request::End]);
    assert_eq!(r, Err("cannot write to stdout: session closed".into()));
    assert_eq!(resp, []);
}

// 4096 files, one of them `plain`.
fn large_directory(name: &str) -> TempDir {
    let t = TempDir::new(name);
    for i in 0..4095 {
        std::fs::File::create(t.path(&format!("f{i:04}"))).unwrap();
    }
    std::fs::write(t.path("plain"), b"plain").unwrap();
    t
}

#[test]
fn walk_with_hash_checks_the_session_after_every_file_it_read() {
    // Of 10 entries, 2 files are read: the others are the path, directories, symlinks, a sensitive file and one too large.
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = fixture("closedread");
    let counting = Config {
        output_closed: || {
            CHECKS.fetch_add(1, Ordering::SeqCst);
            false
        },
        ..config()
    };
    let (entries, _, _) = walk_in(
        &counting,
        WalkRequest {
            max_hash_size: 1000,
            ..hashed_walk(t.bytes(""), vec![t.pattern("secret")])
        },
    );
    assert_eq!(entries.len(), 10);
    let read = entries
        .iter()
        .filter(|e| matches!(e.hash, HashState::Xxh3(_)));
    assert_eq!(read.count(), 2);
    assert_eq!(CHECKS.load(Ordering::SeqCst), 2);
}

#[test]
fn walk_sensitive_metadata_opt_in() {
    let t = fixture("optin");
    let (entries, _, _) = walk(WalkRequest {
        path: t.bytes("secret"),
        hash: true,
        max_hash_size: 1000,
        sensitive: SensitivePolicy {
            extra: vec![t.pattern("secret")],
            metadata: true,
        },
        ..Default::default()
    });
    let k = find(&entries, &t.bytes("secret/key"));
    assert!(k.sensitive);
    assert_eq!(k.size, Some(7));
    // The opt-in covers metadata only, never the hash, nor what only a hash needs.
    assert_eq!(k.hash, HashState::Withheld);
    assert_eq!((k.ctime, k.ino), (None, None));
}

// Content of `n` bytes, the same as the files that gave the expected hashes.
fn pattern(n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| u8::try_from((i * 31 + 7) % 251).unwrap())
        .collect()
}

#[test]
#[expect(clippy::unreadable_literal, reason = "as xxhsum -H2 prints them")]
fn walk_hashes_match_xxhsum() {
    // XXH3-128 as `xxhsum -H2` (xxHash 0.8.4) prints it for pattern(n). The
    // sizes cover each code path of XXH3-128 (up to 16, 128 and 240 bytes,
    // and longer) and files read in more than one 64 KiB chunk.
    let expected: [(usize, u128); 11] = [
        (0, 0x99aa06d3014798d86001c324468d497f),
        (3, 0x46f66cb93538156515f7093b173d005c),
        (16, 0xda917c385cc874c00d463cb04ceffbaf),
        (17, 0xd443578f2c4e2fb495c34448580e19c8),
        (128, 0x22c34350373a38ae5b77925b2c683a12),
        (129, 0xc4a7d8f7893f2090d6d9e73553568be1),
        (240, 0xe29d70b8920fd24bc6ed4333f79384f8),
        (241, 0xf91b3cb8ed0fa91a07525dbc14902c7f),
        (1023, 0x0789e58514a0668bfe4f1eaedb87b59b),
        (65543, 0x3a7f00e456967239fea72e2fe49764e3),
        (300000, 0xe064c65f8982f7b5bd166ac77b8df711),
    ];
    let t = TempDir::new("xxhsum");
    for (n, _) in expected {
        std::fs::write(t.path(&format!("f{n}")), pattern(n)).unwrap();
    }
    let (entries, errors, _) = walk(WalkRequest {
        path: t.bytes(""),
        hash: true,
        max_hash_size: 1 << 20,
        ..Default::default()
    });
    assert!(errors.is_empty(), "{errors:?}");
    for (n, h) in expected {
        assert_eq!(
            find(&entries, &t.bytes(&format!("f{n}"))).hash,
            HashState::Xxh3(h.to_be_bytes()),
            "{n} bytes"
        );
    }
}

#[test]
fn walk_starts_at_the_path() {
    let t = fixture("start");
    let (entries, errors, _) = walk(WalkRequest {
        path: t.bytes("sub"),
        ..Default::default()
    });
    assert!(errors.is_empty(), "{errors:?}");
    let paths: Vec<_> = entries.iter().map(|e| e.path.clone()).collect();
    assert_eq!(paths, [t.bytes("sub"), t.bytes("sub/a.conf")]);
    assert_eq!(entries[0].kind, FileKind::Directory);
}

#[test]
fn walk_never_follows_a_symlink_to_the_path() {
    let t = fixture("startlink");
    let symlink = "a path component is a symlink or not a directory".to_string();
    for p in ["link", "link/a.conf", "big", "big/x"] {
        let (entries, errors, _) = walk(WalkRequest {
            path: t.bytes(p),
            ..Default::default()
        });
        assert_eq!(entries, Vec::<Entry>::new(), "{p}");
        assert_eq!(errors, [(t.bytes(p), symlink.clone())], "{p}");
    }
}

#[test]
fn walk_of_a_missing_path_is_empty() {
    let t = fixture("startmissing");
    for p in ["missing", "missing/x"] {
        let (entries, errors, _) = walk(WalkRequest {
            path: t.bytes(p),
            ..Default::default()
        });
        assert_eq!(entries, Vec::<Entry>::new(), "{p}");
        assert!(errors.is_empty(), "{p}: {errors:?}");
    }
}

#[test]
fn walk_reports_a_path_it_cannot_open() {
    let t = fixture("starterror");
    let long = t.bytes(&format!("{}/x", "n".repeat(300)));
    let (entries, errors, _) = walk(WalkRequest {
        path: long.clone(),
        ..Default::default()
    });
    assert_eq!(entries, Vec::<Entry>::new());
    // From the libc the test runs with: glibc and musl word it differently.
    let message = io::Error::from_raw_os_error(libc::ENAMETOOLONG).to_string();
    assert_eq!(errors, [(long, message)]);
}

#[test]
fn walk_rejects_invalid_requests() {
    for path in [b"relative".to_vec(), b"/a/../etc".to_vec()] {
        let (_, _, resp) = session(&[Request::Walk(WalkRequest {
            path,
            ..Default::default()
        })]);
        assert!(matches!(
            resp[..],
            [Response::Error {
                kind: ErrorKind::InvalidRequest,
                ..
            }]
        ));
    }
}

fn read(p: Vec<u8>, max: u64, extra: Vec<Vec<u8>>, metadata: bool) -> Result<Vec<u8>, ErrorKind> {
    read_in(&config(), p, max, extra, metadata)
}

fn read_request(path: Vec<u8>, max_size: u64, extra: Vec<Vec<u8>>, metadata: bool) -> Request {
    Request::ReadFile(ReadFileRequest {
        path,
        max_size,
        sensitive: SensitivePolicy { extra, metadata },
    })
}

// A read whose scan for hard links ends because the session has ended.
fn assert_scan_closed(config: &Config, path: Vec<u8>, extra: Vec<Vec<u8>>) {
    let reqs = [read_request(path, 100, extra, false), Request::End];
    let (r, _, resp) = session_in(config, &reqs);
    assert_eq!(r, Err("cannot write to stdout: session closed".into()));
    assert_eq!(resp, []);
}

fn read_in(
    config: &Config,
    p: Vec<u8>,
    max: u64,
    extra: Vec<Vec<u8>>,
    metadata: bool,
) -> Result<Vec<u8>, ErrorKind> {
    let reqs = [read_request(p, max, extra, metadata)];
    let (_, _, resp) = session_in(config, &reqs);
    let mut data = Vec::new();
    for r in resp {
        match r {
            Response::Chunk(b) => data.extend(b),
            Response::ChunkEnd => return Ok(data),
            Response::Error { kind, .. } => return Err(kind),
            other => panic!("unexpected {other:?}"),
        }
    }
    panic!("no end");
}

#[test]
fn read_file() {
    let t = fixture("read");
    assert_eq!(
        read(t.bytes("sub/a.conf"), 100, vec![], false),
        Ok(b"abc".to_vec())
    );
    assert_eq!(
        read(t.bytes("big"), 100, vec![], false),
        Err(ErrorKind::TooLarge)
    );
    assert_eq!(
        read(t.bytes("nope"), 100, vec![], false),
        Err(ErrorKind::NotFound)
    );
    assert_eq!(
        read(t.bytes("sub"), 100, vec![], false),
        Err(ErrorKind::NotRegular)
    );
}

#[test]
fn read_file_never_follows_symlinks() {
    let t = fixture("readlink");
    std::fs::write(t.path("target"), b"t").unwrap();
    symlink(t.path("target"), t.path("filelink")).unwrap();
    assert_eq!(
        read(t.bytes("filelink"), 100, vec![], false),
        Err(ErrorKind::NotRegular)
    );
    assert_eq!(
        read(t.bytes("link/a.conf"), 100, vec![], false),
        Err(ErrorKind::NotRegular)
    );
}

#[test]
fn read_file_large_content_is_chunked() {
    let t = TempDir::new("chunks");
    let data: Vec<u8> = (0..(CHUNK_SIZE * 2 + 17))
        .map(|i| u8::try_from(i % 256).unwrap())
        .collect();
    std::fs::write(t.path("f"), &data).unwrap();
    assert_eq!(read(t.bytes("f"), u64::MAX, vec![], false), Ok(data));
}

#[test]
fn sensitive_content_is_never_sent() {
    let t = fixture("sensitive");
    let extra = vec![t.pattern("secret")];
    for metadata in [false, true] {
        assert_eq!(
            read(t.bytes("secret/key"), 100, extra.clone(), metadata),
            Err(ErrorKind::Sensitive)
        );
    }
    // Built-in patterns apply whatever the request says (no extra patterns,
    // metadata opt-in). Which paths the real list holds is a unit test in
    // sensitive.rs.
    let builtin = Config {
        sensitive: vec![t.pattern("secret"), t.pattern("sub/*.conf")],
        ..config()
    };
    for p in ["secret/key", "sub/a.conf"] {
        assert_eq!(
            read_in(&builtin, t.bytes(p), u64::MAX, vec![], true),
            Err(ErrorKind::Sensitive),
            "{p}"
        );
    }
    // Ways around the path check are rejected before any file is opened.
    for p in [
        &b"/etc/../etc/shadow"[..],
        b"/etc//shadow",
        b"/etc/./shadow",
        b"etc/shadow",
        b"/etc/shadow/",
    ] {
        assert_eq!(
            read(p.to_vec(), u64::MAX, vec![], true),
            Err(ErrorKind::InvalidRequest)
        );
    }
    // A symlink to a sensitive file is not followed.
    symlink(t.path("secret/key"), t.path("alias")).unwrap();
    assert_eq!(
        read(t.bytes("alias"), 100, extra, true),
        Err(ErrorKind::NotRegular)
    );
}

#[test]
fn dpkg_status() {
    let t = TempDir::new("dpkg");
    let status = b"Package: bash\nStatus: install ok installed\nVersion: 5.2\n\n".repeat(20_000);
    std::fs::write(t.path("status"), &status).unwrap();
    let present = Config {
        dpkg_status: t.bytes("status"),
        ..config()
    };
    let (_, _, resp) = session_in(&present, &[Request::DpkgStatus]);
    let mut data = Vec::new();
    for r in &resp[..resp.len() - 1] {
        let Response::Chunk(b) = r else {
            panic!("unexpected {r:?}")
        };
        data.extend_from_slice(b);
    }
    assert_eq!(resp.last(), Some(&Response::ChunkEnd));
    assert!(resp.len() > 2, "sent in chunks");
    assert_eq!(data, status);

    let missing = Config {
        dpkg_status: t.bytes("missing"),
        ..config()
    };
    let (_, _, resp) = session_in(&missing, &[Request::DpkgStatus]);
    assert!(matches!(
        resp[..],
        [Response::Error {
            kind: ErrorKind::NotFound,
            ..
        }]
    ));
}

#[test]
fn access_times_never_change() {
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, SystemTime};
    let t = fixture("atime");
    // An access time a year in the past: with relatime, any plain read
    // would update it.
    let old = SystemTime::now() - Duration::from_hours(8760);
    let paths = ["", "sub", "sub/a.conf", "big", "secret/key"];
    for p in paths {
        let f = std::fs::File::open(t.path(p)).unwrap();
        f.set_times(std::fs::FileTimes::new().set_accessed(old))
            .unwrap();
    }
    let atimes = || -> Vec<i64> {
        paths
            .iter()
            .map(|p| std::fs::symlink_metadata(t.path(p)).unwrap().atime())
            .collect()
    };
    let before = atimes();
    walk(WalkRequest {
        path: t.bytes(""),
        hash: true,
        max_hash_size: 1 << 20,
        ..Default::default()
    });
    read(t.bytes("sub/a.conf"), 100, vec![], false).unwrap();
    read(t.bytes("big"), 1 << 20, vec![], false).unwrap();
    let paths = vec![t.bytes("sub/a.conf"), t.bytes("big")];
    let hashed = hash(&config(), paths, 1 << 20, vec![]);
    assert!(hashed.iter().all(Result::is_ok));
    assert_eq!(atimes(), before);
}

// A walk that hashes, with extra sensitive patterns and without the metadata opt-in.
fn hashed_walk(path: Vec<u8>, extra: Vec<Vec<u8>>) -> WalkRequest {
    WalkRequest {
        path,
        hash: true,
        max_hash_size: 100,
        sensitive: SensitivePolicy {
            extra,
            metadata: false,
        },
        ..Default::default()
    }
}

#[test]
fn hard_links_to_sensitive_files_are_sensitive() {
    let t = fixture("hardlink");
    let c = scanning(&t);
    std::fs::hard_link(t.path("secret/key"), t.path("innocent")).unwrap();
    let extra = vec![t.pattern("secret")];
    assert_eq!(
        read_in(&c, t.bytes("innocent"), 100, extra.clone(), true),
        Err(ErrorKind::Sensitive)
    );
    let (entries, _, _) = walk_in(&c, hashed_walk(t.bytes(""), extra));
    let e = find(&entries, &t.bytes("innocent"));
    assert!(e.sensitive);
    assert_eq!(e.hash, HashState::Withheld);
    assert_eq!(e.size, None);
    // Found by a pattern with a star too.
    assert_eq!(
        read_in(&c, t.bytes("innocent"), 100, vec![t.pattern("sec*")], false),
        Err(ErrorKind::Sensitive)
    );
    // Without the pattern it is an ordinary file.
    assert_eq!(
        read_in(&c, t.bytes("innocent"), 100, vec![], false),
        Ok(b"hunter2".to_vec())
    );
    // A sensitive file, not a directory, found by each kind of wildcard.
    std::fs::create_dir(t.path("x")).unwrap();
    std::fs::write(t.path("x/secret"), b"hunter3").unwrap();
    std::fs::hard_link(t.path("x/secret"), t.path("sub/copy")).unwrap();
    for pattern in ["x/se?ret", "x/[s]ecret", "**/secret"] {
        let extra = vec![t.pattern(pattern)];
        assert_eq!(
            read_in(&c, t.bytes("sub/copy"), 100, extra.clone(), false),
            Err(ErrorKind::Sensitive),
            "{pattern}"
        );
        let (entries, _, _) = walk_in(&c, hashed_walk(t.bytes("sub"), extra));
        let e = find(&entries, &t.bytes("sub/copy"));
        assert!(e.sensitive, "{pattern}");
        assert_eq!((&e.hash, e.size), (&HashState::Withheld, None), "{pattern}");
    }
    assert_eq!(
        read_in(&c, t.bytes("sub/copy"), 100, vec![], false),
        Ok(b"hunter3".to_vec())
    );
}

// Gives `first`, runs `between` once, then gives `rest`: the session handles every request of `first` before `between` runs.
struct Then<F: FnOnce()> {
    first: Cursor<Vec<u8>>,
    between: Option<F>,
    rest: Cursor<Vec<u8>>,
}

impl<F: FnOnce()> io::Read for Then<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.first.read(buf)?;
        if n > 0 || buf.is_empty() {
            return Ok(n);
        }
        if let Some(f) = self.between.take() {
            f();
        }
        self.rest.read(buf)
    }
}

#[test]
fn a_hard_link_made_after_the_scan_is_sensitive() {
    let t = fixture("link-after-scan");
    let extra = vec![t.pattern("secret")];
    let read = |p: &str| read_request(t.bytes(p), 100, extra.clone(), false);
    let walk = hashed_walk(t.bytes(""), extra.clone());
    let mut input = Then {
        first: Cursor::new(frames(Some(hello()), &[read("secret/key")])),
        between: Some(|| std::fs::hard_link(t.path("secret/key"), t.path("innocent")).unwrap()),
        rest: Cursor::new(frames(
            None,
            &[read("innocent"), Request::Walk(walk), Request::End],
        )),
    };
    let (r, _, resp) = run(&scanning(&t), &mut input);
    assert_eq!(r, Ok(End::Request));
    let (mut kinds, mut entries) = (Vec::new(), Vec::new());
    for r in resp {
        match r {
            Response::Error { kind, .. } => kinds.push(kind),
            Response::Entries(v) => entries.extend(v),
            _ => {}
        }
    }
    assert_eq!(kinds, [ErrorKind::Sensitive, ErrorKind::Sensitive]);
    let e = find(&entries, &t.bytes("innocent"));
    assert!(e.sensitive);
    assert_eq!(e.hash, HashState::Withheld);
}

// As when `passwd` replaces `/etc/shadow`, which a backup of `/etc` made of hard links still holds.
#[test]
fn a_hard_link_stays_sensitive_when_the_sensitive_name_is_gone() {
    let t = fixture("last-link");
    std::fs::hard_link(t.path("secret/key"), t.path("backup")).unwrap();
    std::fs::write(t.path("new"), "new").unwrap();
    let extra = vec![t.pattern("secret")];
    let read = |p: &str| read_request(t.bytes(p), 100, extra.clone(), false);
    let walk = hashed_walk(t.bytes(""), extra.clone());
    let mut input = Then {
        first: Cursor::new(frames(Some(hello()), &[read("secret/key")])),
        between: Some(|| std::fs::rename(t.path("new"), t.path("secret/key")).unwrap()),
        rest: Cursor::new(frames(
            None,
            &[read("backup"), Request::Walk(walk), Request::End],
        )),
    };
    let (r, _, resp) = run(&scanning(&t), &mut input);
    assert_eq!(r, Ok(End::Request));
    let (mut kinds, mut entries) = (Vec::new(), Vec::new());
    for r in resp {
        match r {
            Response::Error { kind, .. } => kinds.push(kind),
            Response::Entries(v) => entries.extend(v),
            _ => {}
        }
    }
    assert_eq!(kinds, [ErrorKind::Sensitive, ErrorKind::Sensitive]);
    let e = find(&entries, &t.bytes("backup"));
    assert!(e.sensitive);
    assert_eq!(e.hash, HashState::Withheld);
}

#[test]
fn a_lifted_file_is_not_sensitive() {
    let t = TempDir::new("lifted");
    let c = scanning(&t);
    std::fs::create_dir(t.path("s")).unwrap();
    for name in ["open", "other"] {
        std::fs::write(t.path(&format!("s/{name}")), name).unwrap();
        std::fs::hard_link(t.path(&format!("s/{name}")), t.path(name)).unwrap();
    }
    let extra = vec![t.pattern("s/*"), t.negated("s/open")];
    assert_eq!(
        read_in(&c, t.bytes("open"), 100, extra.clone(), false),
        Ok(b"open".to_vec())
    );
    assert_eq!(
        read_in(&c, t.bytes("other"), 100, extra, false),
        Err(ErrorKind::Sensitive)
    );
}

// The scan for hard links stats `s`, `s/sub` and `s/sub/key`: not `other`, which no pattern can reach.
#[test]
fn the_scan_for_hard_links_enters_only_directories_a_pattern_can_reach() {
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("reach");
    std::fs::create_dir_all(t.path("s/sub")).unwrap();
    std::fs::create_dir(t.path("other")).unwrap();
    std::fs::write(t.path("s/sub/key"), b"key").unwrap();
    std::fs::hard_link(t.path("s/sub/key"), t.path("other/copy")).unwrap();
    // Closed at the fourth name the scan would stat.
    let counting = Config {
        output_closed: || CHECKS.fetch_add(1, Ordering::SeqCst) >= 3,
        ..scanning(&t)
    };
    assert_eq!(
        read_in(
            &counting,
            t.bytes("other/copy"),
            100,
            vec![t.pattern("s/sub")],
            false
        ),
        Err(ErrorKind::Sensitive)
    );
    assert_eq!(CHECKS.load(Ordering::SeqCst), 3);
}

// No pattern reaches a name in the directory, so only reading it is checked.
#[test]
fn the_scan_for_hard_links_checks_the_session_every_4096_names() {
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = large_directory("scannames");
    let counting = Config {
        output_closed: || {
            CHECKS.fetch_add(1, Ordering::SeqCst);
            false
        },
        ..scanning(&t)
    };
    let extra = vec![t.pattern("x/y")];
    assert_eq!(
        read_in(&counting, t.bytes("plain"), 100, extra, false),
        Ok(b"plain".to_vec())
    );
    assert_eq!(CHECKS.load(Ordering::SeqCst), 1);
}

// The end of the session is no directory that the scan skips.
#[test]
fn the_scan_for_hard_links_ends_while_it_reads_a_large_directory() {
    let t = large_directory("scanlarge");
    let closed = Config {
        output_closed: || true,
        ..scanning(&t)
    };
    assert_scan_closed(&closed, t.bytes("plain"), vec![t.pattern("x/y")]);
}

// No rule can reach the start of the scan: it is not even opened.
#[test]
fn the_scan_for_hard_links_skips_a_start_no_pattern_can_reach() {
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = fixture("unreached");
    let counting = Config {
        output_closed: || {
            CHECKS.fetch_add(1, Ordering::SeqCst);
            false
        },
        ..scanning(&t)
    };
    let elsewhere = vec![b"/nonexistent/parity-test/x".to_vec()];
    assert_eq!(
        read_in(&counting, t.bytes("sub/a.conf"), 100, elsewhere, false),
        Ok(b"abc".to_vec())
    );
    assert_eq!(CHECKS.load(Ordering::SeqCst), 0);
}

// A `!` of the request never lifts a built-in pattern, for the file and for a hard link to it.
#[test]
fn a_negation_never_lifts_a_builtin_pattern() {
    let t = fixture("builtinlift");
    std::fs::hard_link(t.path("secret/key"), t.path("innocent")).unwrap();
    let builtin = Config {
        sensitive: vec![t.pattern("secret/key")],
        ..scanning(&t)
    };
    let lift = vec![t.negated("secret/key")];
    for p in ["secret/key", "innocent"] {
        assert_eq!(
            read_in(&builtin, t.bytes(p), 100, lift.clone(), false),
            Err(ErrorKind::Sensitive),
            "{p}"
        );
    }
}

#[test]
fn the_scan_for_hard_links_stops_when_the_session_has_ended() {
    let t = fixture("scanclosed");
    let closed = Config {
        output_closed: || true,
        ..scanning(&t)
    };
    assert_scan_closed(&closed, t.bytes("sub/a.conf"), vec![t.pattern("secret")]);
}

// With the session ended, a scan would end it: the request is refused before it.
#[test]
fn an_invalid_request_starts_no_scan() {
    let t = fixture("noscan");
    let closed = Config {
        output_closed: || true,
        ..scanning(&t)
    };
    let sensitive = SensitivePolicy {
        extra: vec![t.pattern("secret")],
        metadata: false,
    };
    let walk = |path: &[u8], excludes: Vec<Vec<u8>>| {
        Request::Walk(WalkRequest {
            path: path.to_vec(),
            excludes,
            sensitive: sensitive.clone(),
            ..Default::default()
        })
    };
    let reqs = [
        read_request(b"relative".to_vec(), 100, sensitive.extra.clone(), false),
        walk(b"relative", vec![]),
        walk(&t.bytes(""), vec![b"relative".to_vec()]),
        // One path is enough to refuse all.
        hash_request(
            vec![t.bytes("big"), b"relative".to_vec()],
            100,
            sensitive.extra.clone(),
        ),
        // The sensitive patterns are checked first.
        read_request(b"relative".to_vec(), 100, vec![b"relative".to_vec()], false),
    ];
    let (_, _, resp) = session_in(&closed, &reqs);
    let messages: Vec<&str> = resp
        .iter()
        .map(|r| match r {
            Response::Error {
                kind: ErrorKind::InvalidRequest,
                message,
            } => message.as_str(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(
        messages,
        [
            "path is not absolute: relative",
            "path is not absolute: relative",
            "invalid exclude: does not start with '/' (any depth is '/**/name')",
            "path is not absolute: relative",
            "invalid sensitive pattern: does not start with '/' (any depth is '/**/name')",
        ]
    );
}

// The scan checks for the end of the session at every name it stats.
#[test]
fn the_scan_for_hard_links_stops_between_files_when_the_session_has_ended() {
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("scanbetween");
    for name in ["f1", "f2", "f3", "f4"] {
        std::fs::write(t.path(name), name).unwrap();
    }
    std::fs::write(t.path("plain"), b"plain").unwrap();
    let counting = Config {
        output_closed: || CHECKS.fetch_add(1, Ordering::SeqCst) >= 1,
        ..scanning(&t)
    };
    assert_scan_closed(&counting, t.bytes("plain"), vec![t.pattern("f*")]);
    assert_eq!(CHECKS.load(Ordering::SeqCst), 2);
}

#[test]
fn walk_hashes_only_on_request() {
    use std::os::unix::fs::PermissionsExt;
    let t = fixture("hashopts");
    std::fs::set_permissions(t.path("big"), std::fs::Permissions::from_mode(0o640)).unwrap();
    let req = |hash| WalkRequest {
        path: t.bytes(""),
        hash,
        max_hash_size: 5000,
        ..Default::default()
    };
    let (entries, _, _) = walk(req(false));
    let big = find(&entries, &t.bytes("big"));
    assert_eq!(big.hash, HashState::None);
    assert_eq!(big.mode, 0o640);
    assert_eq!(big.rdev, None);
    let (entries, _, _) = walk(req(true));
    assert!(matches!(
        find(&entries, &t.bytes("big")).hash,
        HashState::Xxh3(_)
    ));
}

#[test]
fn walk_hashes_files_of_many_chunks() {
    let t = TempDir::new("manychunks");
    let f = std::fs::File::create(t.path("f")).unwrap();
    f.set_len(17 << 20).unwrap();
    let (entries, _, _) = walk(WalkRequest {
        path: t.bytes(""),
        hash: true,
        max_hash_size: u64::MAX,
        ..Default::default()
    });
    assert!(matches!(
        find(&entries, &t.bytes("f")).hash,
        HashState::Xxh3(_)
    ));
}

#[test]
fn walk_hash_checks_the_session_every_256_chunks() {
    // One check per file that was read, and one per 256 chunks of 64 KiB while hashing: two files, of 255 and 256 chunks.
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("closedchecks");
    for (name, chunks) in [("a", 255), ("b", 256)] {
        let f = std::fs::File::create(t.path(name)).unwrap();
        f.set_len(chunks << 16).unwrap();
    }
    let counting = Config {
        output_closed: || {
            CHECKS.fetch_add(1, Ordering::SeqCst);
            false
        },
        ..config()
    };
    let req = WalkRequest {
        path: t.bytes(""),
        hash: true,
        max_hash_size: u64::MAX,
        ..Default::default()
    };
    let (r, _, _) = session_in(&counting, &[Request::Walk(req), Request::End]);
    assert!(r.is_ok());
    assert_eq!(CHECKS.load(Ordering::SeqCst), 3);
}

fn hash_request(paths: Vec<Vec<u8>>, max_size: u64, extra: Vec<Vec<u8>>) -> Request {
    Request::HashFiles(HashFilesRequest {
        paths,
        max_size,
        sensitive: SensitivePolicy {
            extra,
            metadata: true,
        },
    })
}

type Hashed = Result<([u8; 16], FileState), ErrorKind>;

// The answers, one for each path.
fn hash(config: &Config, paths: Vec<Vec<u8>>, max: u64, extra: Vec<Vec<u8>>) -> Vec<Hashed> {
    let (r, _, mut resp) = session_in(config, &[hash_request(paths, max, extra), Request::End]);
    assert_eq!(r, Ok(End::Request));
    assert_eq!(resp.pop(), Some(Response::Bye));
    let mut answers = Vec::new();
    for r in resp {
        let Response::Hashes(v) = r else {
            panic!("unexpected {r:?}");
        };
        answers.extend(v.into_iter().map(|h| h.map_err(|(kind, _)| kind)));
    }
    answers
}

// As the walk gives it, and the state as well.
#[test]
fn hash_files_agrees_with_the_walk() {
    let t = TempDir::new("hashfiles");
    let sizes = [0, 3, 65543, 300_000];
    for n in sizes {
        std::fs::write(t.path(&format!("f{n}")), pattern(n)).unwrap();
    }
    let (entries, _, _) = walk(WalkRequest {
        path: t.bytes(""),
        hash: true,
        max_hash_size: 300_000,
        ..Default::default()
    });
    let paths: Vec<_> = sizes.iter().map(|n| t.bytes(&format!("f{n}"))).collect();
    let answers = hash(&config(), paths.clone(), 300_000, vec![]);
    for (p, answer) in paths.iter().zip(answers) {
        let (hash, state) = answer.unwrap();
        let e = find(&entries, p);
        assert_eq!(
            (HashState::Xxh3(hash), Some(state)),
            (e.hash.clone(), e.state())
        );
    }
}

#[test]
fn hash_files_answers_each_path_in_order() {
    let t = fixture("hasherrors");
    std::fs::hard_link(t.path("secret/key"), t.path("innocent")).unwrap();
    symlink("big", t.path("filelink")).unwrap();
    let paths = [
        "big",
        "nope",
        "sub",
        "filelink",
        "link/a.conf",
        "secret/key",
        "innocent",
        "sub/a.conf",
    ];
    let answers = hash(
        &scanning(&t),
        paths.map(|p| t.bytes(p)).to_vec(),
        4999,
        vec![t.pattern("secret")],
    );
    let sizes: Vec<_> = answers
        .into_iter()
        .map(|a| a.map(|(_, state)| state.size))
        .collect();
    assert_eq!(
        sizes,
        [
            Err(ErrorKind::TooLarge),
            Err(ErrorKind::NotFound),
            Err(ErrorKind::NotRegular),
            Err(ErrorKind::NotRegular),
            Err(ErrorKind::NotRegular),
            Err(ErrorKind::Sensitive),
            Err(ErrorKind::Sensitive),
            Ok(3),
        ]
    );
    assert_eq!(hash(&config(), vec![], 100, vec![]), []);
}

#[test]
fn hash_files_answers_in_batches() {
    let t = fixture("hashbatches");
    let mut paths = vec![t.bytes("sub/a.conf"); 1000];
    paths.push(t.bytes("nope"));
    let (_, _, resp) = session(&[hash_request(paths, 100, vec![]), Request::End]);
    let sizes: Vec<_> = resp
        .iter()
        .map(|r| match r {
            Response::Hashes(v) => v.len(),
            _ => 0,
        })
        .collect();
    assert_eq!(sizes, [500, 500, 1, 0]);
}

// The check for the end of the session, after 256 chunks, changes the file.
#[test]
fn hash_files_shows_a_change_while_the_file_was_read() {
    use std::os::unix::fs::MetadataExt;
    static FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let t = TempDir::new("hashchange");
    let f = std::fs::File::create(t.path("f")).unwrap();
    f.set_len(256 << 16).unwrap();
    f.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
    FILE.set(t.path("f")).unwrap();
    let changing = Config {
        output_closed: || {
            let f = std::fs::File::options()
                .write(true)
                .open(FILE.get().unwrap());
            f.unwrap().set_len((256 << 16) + 1).unwrap();
            false
        },
        ..config()
    };
    let hashed = hash(&changing, vec![t.bytes("f")], u64::MAX, vec![]);
    let (_, state) = hashed[0].unwrap();
    let m = std::fs::metadata(t.path("f")).unwrap();
    assert_eq!((state.size, state.mtime.0), ((256 << 16) + 1, m.mtime()));
    assert_ne!(state.mtime.0, 0);
}

// The check for the end of the session, after the first file, renames the directory.
#[test]
fn hash_files_keeps_the_directory_open() {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let t = fixture("hashdir");
    DIR.set(t.path("sub")).unwrap();
    let renaming = Config {
        output_closed: || {
            let dir = DIR.get().unwrap();
            let _ = std::fs::rename(dir, dir.with_extension("renamed"));
            false
        },
        ..config()
    };
    let paths = ["sub/a.conf", "sub/a.conf", "big", "sub/a.conf"];
    let found: Vec<_> = hash(&renaming, paths.map(|p| t.bytes(p)).to_vec(), 5000, vec![])
        .into_iter()
        .map(|a| a.map(|(_, state)| state.size))
        .collect();
    assert_eq!(found, [Ok(3), Ok(3), Ok(5000), Err(ErrorKind::NotFound)]);
}

// The check for the end of the session, after the first file, replaces the directory.
#[test]
fn hash_files_finds_a_replaced_directory() {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let t = fixture("hashreplaced");
    std::fs::write(t.path("sub/gone"), b"gone").unwrap();
    std::fs::create_dir(t.path("sub.new")).unwrap();
    std::fs::write(t.path("sub.new/a.conf"), b"after").unwrap();
    DIR.set(t.path("sub")).unwrap();
    let replacing = Config {
        output_closed: || {
            let dir = DIR.get().unwrap();
            let new = dir.with_extension("new");
            if new.exists() {
                std::fs::remove_dir_all(dir).unwrap();
                std::fs::rename(new, dir).unwrap();
            }
            false
        },
        ..config()
    };
    let paths = ["sub/a.conf", "sub/a.conf", "sub/gone", "sub/a.conf"];
    let found: Vec<_> = hash(&replacing, paths.map(|p| t.bytes(p)).to_vec(), 100, vec![])
        .into_iter()
        .map(|a| a.map(|(_, state)| state.size))
        .collect();
    assert_eq!(found, [Ok(3), Ok(5), Err(ErrorKind::NotFound), Ok(5)]);
}

// Half of the chunks are read before the session ends, the other file not at all.
#[test]
fn hash_files_stops_when_the_session_has_ended() {
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("hashclosed");
    let f = std::fs::File::create(t.path("f")).unwrap();
    f.set_len(512 << 16).unwrap();
    let closed = Config {
        output_closed: || {
            CHECKS.fetch_add(1, Ordering::SeqCst);
            true
        },
        ..config()
    };
    let req = hash_request(vec![t.bytes("f"), t.bytes("f")], u64::MAX, vec![]);
    let (r, _, resp) = session_in(&closed, &[req, Request::End]);
    assert_eq!(r, Err("cannot write to stdout: session closed".into()));
    assert_eq!(resp, []);
    assert_eq!(CHECKS.load(Ordering::SeqCst), 1);
}

// Checked 4 times in the file, of 1024 chunks, and once after it: the second check comes 10 seconds after the hello.
#[test]
fn hash_files_shows_that_it_is_alive() {
    let t = TempDir::new("hashalive");
    let f = std::fs::File::create(t.path("f")).unwrap();
    f.set_len(1024 << 16).unwrap();
    let req = hash_request(vec![t.bytes("f")], u64::MAX, vec![]);
    let (r, _, resp) = session_in(&ticking(config()), &[req, Request::End]);
    assert_eq!(r, Ok(End::Request));
    assert_eq!(resp[..2], [Response::Alive, Response::Alive]);
    assert!(matches!(&resp[2..], [Response::Hashes(v), Response::Bye] if v.len() == 1));
}

// The path and 159 files: checked 5 times, at every 32nd entry.
#[test]
fn walk_shows_that_it_is_alive() {
    let t = TempDir::new("walkalive");
    for i in 0..159 {
        std::fs::write(t.path(&format!("f{i:03}")), b"").unwrap();
    }
    let req = WalkRequest {
        path: t.bytes(""),
        ..Default::default()
    };
    let (r, _, resp) = session_in(&ticking(config()), &[Request::Walk(req), Request::End]);
    assert_eq!(r, Ok(End::Request));
    assert_eq!(resp[..2], [Response::Alive, Response::Alive]);
    assert!(matches!(
        &resp[2..],
        [Response::Entries(v), Response::WalkEnd, Response::Bye] if v.len() == 160
    ));
}

#[test]
fn the_scan_for_hard_links_shows_that_it_is_alive() {
    let t = TempDir::new("scanalive");
    for name in ["f1", "f2", "f3", "f4", "f5", "plain"] {
        std::fs::write(t.path(name), name).unwrap();
    }
    let req = read_request(t.bytes("plain"), 100, vec![t.pattern("f*")], false);
    let (r, _, resp) = session_in(&ticking(scanning(&t)), &[req, Request::End]);
    assert_eq!(r, Ok(End::Request));
    assert_eq!(
        resp,
        [
            Response::Alive,
            Response::Alive,
            Response::Chunk(b"plain".to_vec()),
            Response::ChunkEnd,
            Response::Bye
        ]
    );
}

// After each of the 3 chunks, and after the file.
#[test]
fn hash_files_looks_at_the_clock_after_every_chunk() {
    let t = TempDir::new("hashdue");
    let f = std::fs::File::create(t.path("f")).unwrap();
    f.set_len(3 << 16).unwrap();
    let req = hash_request(vec![t.bytes("f")], u64::MAX, vec![]);
    let (r, _, resp) = session_in(&always_due(config()), &[req, Request::End]);
    assert_eq!(r, Ok(End::Request));
    assert_eq!(resp[..4], [const { Response::Alive }; 4]);
    assert!(matches!(&resp[4..], [Response::Hashes(_), Response::Bye]));
}

// For the path, for each of the 3 names while the directory is read, and for each of them again when the walk looks at it.
#[test]
fn walk_looks_at_the_clock_after_every_name() {
    let t = TempDir::new("walkdue");
    for name in ["f1", "f2", "f3"] {
        std::fs::write(t.path(name), b"").unwrap();
    }
    let req = WalkRequest {
        path: t.bytes(""),
        ..Default::default()
    };
    let (r, _, resp) = session_in(&always_due(config()), &[Request::Walk(req), Request::End]);
    assert_eq!(r, Ok(End::Request));
    assert_eq!(resp[..7], [const { Response::Alive }; 7]);
    assert!(matches!(
        &resp[7..],
        [Response::Entries(_), Response::WalkEnd, Response::Bye]
    ));
}

// No pattern reaches a name in the directory, so the clock is looked at only while it is read.
#[test]
fn the_scan_for_hard_links_looks_at_the_clock_after_every_name_it_reads() {
    let t = TempDir::new("scandue");
    for name in ["f1", "f2", "plain"] {
        std::fs::write(t.path(name), name).unwrap();
    }
    let req = read_request(t.bytes("plain"), 100, vec![t.pattern("x/y")], false);
    let (r, _, resp) = session_in(&always_due(scanning(&t)), &[req, Request::End]);
    assert_eq!(r, Ok(End::Request));
    assert_eq!(resp[..3], [const { Response::Alive }; 3]);
    assert!(matches!(
        &resp[3..],
        [Response::Chunk(_), Response::ChunkEnd, Response::Bye]
    ));
}

// 3 checks, 15 seconds in all, but never 10 seconds after a batch.
#[test]
fn an_answer_restarts_the_time() {
    let t = TempDir::new("restart");
    for i in 0..99 {
        std::fs::write(t.path(&format!("f{i:02}")), b"").unwrap();
    }
    let req = WalkRequest {
        path: t.bytes(""),
        batch_size: 10,
        ..Default::default()
    };
    let (r, _, resp) = session_in(&ticking(config()), &[Request::Walk(req), Request::End]);
    assert_eq!(r, Ok(End::Request));
    assert_eq!(resp.len(), 12);
    assert!(!resp.contains(&Response::Alive));
}

#[test]
fn no_sign_of_life_after_the_session_has_ended() {
    let t = fixture("closedalive");
    let closed = Config {
        output_closed: || true,
        ..always_due(config())
    };
    let req = hash_request(vec![t.bytes("big")], u64::MAX, vec![]);
    let (r, _, resp) = session_in(&closed, &[req, Request::End]);
    assert_eq!(r, Err("cannot write to stdout: session closed".into()));
    assert_eq!(resp, []);
}

// Fails once, at the frame after the hello.
struct FailsOnce(usize);

impl Write for FailsOnce {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0 += 1;
        if self.0 == 2 {
            return Err(io::Error::other("gone"));
        }
        Ok(())
    }
}

// In each request, the second check comes before the first message of the answer: between two files, in a file, and in the scan.
#[test]
fn a_sign_of_life_that_cannot_be_written_ends_the_session() {
    let t = TempDir::new("failedalive");
    let f = std::fs::File::create(t.path("f1")).unwrap();
    f.set_len(512 << 16).unwrap();
    for name in ["f2", "plain"] {
        std::fs::write(t.path(name), name).unwrap();
    }
    let hash_files = hash_request(vec![t.bytes("f2"), t.bytes("plain")], u64::MAX, vec![]);
    let walk = Request::Walk(WalkRequest {
        max_hash_size: u64::MAX,
        ..hashed_walk(t.bytes(""), vec![])
    });
    let scan = read_request(t.bytes("plain"), 100, vec![t.pattern("f*")], false);
    for (name, config, req) in [
        ("hash_files", config(), hash_files),
        ("walk", config(), walk),
        ("scan", scanning(&t), scan),
    ] {
        let mut input = Cursor::new(frames(Some(hello()), &[req, Request::End]));
        let mut output = FailsOnce(0);
        let r = session::run(&mut input, &mut output, &ticking(config));
        assert_eq!(r, Err("cannot write to stdout: gone".into()), "{name}");
        assert_eq!(output.0, 2, "{name}");
    }
}

#[test]
fn read_file_limits_and_errors() {
    let t = fixture("readlimits");
    assert_eq!(
        read(t.bytes("big"), 5000, vec![], false).map(|d| d.len()),
        Ok(5000)
    );
    assert_eq!(
        read(t.bytes("nodir/x"), 100, vec![], false),
        Err(ErrorKind::NotFound)
    );
    let long = format!("{}/{}", t.0.display(), "n".repeat(300));
    assert_eq!(
        read(long.into_bytes(), 100, vec![], false),
        Err(ErrorKind::Io)
    );
    assert_eq!(MAX_READ, 64 << 20);
}

#[test]
fn sensitive_patterns_apply_per_request() {
    let t = fixture("perrequest");
    let req = |extra| read_request(t.bytes("sub/a.conf"), 100, extra, false);
    let (_, _, resp) = session(&[req(vec![]), req(vec![t.pattern("sub")]), Request::End]);
    assert!(matches!(
        &resp[..2],
        [Response::Chunk(_), Response::ChunkEnd]
    ));
    assert!(matches!(
        &resp[2..],
        [
            Response::Error {
                kind: ErrorKind::Sensitive,
                ..
            },
            Response::Bye
        ]
    ));
}

#[test]
fn walk_reports_long_link_targets() {
    let t = TempDir::new("longlink");
    let target = format!("/{}", "x/".repeat(2000));
    symlink(&target, t.path("l")).unwrap();
    let (entries, _, _) = walk(WalkRequest {
        path: t.bytes(""),
        ..Default::default()
    });
    assert_eq!(
        find(&entries, &t.bytes("l")).link_target.as_deref(),
        Some(target.as_bytes())
    );
}

// Restores the mode of a directory the test made unreadable, also when the test panics.
struct Restore(PathBuf);

impl Drop for Restore {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

// Removes the fixtures of the test below that a killed run left behind, which `remove_dir_all` cannot remove while their `d` is not
// searchable. A fixture of a process that still runs stays.
fn remove_old_unstatable_fixtures() {
    use std::os::unix::fs::PermissionsExt;
    let Ok(entries) = std::fs::read_dir(env!("CARGO_TARGET_TMPDIR")) else {
        return;
    };
    let own = std::process::id().to_string();
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|n| {
            n.strip_prefix("parity-test-")?
                .strip_suffix("-exclude-unstatable")
        }) else {
            continue;
        };
        if pid != own && std::path::Path::new("/proc").join(pid).exists() {
            continue;
        }
        let _ =
            std::fs::set_permissions(e.path().join("d"), std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(e.path());
    }
}

// Excluded as a file, lifted as a directory, so only the stat can decide what `d/f` is. A stat that fails is an error, whatever `d/f` is.
#[test]
fn walk_reports_an_entry_that_only_the_stat_could_exclude() {
    use std::os::unix::fs::PermissionsExt;
    remove_old_unstatable_fixtures();
    for is_dir in [false, true] {
        let t = TempDir::new("exclude-unstatable");
        std::fs::create_dir(t.path("d")).unwrap();
        if is_dir {
            std::fs::create_dir(t.path("d/f")).unwrap();
        } else {
            std::fs::write(t.path("d/f"), b"").unwrap();
        }
        let _restore = Restore(t.path("d"));
        // Readable but not searchable: the stat fails unless the test runs as root.
        std::fs::set_permissions(t.path("d"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let stated = std::fs::symlink_metadata(t.path("d/f")).is_ok();
        let (entries, errors, _) = walk(WalkRequest {
            path: t.bytes(""),
            excludes: vec![t.pattern("d/f"), t.negated("d/f/")],
            ..Default::default()
        });
        let error_paths: Vec<_> = errors.iter().map(|(p, _)| p.clone()).collect();
        let (paths, error_paths_expected) = match (stated, is_dir) {
            (false, _) => (vec!["", "/d"], vec![t.bytes("d/f")]),
            (true, false) => (vec!["", "/d"], vec![]),
            (true, true) => (vec!["", "/d", "/d/f"], vec![]),
        };
        assert_eq!(error_paths, error_paths_expected, "{is_dir} {errors:?}");
        assert_eq!(rel_paths(&t, &entries), paths, "{is_dir}");
    }
}

// Moves the directory `s` of `t` so far down that its path has `len` bytes, and returns that path. What is in it can have a path that is too
// long to create.
fn move_deep(t: &TempDir, len: usize) -> PathBuf {
    let parent = len - "/s".len();
    let mut chain = t.0.join("chain");
    while parent - chain.as_os_str().len() - 1 > 100 {
        chain.push("n".repeat(99));
    }
    let rest = parent - chain.as_os_str().len() - 1;
    chain.push("m".repeat(rest));
    std::fs::create_dir_all(&chain).unwrap();
    let deep = chain.join("s");
    std::fs::rename(t.path("s"), &deep).unwrap();
    assert_eq!(deep.as_os_str().len(), len);
    deep
}

// The order the CLI insists on (docs/protocol.md, Session), with the errors in their place between the entries.
#[test]
fn walk_sends_entries_and_errors_in_order() {
    let t = TempDir::new("order");
    // By bytes of the whole path, `d-b` and `d.b` would come before `d/x`.
    std::fs::create_dir_all(t.path("s/d/x")).unwrap();
    let long = "l".repeat(20);
    for f in ["s/d-b", "s/d.b", "s/e", &format!("s/d/{long}")] {
        std::fs::write(t.path(f), b"").unwrap();
    }
    let start = move_deep(&t, 4080);
    let req = WalkRequest {
        path: start.as_os_str().as_bytes().to_vec(),
        batch_size: 3,
        ..Default::default()
    };
    let (r, _, resp) = session_in(&config(), &[Request::Walk(req), Request::End]);
    assert_eq!(r, Ok(End::Request));
    let below = |p: &[u8]| String::from_utf8(p[4080..].to_vec()).unwrap();
    let got: Vec<_> = resp
        .iter()
        .map(|r| match r {
            Response::Entries(v) => v.iter().map(|e| below(&e.path)).collect(),
            Response::WalkError { path, message } => vec![below(path), message.clone()],
            Response::WalkEnd => vec!["end".into()],
            Response::Bye => vec!["bye".into()],
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let expected: [&[&str]; 6] = [
        &["", "/d"],
        &[&format!("/d/{long}"), "path too long"],
        &["/d/x", "/d-b", "/d.b"],
        &["/e"],
        &["end"],
        &["bye"],
    ];
    assert_eq!(got, expected);
}

// An excluded child is skipped before its path length is checked and before any stat.
#[test]
fn walk_skips_an_excluded_child_whose_path_is_too_long() {
    let t = TempDir::new("exclude-too-long");
    std::fs::create_dir_all(t.path("s/x")).unwrap();
    // `deep/x` has 4097 bytes.
    let deep = move_deep(&t, 4095);
    let walk_deep = |excludes| {
        walk(WalkRequest {
            path: deep.as_os_str().as_bytes().to_vec(),
            excludes,
            ..Default::default()
        })
    };
    let (_, errors, _) = walk_deep(vec![]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].1, "path too long");
    let (entries, errors, _) = walk_deep(vec![t.pattern("**/x")]);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(entries.len(), 1);
}
