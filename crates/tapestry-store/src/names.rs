//! Validated names: named-file paths, log names, blob stores, extensions,
//! sequence numbers and trash ids.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use unicode_normalization::is_nfc;

use crate::hash::Sha256;

/// Any path component containing this marks a temporary file.
pub(crate) const TEMP_MARKER: &str = ".~tps.";
/// The store's own folder inside the project.
pub(crate) const META_DIR: &str = ".tapestry";
/// The longest component allowed, in bytes.
pub(crate) const MAX_COMPONENT_BYTES: usize = 255;
/// The longest relative path allowed, in bytes.
pub(crate) const MAX_PATH_BYTES: usize = 1024;

const FORBIDDEN: &[char] = &[':', '\\', '*', '?', '"', '<', '>', '|', '/'];

/// Why a name was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameError {
    /// The name, or one of its components, is empty.
    Empty,
    /// The path is absolute, or contains a `.` or `..` component.
    NotRelative,
    /// The component is reserved: a Windows device name, the store's own
    /// folder, or a name containing the temporary-file marker.
    Reserved(String),
    /// The name contains a character that is not portable.
    BadChar(char),
    /// The name is not in Unicode normalisation form C.
    NotNfc,
    /// A component is longer than 255 bytes, or the path is longer than
    /// 1,024 bytes, or a store name or extension is too long.
    TooLong,
    /// Two names in the same project differ only by letter case.
    CaseCollision {
        /// The name seen first.
        first: String,
        /// The name that collides with it.
        second: String,
    },
    /// The same path would have to be both a file and a folder.
    FileDirConflict(String),
    /// A named file or log would live inside a blob store's folder.
    InsideBlobStore(String),
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty name or component"),
            Self::NotRelative => write!(f, "path is not relative or contains . or .."),
            Self::Reserved(c) => write!(f, "reserved name {c:?}"),
            Self::BadChar(c) => write!(f, "character {c:?} is not portable"),
            Self::NotNfc => write!(f, "name is not in Unicode NFC"),
            Self::TooLong => write!(f, "name is too long"),
            Self::CaseCollision { first, second } => {
                write!(f, "{first:?} and {second:?} differ only by case")
            }
            Self::FileDirConflict(p) => write!(f, "{p:?} would be both a file and a folder"),
            Self::InsideBlobStore(p) => write!(f, "{p:?} is inside a blob store"),
        }
    }
}

impl std::error::Error for NameError {}

