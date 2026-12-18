//! Sensitive paths: `docs/collect-mode.md`, Patterns and sensitive paths.

use std::collections::HashSet;
use std::os::fd::{AsFd, OwnedFd};

use parity_proto::FileKind;
use parity_proto::pattern::RuleSet;

use crate::{fs, path, sys};

// Built in, always applied. Extra patterns from the CLI only add to it.
const BUILTIN: &[&str] = &[
    "/etc/shadow",
    "/etc/shadow-",
    "/etc/gshadow",
    "/etc/gshadow-",
    "/etc/security/opasswd",
    "/var/backups/shadow.bak",
    "/var/backups/gshadow.bak",
    "/etc/ssh/ssh_host_*_key",
    "/etc/ssl/private",
    "/etc/krb5.keytab",
    "/etc/ipsec.secrets",
    "/etc/ppp/chap-secrets",
    "/etc/ppp/pap-secrets",
    "/etc/wireguard",
    "/etc/NetworkManager/system-connections",
    "/etc/letsencrypt/archive",
    "/etc/letsencrypt/keys",
    "/root/.ssh",
    "/root/.gnupg",
    "/home/*/.ssh",
    "/home/*/.gnupg",
    "/var/lib/systemd/random-seed",
];

const MAX_EXTRA: usize = 256;

// The built-in patterns, as [`Sensitive::from_patterns`] takes them.
pub(crate) fn builtin() -> Vec<Vec<u8>> {
    BUILTIN.iter().map(|p| p.as_bytes().to_vec()).collect()
}

#[derive(Debug)]
pub(crate) struct Sensitive {
    builtin: RuleSet,
    // A `!` here lifts only these rules.
    user: RuleSet,
    // Device and inode of sensitive regular files, also those with one link: a link made after the scan is still found.
    linked: HashSet<(u64, u64)>,
}

impl Sensitive {
    // The list from the patterns that always apply and the extra patterns of a request, without looking for hard links: opens no file.
    pub(crate) fn from_patterns(builtin: &[Vec<u8>], extra: &[Vec<u8>]) -> Result<Self, String> {
        if extra.len() > MAX_EXTRA {
            return Err(format!("more than {MAX_EXTRA} sensitive patterns"));
        }
        let parse =
            |p| RuleSet::parse(p).map_err(|(_, e)| format!("invalid sensitive pattern: {e}"));
        let builtin = parse(builtin)?;
        if builtin.has_negation() {
            return Err(
                "invalid sensitive pattern: '!' is not allowed in the built-in list".into(),
            );
        }
        Ok(Sensitive {
            builtin,
            user: parse(extra)?,
            linked: HashSet::new(),
        })
    }

    // Looks for hard links to sensitive files at and below `root`, a validated path.
    pub(crate) fn scan_links(&mut self, root: &[u8], closed: fn() -> bool) -> Result<(), String> {
        let mut linked = HashSet::new();
        if self.may_cover(root)
            && let Ok(fd) = fs::open_dir(root)
        {
            self.scan(fd, root, self.matches(root, true), closed, &mut linked)?;
        }
        self.linked = linked;
        Ok(())
    }

    pub(crate) fn matches(&self, p: &[u8], is_dir: bool) -> bool {
        self.builtin.covers(p, is_dir) || self.user.covers(p, is_dir)
    }

    // What `matches` gives for every path in the directory `dir`, if the directory decides it: all are sensitive below a sensitive
    // directory, and none where no pattern reaches. `covered`: what `matches` gave for `dir`.
    pub(crate) fn decides_below(&self, covered: bool, dir: &[u8]) -> Option<bool> {
        if covered {
            Some(true)
        } else if self.may_cover(dir) {
            None
        } else {
            Some(false)
        }
    }

    // `matches` for a path in a directory, from what `decides_below` gave for the directory: else only the path itself is decided.
    pub(crate) fn matches_below(&self, parent: Option<bool>, p: &[u8], is_dir: bool) -> bool {
        parent.unwrap_or_else(|| {
            self.builtin.decide(p, is_dir) == Some(true)
                || self.user.decide(p, is_dir) == Some(true)
        })
    }

