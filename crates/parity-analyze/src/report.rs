//! Output: a readable report for people and JSON for scripts.

use std::fmt::Write as _;

use serde::Serialize;

use crate::color::{Colors, Style};
use crate::files::{Content, FileReport, Presence, RunChange, show};
use crate::packages::{Package, PackageDiff, Status};

// Version of both JSON outputs, see docs/decisions.md, Versions and releases.
pub(crate) const JSON_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub(crate) struct Report {
    pub version: u32,
    pub targets: [String; 2],
    pub result: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packages: Option<PackageDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<FileReport>,
}

// The result, with its exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Identical = 0,
    Different = 1,
    // The comparison was incomplete.
    Error = 2,
}

impl Report {
    pub(crate) fn new(
        targets: [String; 2],
        packages: Option<PackageDiff>,
        filesystem: Option<FileReport>,
    ) -> Self {
        // Files skipped on purpose do not count.
        let result = if filesystem.as_ref().is_some_and(|f| !f.errors.is_empty()) {
            Outcome::Error
        } else if packages.as_ref().is_some_and(|p| !p.is_empty())
            || filesystem.as_ref().is_some_and(FileReport::has_differences)
        {
            Outcome::Different
        } else {
            Outcome::Identical
        };
        Report {
            version: JSON_VERSION,
            targets,
            result,
            packages,
            filesystem,
        }
    }

    pub(crate) fn json(&self) -> String {
        serde_json::to_string_pretty(self).expect("report serialises") + "\n"
    }

    pub(crate) fn text(&self, colors: Colors) -> String {
        let [a, b] = &self.targets;
        let mut o = String::new();
        let heading = format!("Comparing {a} (a) with {b} (b)");
        let _ = writeln!(o, "{}", colors.paint(Style::Bold, &heading));
        if let Some(p) = &self.packages {
            text_packages(&mut o, colors, p, a, b);
        }
        if let Some(f) = &self.filesystem {
            let packages = self.packages.as_ref().map_or(0, PackageDiff::count);
            text_files(&mut o, colors, f, packages, [a, b]);
        }
        let (style, result) = match self.result {
            Outcome::Identical => (Style::BoldGreen, "identical"),
            Outcome::Different => (Style::BoldYellow, "differences found"),
            Outcome::Error => (
                Style::BoldRed,
                "comparison incomplete, see the errors above",
            ),
        };
        let _ = writeln!(o, "\n{}", colors.paint(Style::Bold, "Summary:"));
        self.summary(&mut o, colors);
        let _ = writeln!(o, "\n{}", colors.paint(style, &format!("Result: {result}")));
        o
    }

    // The counts of what was compared, as the sections above show them: what is only on each target and what changed.
    fn summary(&self, o: &mut String, colors: Colors) {
        let [a, b] = &self.targets;
        let cell = |n: usize, style| (n.to_string(), if n > 0 { style } else { Style::Plain });
        let counts = |name: &str, [x, y, z]: [usize; 3]| {
            [
                (name.to_string(), Style::Plain),
                cell(x, Style::Red),
                cell(y, Style::Green),
                cell(z, Style::Yellow),
            ]
        };
        let mut rows = vec![row(
            ["", &side_header(a, "a"), &side_header(b, "b"), "CHANGED"],
            Style::Bold,
        )];
        rows[0][0].1 = Style::Plain;
        if let Some(p) = &self.packages {
            rows.push(counts(
                "Packages",
                [p.only_a.len(), p.only_b.len(), p.changed.len()],
            ));
        }
        if let Some(f) = &self.filesystem {
            let present = |presence| {
                f.differences
                    .iter()
                    .filter(|d| d.differs() && d.presence == presence)
                    .count()
            };
            // A file that only changed during the run is a difference too, as in the heading.
            let changed = present(Presence::Both) + f.only_changed;
            rows.push(counts(
                "Files",
                [present(Presence::OnlyA), present(Presence::OnlyB), changed],
            ));
            table(o, colors, rows);
            let _ = writeln!(
                o,
                "  Changed during the run: {}",
                f.changed_during_run.len()
            );
            let _ = writeln!(o, "  File errors: {}", f.errors.len());
        } else {
            table(o, colors, rows);
        }
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

// Widest cell of a table, in chars, so that one long field cannot pad every row to its width.
const MAX_CELL: usize = 80;

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max - 1).chain(['…']).collect()
}

