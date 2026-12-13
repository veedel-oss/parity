//! Patterns built from the bytes that matter to the matcher, compared with
//! `git check-ignore` over a small tree: a difference from git is a bug. The
//! comparison test in tests/gitignore-comparison keeps the same tree and call.
#![no_main]

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::{env, fs};

use libfuzzer_sys::fuzz_target;
use parity_proto::pattern::RuleSet;

const DIRS: &[&[u8]] = &[b"a", b"a/b", b"a/b/c", b"a/x", b"d", b"e", b"e/f", b"x y"];

const FILES: &[&[u8]] = &[
    b"a/file",
    b"a/b/file",
    b"a/b/c/file",
    b"a/x/b",
    b"a/.dot",
    b"d/file",
    b"e/f/g",
    b"x y/f",
    b".dot",
    b"q",
    b"z",
    b"Z",
    b"ab",
    b"axb",
    b"a*b",
    b"a\\b",
    b"a[b",
    b"a]",
    b"a-b",
    b"tr",
    b"tr ",
    b"tab\t",
    b"caf\xe9",
    b"\xff",
];

const ALPHABET: &[u8] = b"/*?[]!^-\\:abx. ";
const END: u8 = 255;
const MAX_PATTERNS: usize = 8;

fn git(dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut command = Command::new("git");
    // An inherited GIT_DIR or GIT_CONFIG_PARAMETERS would point git at another repository or config.
    for (name, _) in env::vars_os() {
        if name.as_bytes().starts_with(b"GIT_") {
            command.env_remove(name);
        }
    }
    let mut child = command
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // Else git reads the user's default excludes file.
        .env("XDG_CONFIG_HOME", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("git is not installed or does not start (this target compares with git check-ignore): {e}"));
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = git(dir, args, b"");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn paths() -> impl Iterator<Item = (&'static [u8], bool)> {
    DIRS.iter()
        .map(|d| (*d, true))
        .chain(FILES.iter().map(|f| (*f, false)))
}

fn tree() -> &'static Path {
    static TREE: OnceLock<PathBuf> = OnceLock::new();
    TREE.get_or_init(|| {
        let dir = env::temp_dir().join(format!("parity-fuzz-pattern-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
        git_ok(&dir, &["init", "-q"]);
        git_ok(&dir, &["config", "core.ignorecase", "false"]);
        for (path, is_dir) in paths() {
            let full = dir.join(OsStr::from_bytes(path));
            if is_dir {
                fs::create_dir(full).unwrap();
            } else {
                fs::write(full, b"").unwrap();
            }
        }
        dir
    })
}

fn patterns(data: &[u8]) -> Vec<Vec<u8>> {
    let mut patterns = Vec::new();
    for part in data.split(|b| *b == END).take(MAX_PATTERNS) {
        if part.is_empty() {
            continue;
        }
        let mut pattern: Vec<u8> = part
            .iter()
            .map(|b| ALPHABET[*b as usize % ALPHABET.len()])
            .collect();
        let at = usize::from(pattern[0] == b'!');
        if pattern.get(at) != Some(&b'/') {
            pattern.insert(at, b'/');
        }
        patterns.push(pattern);
    }
    patterns
}

fuzz_target!(|data: &[u8]| {
    let patterns = patterns(data);
    let Ok(rules) = RuleSet::parse(&patterns) else {
        return;
    };
    let dir = tree();
    let mut gitignore = Vec::new();
    for p in &patterns {
        gitignore.extend_from_slice(p);
        gitignore.push(b'\n');
    }
    fs::write(dir.join(".gitignore"), gitignore).unwrap();
    let mut stdin = Vec::new();
    for (path, _) in paths() {
        stdin.extend_from_slice(path);
        stdin.push(0);
    }
    let out = git(
        dir,
        &["check-ignore", "-v", "-n", "-z", "--stdin", "--no-index"],
        &stdin,
    );
    // 1: no path is ignored.
    assert!(
        matches!(out.status.code(), Some(0 | 1)),
        "git check-ignore: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Records of <source> NUL <linenum> NUL <pattern> NUL <pathname> NUL.
    let fields: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
    let records: Vec<&[&[u8]]> = fields[..fields.len() - 1].chunks(4).collect();
    assert_eq!(
        records.len(),
        paths().count(),
        "git check-ignore answered {} records",
        records.len()
    );
    for (record, (path, is_dir)) in records.iter().zip(paths()) {
        let [source, _, pattern, pathname] = record else {
            panic!("git check-ignore: incomplete record {record:?}");
        };
        assert_eq!(*pathname, path, "git check-ignore answered another path");
        assert!(
            pattern.is_empty() || *source == b".gitignore",
            "a pattern from {}",
            source.escape_ascii()
        );
        let git = !pattern.is_empty() && !pattern.starts_with(b"!");
        let parity = rules.covers(&[b"/", path].concat(), is_dir);
        assert!(
            parity == git,
            "{:?}: {}: git {git} (rule {:?}), parity {parity}",
            patterns
                .iter()
                .map(|p| p.escape_ascii().to_string())
                .collect::<Vec<_>>(),
            path.escape_ascii(),
            pattern.escape_ascii().to_string()
        );
    }
});