    // Whether a file is a hard link of a sensitive file.
    pub(crate) fn is_link_of_sensitive(&self, st: &libc::stat) -> bool {
        st.st_nlink > 1 && self.linked.contains(&(st.st_dev, st.st_ino))
    }

    fn may_cover(&self, p: &[u8]) -> bool {
        self.builtin.may_cover_at_or_below(p) || self.user.may_cover_at_or_below(p)
    }

    // Notes the sensitive regular files below the directory `fd` at `p`. Stats only names a rule can reach, which
    // includes every name below a sensitive directory. `covered`: what `matches` gave for `p`.
    fn scan(
        &self,
        fd: OwnedFd,
        p: &[u8],
        covered: bool,
        closed: fn() -> bool,
        linked: &mut HashSet<(u64, u64)>,
    ) -> Result<(), String> {
        let Ok((dir, names)) = sys::Dir::read(fd) else {
            return Ok(());
        };
        for name in names {
            let child = path::join(p, name.as_bytes());
            if path::too_long(&child) || !(covered || self.may_cover(&child)) {
                continue;
            }
            if closed() {
                return Err("session closed".into());
            }
            let Ok(st) = sys::fstatat(dir.as_fd(), &name) else {
                continue;
            };
            let is_dir = sys::file_kind(st.st_mode) == FileKind::Directory;
            let sensitive = self.matches_below(covered.then_some(true), &child, is_dir);
            if is_dir {
                if let Ok(sub) = sys::openat(dir.as_fd(), &name, sys::DIR_FLAGS) {
                    self.scan(sub, &child, sensitive, closed, linked)?;
                }
            } else if sensitive {
                note(&st, linked);
            }
        }
        Ok(())
    }
}