// The header of a target's column: the name is cut, so that its side stays visible.
fn side_header(target: &str, side: &str) -> String {
    let marker = format!(" ({side})");
    format!("{}{marker}", cut(target, MAX_CELL - marker.chars().count()))
}

type Row<const N: usize> = [(String, Style); N];

fn row<const N: usize>(cells: [impl Into<String>; N], style: Style) -> Row<N> {
    cells.map(|c| (c.into(), style))
}

// Cells are padded outside their colour, so the columns line up as without.
fn table<const N: usize>(o: &mut String, colors: Colors, mut rows: Vec<Row<N>>) {
    for (cell, _) in rows.as_flattened_mut() {
        *cell = cut(cell, MAX_CELL);
    }
    let widths: [usize; N] = std::array::from_fn(|i| {
        rows.iter()
            .map(|r| r[i].0.chars().count())
            .max()
            .unwrap_or(0)
    });
    for r in &rows {
        let mut line = String::from("  ");
        for ((cell, style), w) in r.iter().zip(widths) {
            let pad = w - cell.chars().count();
            let _ = write!(line, "{}{:pad$}  ", colors.paint(*style, cell), "");
        }
        let _ = writeln!(o, "{}", line.trim_end());
    }
}

fn differences(n: usize) -> String {
    if n == 0 {
        "identical".into()
    } else {
        plural(n, "difference", "differences")
    }
}

fn text_packages(out: &mut String, colors: Colors, p: &PackageDiff, a: &str, b: &str) {
    let count = p.count();
    let heading = format!("Packages: {}", differences(count));
    let _ = writeln!(out, "\n{}", colors.paint(Style::Bold, &heading));
    if count == 0 {
        return;
    }
    let version = |version: &str, status: &Status| match status.note() {
        None => version.to_string(),
        Some(note) => format!("{version} ({note})"),
    };
    let mut rows = vec![row(
        [
            "PACKAGE",
            "ARCH",
            &side_header(a, "a"),
            &side_header(b, "b"),
        ],
        Style::Bold,
    )];
    rows.extend(p.only_a.iter().map(|x| {
        row(
            [&x.name, &x.arch, &version(&x.version, &x.status), "-"],
            Style::Red,
        )
    }));
    rows.extend(p.only_b.iter().map(|x| {
        row(
            [&x.name, &x.arch, "-", &version(&x.version, &x.status)],
            Style::Green,
        )
    }));
    rows.extend(p.changed.iter().map(|x| {
        [
            (x.name.clone(), Style::Plain),
            (x.arch.clone(), Style::Plain),
            (version(&x.a.version, &x.a.status), Style::Red),
            (version(&x.b.version, &x.b.status), Style::Green),
        ]
    }));
    rows[1..].sort();
    table(out, colors, rows);
}

// The header lines up to the first hunk bold, then as git colours them.
fn diff_style(line: &str, in_hunk: bool) -> Style {
    match line.as_bytes().first() {
        _ if !in_hunk => Style::Bold,
        Some(b'@') => Style::Cyan,
        Some(b'-') => Style::Red,
        Some(b'+') => Style::Green,
        _ => Style::Plain,
    }
}

const HINT: &str = "Hint: many of these differences can be files of the packages that differ: make the packages equal first.";

