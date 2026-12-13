use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use parity_proto::pattern::{PatternError, RuleSet};

// fuzz/fuzz_targets/pattern_git.rs has the same tree.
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

// Each pattern and pair of rules measured with git check-ignore, except `/a[x/y]file`, which Parity refuses; then three longer
// sets that mix rules and negations.
const RULE_SETS: &[&[&[u8]]] = &[
    &[b"/a"],
    &[b"/a/"],
    &[b"/*"],
    &[b"/a/?dot"],
    &[b"/a/*"],
    &[b"/**"],
    &[b"/a/**"],
    &[b"/a/**/"],
    &[b"/**/file"],
    &[b"/a/**/b"],
    &[b"/a/**/**/b"],
    &[b"/a**"],
    &[b"/a/**b"],
    &[b"/a/***"],
    &[b"/a\\*b"],
    &[b"/a\\b"],
    &[b"/tr "],
    &[b"/tr\\ "],
    &[b"/tab\t"],
    &[b"/[[:upper:]]"],
    &[b"/[!q]"],
    &[b"/[^q]"],
    &[b"/[]q]"],
    &[b"/[q\\]]"],
    &[b"/a[]-]b"],
    &[b"/[z-a]"],
    &[b"/a", b"!/a/file"],
    &[b"/a/*", b"!/a/b"],
    &[b"/a", b"!/a/b", b"/a/b/c"],
    &[b"/**/file", b"!/a/b/**"],
    &[b"/*", b"!/a", b"/a/*", b"!/a/b"],
];

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    // Inherited, GIT_DIR (git sets it for a hook) or GIT_CONFIG_PARAMETERS would point git at another repository or config.
    for (name, _) in std::env::vars_os() {
        if name.as_bytes().starts_with(b"GIT_") {
            command.env_remove(name);
        }
    }
    command
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // Else git reads the user's default excludes file.
        .env("XDG_CONFIG_HOME", dir);
    command
}

fn git(dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut child = git_command(dir, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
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

fn paths() -> Vec<(&'static [u8], bool)> {
    DIRS.iter()
        .map(|d| (*d, true))
        .chain(FILES.iter().map(|f| (*f, false)))
        .collect()
}

// For each path, whether git ignores it.
fn git_ignored(dir: &Path, patterns: &[&[u8]], paths: &[(&[u8], bool)]) -> Vec<bool> {
    let mut gitignore = Vec::new();
    for p in patterns {
        gitignore.extend_from_slice(p);
        gitignore.push(b'\n');
    }
    fs::write(dir.join(".gitignore"), gitignore).unwrap();
    let mut stdin = Vec::new();
    for (path, _) in paths {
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
        paths.len(),
        "git check-ignore answered {} records",
        records.len()
    );
    records
        .iter()
        .zip(paths)
        .map(|(record, (path, _))| {
            let [source, _, pattern, pathname] = record else {
                panic!("git check-ignore: incomplete record {record:?}");
            };
            assert_eq!(pathname, path, "git check-ignore answered another path");
            assert!(
                pattern.is_empty() || *source == b".gitignore",
                "a pattern from {}",
                source.escape_ascii()
            );
            !pattern.is_empty() && !pattern.starts_with(b"!")
        })
        .collect()
}

#[test]
fn covers_as_git_check_ignore() {
    let version = git_command(&std::env::temp_dir(), &["--version"]).output();
    match version {
        Ok(out) if out.status.success() => {
            println!("{}", String::from_utf8_lossy(&out.stdout).trim_end());
        }
        _ => panic!("git is not installed: this test compares the matcher with git check-ignore"),
    }

    assert_eq!(
        RuleSet::parse(&[b"/a[x/y]file".to_vec()]).unwrap_err(),
        (0, PatternError::SlashInBracket)
    );

    let path = std::env::temp_dir().join(format!("gitignore-comparison-{}", std::process::id()));
    fs::create_dir(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let dir = TempDir(path);
    git_ok(&dir.0, &["init", "-q"]);
    git_ok(&dir.0, &["config", "core.ignorecase", "false"]);
    let paths = paths();
    for (path, is_dir) in &paths {
        let full = dir.0.join(OsStr::from_bytes(path));
        if *is_dir {
            fs::create_dir(full).unwrap();
        } else {
            fs::write(full, b"").unwrap();
        }
    }

    let mut differences = Vec::new();
    for patterns in RULE_SETS {
        for p in *patterns {
            assert!(
                p.starts_with(b"/") || p.starts_with(b"!/"),
                "{}: Parity removes whitespace at the front, git does not",
                p.escape_ascii()
            );
        }
        let rules =
            RuleSet::parse(&patterns.iter().map(|p| p.to_vec()).collect::<Vec<_>>()).unwrap();
        let ignored = git_ignored(&dir.0, patterns, &paths);
        let set: Vec<_> = patterns
            .iter()
            .map(|p| p.escape_ascii().to_string())
            .collect();
        assert!(
            ignored.contains(&true),
            "{set:?}: git ignores no path of the tree"
        );
        for ((path, is_dir), git) in paths.iter().zip(ignored) {
            let parity = rules.covers(&[b"/", *path].concat(), *is_dir);
            if parity != git {
                differences.push(format!(
                    "{set:?}: {}: git {git}, parity {parity}",
                    path.escape_ascii()
                ));
            }
        }
    }
    assert!(
        differences.is_empty(),
        "differences from git check-ignore:\n{}",
        differences.join("\n")
    );
}