fn note(st: &libc::stat, linked: &mut HashSet<(u64, u64)>) {
    if sys::file_kind(st.st_mode) == FileKind::Regular {
        linked.insert((st.st_dev, st.st_ino));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_patterns() {
        let s = Sensitive::from_patterns(&builtin(), &[]).unwrap();
        for (p, is_dir) in [
            (&b"/etc/shadow"[..], false),
            (b"/etc/gshadow-", false),
            (b"/etc/ssh/ssh_host_rsa_key", false),
            (b"/etc/ssl/private", true),
            (b"/etc/ssl/private/server.key", false),
            (b"/root/.ssh/id_ed25519", false),
            (b"/home/alice/.ssh/authorized_keys", false),
        ] {
            assert!(s.matches(p, is_dir), "{}", String::from_utf8_lossy(p));
        }
        for (p, is_dir) in [
            (&b"/etc/passwd"[..], false),
            (b"/etc/shadowx", false),
            (b"/etc/ssh/ssh_host_rsa_key.pub", false),
            (b"/etc/ssl", true),
            (b"/etc/ssl/certs/x.pem", false),
            (b"/home/alice", true),
            (b"/home/alice/.bashrc", false),
            (b"/", true),
        ] {
            assert!(!s.matches(p, is_dir), "{}", String::from_utf8_lossy(p));
        }
    }

    #[test]
    fn a_directory_decides_for_its_children() {
        let s = Sensitive::from_patterns(
            &[b"/s/*/key".to_vec()],
            &[b"/u".to_vec(), b"!/n/x".to_vec()],
        )
        .unwrap();
        assert_eq!(s.decides_below(true, b"/other"), Some(true));
        for (dir, expected) in [
            (&b"/"[..], None),
            (b"/s", None),
            (b"/s/a", None),
            (b"/u", None),
            (b"/other", Some(false)),
            (b"/n", Some(false)),
        ] {
            assert_eq!(
                s.decides_below(false, dir),
                expected,
                "{}",
                dir.escape_ascii()
            );
        }
    }

    #[test]
    fn matches_below_the_parent() {
        let patterns = |p: &[&[u8]]| p.iter().map(|p| p.to_vec()).collect::<Vec<_>>();
        let s = Sensitive::from_patterns(
            &patterns(&[b"/s"]),
            &patterns(&[b"/u/*", b"!/u/open", b"/d/"]),
        )
        .unwrap();
        for (parent, p, is_dir, expected) in [
            (None, &b"/s"[..], true, true),
            (None, b"/u/x", false, true),
            (None, b"/u/open", false, false),
            (None, b"/other", false, false),
            (None, b"/d", true, true),
            (None, b"/d", false, false),
            (Some(true), b"/s/x", false, true),
            (Some(false), b"/u/x", false, false),
        ] {
            assert_eq!(
                s.matches_below(parent, p, is_dir),
                expected,
                "{}",
                p.escape_ascii()
            );
        }
        // As `matches` from the root down.
        for (p, is_dir) in [
            (&b"/s/a/b"[..], false),
            (b"/u/open/x", false),
            (b"/d/x", true),
            (b"/other/x", false),
        ] {
            let cut = p.iter().rposition(|&b| b == b'/').unwrap();
            let parent = s.decides_below(s.matches(&p[..cut], true), &p[..cut]);
            assert_eq!(
                s.matches_below(parent, p, is_dir),
                s.matches(p, is_dir),
                "{}",
                p.escape_ascii()
            );
        }
    }

    #[test]
    fn extra_patterns_add() {
        let new = |extra: &[&[u8]]| {
            Sensitive::from_patterns(
                &builtin(),
                &extra.iter().map(|p| p.to_vec()).collect::<Vec<_>>(),
            )
        };
        let s = new(&[b"/srv/*/secrets"]).unwrap();
        assert!(s.matches(b"/srv/app/secrets/db", false));
        assert!(s.matches(b"/etc/shadow", false));
        // A negation lifts only the extra patterns, never the built-in ones.
        let s = new(&[b"!/etc/shadow", b"!/home/*/.ssh"]).unwrap();
        assert!(s.matches(b"/etc/shadow", false));
        assert!(s.matches(b"/home/alice/.ssh/id", false));
        let s = new(&[b"/srv/*", b"!/srv/public"]).unwrap();
        assert!(s.matches(b"/srv/app", true));
        assert!(!s.matches(b"/srv/public", true));
        assert_eq!(
            new(&[b"relative"]).unwrap_err(),
            "invalid sensitive pattern: does not start with '/' (any depth is '/**/name')"
        );
        assert!(new(&[b"/a/../b"]).is_err());
        assert!(Sensitive::from_patterns(&[], &vec![b"/x".to_vec(); MAX_EXTRA]).is_ok());
        assert!(Sensitive::from_patterns(&[], &vec![b"/x".to_vec(); MAX_EXTRA + 1]).is_err());
    }

    #[test]
    fn builtin_patterns_have_no_negation() {
        let builtin = [b"/etc/shadow".to_vec(), b"!/x".to_vec()];
        assert_eq!(
            Sensitive::from_patterns(&builtin, &[]).unwrap_err(),
            "invalid sensitive pattern: '!' is not allowed in the built-in list"
        );
        assert!(Sensitive::from_patterns(&builtin[..1], &[]).is_ok());
    }

    #[test]
    fn hard_links_need_a_second_name() {
        let mut s = Sensitive::from_patterns(&[], &[]).unwrap();
        s.linked.insert((1, 2));
        // SAFETY: stat is plain data, all zeroes is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (st.st_dev, st.st_ino, st.st_nlink) = (1, 2, 2);
        assert!(s.is_link_of_sensitive(&st));
        st.st_nlink = 1;
        assert!(!s.is_link_of_sensitive(&st));
    }

    #[test]
    fn only_regular_files_are_noted() {
        // SAFETY: stat is plain data, all zeroes is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let mut linked = HashSet::new();
        for (mode, nlink, ino) in [
            (libc::S_IFREG, 1, 1),
            (libc::S_IFDIR, 2, 2),
            (libc::S_IFREG, 2, 3),
            (libc::S_IFREG, 3, 4),
        ] {
            (st.st_mode, st.st_nlink, st.st_ino) = (mode | 0o644, nlink, ino);
            note(&st, &mut linked);
        }
        assert_eq!(linked, HashSet::from([(0, 1), (0, 3), (0, 4)]));
    }
}
