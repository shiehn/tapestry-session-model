//! Trash entries: origin records, the path encoding, and the age and cap
//! rules.
//!
//! Each entry is a folder `.tapestry/trash/<id>/`. It holds `origin.json`,
//! which records where the item came from, and `item`, the item itself. The
//! origin record is written and made durable before the item is moved in, so
//! a crash leaves each item either in place or in trash with its origin.

use crate::canonical::{self, Value};
use crate::hash::Sha256;
use crate::io::RawPath;
use crate::layout;
use crate::names::{LogName, Seq, TrashId};

fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-' | b'/')
}

/// Percent-encodes raw path bytes. Every byte outside
/// `A-Z a-z 0-9 . _ ~ - /` becomes `%XX` in uppercase hex, including `%`.
pub(crate) fn encode_path(raw: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut s = String::with_capacity(raw.len());
    for &b in raw {
        if unreserved(b) {
            s.push(char::from(b));
        } else {
            s.push('%');
            s.push(char::from(HEX[usize::from(b >> 4)]));
            s.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
    s
}

/// Decodes [`encode_path`]. Returns `None` for anything it would not have
/// written.
pub(crate) fn decode_path(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hi = char::from(*b.get(i + 1)?).to_digit(16)?;
            let lo = char::from(*b.get(i + 2)?).to_digit(16)?;
            out.push(u8::try_from(hi * 16 + lo).ok()?);
            i += 3;
        } else if unreserved(b[i]) {
            out.push(b[i]);
            i += 1;
        } else {
            return None;
        }
    }
    Some(out)
}

/// What a trash entry holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrashKind {
    /// A blob moved out by GC.
    Blob,
    /// A named-file folder entry moved out by GC.
    File,
    /// A log tail saved by a set-aside or a broken-line cut.
    LogTail,
    /// An unreadable manifest kept as evidence.
    Manifest,
}

impl TrashKind {
    /// The name used in `origin.json`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::File => "file",
            Self::LogTail => "log-tail",
            Self::Manifest => "manifest",
        }
    }

    /// Parses the name used in `origin.json`.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "blob" => Some(Self::Blob),
            "file" => Some(Self::File),
            "log-tail" => Some(Self::LogTail),
            "manifest" => Some(Self::Manifest),
            _ => None,
        }
    }
}

/// The contents of `origin.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    /// When the entry was made, in Unix milliseconds.
    pub(crate) at_ms: u64,
    /// What it holds.
    pub(crate) kind: TrashKind,
    /// The original path as raw bytes.
    pub(crate) path: Vec<u8>,
    /// The item's SHA-256.
    pub(crate) sha256: Sha256,
    /// The item's size.
    pub(crate) size: u64,
    /// For log tails: the log.
    pub(crate) log: Option<LogName>,
    /// For log tails: the first sequence number in the tail.
    pub(crate) from_seq: Option<Seq>,
}

impl Origin {
    /// The record as canonical JSON.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut members = vec![
            ("at_ms", Value::from(self.at_ms)),
            ("kind", Value::from(self.kind.as_str())),
            ("path", Value::from(encode_path(&self.path))),
            ("sha256", Value::from(self.sha256.to_hex())),
            ("size", Value::from(self.size)),
        ];
        if let Some(log) = &self.log {
            members.push(("log", Value::from(log.as_str())));
        }
        if let Some(seq) = self.from_seq {
            members.push(("from_seq", Value::from(seq.0)));
        }
        canonical::to_vec(&Value::object(members))
    }

    /// Parses a record. Returns `None` for anything malformed.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let v = canonical::from_slice(bytes).ok()?;
        let log = match v.get("log") {
            None => None,
            Some(l) => Some(LogName::new(l.as_str()?).ok()?),
        };
        let from_seq = match v.get("from_seq") {
            None => None,
            Some(s) => Some(Seq(s.as_u64()?)),
        };
        Some(Self {
            at_ms: v.get("at_ms")?.as_u64()?,
            kind: TrashKind::parse(v.get("kind")?.as_str()?)?,
            path: decode_path(v.get("path")?.as_str()?)?,
            sha256: Sha256::from_hex(v.get("sha256")?.as_str()?)?,
            size: v.get("size")?.as_u64()?,
            log,
            from_seq,
        })
    }
}

