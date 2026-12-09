//! The manifest: the truth about a project.
//!
//! It records each named file's size and SHA-256, each blob's size, each
//! log's committed prefix, the generation and the format version. Its bytes
//! are canonical JSON with a self-checksum; see the `format` module.

use std::collections::BTreeMap;

use crate::canonical::{self, Value};
use crate::hash::Sha256;
use crate::names::{BlobId, BlobStore, FilePath, LogName, Seq, check_tree};
use crate::report::Problem;
use crate::{CRATE_VERSION, FORMAT_VERSION};

/// The value of the manifest's `format` member.
pub(crate) const FORMAT_NAME: &str = "tapestry-store";

/// A named file's entry in the manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 of the contents.
    pub sha256: Sha256,
}

/// A log's committed prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogPrefix {
    /// The first committed sequence number, or `None` if nothing is
    /// committed.
    pub first: Option<Seq>,
    /// The last committed sequence number, or `None` if nothing is
    /// committed.
    pub last: Option<Seq>,
    /// The prefix's length in bytes.
    pub bytes: u64,
    /// SHA-256 of the prefix.
    pub sha256: Sha256,
}

impl LogPrefix {
    /// The prefix of a log with no committed records.
    pub fn empty() -> Self {
        Self {
            first: None,
            last: None,
            bytes: 0,
            sha256: Sha256::empty(),
        }
    }

    /// Whether no records are committed.
    pub fn is_empty(&self) -> bool {
        self.last.is_none()
    }

    /// How many records are committed.
    pub fn count(&self) -> u64 {
        match (self.first, self.last) {
            (Some(f), Some(l)) => l.0 - f.0 + 1,
            _ => 0,
        }
    }
}

/// A parsed manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub(crate) generation: u64,
    pub(crate) files: BTreeMap<FilePath, FileEntry>,
    pub(crate) blobs: BTreeMap<BlobId, u64>,
    pub(crate) logs: BTreeMap<LogName, LogPrefix>,
    pub(crate) writer: String,
}

impl Manifest {
    /// A manifest with nothing in it.
    pub(crate) fn empty(generation: u64) -> Self {
        Self {
            generation,
            files: BTreeMap::new(),
            blobs: BTreeMap::new(),
            logs: BTreeMap::new(),
            writer: CRATE_VERSION.to_owned(),
        }
    }

    /// A copy under a new generation, written by this crate.
    pub(crate) fn successor(&self, generation: u64) -> Self {
        let mut m = self.clone();
        m.generation = generation;
        m.writer = CRATE_VERSION.to_owned();
        m
    }

    /// The generation number.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The crate version that wrote this manifest.
    pub fn writer_version(&self) -> &str {
        &self.writer
    }

    /// Every named file, in path order.
    pub fn files(&self) -> impl Iterator<Item = (&FilePath, &FileEntry)> {
        self.files.iter()
    }

    /// One named file's entry.
    pub fn file(&self, path: &FilePath) -> Option<&FileEntry> {
        self.files.get(path)
    }

    /// Every listed blob and its size.
    pub fn blobs(&self) -> impl Iterator<Item = (&BlobId, u64)> {
        self.blobs.iter().map(|(id, size)| (id, *size))
    }

    /// One blob's size, if it is listed.
    pub fn blob_size(&self, id: &BlobId) -> Option<u64> {
        self.blobs.get(id).copied()
    }

    /// Every log and its committed prefix.
    pub fn logs(&self) -> impl Iterator<Item = (&LogName, &LogPrefix)> {
        self.logs.iter()
    }

    /// One log's committed prefix.
    pub fn log(&self, log: &LogName) -> Option<&LogPrefix> {
        self.logs.get(log)
    }

    /// Whether two manifests describe the same project, ignoring the
    /// generation and the writer.
    pub fn same_content(&self, other: &Manifest) -> bool {
        self.files == other.files && self.blobs == other.blobs && self.logs == other.logs
    }

