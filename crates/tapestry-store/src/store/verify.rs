//! Verifying a manifest against the files it names.
//!
//! Verification only reads. A manifest verifies when:
//!
//! - every named file has its recorded size and SHA-256, at its path or in
//!   the journal;
//! - every log's committed prefix matches, at its path or in the journal.
//!
//! Blobs never fail verification. A blob that is missing or has
//! the wrong size is reported as missing media.
//!
//! I/O errors while checking an item count as that item failing, so a bad
//! sector leads to the previous manifest or to recovery mode, never to a
//! failed open.

use std::collections::BTreeMap;

use crate::hash::Sha256;
use crate::io::{Io, RawPath, read_file, read_file_opt};
use crate::layout::{self, raw};
use crate::logfmt::verify_prefix;
use crate::manifest::{FileEntry, LogPrefix, Manifest};
use crate::names::{BlobId, FilePath, LogName};
use crate::report::Problem;

/// A manifest file as read from disk.
#[derive(Debug)]
pub(crate) enum Loaded {
    /// The file does not exist.
    Missing,
    /// The file could not be read or parsed.
    Bad {
        /// Its bytes, if they could be read.
        bytes: Option<Vec<u8>>,
        /// Why it is bad.
        problem: Problem,
    },
    /// The file parsed and its checksum matched.
    Parsed {
        /// Its bytes.
        bytes: Vec<u8>,
        /// The parsed manifest.
        manifest: Manifest,
    },
}

impl Loaded {
    /// The parsed manifest, if any.
    pub(crate) fn manifest(&self) -> Option<&Manifest> {
        match self {
            Self::Parsed { manifest, .. } => Some(manifest),
            _ => None,
        }
    }

    /// The file's bytes, if they could be read.
    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Parsed { bytes, .. } => Some(bytes),
            Self::Bad {
                bytes: Some(bytes), ..
            } => Some(bytes),
            _ => None,
        }
    }

    /// The format version, if the file is from a newer format.
    pub(crate) fn unsupported(&self) -> Option<u64> {
        match self {
            Self::Bad {
                problem: Problem::UnsupportedFormat(v),
                ..
            } => Some(*v),
            _ => None,
        }
    }
}

/// Reads and parses the manifest file at `path`.
pub(crate) fn load<I: Io>(io: &I, path: &str) -> Loaded {
    match read_file_opt(io, &raw(path)) {
        Ok(None) => Loaded::Missing,
        Err(e) => Loaded::Bad {
            bytes: None,
            problem: Problem::Unreadable(e.to_string()),
        },
        Ok(Some(bytes)) => match Manifest::from_bytes(&bytes) {
            Ok(manifest) => Loaded::Parsed { bytes, manifest },
            Err(problem) => Loaded::Bad {
                bytes: Some(bytes),
                problem,
            },
        },
    }
}

/// Where an item verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// At its own path.
    Path,
    /// In the journal.
    Journal,
}

/// A log whose committed prefix verified.
#[derive(Debug)]
pub(crate) struct FoundLog {
    /// Where it verified.
    pub(crate) source: Source,
    /// The whole file, including any uncommitted tail.
    pub(crate) bytes: Vec<u8>,
    /// Whether a file exists. A log with nothing committed may have none.
    pub(crate) exists: bool,
}

/// A manifest that verified, with what verification found.
#[derive(Debug)]
pub(crate) struct Verified {
    /// The manifest.
    pub(crate) manifest: Manifest,
    /// Named files that verified only in the journal, with their hashes.
    pub(crate) files_in_journal: Vec<(FilePath, Sha256)>,
    /// Every log, with the bytes it verified from.
    pub(crate) logs: BTreeMap<LogName, FoundLog>,
    /// Listed blobs that are missing or have the wrong size.
    pub(crate) missing_media: Vec<BlobId>,
}

/// Verifies a loaded manifest file, or says why it cannot.
pub(crate) fn verify_loaded<I: Io>(io: &I, loaded: &Loaded) -> Result<Verified, Vec<Problem>> {
    match loaded {
        Loaded::Missing => Err(vec![Problem::Missing]),
        Loaded::Bad { problem, .. } => Err(vec![problem.clone()]),
        Loaded::Parsed { manifest, .. } => verify(io, manifest),
    }
}