/// The folder of a trash entry.
pub(crate) fn entry_dir(id: &TrashId) -> RawPath {
    layout::raw(layout::TRASH).join(id.as_str())
}

/// The origin record of a trash entry.
pub(crate) fn origin_path(id: &TrashId) -> RawPath {
    entry_dir(id).join("origin.json")
}

/// The item of a trash entry.
pub(crate) fn item_path(id: &TrashId) -> RawPath {
    entry_dir(id).join("item")
}

/// What a trash cleanup pass should do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cleanup {
    /// Entries to delete, oldest first.
    pub(crate) delete: Vec<TrashId>,
    /// Bytes left after deleting them.
    pub(crate) kept_bytes: u64,
    /// Whether the bytes left are over the cap.
    pub(crate) over_cap: bool,
}

/// Plans a cleanup pass over `(id, size)` entries.
///
/// - Entries at least `grace_ms` old are deleted.
/// - The cap never deletes an entry younger than the grace period (answer
///   11). So once old entries are gone, the cap only decides `over_cap`.
/// - If any entry is dated after `now_ms`, the clock has gone backwards and
///   nothing is deleted on this pass.
pub(crate) fn plan_cleanup(
    entries: &[(TrashId, u64)],
    now_ms: u64,
    grace_ms: u64,
    cap: u64,
) -> Cleanup {
    let total = entries
        .iter()
        .fold(0u64, |acc, (_, size)| acc.saturating_add(*size));
    if entries.iter().any(|(id, _)| id.created_ms() > now_ms) {
        return Cleanup {
            delete: Vec::new(),
            kept_bytes: total,
            over_cap: total > cap,
        };
    }
    let mut sorted: Vec<&(TrashId, u64)> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut delete = Vec::new();
    let mut kept = 0u64;
    for (id, size) in sorted {
        if now_ms - id.created_ms() >= grace_ms {
            delete.push(id.clone());
        } else {
            kept = kept.saturating_add(*size);
        }
    }
    Cleanup {
        delete,
        kept_bytes: kept,
        over_cap: kept > cap,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_encoding_round_trips_any_bytes() {
        let all: Vec<u8> = (0u8..=255).collect();
        let enc = encode_path(&all);
        assert!(enc.is_ascii());
        assert_eq!(decode_path(&enc), Some(all));
        assert_eq!(encode_path(b"a b/%.wav"), "a%20b/%25.wav");
        assert_eq!(encode_path("é".as_bytes()), "%C3%A9");
        assert_eq!(decode_path("a b"), None);
        assert_eq!(decode_path("%4"), None);
    }

    #[test]
    fn origin_round_trip() {
        let o = Origin {
            at_ms: 1234,
            kind: TrashKind::LogTail,
            path: b"logs/edits.log".to_vec(),
            sha256: Sha256::of(b"tail"),
            size: 4,
            log: Some(LogName::new("logs/edits.log").unwrap()),
            from_seq: Some(Seq(9)),
        };
        let bytes = o.to_bytes();
        assert!(canonical::is_canonical(&bytes));
        assert_eq!(Origin::from_bytes(&bytes), Some(o));
    }

    #[test]
    fn cleanup_rules() {
        let day = 86_400_000;
        let old = TrashId::new(1_000, 0);
        let young = TrashId::new(1_000 + day, 1);
        let entries = vec![(young.clone(), 3 << 30), (old.clone(), 10)];
        let c = plan_cleanup(&entries, 1_000 + day + 5, day, 2 << 30);
        assert_eq!(c.delete, vec![old]);
        assert_eq!(c.kept_bytes, 3 << 30);
        assert!(c.over_cap, "a young 3 GiB entry stays and is reported");

        let back = plan_cleanup(&entries, 500, day, 2 << 30);
        assert!(back.delete.is_empty(), "clock went backwards");
    }
}