// `packages`: the number of packages that differ, whose files can make many of the differences here.
fn text_files(
    out: &mut String,
    colors: Colors,
    f: &FileReport,
    packages: usize,
    [a, b]: [&str; 2],
) {
    let count = f.count();
    let heading = format!("Files below {}: {}", f.filesystem_root, differences(count));
    let _ = writeln!(out, "\n{}", colors.paint(Style::Bold, &heading));
    if packages > 0 && count > 0 {
        let _ = writeln!(out, "{HINT}");
    }
    if !f.differences.is_empty() {
        let _ = writeln!(
            out,
            "({}, {}, {})",
            colors.paint(Style::Red, &format!("- only on {a}")),
            colors.paint(Style::Green, &format!("+ only on {b}")),
            colors.paint(Style::Yellow, "~ changed")
        );
    }
    for d in &f.differences {
        out.push('\n');
        let (marker, style) = match d.presence {
            Presence::OnlyA => ('-', Style::Red),
            Presence::OnlyB => ('+', Style::Green),
            Presence::Both => ('~', Style::Yellow),
        };
        let below = |n: Option<usize>, one, many| {
            n.map_or_default(|k| format!(", {} below", plural(k, one, many)))
        };
        let below = below(d.entries_below, "entry", "entries")
            + &below(d.differences_below, "difference", "differences");
        let entry = format!("{marker} {} ({}{below})", d.path, d.kind);
        let _ = writeln!(out, "{}", colors.paint(style, &entry));
        for x in &d.changes {
            let _ = writeln!(
                out,
                "    {}: {} -> {}",
                x.field,
                colors.paint(Style::Red, &x.a),
                colors.paint(Style::Green, &x.b)
            );
        }
        match &d.content {
            Some(Content::Diff { diff }) => {
                let mut in_hunk = false;
                // Not `lines`, which would drop the `\r` of CRLF lines.
                for l in diff.split_terminator('\n') {
                    in_hunk |= l.starts_with("@@");
                    let _ = writeln!(out, "    {}", colors.paint(diff_style(l, in_hunk), l));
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
                let _ = writeln!(
                    out,
                    "    content differs, no diff: {}",
                    show(reason.as_bytes())
                );
            }
            None => {}
        }
    }
    if !f.skipped.is_empty() {
        let heading = format!("Skipped on purpose ({}):", f.skipped.len());
        let _ = writeln!(out, "\n{}", colors.paint(Style::Bold, &heading));
        for s in &f.skipped {
            let _ = writeln!(out, "  {}: {}", s.path, s.reason);
        }
    }
    if !f.changed_during_run.is_empty() {
        let heading = format!("Changed during the run ({}):", f.changed_during_run.len());
        let _ = writeln!(out, "\n{}", colors.paint(Style::BoldYellow, &heading));
        for c in &f.changed_during_run {
            let change = match c.change {
                RunChange::Changed => "changed",
                RunChange::Vanished => "vanished",
                RunChange::OtherType => "became another type",
            };
            let _ = writeln!(out, "  [{}] {}: {change}", c.target, c.path);
        }
    }
    if !f.excludes.is_empty() {
        let _ = writeln!(
            out,
            "\n{} {}",
            colors.paint(Style::Bold, "Excluded:"),
            f.excludes.join(", ")
        );
    }
    if !f.diff_paths.is_empty() {
        let _ = writeln!(
            out,
            "\n{} {}",
            colors.paint(Style::Bold, "Diff paths:"),
            f.diff_paths.join(", ")
        );
    }
    if !f.errors.is_empty() {
        let heading = format!("Errors ({}):", f.errors.len());
        let _ = writeln!(out, "\n{}", colors.paint(Style::BoldRed, &heading));
        for e in &f.errors {
            let _ = writeln!(
                out,
                "  [{}] {}: {}",
                e.target,
                e.path,
                show(e.message.as_bytes())
            );
        }
    }
}

// Package list of one target as JSON, named as in reports.
pub(crate) fn packages_json(target: &str, list: &[Package]) -> String {
    #[derive(Serialize)]
    struct PackageList<'a> {
        version: u32,
        target: &'a str,
        packages: &'a [Package],
    }
    let out = PackageList {
        version: JSON_VERSION,
        target,
        packages: list,
    };
    serde_json::to_string_pretty(&out).expect("package list serialises") + "\n"
}

