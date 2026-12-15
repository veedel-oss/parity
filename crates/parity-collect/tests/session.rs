//! Collect mode over byte streams. The root check is bypassed by calling the
//! session directly; everything else is the real code path.

use std::io::{self, Cursor, Write};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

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
    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
    // A pattern for `rel` below the fixture, whose own path is escaped: a `*`, `?`, `[`, `\` or space in it is literal.
    fn pattern(&self, rel: &str) -> Vec<u8> {
        let mut p = escape(&self.bytes(""));
        p.push(b'/');
        p.extend_from_slice(rel.as_bytes());
        p
    }
    fn bytes(&self, rel: &str) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt;
        let p = if rel.is_empty() {
            self.0.clone()
        } else {
            self.path(rel)
        };
        p.as_os_str().as_bytes().to_vec()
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
        working_interval: Duration::from_secs(3600),
    }
}

// Sends `Working` at every progress point.
fn working(config: Config) -> Config {
    Config {
        working_interval: Duration::ZERO,
        ..config
    }
}

fn count_working(resp: &[Response]) -> usize {
    resp.iter().filter(|r| **r == Response::Working).count()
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
    session_in(&config(), Some(hello()), reqs)
}

fn session_with(
    hello: Option<Hello>,
    reqs: &[Request],
) -> (Result<End, String>, Hello, Vec<Response>) {
    session_in(&config(), hello, reqs)
}

fn session_in(
    config: &Config,
    hello: Option<Hello>,
    reqs: &[Request],
) -> (Result<End, String>, Hello, Vec<Response>) {
    let mut input = Cursor::new(frames(hello, reqs));
    let mut output = Vec::new();
    let r = session::run(&mut input, &mut output, config);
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
    let (r, _, resp) = session_with(None, &[]);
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
        let (r, _, resp) = session_with(Some(h(major, minor)), &[Request::Ping { nonce: 1 }]);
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
    let mut output = Vec::new();
    assert!(session::run(&mut Cursor::new(buf), &mut output, &config()).is_err());
    let mut out = &output[..];
    read_frame(&mut out, MAX_FRAME).unwrap();
    let r = Response::decode(&read_frame(&mut out, MAX_FRAME).unwrap().unwrap()).unwrap();
    assert!(matches!(
        r,
        Response::Error {
            kind: ErrorKind::InvalidRequest,
            ..
        }
    ));
    assert!(read_frame(&mut out, MAX_FRAME).unwrap().is_none());
}