    fn body(&self) -> BTreeMap<String, Value> {
        let mut stores: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        for (id, size) in &self.blobs {
            stores
                .entry(id.store.as_str().to_owned())
                .or_default()
                .insert(
                    id.file_name(),
                    Value::object([("size", Value::from(*size))]),
                );
        }
        let blobs: BTreeMap<String, Value> = stores
            .into_iter()
            .map(|(k, v)| (k, Value::Object(v)))
            .collect();
        let files: BTreeMap<String, Value> = self
            .files
            .iter()
            .map(|(p, e)| {
                (
                    p.as_str().to_owned(),
                    Value::object([
                        ("sha256", Value::from(e.sha256.to_hex())),
                        ("size", Value::from(e.size)),
                    ]),
                )
            })
            .collect();
        let logs: BTreeMap<String, Value> = self
            .logs
            .iter()
            .map(|(l, p)| {
                (
                    l.as_str().to_owned(),
                    Value::object([
                        ("bytes", Value::from(p.bytes)),
                        ("first_seq", Value::from(p.first.map(|s| s.0))),
                        ("last_seq", Value::from(p.last.map(|s| s.0))),
                        ("sha256", Value::from(p.sha256.to_hex())),
                    ]),
                )
            })
            .collect();
        let mut m = BTreeMap::new();
        m.insert("blobs".to_owned(), Value::Object(blobs));
        m.insert("files".to_owned(), Value::Object(files));
        m.insert("format".to_owned(), Value::from(FORMAT_NAME));
        m.insert("format_version".to_owned(), Value::from(FORMAT_VERSION));
        m.insert("generation".to_owned(), Value::from(self.generation));
        m.insert("logs".to_owned(), Value::Object(logs));
        m.insert(
            "writer".to_owned(),
            Value::object([("crate_version", Value::from(self.writer.as_str()))]),
        );
        m
    }

    /// The manifest's canonical bytes, including its checksum.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut body = self.body();
        let sum = Sha256::of(&canonical::to_vec(&Value::Object(body.clone())));
        body.insert(
            "checksum".to_owned(),
            Value::from(format!("sha256:{}", sum.to_hex())),
        );
        canonical::to_vec(&Value::Object(body))
    }

    /// Parses and checks a manifest: syntax, format name and version,
    /// checksum, names, and the consistency of each log prefix. It does not
    /// look at the files the manifest names.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Problem> {
        let value = canonical::from_slice(bytes).map_err(|e| bad(e.to_string()))?;
        let Value::Object(mut top) = value else {
            return Err(bad("manifest is not an object"));
        };
        if top.get("format").and_then(Value::as_str) != Some(FORMAT_NAME) {
            return Err(bad("not a tapestry-store manifest"));
        }
        let version = u64_of(&top, "format_version")?;
        if version > u64::from(FORMAT_VERSION) {
            return Err(Problem::UnsupportedFormat(version));
        }
        if version == 0 {
            return Err(bad("format_version 0 does not exist"));
        }
        let checksum = match top.remove("checksum") {
            Some(Value::String(s)) => s,
            _ => return Err(bad("missing checksum")),
        };
        let body = Value::Object(top);
        let sum = Sha256::of(&canonical::to_vec(&body));
        if checksum != format!("sha256:{}", sum.to_hex()) {
            return Err(Problem::BadChecksum);
        }
        let top = as_obj(&body, "manifest")?;

        let generation = u64_of(top, "generation")?;

        let mut files = BTreeMap::new();
        for (k, v) in as_obj(member(top, "files")?, "files")? {
            let path = FilePath::new(k).map_err(|e| bad(format!("file {k:?}: {e}")))?;
            let e = as_obj(v, "file entry")?;
            files.insert(
                path,
                FileEntry {
                    size: u64_of(e, "size")?,
                    sha256: hash_of(e, "sha256")?,
                },
            );
        }

        let mut blobs = BTreeMap::new();
        for (store_name, entries) in as_obj(member(top, "blobs")?, "blobs")? {
            let store = BlobStore::new(store_name)
                .map_err(|e| bad(format!("blob store {store_name:?}: {e}")))?;
            for (name, e) in as_obj(entries, "blob store")? {
                let id = BlobId::parse_file_name(&store, name)
                    .filter(|id| id.file_name() == *name)
                    .ok_or_else(|| bad(format!("blob name {name:?}")))?;
                blobs.insert(id, u64_of(as_obj(e, "blob entry")?, "size")?);
            }
        }

        let mut logs = BTreeMap::new();
        for (k, v) in as_obj(member(top, "logs")?, "logs")? {
            let log = LogName::new(k).map_err(|e| bad(format!("log {k:?}: {e}")))?;
            let e = as_obj(v, "log entry")?;
            let prefix = LogPrefix {
                first: seq_of(e, "first_seq")?,
                last: seq_of(e, "last_seq")?,
                bytes: u64_of(e, "bytes")?,
                sha256: hash_of(e, "sha256")?,
            };
            let consistent = match (prefix.first, prefix.last) {
                (None, None) => prefix.bytes == 0 && prefix.sha256 == Sha256::empty(),
                (Some(f), Some(l)) => f <= l && prefix.bytes > 0,
                _ => false,
            };
            if !consistent {
                return Err(bad(format!("log {k:?}: inconsistent committed prefix")));
            }
            logs.insert(log, prefix);
        }

        if let Some(l) = logs.keys().find(|l| files.contains_key(l.as_path())) {
            return Err(bad(format!("{l} is both a named file and a log")));
        }
        let stores: Vec<&str> = blobs.keys().map(|id| id.store.as_str()).collect();
        let paths = files
            .keys()
            .map(FilePath::as_str)
            .chain(logs.keys().map(LogName::as_str));
        check_tree(paths, stores.iter().copied()).map_err(|e| bad(e.to_string()))?;

        let writer = top
            .get("writer")
            .and_then(|w| w.get("crate_version"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        Ok(Self {
            generation,
            files,
            blobs,
            logs,
            writer,
        })
    }
}

