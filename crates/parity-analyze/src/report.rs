//! Output: a readable report for people and JSON for scripts.

use std::fmt::Write as _;

use serde::Serialize;

use crate::files::{Content, FileReport, Presence};
use crate::packages::{Package, PackageDiff};

#[derive(Debug, Serialize)]
pub struct Report {
    pub targets: [String; 2],
    // `identical`, `different` or `error` (see the exit codes).
    pub result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packages: Option<PackageDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etc: Option<EtcReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<FilesystemReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

// The files of `--check etc`.
#[derive(Debug, Serialize)]
pub struct EtcReport {
    pub etc_dirs: Vec<String>,
    #[serde(flatten)]
    pub files: FileReport,
}

// The files of `--check filesystem`.
#[derive(Debug, Serialize)]
pub struct FilesystemReport {
    pub filesystem_root: String,
    #[serde(flatten)]
    pub files: FileReport,
}

pub const EXIT_IDENTICAL: i32 = 0;
pub const EXIT_DIFFERENT: i32 = 1;
pub const EXIT_ERROR: i32 = 2;

impl Report {
    pub fn new(
        targets: [String; 2],
        packages: Option<PackageDiff>,
        etc: Option<EtcReport>,
        filesystem: Option<FilesystemReport>,
        notes: Vec<String>,
    ) -> Self {
        let mut r = Report {
            targets,
            result: "identical",
            packages,
            etc,
            filesystem,
            notes,
        };
        r.result = match r.exit_code() {
            EXIT_IDENTICAL => "identical",
            EXIT_DIFFERENT => "different",
            _ => "error",
        };
        r
    }

    // 0 identical, 1 different, 2 if the comparison was incomplete. Files
    // skipped on purpose do not count.
    pub fn exit_code(&self) -> i32 {
        if self.files().any(|f| !f.errors.is_empty()) {
            return EXIT_ERROR;
        }
        let pkgs = self.packages.as_ref().is_some_and(|p| !p.is_empty());
        if pkgs || self.files().any(FileReport::has_differences) {
            EXIT_DIFFERENT
        } else {
            EXIT_IDENTICAL
        }
    }

    fn files(&self) -> impl Iterator<Item = &FileReport> {
        let etc = self.etc.as_ref().map(|e| &e.files);
        etc.into_iter()
            .chain(self.filesystem.as_ref().map(|f| &f.files))
    }

    pub fn json(&self) -> String {
        serde_json::to_string_pretty(self).expect("report serialises") + "\n"
    }

