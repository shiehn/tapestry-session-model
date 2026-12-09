//! The log line format.
//!
//! A line is `<seq> <crc> <payload>\n`, where:
//! - `<crc>` is the CRC-32C of `<seq> <payload>`, written as 8 lowercase
//!   hex digits;
//! - each line's sequence number is exactly one more than the line before.
//!
//! The scanner tells a *torn* last line (no line feed) from a *broken* line
//! (a line feed, but bad syntax, a bad CRC or the wrong sequence number).

use std::fmt;

use crate::hash::{Sha256, crc32c, crc32c_update};
use crate::manifest::LogPrefix;
use crate::names::Seq;

/// Why a complete line is broken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LineError {
    /// The line does not have the `<seq> <crc> <payload>` shape.
    Syntax,
    /// The CRC does not match.
    Checksum,
    /// The sequence number is not the one expected.
    Sequence { expected: Seq, found: Seq },
}

impl fmt::Display for LineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax => write!(f, "malformed line"),
            Self::Checksum => write!(f, "line checksum mismatch"),
            Self::Sequence { expected, found } => {
                write!(f, "expected sequence number {expected}, found {found}")
            }
        }
    }
}

/// Encodes one line, including its line feed. `payload` must not contain a
/// line feed, and `seq` must be at least 1.
pub(crate) fn encode_line(seq: Seq, payload: &[u8]) -> Vec<u8> {
    let head = seq.0.to_string();
    let crc = crc32c_update(crc32c_update(crc32c(head.as_bytes()), b" "), payload);
    let mut out = Vec::with_capacity(head.len() + 10 + payload.len() + 1);
    out.extend_from_slice(head.as_bytes());
    out.push(b' ');
    out.extend_from_slice(format!("{crc:08x}").as_bytes());
    out.push(b' ');
    out.extend_from_slice(payload);
    out.push(b'\n');
    out
}

/// Parses one line without its line feed.
pub(crate) fn parse_line(line: &[u8]) -> Result<(Seq, &[u8]), LineError> {
    let sp = line
        .iter()
        .position(|&b| b == b' ')
        .ok_or(LineError::Syntax)?;
    let digits = &line[..sp];
    if digits.is_empty()
        || digits.len() > 20
        || digits[0] == b'0'
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return Err(LineError::Syntax);
    }
    let seq: u64 = std::str::from_utf8(digits)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(LineError::Syntax)?;
    let rest = &line[sp + 1..];
    if rest.len() < 9 || rest[8] != b' ' {
        return Err(LineError::Syntax);
    }
    let crc_hex = &rest[..8];
    if !crc_hex
        .iter()
        .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(LineError::Syntax);
    }
    let crc_text = std::str::from_utf8(crc_hex).map_err(|_| LineError::Syntax)?;
    let crc = u32::from_str_radix(crc_text, 16).map_err(|_| LineError::Syntax)?;
    let payload = &rest[9..];
    let actual = crc32c_update(crc32c_update(crc32c(digits), b" "), payload);
    if actual != crc {
        return Err(LineError::Checksum);
    }
    Ok((Seq(seq), payload))
}

/// Where one valid line lies in a log file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LineSpan {
    /// Its sequence number.
    pub(crate) seq: Seq,
    /// Offset of its first byte.
    pub(crate) start: u64,
    /// Offset of its payload.
    pub(crate) payload_start: u64,
    /// Offset just past its line feed.
    pub(crate) end: u64,
}

#[cfg(test)]
impl LineSpan {
    /// The payload bytes, taken from the file's bytes. Used by tests only.
    pub(crate) fn payload<'a>(&self, file: &'a [u8]) -> &'a [u8] {
        let a = usize::try_from(self.payload_start).unwrap_or(usize::MAX);
        let b = usize::try_from(self.end.saturating_sub(1)).unwrap_or(usize::MAX);
        file.get(a..b).unwrap_or(&[])
    }
}

/// How a scan ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ScanEnd {
    /// Every byte belongs to a valid line.
    Clean,
    /// The last line has no line feed. It starts at `offset`.
    Torn { offset: u64 },
    /// The line at `offset` ends in a line feed but is broken.
    Broken { offset: u64, error: LineError },
}