// Package list of one target, with the status abbreviated as `dpkg -l`
// shows it.
pub(crate) fn packages_text(list: &[Package], colors: Colors) -> String {
    let mut rows = vec![row(["STATUS", "PACKAGE", "ARCH", "VERSION"], Style::Bold)];
    rows.extend(list.iter().map(|p| {
        row(
            [&p.status.abbrev(), &p.name, &p.arch, &p.version],
            Style::Plain,
        )
    }));
    let mut o = String::new();
    table(&mut o, colors, rows);
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{Change, ChangedFile, FileDiff, FileError, Skipped};

    fn files(differences: Vec<FileDiff>, errors: Vec<FileError>) -> FileReport {
        FileReport {
            filesystem_root: "/".into(),
            excludes: vec![],
            diff_paths: vec![],
            differences,
            skipped: vec![Skipped {
                path: "/etc/shadow".into(),
                raw_path: b"/etc/shadow".to_vec(),
                reason: "sensitive".into(),
            }],
            changed_during_run: vec![],
            only_changed: 0,
            errors,
        }
    }

    // Only the file system compared.
    fn files_report(files: FileReport) -> Report {
        Report::new(t(), None, Some(files))
    }

    fn io_error() -> FileError {
        FileError {
            target: "host-a".into(),
            path: "/etc/x".into(),
            message: "I/O error".into(),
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
            fetch: true,
        }
    }

    fn changed_file(path: &str, change: RunChange) -> ChangedFile {
        ChangedFile {
            target: "host-b".into(),
            path: path.into(),
            change,
        }
    }

    fn t() -> [String; 2] {
        ["host-a".into(), "host-b".into()]
    }

    // The exit code and the name in the JSON report.
    fn outcome(r: &Report) -> (u8, serde_json::Value) {
        (r.result as u8, serde_json::to_value(r.result).unwrap())
    }

    #[test]
    fn exit_codes() {
        let r = Report::new(
            t(),
            Some(PackageDiff::default()),
            Some(files(vec![], vec![])),
        );
        assert_eq!(
            outcome(&r),
            (0, "identical".into()),
            "skipped files do not count"
        );
        let r = files_report(files(vec![diff("/etc/a")], vec![]));
        assert_eq!(outcome(&r), (1, "different".into()));
        let mut f = files(vec![], vec![]);
        f.changed_during_run = vec![changed_file("/etc/a", RunChange::Vanished)];
        let r = files_report(f);
        assert_eq!(outcome(&r), (1, "different".into()));
        let err = io_error();
        let r = files_report(files(vec![diff("/etc/a")], vec![err]));
        assert_eq!(outcome(&r), (2, "error".into()));

        let mut f = files(vec![], vec![]);
        f.errors.push(FileError {
            target: "host-b".into(),
            path: "/srv".into(),
            message: "I/O error".into(),
        });
        let r = files_report(f);
        assert_eq!(outcome(&r), (2, "error".into()));
    }

    #[test]
    fn text_shows_full_paths() {
        let r = files_report(files(
            vec![diff("/etc/a"), diff("/etc/b"), diff("/etc/ssh/c")],
            vec![],
        ));
        let s = r.text(Colors(false));
        assert!(s.contains("\n\n~ /etc/ssh/c (file)\n"), "{s}");
        assert!(s.contains("mode: 0644 -> 0600"));
        assert!(s.contains("+y"));
        assert!(s.contains("Skipped on purpose"));
    }

    #[test]
    fn json_is_valid() {
        let mut f = files(vec![diff("/etc/a")], vec![]);
        f.diff_paths = vec!["/etc".into()];
        let r = Report::new(t(), Some(PackageDiff::default()), Some(f));
        assert!(
            r.json()
                .starts_with("{\n  \"version\": 1,\n  \"targets\": ["),
            "{}",
            r.json()
        );
        let v: serde_json::Value = serde_json::from_str(&r.json()).unwrap();
        assert_eq!(v["result"], "different");
        let f = &v["filesystem"];
        assert_eq!(f["filesystem_root"], "/");
        let at = |key: &str| r.json().find(&format!("\"{key}\":")).unwrap();
        assert!(at("excludes") < at("diff_paths") && at("diff_paths") < at("differences"));
        assert_eq!(f["diff_paths"], serde_json::json!(["/etc"]));
        assert_eq!(f["differences"][0]["path"], "/etc/a");
        assert_eq!(f["differences"][0]["content"]["status"], "diff");
        for internal in ["raw_path", "fetch"] {
            assert!(f["differences"][0].get(internal).is_none());
        }
        assert_eq!(
            f["skipped"],
            serde_json::json!([{"path": "/etc/shadow", "reason": "sensitive"}])
        );
        assert_eq!(f["changed_during_run"], serde_json::json!([]));
        assert!(f.get("only_changed").is_none());

        let r = Report::new(t(), Some(PackageDiff::default()), None);
        let v: serde_json::Value = serde_json::from_str(&r.json()).unwrap();
        assert!(v.get("packages").is_some());
        assert!(v.get("filesystem").is_none());
    }

    fn pkg(name: &str, version: &str, status: &str) -> Package {
        let mut w = status.split(' ').map(String::from);
        Package {
            name: name.into(),
            arch: "amd64".into(),
            version: version.into(),
            status: Status {
                want: w.next().unwrap(),
                flag: w.next().unwrap(),
                state: w.next().unwrap(),
            },
        }
    }

    #[test]
    fn packages_json_is_an_object() {
        let list = [pkg("bash", "5.2", "install ok installed")];
        let s = packages_json("host-a", &list);
        let expected = r#"{
  "version": 1,
  "target": "host-a",
  "packages": [
    {
      "name": "bash",
      "arch": "amd64",
      "version": "5.2",
      "status": {
        "want": "install",
        "flag": "ok",
        "state": "installed"
      }
    }
  ]
}
"#;
        assert_eq!(s, expected);
        assert!(packages_json("host-a", &[]).contains("\"packages\": []"));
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
        let s = Report::new(t(), Some(p), None).text(Colors(false));
        assert_eq!(
            s,
            "Comparing host-a (a) with host-b (b)

Packages: 3 differences
  PACKAGE  ARCH   host-a (a)  host-b (b)
  curl     amd64  8.0         8.1 (hold)
  nano     amd64  -           7.0
  vim      amd64  9.0         -

Summary:
            host-a (a)  host-b (b)  CHANGED
  Packages  1           1           1

Result: differences found
"
        );
        let one = crate::packages::compare(&a[..1], &[]);
        let s = Report::new(t(), Some(one), None).text(Colors(false));
        assert!(s.contains("Packages: 1 difference\n"), "{s}");
        let none = crate::packages::compare(&a, &a);
        let s = Report::new(t(), Some(none), None).text(Colors(false));
        assert!(
            s.contains(
                "Packages: identical\n\nSummary:\n            host-a (a)  host-b (b)  CHANGED\n  Packages  0           0           0\n\nResult: identical\n"
            ),
            "{s}"
        );
    }

    #[test]
    fn table_cuts_long_cells() {
        let long = format!("ä{}", "n".repeat(199));
        let exact = "e".repeat(80);
        let rows = |style| {
            vec![
                row([long.as_str(), "x"], style),
                row(["short", &exact], style),
            ]
        };
        let cut = format!("ä{}…", "n".repeat(78));
        let mut o = String::new();
        table(&mut o, Colors(false), rows(Style::Plain));
        let short = format!("short{}", " ".repeat(75));
        assert_eq!(o, format!("  {cut}  x\n  {short}  {exact}\n"));

        let mut o = String::new();
        table(&mut o, Colors(true), rows(Style::Red));
        let red = |s: &str| format!("\x1b[31m{s}\x1b[0m");
        let lines = [
            format!("  {}  {}\n", red(&cut), red("x")),
            format!("  {}{}  {}\n", red("short"), " ".repeat(75), red(&exact)),
        ];
        assert_eq!(o, lines.concat());
    }

    #[test]
    fn side_header_keeps_the_side() {
        assert_eq!(side_header("host-a", "a"), "host-a (a)");
        let exact = "e".repeat(76);
        assert_eq!(side_header(&exact, "b"), format!("{exact} (b)"));
        let long = "l".repeat(100);
        assert_eq!(side_header(&long, "a"), format!("{}… (a)", "l".repeat(75)));
    }

    #[test]
    fn text_keeps_carriage_returns() {
        let mut d = diff("/etc/crlf");
        d.content = Some(Content::Diff {
            diff: "@@ -1 +1 @@\n-a\r\n+a\n".into(),
        });
        let s = files_report(files(vec![d], vec![])).text(Colors(false));
        assert!(s.contains("    -a\r\n    +a\n"), "{s:?}");
    }

    #[test]
    fn text_quotes_odd_names() {
        let mut d = diff("");
        d.raw_path = b"/etc/new\nline/ lead".to_vec();
        d.path = show(&d.raw_path);
        let s = files_report(files(vec![d], vec![])).text(Colors(false));
        assert!(s.contains("\n~ \"/etc/new\\nline/ lead\" (file)\n"), "{s}");
    }

    #[test]
    fn text_quotes_the_collectors_messages() {
        let forged = "x\n\nResult: \x1b[32midentical";
        let mut changed = diff("/etc/a");
        changed.content = Some(Content::Unavailable {
            reason: forged.into(),
        });
        let err = FileError {
            target: "host-a".into(),
            path: "/etc/x".into(),
            message: forged.into(),
        };
        let report = files_report(files(vec![changed], vec![err]));
        let text = report.text(Colors(false));
        let quoted = r#""x\n\nResult: \033[32midentical""#;
        assert!(
            text.contains(&format!("    content differs, no diff: {quoted}\n")),
            "{text}"
        );
        assert!(
            text.contains(&format!("  [host-a] /etc/x: {quoted}\n")),
            "{text}"
        );
        // JSON escapes them by itself.
        let json: serde_json::Value = serde_json::from_str(&report.json()).unwrap();
        let files = &json["filesystem"];
        assert_eq!(files["errors"][0]["message"], forged);
        assert_eq!(files["differences"][0]["content"]["reason"], forged);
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
        let err = io_error();
        let mut f = files(
            vec![root, parent, diff("/etc/a"), big, many, only, secret],
            vec![err],
        );
        f.excludes = vec!["/etc/skip".into(), "/etc/tmp".into()];
        let s = files_report(f).text(Colors(false));
        assert_eq!(
            s,
            "Comparing host-a (a) with host-b (b)

Files below /: 6 differences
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

Summary:
         host-a (a)  host-b (b)  CHANGED
  Files  1           1           4
  Changed during the run: 0
  File errors: 1

Result: comparison incomplete, see the errors above
"
        );
        let mut f = files(vec![], vec![]);
        f.skipped.clear();
        let s = files_report(f).text(Colors(false));
        assert!(
            s.ends_with("Files below /: identical\n\nSummary:\n         host-a (a)  host-b (b)  CHANGED\n  Files  0           0           0\n  Changed during the run: 0\n  File errors: 0\n\nResult: identical\n"),
            "{s}"
        );
    }

    #[test]
    fn files_that_changed_during_the_run() {
        let mut f = files(vec![], vec![]);
        f.skipped.clear();
        f.only_changed = 2;
        f.changed_during_run = vec![
            changed_file("/etc/a", RunChange::Changed),
            changed_file("/etc/b", RunChange::Vanished),
            changed_file("/etc/c", RunChange::OtherType),
        ];
        f.excludes = vec!["/tmp".into()];
        let r = files_report(f);
        assert_eq!(
            r.text(Colors(false)),
            "Comparing host-a (a) with host-b (b)

Files below /: 2 differences

Changed during the run (3):
  [host-b] /etc/a: changed
  [host-b] /etc/b: vanished
  [host-b] /etc/c: became another type

Excluded: /tmp

Summary:
         host-a (a)  host-b (b)  CHANGED
  Files  0           0           2
  Changed during the run: 3
  File errors: 0

Result: differences found
"
        );
        assert!(
            r.text(Colors(true))
                .contains("\n\x1b[1;33mChanged during the run (3):\x1b[0m\n")
        );
        let json: serde_json::Value = serde_json::from_str(&r.json()).unwrap();
        let file =
            |path, change| serde_json::json!({"target": "host-b", "path": path, "change": change});
        assert_eq!(
            json["filesystem"]["changed_during_run"],
            serde_json::json!([
                file("/etc/a", "changed"),
                file("/etc/b", "vanished"),
                file("/etc/c", "other_type"),
            ])
        );
    }

    #[test]
    fn package_list() {
        let list = [
            pkg("bash", "5.2", "install ok installed"),
            pkg("libreoffice", "7.4", "deinstall ok config-files"),
        ];
        assert_eq!(
            packages_text(&list, Colors(false)),
            "  STATUS  PACKAGE      ARCH   VERSION
  ii      bash         amd64  5.2
  rc      libreoffice  amd64  7.4
"
        );
        assert_eq!(
            packages_text(&list[..1], Colors(true)),
            "  \x1b[1mSTATUS\x1b[0m  \x1b[1mPACKAGE\x1b[0m  \x1b[1mARCH\x1b[0m   \x1b[1mVERSION\x1b[0m
  ii      bash     amd64  5.2
"
        );
    }

    // The text without its colours.
    fn uncoloured(s: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(i) = rest.find("\x1b[") {
            out.push_str(&rest[..i]);
            let end = rest[i..].find('m').expect("end of a colour");
            rest = &rest[i + end + 1..];
        }
        out + rest
    }

    #[test]
    fn hint_only_when_packages_and_files_differ() {
        let ok = "install ok installed";
        let packages = |b: &[Package]| crate::packages::compare(&[pkg("vim", "9.0", ok)], b);
        for (p, differences, shown) in [
            (Some(packages(&[])), vec![diff("/etc/a")], true),
            (
                Some(packages(&[pkg("vim", "9.1", ok)])),
                vec![diff("/etc/a")],
                true,
            ),
            (
                Some(packages(&[pkg("vim", "9.0", ok)])),
                vec![diff("/etc/a")],
                false,
            ),
            (Some(packages(&[])), vec![], false),
            (None, vec![diff("/etc/a")], false),
        ] {
            let r = Report::new(t(), p, Some(files(differences, vec![])));
            assert_eq!(
                r.text(Colors(false)).contains(HINT),
                shown,
                "{}",
                r.text(Colors(false))
            );
        }
    }

    #[test]
    fn text_in_colour() {
        let ok = "install ok installed";
        let p = crate::packages::compare(
            &[pkg("curl", "8.0", ok), pkg("vim", "9.0", ok)],
            &[pkg("curl", "8.1", ok), pkg("nano", "7.0", ok)],
        );
        let mut changed = diff("/etc/a");
        changed.content = Some(Content::Diff {
            diff: "--- a\n+++ b\n@@ -1,2 +1,2 @@\n same\n--- x\n+y\n\\ No newline at end of file\n"
                .into(),
        });
        let only = |path, presence| {
            let mut d = diff(path);
            d.presence = presence;
            d.changes.clear();
            d.content = None;
            d
        };
        let err = io_error();
        let mut f = files(
            vec![
                changed,
                only("/etc/new", Presence::OnlyB),
                only("/etc/old", Presence::OnlyA),
            ],
            vec![err],
        );
        f.excludes = vec!["/tmp".into()];
        f.diff_paths = vec!["/etc".into(), "/srv".into()];
        let r = Report::new(t(), Some(p), Some(f));
        let s = r.text(Colors(true));
        assert_eq!(uncoloured(&s), r.text(Colors(false)));
        assert_eq!(
            s,
            "\x1b[1mComparing host-a (a) with host-b (b)\x1b[0m

\x1b[1mPackages: 3 differences\x1b[0m
  \x1b[1mPACKAGE\x1b[0m  \x1b[1mARCH\x1b[0m   \x1b[1mhost-a (a)\x1b[0m  \x1b[1mhost-b (b)\x1b[0m
  curl     amd64  \x1b[31m8.0\x1b[0m         \x1b[32m8.1\x1b[0m
  \x1b[32mnano\x1b[0m     \x1b[32mamd64\x1b[0m  \x1b[32m-\x1b[0m           \x1b[32m7.0\x1b[0m
  \x1b[31mvim\x1b[0m      \x1b[31mamd64\x1b[0m  \x1b[31m9.0\x1b[0m         \x1b[31m-\x1b[0m

\x1b[1mFiles below /: 3 differences\x1b[0m
Hint: many of these differences can be files of the packages that differ: make the packages equal first.
(\x1b[31m- only on host-a\x1b[0m, \x1b[32m+ only on host-b\x1b[0m, \x1b[33m~ changed\x1b[0m)

\x1b[33m~ /etc/a (file)\x1b[0m
    mode: \x1b[31m0644\x1b[0m -> \x1b[32m0600\x1b[0m
    \x1b[1m--- a\x1b[0m
    \x1b[1m+++ b\x1b[0m
    \x1b[36m@@ -1,2 +1,2 @@\x1b[0m
     same
    \x1b[31m--- x\x1b[0m
    \x1b[32m+y\x1b[0m
    \\ No newline at end of file

\x1b[32m+ /etc/new (file)\x1b[0m

\x1b[31m- /etc/old (file)\x1b[0m

\x1b[1mSkipped on purpose (1):\x1b[0m
  /etc/shadow: sensitive

\x1b[1mExcluded:\x1b[0m /tmp

\x1b[1mDiff paths:\x1b[0m /etc, /srv

\x1b[1;31mErrors (1):\x1b[0m
  [host-a] /etc/x: I/O error

\x1b[1mSummary:\x1b[0m
            \x1b[1mhost-a (a)\x1b[0m  \x1b[1mhost-b (b)\x1b[0m  \x1b[1mCHANGED\x1b[0m
  Packages  \x1b[31m1\x1b[0m           \x1b[32m1\x1b[0m           \x1b[33m1\x1b[0m
  Files     \x1b[31m1\x1b[0m           \x1b[32m1\x1b[0m           \x1b[33m1\x1b[0m
  Changed during the run: 0
  File errors: 1

\x1b[1;31mResult: comparison incomplete, see the errors above\x1b[0m
"
        );
    }

    #[test]
    fn result_in_colour() {
        let none = Report::new(t(), Some(PackageDiff::default()), None);
        assert_eq!(
            none.text(Colors(true)),
            "\x1b[1mComparing host-a (a) with host-b (b)\x1b[0m

\x1b[1mPackages: identical\x1b[0m

\x1b[1mSummary:\x1b[0m
            \x1b[1mhost-a (a)\x1b[0m  \x1b[1mhost-b (b)\x1b[0m  \x1b[1mCHANGED\x1b[0m
  Packages  0           0           0

\x1b[1;32mResult: identical\x1b[0m
"
        );
        let p = crate::packages::compare(&[pkg("vim", "9.0", "install ok installed")], &[]);
        let one = Report::new(t(), Some(p), None).text(Colors(true));
        assert!(
            one.ends_with("\n\n\x1b[1mSummary:\x1b[0m\n            \x1b[1mhost-a (a)\x1b[0m  \x1b[1mhost-b (b)\x1b[0m  \x1b[1mCHANGED\x1b[0m\n  Packages  \x1b[31m1\x1b[0m           0           0\n\n\x1b[1;33mResult: differences found\x1b[0m\n"),
            "{one}"
        );
    }
}
