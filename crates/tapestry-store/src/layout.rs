//! Where things live inside a project folder, and the names of journal
//! entries and temporaries. See the `format` module.

use crate::hash::Sha256;
use crate::io::RawPath;
use crate::names::{LogName, META_DIR, TEMP_MARKER};

/// The current manifest.
pub(crate) const MANIFEST: &str = ".tapestry/manifest.json";
/// The previous manifest.
pub(crate) const PREV_MANIFEST: &str = ".tapestry/manifest.prev.json";
/// The lock file.
pub(crate) const LOCK: &str = ".tapestry/lock";
/// The journal folder.
pub(crate) const JOURNAL: &str = ".tapestry/journal";
/// Journal links to named-file versions.
pub(crate) const JOURNAL_FILES: &str = ".tapestry/journal/f";
/// Journal links to log versions.
pub(crate) const JOURNAL_LOGS: &str = ".tapestry/journal/l";
/// Journal links to manifests.
pub(crate) const JOURNAL_MANIFESTS: &str = ".tapestry/journal/m";
/// The trash folder.
pub(crate) const TRASH: &str = ".tapestry/trash";
/// The cache folder. Never truth.
pub(crate) const CACHE: &str = ".tapestry/cache";

/// Every folder a project has, parents first.
pub(crate) const SKELETON: [&str; 7] = [
    META_DIR,
    JOURNAL,
    JOURNAL_FILES,
    JOURNAL_LOGS,
    JOURNAL_MANIFESTS,
    TRASH,
    CACHE,
];

/// A layout path as a [`RawPath`].
pub(crate) fn raw(s: &str) -> RawPath {
    RawPath::from(s)
}

/// The journal link for a named-file version.
pub(crate) fn journal_file(h: &Sha256) -> RawPath {
    raw(JOURNAL_FILES).join(&h.to_hex())
}

/// The first 16 hex digits of the SHA-256 of a log's name.
pub(crate) fn log_key(log: &LogName) -> String {
    let mut hex = Sha256::of(log.as_str().as_bytes()).to_hex();
    hex.truncate(16);
    hex
}

/// The journal link for a log version, keyed by its committed-prefix hash.
pub(crate) fn journal_log(log: &LogName, prefix_hash: &Sha256) -> RawPath {
    raw(JOURNAL_LOGS).join(&format!("{}-{}", log_key(log), prefix_hash.to_hex()))
}

/// Parses a name in `journal/l`: the log key and the prefix hash.
pub(crate) fn parse_journal_log(name: &str) -> Option<(&str, Sha256)> {
    let (key, hex) = name.split_once('-')?;
    let ok = key.len() == 16 && key.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    if !ok {
        return None;
    }
    Some((key, Sha256::from_hex(hex)?))
}

/// The journal link for a manifest.
pub(crate) fn journal_manifest(generation: u64) -> RawPath {
    raw(JOURNAL_MANIFESTS).join(&format!("{generation:020}.json"))
}

/// Parses a name in `journal/m` into its generation.
pub(crate) fn parse_journal_manifest(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".json")?;
    if digits.len() != 20 || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// A temporary beside `target`: `.<name>.~tps.<generation>.<nonce>`.
pub(crate) fn temp_beside(target: &RawPath, generation: u64, nonce: u64) -> RawPath {
    let mut name = Vec::with_capacity(target.file_name().len() + 48);
    name.push(b'.');
    name.extend_from_slice(target.file_name());
    name.extend_from_slice(format!("{TEMP_MARKER}{generation}.{nonce:016x}").as_bytes());
    match target.parent() {
        Some(p) => p.join_bytes(&name),
        None => RawPath::new(name),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Whether a file name is a temporary.
pub(crate) fn is_temp(name: &[u8]) -> bool {
    find(name, TEMP_MARKER.as_bytes()).is_some()
}

/// The generation recorded in a temporary's name, if it has one.
pub(crate) fn temp_generation(name: &[u8]) -> Option<u64> {
    let marker = TEMP_MARKER.as_bytes();
    let at = find(name, marker)?;
    let rest = &name[at + marker.len()..];
    let end = rest.iter().position(|&b| b == b'.').unwrap_or(rest.len());
    let digits = &rest[..end];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// The folders above a relative path, outermost first: `a`, `a/b` for
/// `a/b/c`.
pub(crate) fn ancestors_of(path: &str) -> Vec<&str> {
    path.match_indices('/').map(|(i, _)| &path[..i]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_names_round_trip() {
        let log = LogName::new("logs/edits.log").unwrap();
        let h = Sha256::of(b"p");
        let p = journal_log(&log, &h);
        let name = std::str::from_utf8(p.file_name()).unwrap();
        assert_eq!(parse_journal_log(name), Some((log_key(&log).as_str(), h)));
        let m = journal_manifest(42);
        let name = std::str::from_utf8(m.file_name()).unwrap();
        assert_eq!(name, "00000000000000000042.json");
        assert_eq!(parse_journal_manifest(name), Some(42));
        assert_eq!(parse_journal_manifest("42.json"), None);
    }

    #[test]
    fn temp_names() {
        let t = temp_beside(&RawPath::from("clips/c1.json"), 17, 0xab);
        assert_eq!(t.to_str(), Some("clips/.c1.json.~tps.17.00000000000000ab"));
        assert!(is_temp(t.file_name()));
        assert_eq!(temp_generation(t.file_name()), Some(17));
        let top = temp_beside(&RawPath::from("session.json"), 3, 1);
        assert_eq!(top.parent(), Some(RawPath::root()));
        assert!(!is_temp(b"session.json"));
        assert_eq!(temp_generation(b".x.~tps.zz.1"), None);
    }

    #[test]
    fn ancestors() {
        assert_eq!(ancestors_of("a/b/c"), vec!["a", "a/b"]);
        assert!(ancestors_of("top").is_empty());
    }
}