/// The result of scanning a log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Scan {
    /// The valid lines, in order.
    pub(crate) lines: Vec<LineSpan>,
    /// How the scan ended.
    pub(crate) end: ScanEnd,
}

impl Scan {
    /// The offset just past the last valid line.
    pub(crate) fn valid_len(&self) -> u64 {
        self.lines.last().map_or(0, |l| l.end)
    }

    /// The first valid sequence number.
    pub(crate) fn first_seq(&self) -> Option<Seq> {
        self.lines.first().map(|l| l.seq)
    }

    /// The last valid sequence number.
    pub(crate) fn last_seq(&self) -> Option<Seq> {
        self.lines.last().map(|l| l.seq)
    }

    /// The span of the line with sequence number `seq`.
    pub(crate) fn find(&self, seq: Seq) -> Option<&LineSpan> {
        let first = self.first_seq()?;
        let idx = usize::try_from(seq.0.checked_sub(first.0)?).ok()?;
        self.lines.get(idx).filter(|l| l.seq == seq)
    }
}

/// Scans `bytes` as a log. If `first` is given, the first line must carry
/// that sequence number.
pub(crate) fn scan(bytes: &[u8], first: Option<Seq>) -> Scan {
    let mut lines = Vec::new();
    let mut pos = 0usize;
    let mut expect = first;
    while pos < bytes.len() {
        let Some(nl) = bytes[pos..].iter().position(|&b| b == b'\n') else {
            return Scan {
                lines,
                end: ScanEnd::Torn { offset: pos as u64 },
            };
        };
        let line = &bytes[pos..pos + nl];
        let parsed = parse_line(line).and_then(|(seq, payload)| match expect {
            Some(e) if e != seq => Err(LineError::Sequence {
                expected: e,
                found: seq,
            }),
            _ => Ok((seq, payload)),
        });
        match parsed {
            Ok((seq, payload)) => {
                let payload_start = pos + (line.len() - payload.len());
                lines.push(LineSpan {
                    seq,
                    start: pos as u64,
                    payload_start: payload_start as u64,
                    end: (pos + nl + 1) as u64,
                });
                expect = Some(seq.plus_one());
            }
            Err(error) => {
                return Scan {
                    lines,
                    end: ScanEnd::Broken {
                        offset: pos as u64,
                        error,
                    },
                };
            }
        }
        pos += nl + 1;
    }
    Scan {
        lines,
        end: ScanEnd::Clean,
    }
}

/// Checks that `bytes` starts with exactly the committed prefix `p`: its
/// length, its hash, complete valid lines only, and the right first and last
/// sequence numbers.
pub(crate) fn verify_prefix(bytes: &[u8], p: &LogPrefix) -> Result<(), String> {
    let n = usize::try_from(p.bytes).map_err(|_| "committed prefix too large".to_owned())?;
    let Some(prefix) = bytes.get(..n) else {
        return Err(format!(
            "file has {} bytes; committed prefix has {}",
            bytes.len(),
            p.bytes
        ));
    };
    if Sha256::of(prefix) != p.sha256 {
        return Err("committed prefix hash differs".to_owned());
    }
    let s = scan(prefix, p.first);
    match &s.end {
        ScanEnd::Clean => {}
        ScanEnd::Torn { offset } => {
            return Err(format!("committed prefix ends mid-line at byte {offset}"));
        }
        ScanEnd::Broken { offset, error } => {
            return Err(format!("broken committed line at byte {offset}: {error}"));
        }
    }
    if s.first_seq() != p.first || s.last_seq() != p.last {
        return Err(format!(
            "committed records run {:?}..{:?}; manifest says {:?}..{:?}",
            s.first_seq(),
            s.last_seq(),
            p.first,
            p.last
        ));
    }
    Ok(())
}

