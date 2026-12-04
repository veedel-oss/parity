//! Collect mode over byte streams. The root check is bypassed by calling the
//! session directly; everything else is the real code path.

use std::io::{self, Cursor, Write};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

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

// No built-in sensitive patterns and a dpkg database that does not exist:
// nothing outside the fixtures is read. Tests of these set their own.
fn config() -> Config {
    Config {
        dpkg_status: b"/nonexistent/parity-test/dpkg-status".to_vec(),
        sensitive: Vec::new(),
        output_closed: || false,
    }
}

// Runs a session and returns its result, the collect hello and the responses.
fn session(reqs: &[Request]) -> (Result<End, String>, Hello, Vec<Response>) {
    session_in(&config(), Some(Hello::current()), reqs)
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
    assert_eq!(h, Hello::current());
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
    let h = Hello {
        protocol: PROTOCOL_VERSION + 1,
        version: "9.9.9".into(),
    };
    let (r, _, resp) = session_with(Some(h), &[Request::Ping { nonce: 1 }]);
    let e = r.unwrap_err();
    assert!(
        e.contains("9.9.9") && e.contains(env!("CARGO_PKG_VERSION")),
        "{e}"
    );
    assert_eq!(resp, Vec::<Response>::new());
}

#[test]
fn invalid_request_ends_session() {
    let mut buf = frames(Some(Hello::current()), &[]);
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
    let mut buf = frames(Some(Hello::current()), &[]);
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
    let mut input = Cursor::new(frames(
        Some(Hello::current()),
        &[Request::Ping { nonce: 1 }],
    ));
    assert!(session::run(&mut input, &mut Broken, &config()).is_err());
}

type WalkErrors = Vec<(Vec<u8>, String)>;

// The entries within the roots, without the directories above them.
fn walk(req: WalkRequest) -> (Vec<Entry>, WalkErrors, usize) {
    let roots = req.roots.clone();
    let (mut entries, errors, batches) = walk_all(req);
    entries.retain(|e| roots.iter().any(|r| within(&e.path, r)));
    (entries, errors, batches)
}

fn within(p: &[u8], root: &[u8]) -> bool {
    p.starts_with(root) && (p.len() == root.len() || p[root.len()] == b'/')
}

// The number of directories above an absolute path.
fn above(p: &[u8]) -> usize {
    p.split(|&b| b == b'/').filter(|c| !c.is_empty()).count() - 1
}

