//! Validation of paths received from the CLI.

use parity_proto::MAX_PATH;

pub(crate) fn too_long(p: &[u8]) -> bool {
    p.len() > MAX_PATH
}

// Accepts only absolute, normalised paths: no empty, `.` or `..`
// components, no trailing slash (except for `/` itself), no NUL bytes.
pub(crate) fn validate(p: &[u8]) -> Result<(), String> {
    if too_long(p) {
        return Err(format!("path too long: {} bytes", p.len()));
    }
    let show = String::from_utf8_lossy(p);
    if p.first() != Some(&b'/') {
        return Err(format!("path is not absolute: {show}"));
    }
    if p.contains(&0) {
        return Err("path contains a NUL byte".into());
    }
    if p == b"/" {
        return Ok(());
    }
    for c in p[1..].split(|&b| b == b'/') {
        if c.is_empty() || c == b"." || c == b".." {
            return Err(format!("path is not normalised: {show}"));
        }
    }
    Ok(())
}

// Components of a validated path; empty for `/`.
pub(crate) fn components(p: &[u8]) -> impl Iterator<Item = &[u8]> {
    p[1..].split(|&b| b == b'/').filter(|c| !c.is_empty())
}

pub(crate) fn join(parent: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(parent.len() + 1 + name.len());
    p.extend_from_slice(parent);
    if parent != b"/" {
        p.push(b'/');
    }
    p.extend_from_slice(name);
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use parity_proto::MAX_TEXT;

    #[test]
    fn longest_path() {
        let mut p = vec![b'a'; MAX_PATH];
        p[0] = b'/';
        assert!(validate(&p).is_ok());
        assert!(!too_long(&p));
        p.push(b'a');
        assert!(validate(&p).is_err());
        assert!(too_long(&p));
    }

    #[test]
    fn valid_paths() {
        for p in [
            &b"/"[..],
            b"/etc",
            b"/etc/ssh/sshd_config",
            b"/a/.hidden",
            b"/a/..b",
        ] {
            assert!(validate(p).is_ok(), "{p:?}");
        }
    }

    #[test]
    fn invalid_paths() {
        for p in [
            &b""[..],
            b"etc",
            b"//etc",
            b"/etc/",
            b"/etc/../shadow",
            b"/etc/./shadow",
            b"/etc//shadow",
            b"/etc/sh\0adow",
            b"/..",
        ] {
            assert!(validate(p).is_err(), "{p:?}");
        }
        assert!(validate(&[b'/'; MAX_PATH + 1]).is_err());
    }

    // Else the CLI refuses the answer.
    #[test]
    fn an_error_fits_in_a_text() {
        for n in [MAX_PATH, MAX_PATH + 1, 1 << 20] {
            let p = [b"/".as_slice(), &vec![0xff; n - 2], b"/"].concat();
            assert_eq!(p.len(), n);
            let e = validate(&p).unwrap_err();
            assert!(e.len() <= MAX_TEXT, "{n}: {}", e.len());
        }
    }

    #[test]
    fn join_and_components() {
        assert_eq!(join(b"/", b"etc"), b"/etc");
        assert_eq!(join(b"/etc", b"x"), b"/etc/x");
        assert_eq!(components(b"/").count(), 0);
        assert_eq!(components(b"/a/b").collect::<Vec<_>>(), vec![b"a", b"b"]);
    }
}