/// Checks that the file at `p` has `e`'s size and SHA-256.
fn file_matches<I: Io>(io: &I, p: &RawPath, e: &FileEntry) -> Result<(), String> {
    let meta = io
        .metadata(p)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "missing".to_owned())?;
    if meta.is_dir {
        return Err("is a folder".to_owned());
    }
    if meta.len != e.size {
        return Err(format!("size {} differs from {}", meta.len, e.size));
    }
    let bytes = read_file(io, p).map_err(|err| err.to_string())?;
    if bytes.len() as u64 != e.size || Sha256::of(&bytes) != e.sha256 {
        return Err("SHA-256 differs".to_owned());
    }
    Ok(())
}

/// Finds a log whose committed prefix is `p`, at its path or in the
/// journal.
fn find_log<I: Io>(io: &I, log: &LogName, p: &LogPrefix) -> Result<FoundLog, String> {
    let path_reason = match read_file_opt(io, &RawPath::from(log)) {
        Ok(Some(bytes)) => match verify_prefix(&bytes, p) {
            Ok(()) => {
                return Ok(FoundLog {
                    source: Source::Path,
                    bytes,
                    exists: true,
                });
            }
            Err(reason) => reason,
        },
        Ok(None) if p.bytes == 0 => {
            return Ok(FoundLog {
                source: Source::Path,
                bytes: Vec::new(),
                exists: false,
            });
        }
        Ok(None) => "missing".to_owned(),
        Err(e) => e.to_string(),
    };
    if p.bytes > 0
        && let Ok(Some(bytes)) = read_file_opt(io, &layout::journal_log(log, &p.sha256))
        && verify_prefix(&bytes, p).is_ok()
    {
        return Ok(FoundLog {
            source: Source::Journal,
            bytes,
            exists: true,
        });
    }
    Err(format!("{path_reason}; not in the journal either"))
}