fn is_windows_device(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.trim_end_matches(' ').to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    (upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.len() == 4
        && matches!(upper.as_bytes()[3], b'1'..=b'9')
}

fn validate_component(c: &str) -> Result<(), NameError> {
    if c.is_empty() {
        return Err(NameError::Empty);
    }
    if c == "." || c == ".." {
        return Err(NameError::NotRelative);
    }
    if c.len() > MAX_COMPONENT_BYTES {
        return Err(NameError::TooLong);
    }
    if let Some(ch) = c
        .chars()
        .find(|ch| ch.is_control() || FORBIDDEN.contains(ch))
    {
        return Err(NameError::BadChar(ch));
    }
    if let Some(last) = c.chars().last()
        && (last == '.' || last == ' ')
    {
        return Err(NameError::BadChar(last));
    }
    if is_windows_device(c) || c.contains(TEMP_MARKER) {
        return Err(NameError::Reserved(c.to_owned()));
    }
    Ok(())
}

fn validate_path(s: &str) -> Result<(), NameError> {
    if s.is_empty() {
        return Err(NameError::Empty);
    }
    if s.starts_with('/') {
        return Err(NameError::NotRelative);
    }
    if s.len() > MAX_PATH_BYTES {
        return Err(NameError::TooLong);
    }
    if !is_nfc(s) {
        return Err(NameError::NotNfc);
    }
    for c in s.split('/') {
        validate_component(c)?;
    }
    let first = s.split('/').next().unwrap_or(s);
    if first.eq_ignore_ascii_case(META_DIR) {
        return Err(NameError::Reserved(first.to_owned()));
    }
    Ok(())
}

/// Folds a name for case-insensitive comparison.
pub(crate) fn case_fold(s: &str) -> String {
    s.to_lowercase()
}

fn insert_node(
    seen: &mut BTreeMap<String, (String, bool)>,
    orig: &str,
    is_dir: bool,
) -> Result<(), NameError> {
    let key = case_fold(orig);
    match seen.get(&key) {
        None => {
            seen.insert(key, (orig.to_owned(), is_dir));
            Ok(())
        }
        Some((prev, prev_is_dir)) => {
            if prev != orig {
                return Err(NameError::CaseCollision {
                    first: prev.clone(),
                    second: orig.to_owned(),
                });
            }
            if *prev_is_dir != is_dir {
                return Err(NameError::FileDirConflict(orig.to_owned()));
            }
            Ok(())
        }
    }
}

/// Checks that a set of named-file and log paths, together with a set of
/// blob store folders, can coexist in one portable folder tree.
///
/// Refuses names that differ only by case, a path that would be both a file
/// and a folder, and a file inside a blob store.
pub(crate) fn check_tree<'a, P, S>(paths: P, blob_stores: S) -> Result<(), NameError>
where
    P: IntoIterator<Item = &'a str>,
    S: IntoIterator<Item = &'a str>,
{
    let mut seen: BTreeMap<String, (String, bool)> = BTreeMap::new();
    let mut store_keys: Vec<String> = Vec::new();
    for store in blob_stores {
        insert_node(&mut seen, store, true)?;
        store_keys.push(case_fold(store));
    }
    for p in paths {
        let first = p.split('/').next().unwrap_or(p);
        if store_keys.contains(&case_fold(first)) {
            return Err(NameError::InsideBlobStore(p.to_owned()));
        }
        for (idx, _) in p.match_indices('/') {
            insert_node(&mut seen, &p[..idx], true)?;
        }
        insert_node(&mut seen, p, false)?;
    }
    Ok(())
}

/// A validated, portable, relative path for a named file.
///
/// The rules:
/// - `/` is the separator, and the path is in NFC UTF-8.
/// - It has no `.`, `..` or empty components.
/// - It has no Windows device names, no trailing dot or space, and none of
///   the characters `: \ * ? " < > |`.
/// - Each component is at most 255 bytes, and the whole path at most
///   1,024 bytes.
/// - Nothing may live under `.tapestry`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct FilePath(String);

impl FilePath {
    /// Validates `s` as a named-file path.
    pub fn new(s: &str) -> Result<Self, NameError> {
        validate_path(s)?;
        Ok(Self(s.to_owned()))
    }

    /// The path as a string, with `/` separators.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path's components, in order.
    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// The first component.
    pub fn first_component(&self) -> &str {
        self.0.split('/').next().unwrap_or(&self.0)
    }

    /// The folder holding this path, or `None` at the project root.
    pub fn parent(&self) -> Option<&str> {
        self.0.rsplit_once('/').map(|(p, _)| p)
    }

    /// The last component.
    pub fn file_name(&self) -> &str {
        self.0.rsplit_once('/').map_or(self.0.as_str(), |(_, n)| n)
    }
}

impl fmt::Display for FilePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for FilePath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for FilePath {
    type Err = NameError;
    fn from_str(s: &str) -> Result<Self, NameError> {
        Self::new(s)
    }
}

/// The path of a log file. The same rules as [`FilePath`] apply.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct LogName(FilePath);

impl LogName {
    /// Validates `s` as a log path.
    pub fn new(s: &str) -> Result<Self, NameError> {
        Ok(Self(FilePath::new(s)?))
    }

    /// The path as a string.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The path as a [`FilePath`].
    pub fn as_path(&self) -> &FilePath {
        &self.0
    }
}

impl fmt::Display for LogName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.as_str())
    }
}

impl FromStr for LogName {
    type Err = NameError;
    fn from_str(s: &str) -> Result<Self, NameError> {
        Self::new(s)
    }
}

fn validate_pattern(s: &str, max: usize, extra: &[char]) -> Result<(), NameError> {
    if s.is_empty() {
        return Err(NameError::Empty);
    }
    if s.len() > max {
        return Err(NameError::TooLong);
    }
    if let Some(ch) = s
        .chars()
        .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || extra.contains(c)))
    {
        return Err(NameError::BadChar(ch));
    }
    Ok(())
}

/// The name of a blob store: a top-level folder of content-addressed files.
/// Matches `[a-z0-9_-]{1,32}` and is not a Windows device name.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct BlobStore(String);

impl BlobStore {
    /// Validates `s` as a blob store name.
    pub fn new(s: &str) -> Result<Self, NameError> {
        validate_pattern(s, 32, &['_', '-'])?;
        if is_windows_device(s) {
            return Err(NameError::Reserved(s.to_owned()));
        }
        Ok(Self(s.to_owned()))
    }

    /// The store name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BlobStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A blob's file extension, without the dot. Matches `[a-z0-9]{1,16}`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct BlobExt(String);

impl BlobExt {
    /// Validates `s` as a blob extension.
    pub fn new(s: &str) -> Result<Self, NameError> {
        validate_pattern(s, 16, &[])?;
        Ok(Self(s.to_owned()))
    }

    /// The extension, without the dot.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BlobExt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Identifies a blob: its store, the SHA-256 of its bytes, and its extension.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct BlobId {
    /// The blob store holding it.
    pub store: BlobStore,
    /// The SHA-256 of its bytes.
    pub hash: Sha256,
    /// Its extension.
    pub ext: BlobExt,
}

impl BlobId {
    /// Makes a blob id from its parts.
    pub fn new(store: BlobStore, hash: Sha256, ext: BlobExt) -> Self {
        Self { store, hash, ext }
    }

    /// The file name inside the store: `<sha256>.<ext>`.
    pub fn file_name(&self) -> String {
        format!("{}.{}", self.hash.to_hex(), self.ext.as_str())
    }

    /// The path relative to the project: `<store>/<sha256>.<ext>`.
    pub fn path(&self) -> String {
        format!("{}/{}", self.store.as_str(), self.file_name())
    }