    pub fn text(&self) -> String {
        let [a, b] = &self.targets;
        let mut o = String::new();
        let _ = writeln!(o, "Comparing {a} (a) with {b} (b)");
        for n in &self.notes {
            let _ = writeln!(o, "Note: {n}");
        }
        if let Some(p) = &self.packages {
            text_packages(&mut o, p, a, b);
        }
        if let Some(e) = &self.etc {
            text_files(&mut o, &e.etc_dirs.join(", "), &e.files, a, b);
        }
        if let Some(f) = &self.filesystem {
            text_files(&mut o, &f.filesystem_root, &f.files, a, b);
        }
        let _ = writeln!(
            o,
            "\nResult: {}",
            match self.result {
                "identical" => "identical",
                "different" => "differences found",
                _ => "comparison incomplete, see the errors above",
            }
        );
        o
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn table(o: &mut String, rows: &[Vec<String>]) {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..cols)
        .map(|c| {
            rows.iter()
                .filter_map(|r| r.get(c))
                .map(|s| s.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    for r in rows {
        let mut line = String::from("  ");
        for (cell, w) in r.iter().zip(&widths) {
            let _ = write!(line, "{cell:<w$}  ");
        }
        let _ = writeln!(o, "{}", line.trim_end());
    }
}

fn text_packages(out: &mut String, p: &PackageDiff, a: &str, b: &str) {
    let count = p.only_a.len() + p.only_b.len() + p.changed.len();
    let _ = writeln!(
        out,
        "\nPackages: {}",
        if count == 0 {
            "identical".into()
        } else {
            plural(count, "difference", "differences")
        }
    );
    if count == 0 {
        return;
    }
    let mut rows = vec![vec![
        "PACKAGE".into(),
        "ARCH".into(),
        format!("{a} (a)"),
        format!("{b} (b)"),
    ]];
    let show = |version: &str, status: &crate::packages::Status| match status.note() {
        None => version.to_string(),
        Some(count) => format!("{version} ({count})"),
    };
    for x in &p.only_a {
        rows.push(vec![
            x.name.clone(),
            x.arch.clone(),
            show(&x.version, &x.status),
            "-".into(),
        ]);
    }
    for x in &p.only_b {
        rows.push(vec![
            x.name.clone(),
            x.arch.clone(),
            "-".into(),
            show(&x.version, &x.status),
        ]);
    }
    for c in &p.changed {
        rows.push(vec![
            c.name.clone(),
            c.arch.clone(),
            show(&c.a.version, &c.a.status),
            show(&c.b.version, &c.b.status),
        ]);
    }
    rows[1..].sort();
    table(out, &rows);
}

fn text_files(out: &mut String, below: &str, f: &FileReport, a: &str, b: &str) {
    let count = f.count();
    let _ = writeln!(
        out,
        "\nFiles below {below}: {}",
        if count == 0 {
            "identical".into()
        } else {
            plural(count, "difference", "differences")
        }
    );
    if count > 0 {
        let _ = writeln!(out, "(- only on {a}, + only on {b}, ~ changed)");
    }
    for d in &f.differences {
        out.push('\n');
        let marker = match d.presence {
            Presence::OnlyA => '-',
            Presence::OnlyB => '+',
            Presence::Both => '~',
        };
        let below = |n: Option<u64>, one, many| {
            n.map_or_default(|k| {
                let k = usize::try_from(k).unwrap_or(usize::MAX);
                format!(", {} below", plural(k, one, many))
            })
        };
        let below = below(d.entries_below, "entry", "entries")
            + &below(d.differences_below, "difference", "differences");
        let _ = writeln!(out, "{marker} {} ({}{below})", d.path, d.kind);
        for c in &d.changes {
            let _ = writeln!(out, "    {}: {} -> {}", c.field, c.a, c.b);
        }
        match &d.content {
            Some(Content::Diff { diff }) => {
                // Not `lines`, which would drop the `\r` of CRLF lines.
                for l in diff.split_terminator('\n') {
                    let _ = writeln!(out, "    {l}");
                }
            }
            Some(Content::Binary) => {
                let _ = writeln!(out, "    binary files differ");
            }
            Some(Content::TooLarge) => {
                let _ = writeln!(out, "    content differs, too large for a diff");
            }
            Some(Content::Sensitive) => {
                let _ = writeln!(out, "    content differs, sensitive path: no diff");
            }
            Some(Content::Unavailable { reason }) => {
                let _ = writeln!(out, "    content differs, no diff: {reason}");
            }
            None => {}
        }
    }
    if !f.skipped.is_empty() {
        let _ = writeln!(out, "\nSkipped on purpose ({}):", f.skipped.len());
        for s in &f.skipped {
            let _ = writeln!(out, "  {}: {}", s.path, s.reason);
        }
    }
    if !f.excludes.is_empty() {
        let _ = writeln!(out, "\nExcluded: {}", f.excludes.join(", "));
    }
    if !f.errors.is_empty() {
        let _ = writeln!(out, "\nErrors ({}):", f.errors.len());
        for e in &f.errors {
            let _ = writeln!(out, "  [{}] {}: {}", e.target, e.path, e.message);
        }
    }
}

// Package list of one target, with the status abbreviated as `dpkg -l`
// shows it.
pub fn packages_text(list: &[Package]) -> String {
    let mut rows = vec![vec![
        "STATUS".into(),
        "PACKAGE".into(),
        "ARCH".into(),
        "VERSION".into(),
    ]];
    rows.extend(list.iter().map(|p| {
        vec![
            p.status.abbrev(),
            p.name.clone(),
            p.arch.clone(),
            p.version.clone(),
        ]
    }));
    let mut o = String::new();
    table(&mut o, &rows);
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{Change, FileDiff, FileError, Skipped, show};

    fn files(differences: Vec<FileDiff>, errors: Vec<FileError>) -> FileReport {
        FileReport {
            excludes: vec![],
            differences,
            skipped: vec![Skipped {
                path: "/etc/shadow".into(),
                reason: "sensitive".into(),
            }],
            errors,
        }
    }

    fn etc(files: FileReport) -> EtcReport {
        EtcReport {
            etc_dirs: vec!["/etc".into()],
            files,
        }
    }

    fn fs(files: FileReport) -> FilesystemReport {
        FilesystemReport {
            filesystem_root: "/".into(),
            files,
        }
    }

    fn diff(path: &str) -> FileDiff {
        FileDiff {
            path: path.into(),
            raw_path: path.as_bytes().to_vec(),
            presence: Presence::Both,
            kind: "file",
            entries_below: None,
            differences_below: None,
            changes: vec![Change {
                field: "mode",
                a: "0644".into(),
                b: "0600".into(),
            }],
            content: Some(Content::Diff {
                diff: "--- a\n+++ b\n-x\n+y\n".into(),
            }),
        }
    }

    fn t() -> [String; 2] {
        ["host-a".into(), "host-b".into()]
    }

    #[test]
    fn exit_codes() {
        let r = Report::new(
            t(),
            Some(PackageDiff::default()),
            Some(etc(files(vec![], vec![]))),
            None,
            vec![],
        );
        assert_eq!(
            (r.exit_code(), r.result),
            (0, "identical"),
            "skipped files do not count"
        );
        let r = Report::new(
            t(),
            None,
            Some(etc(files(vec![diff("/etc/a")], vec![]))),
            None,
            vec![],
        );
        assert_eq!((r.exit_code(), r.result), (1, "different"));
        let err = FileError {
            target: "host-a".into(),
            path: "/etc/x".into(),
            message: "I/O error".into(),
        };
        let r = Report::new(
            t(),
            None,
            Some(etc(files(vec![diff("/etc/a")], vec![err]))),
            None,
            vec![],
        );
        assert_eq!((r.exit_code(), r.result), (2, "error"));

        // The same for the filesystem section.
        let r = Report::new(
            t(),
            None,
            None,
            Some(fs(files(vec![diff("/srv")], vec![]))),
            vec![],
        );
        assert_eq!((r.exit_code(), r.result), (1, "different"));
        let mut f = files(vec![], vec![]);
        f.errors.push(FileError {
            target: "host-b".into(),
            path: "/srv".into(),
            message: "I/O error".into(),
        });
        let r = Report::new(
            t(),
            None,
            Some(etc(files(vec![], vec![]))),
            Some(fs(f)),
            vec![],
        );
        assert_eq!((r.exit_code(), r.result), (2, "error"));
    }

    #[test]
    fn text_shows_etc_before_filesystem() {
        let r = Report::new(
            t(),
            None,
            Some(etc(files(vec![diff("/etc/a")], vec![]))),
            Some(fs(files(vec![diff("/srv/b")], vec![]))),
            vec![],
        );
        let s = r.text();
        let etc = s.find("\nFiles below /etc: 1 difference\n").unwrap();
        let fs = s.find("\nFiles below /: 1 difference\n").unwrap();
        assert!(etc < fs && s[fs..].contains("~ /srv/b (file)"), "{s}");
    }

    #[test]
    fn text_shows_full_paths() {
        let r = Report::new(
            t(),
            None,
            Some(etc(files(
                vec![diff("/etc/a"), diff("/etc/b"), diff("/etc/ssh/c")],
                vec![],
            ))),
            None,
            vec![],
        );
        let s = r.text();
        assert!(s.contains("\n\n~ /etc/ssh/c (file)\n"), "{s}");
        assert!(s.contains("mode: 0644 -> 0600"));
        assert!(s.contains("+y"));
        assert!(s.contains("Skipped on purpose"));
    }

    #[test]
    fn json_is_valid() {
        let r = Report::new(
            t(),
            Some(PackageDiff::default()),
            Some(etc(files(vec![diff("/etc/a")], vec![]))),
            None,
            vec![],
        );
        let v: serde_json::Value = serde_json::from_str(&r.json()).unwrap();
        assert_eq!(v["result"], "different");
        assert_eq!(v["etc"]["differences"][0]["path"], "/etc/a");
        assert_eq!(v["etc"]["differences"][0]["content"]["status"], "diff");
        assert!(v["etc"]["differences"][0].get("raw_path").is_none());
        assert_eq!(v["etc"]["etc_dirs"][0], "/etc");
        assert!(v.get("filesystem").is_none());

        let r = Report::new(t(), None, None, Some(fs(files(vec![], vec![]))), vec![]);
        let v: serde_json::Value = serde_json::from_str(&r.json()).unwrap();
        assert_eq!(v["filesystem"]["filesystem_root"], "/");
        assert!(v.get("etc").is_none());
    }

    fn pkg(name: &str, version: &str, status: &str) -> Package {
        let mut w = status.split(' ').map(String::from);
        Package {
            name: name.into(),
            arch: "amd64".into(),
            version: version.into(),
            status: crate::packages::Status {
                want: w.next().unwrap(),
                flag: w.next().unwrap(),
                state: w.next().unwrap(),
            },
        }
    }

    #[test]
    fn text_packages_table() {
        let ok = "install ok installed";
        let a = [
            pkg("bash", "5.2", ok),
            pkg("curl", "8.0", ok),
            pkg("vim", "9.0", ok),
        ];
        let b = [
            pkg("bash", "5.2", ok),
            pkg("curl", "8.1", "hold ok installed"),
            pkg("nano", "7.0", ok),
        ];
        let p = crate::packages::compare(&a, &b);
        let s = Report::new(t(), Some(p), None, None, vec!["one note".into()]).text();
        assert_eq!(
            s,
            "Comparing host-a (a) with host-b (b)
Note: one note

Packages: 3 differences
  PACKAGE  ARCH   host-a (a)  host-b (b)
  curl     amd64  8.0         8.1 (hold)
  nano     amd64  -           7.0
  vim      amd64  9.0         -

Result: differences found
"
        );
        let one = crate::packages::compare(&a[..1], &[]);
        let s = Report::new(t(), Some(one), None, None, vec![]).text();
        assert!(s.contains("Packages: 1 difference\n"), "{s}");
        let none = crate::packages::compare(&a, &a);
        let s = Report::new(t(), Some(none), None, None, vec![]).text();
        assert!(
            s.contains("Packages: identical\n\nResult: identical\n"),
            "{s}"
        );
    }

    #[test]
    fn text_keeps_carriage_returns() {
        let mut d = diff("/etc/crlf");
        d.content = Some(Content::Diff {
            diff: "@@ -1 +1 @@\n-a\r\n+a\n".into(),
        });
        let s = Report::new(t(), None, Some(etc(files(vec![d], vec![]))), None, vec![]).text();
        assert!(s.contains("    -a\r\n    +a\n"), "{s:?}");
    }

    #[test]
    fn text_quotes_odd_names() {
        let mut d = diff("");
        d.raw_path = b"/etc/new\nline/ lead".to_vec();
        d.path = show(&d.raw_path);
        let s = Report::new(t(), None, Some(etc(files(vec![d], vec![]))), None, vec![]).text();
        assert!(s.contains("\n~ \"/etc/new\\nline/ lead\" (file)\n"), "{s}");
    }

    #[test]
    fn text_files_all_parts() {
        let content = || Change {
            field: "content",
            a: "1".into(),
            b: "2".into(),
        };
        let mut only = diff("/etc/only");
        only.presence = Presence::OnlyA;
        only.kind = "directory";
        only.entries_below = Some(1);
        only.changes.clear();
        only.content = None;
        let mut root = diff("/");
        root.presence = Presence::OnlyB;
        root.changes.clear();
        root.content = Some(Content::Binary);
        let mut many = diff("/etc/many");
        many.entries_below = Some(2);
        many.changes = vec![content()];
        many.content = Some(Content::Unavailable {
            reason: "gone".into(),
        });
        let mut parent = diff("/etc");
        parent.kind = "directory";
        parent.differences_below = Some(5);
        parent.changes.clear();
        parent.content = None;
        let mut big = diff("/etc/big");
        big.changes = vec![content()];
        big.content = Some(Content::TooLarge);
        let mut secret = diff("/etc/secret");
        secret.changes = vec![content()];
        secret.content = Some(Content::Sensitive);
        let err = FileError {
            target: "host-a".into(),
            path: "/etc/x".into(),
            message: "I/O error".into(),
        };
        let mut f = files(
            vec![root, parent, diff("/etc/a"), big, many, only, secret],
            vec![err],
        );
        f.excludes = vec!["/etc/skip".into(), "/etc/tmp".into()];
        let s = Report::new(t(), None, Some(etc(f)), None, vec![]).text();
        assert_eq!(
            s,
            "Comparing host-a (a) with host-b (b)

Files below /etc: 6 differences
(- only on host-a, + only on host-b, ~ changed)

+ / (file)
    binary files differ

~ /etc (directory, 5 differences below)

~ /etc/a (file)
    mode: 0644 -> 0600
    --- a
    +++ b
    -x
    +y

~ /etc/big (file)
    content: 1 -> 2
    content differs, too large for a diff

~ /etc/many (file, 2 entries below)
    content: 1 -> 2
    content differs, no diff: gone

- /etc/only (directory, 1 entry below)

~ /etc/secret (file)
    content: 1 -> 2
    content differs, sensitive path: no diff

Skipped on purpose (1):
  /etc/shadow: sensitive

Excluded: /etc/skip, /etc/tmp

Errors (1):
  [host-a] /etc/x: I/O error

Result: comparison incomplete, see the errors above
"
        );
        let mut f = files(vec![], vec![]);
        f.skipped.clear();
        let s = Report::new(t(), None, Some(etc(f)), None, vec![]).text();
        assert!(
            s.ends_with("Files below /etc: identical\n\nResult: identical\n"),
            "{s}"
        );
    }

    #[test]
    fn package_list() {
        let list = [
            pkg("bash", "5.2", "install ok installed"),
            pkg("libreoffice", "7.4", "deinstall ok config-files"),
        ];
        assert_eq!(
            packages_text(&list),
            "  STATUS  PACKAGE      ARCH   VERSION
  ii      bash         amd64  5.2
  rc      libreoffice  amd64  7.4
"
        );
    }
}