/// Finds every run of exactly 64 lowercase hex digits in `payload`. Used by
/// GC when `GcOptions::scan_logs_for_hashes` is set.
pub(crate) fn find_hashes(payload: &[u8]) -> Vec<Sha256> {
    let is_hex = |c: u8| matches!(c, b'0'..=b'9' | b'a'..=b'f');
    let mut out = Vec::new();
    let mut i = 0;
    while i < payload.len() {
        if is_hex(payload[i]) {
            let start = i;
            while i < payload.len() && is_hex(payload[i]) {
                i += 1;
            }
            if i - start == 64
                && let Some(h) = std::str::from_utf8(&payload[start..i])
                    .ok()
                    .and_then(Sha256::from_hex)
            {
                out.push(h);
            }
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(range: std::ops::RangeInclusive<u64>) -> Vec<u8> {
        range
            .flat_map(|s| encode_line(Seq(s), format!("{{\"n\":{s}}}").as_bytes()))
            .collect()
    }

    #[test]
    fn encode_parse_round_trip() {
        let line = encode_line(Seq(42), b"hello world");
        assert_eq!(*line.last().unwrap(), b'\n');
        let (seq, payload) = parse_line(&line[..line.len() - 1]).unwrap();
        assert_eq!(seq, Seq(42));
        assert_eq!(payload, b"hello world");
        let empty = encode_line(Seq(1), b"");
        assert_eq!(parse_line(&empty[..empty.len() - 1]).unwrap().1, b"");
    }

    #[test]
    fn corruption_is_detected() {
        let mut line = encode_line(Seq(7), b"payload");
        line.pop();
        let n = line.len();
        line[n - 1] ^= 1;
        assert_eq!(parse_line(&line), Err(LineError::Checksum));
        assert_eq!(parse_line(b"07 00000000 x"), Err(LineError::Syntax));
        assert_eq!(parse_line(b"0 00000000 x"), Err(LineError::Syntax));
        assert_eq!(parse_line(b"\0\0\0\0"), Err(LineError::Syntax));
    }

    #[test]
    fn scan_clean_torn_broken() {
        let mut bytes = log(1..=3);
        let s = scan(&bytes, Some(Seq(1)));
        assert_eq!(s.end, ScanEnd::Clean);
        assert_eq!(s.last_seq(), Some(Seq(3)));
        assert_eq!(s.valid_len(), bytes.len() as u64);
        assert_eq!(s.find(Seq(2)).unwrap().payload(&bytes), b"{\"n\":2}");

        let good = bytes.len() as u64;
        bytes.extend_from_slice(b"4 dead");
        assert_eq!(scan(&bytes, None).end, ScanEnd::Torn { offset: good });

        bytes.extend_from_slice(b"beef\n");
        assert!(matches!(
            scan(&bytes, None).end,
            ScanEnd::Broken { offset, .. } if offset == good
        ));

        let skip = [log(1..=2), log(4..=4)].concat();
        assert!(matches!(
            scan(&skip, None).end,
            ScanEnd::Broken {
                error: LineError::Sequence { .. },
                ..
            }
        ));
        assert!(matches!(
            scan(&log(2..=3), Some(Seq(1))).end,
            ScanEnd::Broken { offset: 0, .. }
        ));
    }

    #[test]
    fn prefix_verification() {
        let bytes = log(5..=9);
        let s = scan(&bytes, None);
        let end = s.find(Seq(7)).unwrap().end;
        let p = LogPrefix {
            first: Some(Seq(5)),
            last: Some(Seq(7)),
            bytes: end,
            sha256: Sha256::of(&bytes[..end as usize]),
        };
        assert_eq!(verify_prefix(&bytes, &p), Ok(()));
        assert!(verify_prefix(&bytes[..end as usize - 1], &p).is_err());
        let wrong = LogPrefix {
            last: Some(Seq(8)),
            ..p
        };
        assert!(verify_prefix(&bytes, &wrong).is_err());
        assert_eq!(verify_prefix(b"", &LogPrefix::empty()), Ok(()));
    }

    #[test]
    fn hash_tokens() {
        let h = Sha256::of(b"x");
        let payload = format!("{{\"blob\":\"audio/{}.wav\",\"x\":\"{}0\"}}", h, h);
        assert_eq!(find_hashes(payload.as_bytes()), vec![h]);
        assert!(find_hashes(b"abc").is_empty());
    }
}
