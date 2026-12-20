//! Debian packages: parsing the list of a target and comparing two.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::files::show;

// The `Status` field of a package: what is wanted, an error flag and the
// current state, for example `install ok installed` or `hold ok installed`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Status {
    pub want: String,
    pub flag: String,
    pub state: String,
}

impl Status {
    fn parse(value: &[u8]) -> Option<Status> {
        let words: Vec<_> = value.split(|&c| c == b' ').map(show).collect();
        let [want, flag, state] = words.try_into().ok()?;
        Some(Status { want, flag, state })
    }

    // The parts that differ from a normally installed package (`install ok
    // installed`), for example "hold" or "deinstall, config-files".
    pub fn note(&self) -> Option<String> {
        let parts: Vec<&str> = [
            (self.want.as_str(), "install"),
            (self.flag.as_str(), "ok"),
            (self.state.as_str(), "installed"),
        ]
        .iter()
        .filter(|(v, normal)| v != normal)
        .map(|(v, _)| *v)
        .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }

    // Two or three letters as `dpkg-query -f '${db:Status-Abbrev}'` and
    // `dpkg -l` show them, for example `ii`, `hi`, `rc` or `iUR`.
    pub fn abbrev(&self) -> String {
        let want = match self.want.as_str() {
            "install" => 'i',
            "hold" => 'h',
            "deinstall" => 'r',
            "purge" => 'p',
            _ => 'u',
        };
        let state = match self.state.as_str() {
            "installed" => 'i',
            "config-files" => 'c',
            "half-installed" => 'H',
            "unpacked" => 'U',
            "half-configured" => 'F',
            "triggers-awaited" => 'W',
            "triggers-pending" => 't',
            _ => 'n',
        };
        let mut s = format!("{want}{state}");
        if self.flag == "reinstreq" {
            s.push('R');
        }
        s
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Package {
    pub name: String,
    pub arch: String,
    pub version: String,
    pub status: Status,
}

// The first line that list_packages.sh prints. Its last line goes on with what became of the query.
pub fn start_line(nonce: &str) -> String {
    format!("PARITY-PACKAGES {nonce}")
}

// A different nonce in every run, not for security.
#[cfg(test)]
pub(crate) fn test_nonce() -> String {
    use std::hash::{BuildHasher, RandomState};
    format!("{:016x}", RandomState::new().hash_one(0u8))
}

// What list_packages.sh prints after its first line START, sorted by name and architecture. None if the target has no dpkg packages.
pub fn parse_list(data: &[u8], start: &str) -> Result<Option<Vec<Package>>, String> {
    let end = format!("{start} ");
    let mut packages = BTreeMap::new();
    let mut malformed = None;
    for (i, line) in data.split_inclusive(|&c| c == b'\n').enumerate() {
        let Some(line) = line.strip_suffix(b"\n") else {
            break;
        };
        if let Some(result) = line.strip_prefix(end.as_bytes()) {
            if result == b"none" {
                return Ok(None);
            }
            let code = match result.strip_suffix(b" foreign") {
                Some(_) if i == 0 => return Ok(None),
                Some(code) => code,
                None => result,
            };
            let code = str::from_utf8(code).ok().and_then(|c| c.parse::<u8>().ok());
            return match (code, malformed) {
                (None, _) => break,
                (Some(0), _) if i == 0 => Err(
                    "dpkg-query lists no packages, not even dpkg: its database is missing or empty"
                        .into(),
                ),
                (Some(0), None) => Ok(Some(packages.into_values().collect())),
                (Some(0), Some(n)) => Err(format!("line {n} of the list has an unexpected format")),
                (Some(code), _) => Err(format!(
                    "dpkg-query ended with exit status {code}; see the messages above"
                )),
            };
        }
        match parse_line(line) {
            Some(p) => {
                packages.insert((p.name.clone(), p.arch.clone()), p);
            }
            None => {
                malformed.get_or_insert(i + 1);
            }
        }
    }
    Err("the list was cut off".into())
}

// Field values come from the target and are quoted as paths are (`files::show`).
fn parse_line(line: &[u8]) -> Option<Package> {
    let fields: Vec<_> = line.split(|&c| c == b'\t').collect();
    let [name, arch, version, status] = fields.try_into().ok()?;
    if name.is_empty() {
        return None;
    }
    Some(Package {
        name: show(name),
        arch: show(arch),
        version: show(version),
        status: Status::parse(status)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackageChange {
    pub name: String,
    pub arch: String,
    pub a: Side,
    pub b: Side,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Side {
    pub version: String,
    pub status: Status,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct PackageDiff {
    pub only_a: Vec<Package>,
    pub only_b: Vec<Package>,
    pub changed: Vec<PackageChange>,
}

impl PackageDiff {
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    pub fn count(&self) -> usize {
        self.only_a.len() + self.only_b.len() + self.changed.len()
    }
}

pub fn compare(a: &[Package], b: &[Package]) -> PackageDiff {
    fn index(list: &[Package]) -> BTreeMap<(&str, &str), &Package> {
        list.iter()
            .map(|p| ((p.name.as_str(), p.arch.as_str()), p))
            .collect()
    }
    let side = |p: &Package| Side {
        version: p.version.clone(),
        status: p.status.clone(),
    };
    let (am, bm) = (index(a), index(b));
    let mut d = PackageDiff::default();
    for (k, pa) in &am {
        match bm.get(k) {
            None => d.only_a.push((*pa).clone()),
            Some(pb) if pa != pb => d.changed.push(PackageChange {
                name: pa.name.clone(),
                arch: pa.arch.clone(),
                a: side(pa),
                b: side(pb),
            }),
            Some(_) => {}
        }
    }
    for (k, pb) in &bm {
        if !am.contains_key(k) {
            d.only_b.push((*pb).clone());
        }
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(name: &str, arch: &str, version: &str, status: &str) -> Package {
        Package {
            name: name.into(),
            arch: arch.into(),
            version: version.into(),
            status: Status::parse(status.as_bytes()).unwrap(),
        }
    }

    const OK: &str = "install ok installed";

    // Parses LIST and an end line with RESULT.
    fn parse(list: &str, result: &str) -> Result<Option<Vec<Package>>, String> {
        let start = start_line(&test_nonce());
        parse_list(format!("{list}{start} {result}\n").as_bytes(), &start)
    }

    #[test]
    fn start_line_has_the_nonce() {
        let test_nonce = test_nonce();
        assert_eq!(
            start_line(&test_nonce),
            format!("PARITY-PACKAGES {test_nonce}")
        );
    }

    #[test]
    fn parses_a_list() {
        let list = "\
libc6\ti386\t2.36-9\tinstall ok installed
libc6\tamd64\t2.36-9\tinstall ok installed
old\tall\t1.0\tdeinstall ok config-files
bare\t\t\tinstall ok half-installed
";
        let packages = vec![
            pkg("bare", "", "", "install ok half-installed"),
            pkg("libc6", "amd64", "2.36-9", OK),
            pkg("libc6", "i386", "2.36-9", OK),
            pkg("old", "all", "1.0", "deinstall ok config-files"),
        ];
        assert_eq!(parse(list, "0"), Ok(Some(packages.clone())));
        // What comes after the end line does not count.
        assert_eq!(parse(list, "0\nlogout"), Ok(Some(packages)));
    }

    #[test]
    fn target_without_dpkg_packages() {
        // Without dpkg-query, or with the tools of dpkg on another distribution.
        for end in ["none", "0 foreign", "2 foreign"] {
            assert_eq!(parse("", end), Ok(None), "{end}");
        }
        // What is listed counts.
        let list = Ok(Some(vec![pkg("bash", "amd64", "5.2", OK)]));
        assert_eq!(parse(BASH, "0 foreign"), list);
        assert!(parse(BASH, "2 foreign").is_err());
    }

    const BASH: &str = "bash\tamd64\t5.2\tinstall ok installed\n";

    #[test]
    fn refuses_an_incomplete_list() {
        let [start, other] = [(); 2].map(|()| start_line(&test_nonce()));
        for list in [
            "",
            BASH,
            &format!("{BASH}{other} 0\n"),
            &format!("{BASH}{start}\n"),
            &format!("{BASH}{start} x\n"),
            // Without the line break, it can be the start of a longer code.
            &format!("{BASH}{start} 0"),
            &format!("bash\tamd{start} 0\n"),
        ] {
            let e = Err("the list was cut off".to_string());
            assert_eq!(parse_list(list.as_bytes(), &start), e, "{list:?}");
        }
    }

    #[test]
    fn refuses_a_failed_query() {
        for list in ["", BASH, "no package\n"] {
            assert_eq!(
                parse(list, "2"),
                Err("dpkg-query ended with exit status 2; see the messages above".into())
            );
        }
    }

    #[test]
    fn refuses_an_empty_list() {
        assert_eq!(
            parse("", "0"),
            Err(
                "dpkg-query lists no packages, not even dpkg: its database is missing or empty"
                    .into()
            )
        );
    }

    #[test]
    fn refuses_a_malformed_line() {
        for line in [
            "",
            "a\tall\tinstall ok installed",
            "a\tall\t1\tinstall ok installed\t",
            "\tall\t1\tinstall ok installed",
            "a\tall\t1\tinstall ok",
            "a\tall\t1\tinstall ok installed x",
        ] {
            assert_eq!(
                parse(&format!("{BASH}{line}\n{BASH}"), "0"),
                Err("line 2 of the list has an unexpected format".into()),
                "{line:?}"
            );
        }
    }

    #[test]
    fn quotes_fields() {
        let start = start_line(&test_nonce());
        let mut list = b"evil\x1b[2J\tam\"d64\t1.0\xe9\tinstall ok \x1binstalled\n".to_vec();
        list.extend(format!("{start} 0\n").bytes());
        assert_eq!(
            parse_list(&list, &start),
            Ok(Some(vec![Package {
                name: r#""evil\033[2J""#.into(),
                arch: r#""am\"d64""#.into(),
                version: r#""1.0\351""#.into(),
                status: Status {
                    want: "install".into(),
                    flag: "ok".into(),
                    state: r#""\033installed""#.into(),
                },
            }]))
        );
    }

    #[test]
    fn status_note_and_abbrev() {
        let s = |v: &str| Status::parse(v.as_bytes()).unwrap();
        assert_eq!(s(OK).note(), None);
        assert_eq!(s(OK).abbrev(), "ii");
        assert_eq!(s("hold ok installed").note().as_deref(), Some("hold"));
        assert_eq!(s("hold ok installed").abbrev(), "hi");
        assert_eq!(
            s("deinstall ok config-files").note().as_deref(),
            Some("deinstall, config-files")
        );
        assert_eq!(s("deinstall ok config-files").abbrev(), "rc");
        assert_eq!(s("install reinstreq half-installed").abbrev(), "iHR");
        for (status, abbrev) in [
            ("purge ok not-installed", "pn"),
            ("install ok unpacked", "iU"),
            ("install ok half-configured", "iF"),
            ("install ok triggers-awaited", "iW"),
            ("install ok triggers-pending", "it"),
            ("unknown ok not-installed", "un"),
        ] {
            assert_eq!(s(status).abbrev(), abbrev, "{status}");
        }
    }

    #[test]
    fn compares() {
        let a = vec![
            pkg("bash", "amd64", "5.2", OK),
            pkg("curl", "amd64", "8.0", OK),
            pkg("less", "amd64", "6.0", OK),
            pkg("vim", "amd64", "9.0", OK),
        ];
        let b = vec![
            pkg("bash", "amd64", "5.2", OK),
            pkg("curl", "amd64", "8.1", OK),
            pkg("less", "amd64", "6.0", "hold ok installed"),
            pkg("nano", "amd64", "7.0", OK),
        ];
        let d = compare(&a, &b);
        assert_eq!(d.only_a, vec![pkg("vim", "amd64", "9.0", OK)]);
        assert_eq!(d.only_b, vec![pkg("nano", "amd64", "7.0", OK)]);
        let changed: Vec<&str> = d.changed.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(changed, ["curl", "less"]);
        assert_eq!(
            (
                d.changed[0].a.version.as_str(),
                d.changed[0].b.version.as_str()
            ),
            ("8.0", "8.1")
        );
        assert_eq!(d.changed[1].b.status.note().as_deref(), Some("hold"));
        assert!(compare(&a, &a).is_empty());
        for (a, b) in [(&a[..1], &[][..]), (&[][..], &a[..1])] {
            assert!(!compare(a, b).is_empty());
        }
        assert!(!compare(&a[1..2], &b[1..2]).is_empty());
    }
}