fn bad(msg: impl Into<String>) -> Problem {
    Problem::Unreadable(msg.into())
}

fn member<'a>(m: &'a BTreeMap<String, Value>, key: &str) -> Result<&'a Value, Problem> {
    m.get(key)
        .ok_or_else(|| bad(format!("missing member {key:?}")))
}

fn as_obj<'a>(v: &'a Value, what: &str) -> Result<&'a BTreeMap<String, Value>, Problem> {
    v.as_object()
        .ok_or_else(|| bad(format!("{what} is not an object")))
}

fn u64_of(m: &BTreeMap<String, Value>, key: &str) -> Result<u64, Problem> {
    member(m, key)?
        .as_u64()
        .ok_or_else(|| bad(format!("{key:?} is not an unsigned integer")))
}

fn hash_of(m: &BTreeMap<String, Value>, key: &str) -> Result<Sha256, Problem> {
    member(m, key)?
        .as_str()
        .and_then(Sha256::from_hex)
        .ok_or_else(|| bad(format!("{key:?} is not a SHA-256")))
}

fn seq_of(m: &BTreeMap<String, Value>, key: &str) -> Result<Option<Seq>, Problem> {
    let v = member(m, key)?;
    if v.is_null() {
        return Ok(None);
    }
    match v.as_u64() {
        Some(n) if n >= 1 => Ok(Some(Seq(n))),
        _ => Err(bad(format!("{key:?} is not a sequence number"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::BlobExt;

    fn sample() -> Manifest {
        let mut m = Manifest::empty(7);
        m.files.insert(
            FilePath::new("session.json").unwrap(),
            FileEntry {
                size: 3,
                sha256: Sha256::of(b"abc"),
            },
        );
        m.blobs.insert(
            BlobId::new(
                BlobStore::new("audio").unwrap(),
                Sha256::of(b"wave"),
                BlobExt::new("wav").unwrap(),
            ),
            4,
        );
        m.logs.insert(
            LogName::new("logs/edits.log").unwrap(),
            LogPrefix {
                first: Some(Seq(3)),
                last: Some(Seq(5)),
                bytes: 60,
                sha256: Sha256::of(b"prefix"),
            },
        );
        m.logs
            .insert(LogName::new("logs/empty.log").unwrap(), LogPrefix::empty());
        m
    }

    #[test]
    fn round_trip() {
        let m = sample();
        let bytes = m.to_bytes();
        assert!(canonical::is_canonical(&bytes));
        let back = Manifest::from_bytes(&bytes).unwrap();
        assert_eq!(back, m);
        assert_eq!(
            back.log(&LogName::new("logs/edits.log").unwrap())
                .unwrap()
                .count(),
            3
        );
    }

    #[test]
    fn checksum_detects_tampering() {
        let text = String::from_utf8(sample().to_bytes()).unwrap();
        let tampered = text.replace("\"generation\": 7", "\"generation\": 8");
        assert_ne!(text, tampered);
        assert_eq!(
            Manifest::from_bytes(tampered.as_bytes()),
            Err(Problem::BadChecksum)
        );
    }

    #[test]
    fn newer_format_refused() {
        let text = String::from_utf8(sample().to_bytes()).unwrap();
        let newer = text.replace("\"format_version\": 1", "\"format_version\": 2");
        assert_eq!(
            Manifest::from_bytes(newer.as_bytes()),
            Err(Problem::UnsupportedFormat(2))
        );
    }

    #[test]
    fn same_content_ignores_generation() {
        let a = sample();
        let b = a.successor(99);
        assert!(a.same_content(&b));
        assert_ne!(a, b);
    }

    #[test]
    fn garbage_is_unreadable() {
        assert!(matches!(
            Manifest::from_bytes(b"\0\0\0"),
            Err(Problem::Unreadable(_))
        ));
        assert!(matches!(
            Manifest::from_bytes(b"{}"),
            Err(Problem::Unreadable(_))
        ));
    }
}