/// Verifies `m` against the folder.
pub(crate) fn verify<I: Io>(io: &I, m: &Manifest) -> Result<Verified, Vec<Problem>> {
    let mut problems = Vec::new();
    let mut files_in_journal = Vec::new();
    for (path, entry) in &m.files {
        let Err(at_path) = file_matches(io, &RawPath::from(path), entry) else {
            continue;
        };
        match file_matches(io, &layout::journal_file(&entry.sha256), entry) {
            Ok(()) => files_in_journal.push((path.clone(), entry.sha256)),
            Err(in_journal) => problems.push(Problem::File {
                path: path.clone(),
                reason: format!("{at_path}; journal: {in_journal}"),
            }),
        }
    }
    let mut logs = BTreeMap::new();
    for (log, prefix) in &m.logs {
        match find_log(io, log, prefix) {
            Ok(found) => {
                logs.insert(log.clone(), found);
            }
            Err(reason) => problems.push(Problem::Log {
                log: log.clone(),
                reason,
            }),
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let missing_media = m
        .blobs
        .iter()
        .filter(|(id, size)| {
            !matches!(
                io.metadata(&RawPath::from(id.path())),
                Ok(Some(meta)) if !meta.is_dir && meta.len == **size
            )
        })
        .map(|(id, _)| id.clone())
        .collect();
    Ok(Verified {
        manifest: m.clone(),
        files_in_journal,
        logs,
        missing_media,
    })
}

/// Reads a log for recovery mode. Returns what was found, and whether its
/// committed prefix verified.
///
/// The path is tried first, then the journal. If neither verifies, the
/// bytes at the path are returned, or nothing if there is no file.
pub(crate) fn read_log_best_effort<I: Io>(
    io: &I,
    log: &LogName,
    prefix: &LogPrefix,
) -> (FoundLog, bool) {
    match find_log(io, log, prefix) {
        Ok(found) => (found, true),
        Err(_) => match read_file_opt(io, &RawPath::from(log)).ok().flatten() {
            Some(bytes) => (
                FoundLog {
                    source: Source::Path,
                    bytes,
                    exists: true,
                },
                false,
            ),
            None => (
                FoundLog {
                    source: Source::Path,
                    bytes: Vec::new(),
                    exists: false,
                },
                false,
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logfmt::encode_line;
    use crate::names::{BlobExt, BlobStore, Seq};
    use crate::sim::SimIo;

    fn with_session() -> (SimIo, Manifest) {
        let io = SimIo::default();
        io.raw_write("session.json", b"abc");
        let mut m = Manifest::empty(1);
        m.files.insert(
            FilePath::new("session.json").unwrap(),
            FileEntry {
                size: 3,
                sha256: Sha256::of(b"abc"),
            },
        );
        (io, m)
    }

    #[test]
    fn verifies_at_path() {
        let (io, m) = with_session();
        let v = verify(&io, &m).unwrap();
        assert!(v.files_in_journal.is_empty());
        assert!(v.missing_media.is_empty());
    }

    #[test]
    fn falls_back_to_the_journal() {
        let (io, m) = with_session();
        io.raw_remove("session.json");
        let j = layout::journal_file(&Sha256::of(b"abc"));
        io.raw_write(j.to_str().unwrap(), b"abc");
        let v = verify(&io, &m).unwrap();
        assert_eq!(v.files_in_journal.len(), 1);
    }

    #[test]
    fn corrupt_file_fails() {
        let (io, m) = with_session();
        io.raw_corrupt("session.json", 1);
        let problems = verify(&io, &m).unwrap_err();
        assert!(matches!(problems[0], Problem::File { .. }));
    }

    #[test]
    fn missing_blob_is_missing_media_not_failure() {
        let (io, mut m) = with_session();
        let id = BlobId::new(
            BlobStore::new("audio").unwrap(),
            Sha256::of(b"wave"),
            BlobExt::new("wav").unwrap(),
        );
        m.blobs.insert(id.clone(), 4);
        let v = verify(&io, &m).unwrap();
        assert_eq!(v.missing_media, vec![id.clone()]);
        io.raw_write(&id.path(), b"wav");
        assert_eq!(verify(&io, &m).unwrap().missing_media, vec![id.clone()]);
        io.raw_write(&id.path(), b"wave");
        assert!(verify(&io, &m).unwrap().missing_media.is_empty());
    }

    #[test]
    fn logs_verify_by_prefix_with_journal_fallback() {
        let io = SimIo::default();
        let log = LogName::new("logs/edits.log").unwrap();
        let mut bytes: Vec<u8> = (1..=3).flat_map(|s| encode_line(Seq(s), b"e")).collect();
        let committed = bytes.len();
        bytes.extend(encode_line(Seq(4), b"tail"));
        let prefix = LogPrefix {
            first: Some(Seq(1)),
            last: Some(Seq(3)),
            bytes: committed as u64,
            sha256: Sha256::of(&bytes[..committed]),
        };
        let mut m = Manifest::empty(1);
        m.logs.insert(log.clone(), prefix);

        io.raw_write(log.as_str(), &bytes);
        let v = verify(&io, &m).unwrap();
        assert_eq!(v.logs[&log].source, Source::Path);
        assert_eq!(v.logs[&log].bytes, bytes);

        io.raw_write(log.as_str(), &bytes[..committed - 1]);
        assert!(verify(&io, &m).is_err());
        let j = layout::journal_log(&log, &prefix.sha256);
        io.raw_write(j.to_str().unwrap(), &bytes[..committed]);
        assert_eq!(verify(&io, &m).unwrap().logs[&log].source, Source::Journal);
    }

    #[test]
    fn empty_log_without_file_verifies() {
        let io = SimIo::default();
        let log = LogName::new("l.log").unwrap();
        let mut m = Manifest::empty(1);
        m.logs.insert(log.clone(), LogPrefix::empty());
        let v = verify(&io, &m).unwrap();
        assert!(!v.logs[&log].exists);
        let (found, ok) = read_log_best_effort(&io, &log, &LogPrefix::empty());
        assert!(ok && !found.exists);
    }

    #[test]
    fn loaded_states() {
        let io = SimIo::default();
        assert!(matches!(load(&io, layout::MANIFEST), Loaded::Missing));
        io.raw_write(layout::MANIFEST, b"{");
        let bad = load(&io, layout::MANIFEST);
        assert_eq!(bad.bytes(), Some(&b"{"[..]));
        assert!(bad.manifest().is_none());
        assert!(bad.unsupported().is_none());
        io.raw_write(layout::MANIFEST, &Manifest::empty(3).to_bytes());
        let good = load(&io, layout::MANIFEST);
        assert_eq!(good.manifest().map(Manifest::generation), Some(3));
    }
}