#[test]
fn oversized_request_is_rejected() {
    let mut buf = frames(Some(hello()), &[]);
    buf.extend_from_slice(&(u32::try_from(MAX_REQUEST_FRAME).unwrap() + 1).to_be_bytes());
    let mut output = Vec::new();
    assert!(session::run(&mut Cursor::new(buf), &mut output, &config()).is_err());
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
    let (r, _, resp) = session_in(config, Some(hello()), &[Request::Walk(req), Request::End]);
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
    assert!(a.mtime.is_some());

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

    for p in ["secret", "secret/key"] {
        let s = find(&entries, &t.bytes(p));
        assert!(s.sensitive);
        assert_eq!((s.size, s.mtime, &s.link_target), (None, None, &None));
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
    let (entries, errors, _) = walk(WalkRequest {
        path: t.bytes(""),
        excludes: vec![t.pattern("lib/*/tmp"), t.pattern("lib/d*/data/f")],
        ..Default::default()
    });
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        rel_paths(&t, &entries),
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
    let mut negated = b"!".to_vec();
    negated.extend(t.pattern("lib/keep"));
    assert_eq!(
        walk_with(&t, "", vec![t.pattern("lib/*"), negated]),
        ["", "/lib", "/lib/keep", "/lib/keep/f"]
    );
}

#[test]
fn walk_lifts_nothing_below_an_excluded_directory() {
    let t = TempDir::new("exclude-not-lifted");
    std::fs::create_dir_all(t.path("lib/keep")).unwrap();
    std::fs::write(t.path("lib/keep/f"), b"").unwrap();
    let mut negated = b"!".to_vec();
    negated.extend(t.pattern("lib/keep"));
    assert_eq!(walk_with(&t, "", vec![t.pattern("lib"), negated]), [""]);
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
    // The session ends while the 16th entry is walked: the batch of the first 10 is sent, nothing after it, and the session ends
    // with an error instead of walking on until the next write fails. One check for the start and one after reading the directory,
    // then two per file, after its stat and for its entry: the entry of the 15th file is the 32nd check.
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("closed");
    for i in 0..25 {
        std::fs::write(t.path(&format!("f{i:02}")), b"").unwrap();
    }
    let closed = Config {
        output_closed: || CHECKS.fetch_add(1, Ordering::SeqCst) >= 31,
        ..config()
    };
    let req = WalkRequest {
        path: t.bytes(""),
        batch_size: 10,
        ..Default::default()
    };
    let (r, _, resp) = session_in(&closed, Some(hello()), &[Request::Walk(req), Request::End]);
    assert!(r.is_err());
    assert!(matches!(&resp[..], [Response::Entries(v)] if v.len() == 10));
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
    // The opt-in covers metadata only, never the hash.
    assert_eq!(k.hash, HashState::Withheld);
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

fn read_in(
    config: &Config,
    p: Vec<u8>,
    max: u64,
    extra: Vec<Vec<u8>>,
    metadata: bool,
) -> Result<Vec<u8>, ErrorKind> {
    let (_, _, resp) = session_in(
        config,
        Some(hello()),
        &[Request::ReadFile(ReadFileRequest {
            path: p,
            max_size: max,
            sensitive: SensitivePolicy { extra, metadata },
        })],
    );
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
    let (_, _, resp) = session_in(&present, Some(hello()), &[Request::DpkgStatus]);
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
    let (_, _, resp) = session_in(&missing, Some(hello()), &[Request::DpkgStatus]);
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
        let f = std::fs::File::open(if p.is_empty() { t.0.clone() } else { t.path(p) }).unwrap();
        f.set_times(std::fs::FileTimes::new().set_accessed(old))
            .unwrap();
    }
    let atimes = || -> Vec<i64> {
        paths
            .iter()
            .map(|p| {
                std::fs::symlink_metadata(if p.is_empty() { t.0.clone() } else { t.path(p) })
                    .unwrap()
                    .atime()
            })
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
    assert_eq!(atimes(), before);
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
    let (entries, _, _) = walk_in(
        &c,
        WalkRequest {
            path: t.bytes(""),
            hash: true,
            max_hash_size: 100,
            sensitive: SensitivePolicy {
                extra,
                metadata: false,
            },
            ..Default::default()
        },
    );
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
        let (entries, _, _) = walk_in(
            &c,
            WalkRequest {
                path: t.bytes("sub"),
                hash: true,
                max_hash_size: 100,
                sensitive: SensitivePolicy {
                    extra,
                    metadata: false,
                },
                ..Default::default()
            },
        );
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
    let read = |p: &str| {
        Request::ReadFile(ReadFileRequest {
            path: t.bytes(p),
            max_size: 100,
            sensitive: SensitivePolicy {
                extra: extra.clone(),
                metadata: false,
            },
        })
    };
    let walk = WalkRequest {
        path: t.bytes(""),
        hash: true,
        max_hash_size: 100,
        sensitive: SensitivePolicy {
            extra: extra.clone(),
            metadata: false,
        },
        ..Default::default()
    };
    let mut input = Then {
        first: Cursor::new(frames(Some(hello()), &[read("secret/key")])),
        between: Some(|| std::fs::hard_link(t.path("secret/key"), t.path("innocent")).unwrap()),
        rest: Cursor::new(frames(
            None,
            &[read("innocent"), Request::Walk(walk), Request::End],
        )),
    };
    let mut output = Vec::new();
    assert_eq!(
        session::run(&mut input, &mut output, &scanning(&t)),
        Ok(End::Request)
    );
    let mut out = &output[..];
    read_frame(&mut out, MAX_FRAME).unwrap();
    let (mut kinds, mut entries) = (Vec::new(), Vec::new());
    while let Some(f) = read_frame(&mut out, MAX_FRAME).unwrap() {
        match Response::decode(&f).unwrap() {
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

#[test]
fn a_lifted_file_is_not_sensitive() {
    let t = TempDir::new("lifted");
    let c = scanning(&t);
    std::fs::create_dir(t.path("s")).unwrap();
    for name in ["open", "other"] {
        std::fs::write(t.path(&format!("s/{name}")), name).unwrap();
        std::fs::hard_link(t.path(&format!("s/{name}")), t.path(name)).unwrap();
    }
    let lifted = [b"!".as_slice(), &t.pattern("s/open")].concat();
    let extra = vec![t.pattern("s/*"), lifted];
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
    // Closed at the seventh check: one after reading each of the 3 directories and one before each of the 3 names the scan stats.
    let counting = Config {
        output_closed: || CHECKS.fetch_add(1, Ordering::SeqCst) >= 6,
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
    assert_eq!(CHECKS.load(Ordering::SeqCst), 3 + 3);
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
    let lift = vec![[b"!".as_slice(), &t.pattern("secret/key")].concat()];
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
    let (r, _, resp) = session_in(
        &closed,
        Some(hello()),
        &[
            Request::ReadFile(ReadFileRequest {
                path: t.bytes("sub/a.conf"),
                max_size: 100,
                sensitive: SensitivePolicy {
                    extra: vec![t.pattern("secret")],
                    metadata: false,
                },
            }),
            Request::End,
        ],
    );
    // Collect mode stops at once, without an answer to a CLI that is gone.
    assert!(r.unwrap_err().starts_with("cannot write to stdout: "));
    assert_eq!(resp, []);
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
    let (r, _, resp) = session_in(
        &counting,
        Some(hello()),
        &[
            Request::ReadFile(ReadFileRequest {
                path: t.bytes("plain"),
                max_size: 100,
                sensitive: SensitivePolicy {
                    extra: vec![t.pattern("f*")],
                    metadata: false,
                },
            }),
            Request::End,
        ],
    );
    // Collect mode stops at once, without an answer to a CLI that is gone.
    assert!(r.unwrap_err().starts_with("cannot write to stdout: "));
    assert_eq!(resp, []);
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
fn walk_hash_checks_the_session_after_every_chunk() {
    // One check per entry, one after reading the directory, one after the stat and one after the open of each file, and one per
    // chunk of 64 KiB while hashing: the path and two files, of 1 and 2 chunks.
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("closedchecks");
    for (name, chunks) in [("a", 1), ("b", 2)] {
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
    let (r, _, _) = session_in(
        &counting,
        Some(hello()),
        &[Request::Walk(req), Request::End],
    );
    assert!(r.is_ok());
    assert_eq!(CHECKS.load(Ordering::SeqCst), 3 + 1 + 2 + 2 + 3);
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
    let req = |extra: Vec<Vec<u8>>| {
        Request::ReadFile(ReadFileRequest {
            path: t.bytes("sub/a.conf"),
            max_size: 100,
            sensitive: SensitivePolicy {
                extra,
                metadata: false,
            },
        })
    };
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
        let mut lift = b"!".to_vec();
        lift.extend(t.pattern("d/f/"));
        let (entries, errors, _) = walk(WalkRequest {
            path: t.bytes(""),
            excludes: vec![t.pattern("d/f"), lift],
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

// An excluded child is skipped before its path length is checked and before any stat.
#[test]
fn walk_skips_an_excluded_child_whose_path_is_too_long() {
    use std::os::unix::ffi::OsStrExt;
    let t = TempDir::new("exclude-too-long");
    // `start/x` is two bytes too long for a path: build `s/x` short and rename `s` below a chain of directories.
    std::fs::create_dir_all(t.path("s/x")).unwrap();
    let mut chain = t.0.join("chain");
    while 4093 - chain.as_os_str().len() - 1 > 100 {
        chain.push("n".repeat(99));
    }
    let rest = 4093 - chain.as_os_str().len() - 1;
    chain.push("m".repeat(rest));
    assert_eq!(chain.as_os_str().len(), 4093);
    std::fs::create_dir_all(&chain).unwrap();
    let deep = chain.join("s");
    std::fs::rename(t.path("s"), &deep).unwrap();
    assert_eq!(deep.as_os_str().len(), 4095);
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

#[test]
fn working_during_walk() {
    let t = fixture("working");
    let req = Request::Walk(WalkRequest {
        path: t.bytes("sub"),
        hash: true,
        max_hash_size: 1 << 20,
        ..Default::default()
    });
    let reqs = [req, Request::End];
    let (r, _, quiet) = session_in(&config(), Some(hello()), &reqs);
    assert_eq!(r, Ok(End::Request));
    let (r, _, resp) = session_in(&working(config()), Some(hello()), &reqs);
    assert_eq!(r, Ok(End::Request));
    let end = resp.iter().position(|r| *r == Response::WalkEnd).unwrap();
    assert!(count_working(&resp[..end]) > 0);
    let without: Vec<Response> = resp
        .into_iter()
        .filter(|r| *r != Response::Working)
        .collect();
    assert_eq!(without, quiet);
}

#[test]
fn working_during_hash() {
    let t = TempDir::new("workinghash");
    std::fs::write(t.path("f"), vec![7u8; 3 << 16]).unwrap();
    let req = Request::Walk(WalkRequest {
        path: t.bytes(""),
        hash: true,
        max_hash_size: 4 << 20,
        ..Default::default()
    });
    let (r, _, resp) = session_in(&working(config()), Some(hello()), &[req, Request::End]);
    assert_eq!(r, Ok(End::Request));
    // One for each of the 2 entries, one after reading the directory, one after the stat and one after the open of the file, and 3
    // from the hash, one per chunk of 64 KiB.
    assert_eq!(count_working(&resp), 2 + 1 + 1 + 1 + 3);
}

#[test]
fn working_during_large_directory() {
    let t = TempDir::new("workingdir");
    for i in 0..2000 {
        std::fs::write(t.path(&format!("f{i:04}")), b"").unwrap();
    }
    std::fs::create_dir(t.path("s")).unwrap();
    for i in 0..3 {
        std::fs::write(t.path(&format!("s/k{i}")), b"k").unwrap();
    }
    let req = Request::ReadFile(ReadFileRequest {
        path: t.bytes("f0000"),
        max_size: 100,
        sensitive: SensitivePolicy {
            extra: vec![t.pattern("s")],
            metadata: false,
        },
    });
    let (r, _, resp) = session_in(&working(scanning(&t)), Some(hello()), &[req, Request::End]);
    assert_eq!(r, Ok(End::Request));
    // The scan reads 2001 names at the start, one every 1000 of them and one after it read them all, skips the 2000 no rule
    // reaches, one every 1000 of them, stats `s`, reads its names and stats them; reading the file sends only chunks.
    assert_eq!(count_working(&resp), 2 + 1 + 2 + 1 + 1 + 3);
}

#[test]
fn working_while_stats_find_only_excluded_directories() {
    let t = TempDir::new("workingexcluded");
    for i in 0..5 {
        std::fs::create_dir(t.path(&format!("d{i}"))).unwrap();
    }
    let req = Request::Walk(WalkRequest {
        path: t.bytes(""),
        excludes: vec![t.pattern("*/")],
        ..Default::default()
    });
    let (r, _, resp) = session_in(&working(config()), Some(hello()), &[req, Request::End]);
    assert_eq!(r, Ok(End::Request));
    // One for the start, one after reading the directory, and one for each directory whose stat shows that it is excluded.
    assert_eq!(count_working(&resp), 1 + 1 + 5);
}
