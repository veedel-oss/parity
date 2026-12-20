//! The holder's first line, which the collector writes and the CLI reads: `docs/collect-mode.md`, Attaching.

use crate::Protocol;

const HOLD_PREFIX: &str = "PARITY-HOLD";

// Its fields up to the version never change, so a collector of any protocol is recognised.
#[derive(Debug, PartialEq, Eq)]
pub struct HoldLine {
    pub protocol: Protocol,
    pub version: String,
    // None if the fields after the version do not parse.
    pub pid: Option<u32>,
}

// `version` is the collector's, not this crate's.
pub fn format_hold_line(protocol: Protocol, version: &str, pid: u32) -> String {
    format!(
        "{HOLD_PREFIX} {} {} {version} {pid}\n",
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
    let pid = it.next().and_then(|pid| pid.parse().ok());
    Some(HoldLine {
        protocol,
        version,
        pid: pid.filter(|_| it.next().is_none()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: Protocol = Protocol { major: 1, minor: 2 };

    #[test]
    fn format() {
        assert_eq!(
            format_hold_line(P, "0.1.0", 42),
            "PARITY-HOLD 1 2 0.1.0 42\n"
        );
    }

    #[test]
    fn round_trip() {
        let protocol = Protocol {
            major: u32::MAX,
            minor: 7,
        };
        let line = format_hold_line(protocol, "1.2.3-rc.1+x", u32::MAX);
        assert_eq!(
            parse_hold_line(&line),
            Some(Ok(HoldLine {
                protocol,
                version: "1.2.3-rc.1+x".into(),
                pid: Some(u32::MAX),
            }))
        );
    }

    #[test]
    fn hold_lines() {
        for (l, pid) in [
            ("PARITY-HOLD 1 2 0.1.0 1234\n", Some(1234)),
            ("PARITY-HOLD 1 2 0.1.0", None),
            ("PARITY-HOLD 1 2 0.1.0 x", None),
            ("PARITY-HOLD 1 2 0.1.0 -1", None),
            // A path of the target, which the CLI never takes.
            ("PARITY-HOLD 1 2 0.1.0 1 2f7573722f62696e2f78", None),
        ] {
            assert_eq!(
                parse_hold_line(l),
                Some(Ok(HoldLine {
                    protocol: P,
                    version: "0.1.0".into(),
                    pid,
                })),
                "{l}"
            );
        }
        assert_eq!(parse_hold_line("hello"), None);
        for l in [
            "PARITY-HOLD",
            "PARITY-HOLD 1 2",
            "PARITY-HOLD x 2 0.1.0 1",
            "PARITY-HOLD 1 x 0.1.0 1",
            "PARITY-HOLDER 1 2 0.1.0 1",
        ] {
            assert_eq!(parse_hold_line(l), Some(Err(Unrecognised)), "{l}");
        }
    }
}
