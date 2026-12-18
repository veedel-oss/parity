//! The holder's first line, which the collector writes and the CLI reads: `docs/collect-mode.md`, Attaching.

use std::fmt::Write as _;

use crate::Protocol;

const HOLD_PREFIX: &str = "PARITY-HOLD";

// Its fields up to the version never change, so a collector of any protocol is recognised.
#[derive(Debug, PartialEq, Eq)]
pub struct HoldLine {
    pub protocol: Protocol,
    pub version: String,
    // None if the fields after the version do not parse.
    pub holder: Option<Holder>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    // Absolute path of the holder's binary, which the escalated command runs.
    pub exe: String,
}

// `version` is the collector's, not this crate's.
pub fn format_hold_line(protocol: Protocol, version: &str, pid: u32, exe: &[u8]) -> String {
    let hex: String = exe.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    format!(
        "{HOLD_PREFIX} {} {} {version} {pid} {hex}\n",
        protocol.major, protocol.minor,
    )
}

// The holder's line, but the fields up to the version do not parse.
#[derive(Debug, PartialEq, Eq)]
pub struct Unrecognised;

// None for a line that is not the holder's.
pub fn parse_hold_line(line: &str) -> Option<Result<HoldLine, Unrecognised>> {
    line.starts_with(HOLD_PREFIX)
        .then(|| fields(line).ok_or(Unrecognised))
}

fn fields(line: &str) -> Option<HoldLine> {
    let mut it = line.trim_end().split(' ');
    if it.next()? != HOLD_PREFIX {
        return None;
    }
    let protocol = Protocol {
        major: it.next()?.parse().ok()?,
        minor: it.next()?.parse().ok()?,
    };
    let version = it.next()?.to_string();
    let holder = (|| {
        let pid = it.next()?.parse().ok()?;
        let hex = it.next()?;
        if it.next().is_some() || hex.len() % 2 != 0 {
            return None;
        }
        let bytes: Option<Vec<u8>> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
            .collect();
        let exe = String::from_utf8(bytes?).ok()?;
        if !exe.starts_with('/') || exe.chars().any(char::is_control) {
            return None;
        }
        Some(Holder { pid, exe })
    })();
    Some(HoldLine {
        protocol,
        version,
        holder,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format() {
        let p = Protocol { major: 1, minor: 2 };
        assert_eq!(
            format_hold_line(p, "0.1.0", 42, b"/usr/bin/x"),
            "PARITY-HOLD 1 2 0.1.0 42 2f7573722f62696e2f78\n"
        );
        assert_eq!(
            format_hold_line(p, "v", 0, &[0x00, 0x0a, 0x1b, 0x7f, 0x80, 0xff, b'/']),
            "PARITY-HOLD 1 2 v 0 000a1b7f80ff2f\n"
        );
    }

    #[test]
    fn round_trip() {
        let protocol = Protocol {
            major: u32::MAX,
            minor: 7,
        };
        // Every hex digit as the low half of a byte, and 2 to f as the high half: 0 and 1 are control characters, which format() covers.
        let ascii: String = (0x20..=0x7e_u8).map(char::from).collect();
        let exe = format!("/{ascii}é€𝄞ж");
        let line = format_hold_line(protocol, "1.2.3-rc.1+x", u32::MAX, exe.as_bytes());
        assert_eq!(
            parse_hold_line(&line),
            Some(Ok(HoldLine {
                protocol,
                version: "1.2.3-rc.1+x".into(),
                holder: Some(Holder { pid: u32::MAX, exe }),
            }))
        );
        // Written as they are, refused when read.
        for exe in [&b"sh"[..], b"/x\x1b", b"/\xff"] {
            let line = format_hold_line(protocol, "v", 1, exe);
            assert_eq!(
                parse_hold_line(&line).unwrap().unwrap().holder,
                None,
                "{line}"
            );
        }
    }

    #[test]
    fn hold_lines() {
        let l = "PARITY-HOLD 1 2 0.1.0 1234 2f7573722f62696e2f706172697479\n";
        assert_eq!(
            parse_hold_line(l),
            Some(Ok(HoldLine {
                protocol: Protocol { major: 1, minor: 2 },
                version: "0.1.0".into(),
                holder: Some(Holder {
                    pid: 1234,
                    exe: "/usr/bin/parity".into()
                }),
            }))
        );
        for l in [
            "PARITY-HOLD 1 2 0.1.0",
            "PARITY-HOLD 1 2 0.1.0 x 2f",
            "PARITY-HOLD 1 2 0.1.0 1 2",
            "PARITY-HOLD 1 2 0.1.0 1 zz",
            "PARITY-HOLD 1 2 0.1.0 1 ff",
            "PARITY-HOLD 1 2 0.1.0 1 2f x",
            // sh, and /x with ESC
            "PARITY-HOLD 1 2 0.1.0 1 7368",
            "PARITY-HOLD 1 2 0.1.0 1 2f781b",
        ] {
            let h = parse_hold_line(l).unwrap().unwrap();
            assert_eq!(h.protocol, Protocol { major: 1, minor: 2 }, "{l}");
            assert_eq!(h.holder, None, "{l}");
        }
        assert_eq!(parse_hold_line("hello"), None);
        for l in [
            "PARITY-HOLD",
            "PARITY-HOLD 1 2",
            "PARITY-HOLD x 2 0.1.0 1 2f",
            "PARITY-HOLD 1 x 0.1.0 1 2f",
            "PARITY-HOLDER 1 2 0.1.0 1 2f",
        ] {
            assert_eq!(parse_hold_line(l), Some(Err(Unrecognised)), "{l}");
        }
    }
}