fn walk_all(req: WalkRequest) -> (Vec<Entry>, WalkErrors, usize) {
    let (r, _, resp) = session(&[Request::Walk(req), Request::End]);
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
        roots: vec![t.bytes("")],
        excludes: vec![t.bytes("skip")],
        hash: true,
        max_hash_size: 1000,
        sensitive: SensitivePolicy {
            extra: vec![t.bytes("secret")],
            metadata: false,
        },
        batch_size: 2,
    });
    assert!(errors.is_empty(), "{errors:?}");

    let root = find(&entries, &t.bytes(""));
    assert_eq!(root.kind, FileKind::Directory);
    assert_eq!(entries[0].path, t.bytes(""), "pre-order, root first");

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
        roots: vec![t.bytes("")],
        excludes: vec![t.bytes("lib/*/tmp"), t.bytes("lib/d*/data/f")],
        ..Default::default()
    });
    assert!(errors.is_empty(), "{errors:?}");
    let mut paths: Vec<String> = entries
        .iter()
        .map(|e| String::from_utf8_lossy(&e.path[t.bytes("").len()..]).into_owned())
        .collect();
    paths.sort();
    assert_eq!(
        paths,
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

#[test]
fn walk_streams_in_batches() {
    let t = TempDir::new("batches");
    for i in 0..25 {
        std::fs::write(t.path(&format!("f{i:02}")), b"").unwrap();
    }
    let (entries, _, batches) = walk(WalkRequest {
        roots: vec![t.bytes("")],
        batch_size: 10,
        ..Default::default()
    });
    assert_eq!(entries.len(), 26);
    assert_eq!(batches, (26 + above(&t.bytes(""))).div_ceil(10));
    let mut sorted = entries.clone();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(entries, sorted, "names are sorted");
}

#[test]
fn walk_stops_when_the_session_has_ended() {
    // The session ends while the 16th entry is walked: the batch of the
    // first 10 is sent, nothing after it, and the session ends with an error
    // instead of walking on until the next write fails.
    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    let t = TempDir::new("closed");
    for i in 0..25 {
        std::fs::write(t.path(&format!("f{i:02}")), b"").unwrap();
    }
    let closed = Config {
        output_closed: || CHECKS.fetch_add(1, Ordering::SeqCst) >= 15,
        ..config()
    };
    let req = WalkRequest {
        roots: vec![t.bytes("")],
        batch_size: 10,
        ..Default::default()
    };
    let (r, _, resp) = session_in(
        &closed,
        Some(Hello::current()),
        &[Request::Walk(req), Request::End],
    );
    assert!(r.is_err());
    assert!(matches!(&resp[..], [Response::Entries(v)] if v.len() == 10));
}

#[test]
fn walk_sensitive_metadata_opt_in() {
    let t = fixture("optin");
    let (entries, _, _) = walk(WalkRequest {
        roots: vec![t.bytes("secret")],
        hash: true,
        max_hash_size: 1000,
        sensitive: SensitivePolicy {
            extra: vec![t.bytes("secret")],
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
        roots: vec![t.bytes("")],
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
fn walk_sends_the_directories_above_the_roots() {
    let t = fixture("above");
    let (entries, errors, _) = walk_all(WalkRequest {
        roots: vec![
            t.bytes("link/a.conf"),
            t.bytes("missing/x"),
            t.bytes("sub/a.conf"),
        ],
        ..Default::default()
    });
    assert!(errors.is_empty(), "{errors:?}");
    let paths: Vec<_> = entries.iter().map(|e| e.path.clone()).collect();
    let mut want = Vec::new();
    let mut p = Vec::new();
    for name in t.bytes("").split(|&b| b == b'/').filter(|c| !c.is_empty()) {
        p.push(b'/');
        p.extend_from_slice(name);
        want.push(p.clone());
    }
    want.extend([t.bytes("link"), t.bytes("sub"), t.bytes("sub/a.conf")]);
    assert_eq!(
        paths, want,
        "each once, down to the symlink, which is not followed"
    );
    assert_eq!(find(&entries, &t.bytes("link")).kind, FileKind::Symlink);
    assert_eq!(
        find(&entries, &t.bytes("link")).link_target.as_deref(),
        Some(&b"sub"[..])
    );
}

#[test]
fn walk_reports_an_error_above_the_root() {
    let t = fixture("aboveerror");
    let root = t.bytes(&format!("{}/x", "n".repeat(300)));
    let (entries, errors, _) = walk(WalkRequest {
        roots: vec![root.clone()],
        ..Default::default()
    });
    assert_eq!(entries, Vec::<Entry>::new());
    // From the libc the test runs with: glibc and musl word it differently.
    let message = io::Error::from_raw_os_error(libc::ENAMETOOLONG).to_string();
    assert_eq!(errors, [(root, message)]);
}

#[test]
fn walk_stops_at_a_file_above_the_root() {
    let t = fixture("abovefile");
    let (entries, errors, _) = walk_all(WalkRequest {
        roots: vec![t.bytes("big/x")],
        hash: true,
        max_hash_size: u64::MAX,
        ..Default::default()
    });
    assert!(errors.is_empty(), "{errors:?}");
    let last = entries.last().unwrap();
    assert_eq!(last.path, t.bytes("big"));
    assert!(matches!(last.hash, HashState::Xxh3(_)));
}

#[test]
fn walk_rejects_invalid_requests() {
    for roots in [
        vec![b"relative".to_vec()],
        vec![b"/a/../etc".to_vec()],
        vec![b"/x".to_vec(); 65],
    ] {
        let (_, _, resp) = session(&[Request::Walk(WalkRequest {
            roots,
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
        Some(Hello::current()),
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
    let extra = vec![t.bytes("secret")];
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
        sensitive: vec![t.bytes("secret"), t.bytes("sub/*.conf")],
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
    let (_, _, resp) = session_in(&present, Some(Hello::current()), &[Request::DpkgStatus]);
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
    let (_, _, resp) = session_in(&missing, Some(Hello::current()), &[Request::DpkgStatus]);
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
        roots: vec![t.bytes("")],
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
    std::fs::hard_link(t.path("secret/key"), t.path("innocent")).unwrap();
    let extra = vec![t.bytes("secret")];
    assert_eq!(
        read(t.bytes("innocent"), 100, extra.clone(), true),
        Err(ErrorKind::Sensitive)
    );
    let (entries, _, _) = walk(WalkRequest {
        roots: vec![t.bytes("innocent")],
        hash: true,
        max_hash_size: 100,
        sensitive: SensitivePolicy {
            extra,
            metadata: false,
        },
        ..Default::default()
    });
    assert!(entries[0].sensitive);
    assert_eq!(entries[0].hash, HashState::Withheld);
    assert_eq!(entries[0].size, None);
    // Found by a pattern with a star too.
    assert_eq!(
        read(t.bytes("innocent"), 100, vec![t.bytes("sec*")], false),
        Err(ErrorKind::Sensitive)
    );
    // Without the pattern it is an ordinary file.
    assert_eq!(
        read(t.bytes("innocent"), 100, vec![], false),
        Ok(b"hunter2".to_vec())
    );
}

#[test]
fn walk_hashes_only_on_request() {
    use std::os::unix::fs::PermissionsExt;
    let t = fixture("hashopts");
    std::fs::set_permissions(t.path("big"), std::fs::Permissions::from_mode(0o640)).unwrap();
    let req = |hash| WalkRequest {
        roots: vec![t.bytes("")],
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
        roots: vec![t.bytes("")],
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
    // One check per entry, and one per 256 chunks of 64 KiB while hashing:
    // the directories above the root, the root and two files, of 255 and
    // 256 chunks.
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
        roots: vec![t.bytes("")],
        hash: true,
        max_hash_size: u64::MAX,
        ..Default::default()
    };
    let (r, _, _) = session_in(
        &counting,
        Some(Hello::current()),
        &[Request::Walk(req), Request::End],
    );
    assert!(r.is_ok());
    assert_eq!(CHECKS.load(Ordering::SeqCst), 4 + above(&t.bytes("")));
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
    assert_eq!(session::MAX_READ, 64 << 20);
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
    let (_, _, resp) = session(&[req(vec![]), req(vec![t.bytes("sub")]), Request::End]);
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
        roots: vec![t.bytes("l")],
        ..Default::default()
    });
    assert_eq!(entries[0].link_target.as_deref(), Some(target.as_bytes()));
}