    /// Parses a file name found in `store`. Returns `None` if it is not a
    /// blob name.
    pub fn parse_file_name(store: &BlobStore, name: &str) -> Option<Self> {
        let (hex, ext) = name.split_once('.')?;
        let hash = Sha256::from_hex(hex)?;
        let ext = BlobExt::new(ext).ok()?;
        Some(Self::new(store.clone(), hash, ext))
    }
}

impl fmt::Display for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}.{}", self.store, self.hash, self.ext)
    }
}

/// A log record's sequence number. The first record of a log is 1.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct Seq(pub u64);

impl Seq {
    /// The sequence number after this one.
    pub fn plus_one(self) -> Seq {
        Seq(self.0.saturating_add(1))
    }
}

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Identifies a trash entry. Ids sort in the order the entries were made.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct TrashId(String);

impl TrashId {
    /// Makes an id from the creation time and a per-process counter.
    pub(crate) fn new(created_ms: u64, counter: u32) -> Self {
        Self(format!("{created_ms:013}-{counter:010}"))
    }

    /// Parses a trash folder name. Returns `None` if it is not an entry id.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        let (a, b) = s.split_once('-')?;
        let digits = |x: &str| !x.is_empty() && x.bytes().all(|c| c.is_ascii_digit());
        (digits(a) && digits(b)).then(|| Self(s.to_owned()))
    }

    /// The id as a string, which is also the entry's folder name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// When the entry was made, in Unix milliseconds.
    pub fn created_ms(&self) -> u64 {
        self.0
            .split_once('-')
            .and_then(|(a, _)| a.parse().ok())
            .unwrap_or(0)
    }
}

impl fmt::Display for TrashId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_paths() {
        for p in ["session.json", "clips/c-0012.json", ".hidden", "a b/c"] {
            assert!(FilePath::new(p).is_ok(), "{p}");
        }
    }

    #[test]
    fn rejects_bad_paths() {
        assert_eq!(FilePath::new(""), Err(NameError::Empty));
        assert_eq!(FilePath::new("/abs"), Err(NameError::NotRelative));
        assert_eq!(FilePath::new("a/../b"), Err(NameError::NotRelative));
        assert_eq!(FilePath::new("a//b"), Err(NameError::Empty));
        assert_eq!(FilePath::new("a:b"), Err(NameError::BadChar(':')));
        assert_eq!(FilePath::new("trail."), Err(NameError::BadChar('.')));
        assert!(matches!(
            FilePath::new("CON.txt"),
            Err(NameError::Reserved(_))
        ));
        assert!(matches!(FilePath::new("com3"), Err(NameError::Reserved(_))));
        assert!(matches!(
            FilePath::new(".tapestry/x"),
            Err(NameError::Reserved(_))
        ));
        assert!(matches!(
            FilePath::new("a/.x.~tps.3.ff"),
            Err(NameError::Reserved(_))
        ));
        assert_eq!(FilePath::new("e\u{301}"), Err(NameError::NotNfc));
        assert_eq!(FilePath::new(&"x".repeat(256)), Err(NameError::TooLong));
    }

    #[test]
    fn tree_checks() {
        assert!(check_tree(["a/b.json", "a/c.json"], ["audio"]).is_ok());
        assert!(matches!(
            check_tree(["Clips/a", "clips/b"], []),
            Err(NameError::CaseCollision { .. })
        ));
        assert!(matches!(
            check_tree(["a", "a/b"], []),
            Err(NameError::FileDirConflict(_))
        ));
        assert!(matches!(
            check_tree(["audio/x.json"], ["audio"]),
            Err(NameError::InsideBlobStore(_))
        ));
    }

    #[test]
    fn store_and_ext_patterns() {
        assert!(BlobStore::new("audio").is_ok());
        assert!(BlobStore::new("state_2-x").is_ok());
        assert_eq!(BlobStore::new("Audio"), Err(NameError::BadChar('A')));
        assert!(matches!(BlobStore::new("nul"), Err(NameError::Reserved(_))));
        assert!(BlobExt::new("wav").is_ok());
        assert_eq!(BlobExt::new("tar.gz"), Err(NameError::BadChar('.')));
    }

    #[test]
    fn blob_names_round_trip() {
        let id = BlobId::new(
            BlobStore::new("audio").unwrap(),
            Sha256::of(b"x"),
            BlobExt::new("wav").unwrap(),
        );
        let parsed = BlobId::parse_file_name(&id.store, &id.file_name()).unwrap();
        assert_eq!(parsed, id);
        assert_eq!(id.path(), format!("audio/{}.wav", id.hash.to_hex()));
    }

    #[test]
    fn trash_ids_sort_by_time() {
        let a = TrashId::new(5, 9);
        let b = TrashId::new(5, 10);
        let c = TrashId::new(40, 0);
        assert!(a < b && b < c);
        assert_eq!(TrashId::parse(b.as_str()), Some(b.clone()));
        assert_eq!(c.created_ms(), 40);
        assert_eq!(TrashId::parse("x-1"), None);
    }
}
