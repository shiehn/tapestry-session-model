//! Error types.
//!
//! A *refusal* means validation rejected an operation before anything was
//! written. A *failure* means writing started and an I/O error occurred; it
//! says which state the project is guaranteed to be in.

use std::fmt;

use crate::hash::Sha256;
use crate::io::{Identity, SyncMarker, VolumeInfo};
use crate::names::{BlobId, FilePath, LogName, NameError, Seq};
use crate::report::LockRecord;

/// Why an operation was refused. A refused operation wrote nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The store was opened read-only.
    ReadOnly,
    /// The store is in recovery mode: neither manifest verified.
    Recovery,
    /// An earlier `fsync` or barrier failed. Reopen the project.
    Poisoned,
    /// The project folder was moved or replaced while open.
    FolderMoved {
        /// The folder's identity when it was opened.
        expected: Identity,
        /// The identity now found at its path, if any.
        found: Option<Identity>,
    },
    /// The volume is not on the allowlist for live projects.
    VolumeNotAllowed {
        /// What the volume reported.
        volume: VolumeInfo,
        /// Why it is refused.
        reason: &'static str,
    },
    /// The folder is inside a cloud or sync folder.
    SyncFolder(SyncMarker),
    /// A log's requested committed sequence number is invalid.
    LogSeq {
        /// The log.
        log: LogName,
        /// The sequence number requested.
        requested: Seq,
        /// The last committed sequence number.
        committed: Option<Seq>,
        /// The last appended sequence number.
        appended: Option<Seq>,
    },
    /// A compaction is out of range.
    Compaction {
        /// The log.
        log: LogName,
        /// The requested drop point.
        drop_through: Seq,
        /// Why it is refused.
        reason: &'static str,
    },
    /// The log is not in the manifest.
    UnknownLog(LogName),
    /// The named file is not in the manifest.
    UnknownFile(FilePath),
    /// `create_log` names a log that already exists.
    LogExists(LogName),
    /// A blob the commit lists is neither present nor restorable from trash.
    BlobMissing(BlobId),
    /// A name breaks the portability rules.
    Name(NameError),
    /// The commit contradicts itself or the project, for example by writing
    /// and removing the same path.
    Conflict {
        /// The path concerned.
        path: String,
        /// Why it conflicts.
        reason: &'static str,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadOnly => write!(f, "the project is open read-only"),
            Self::Recovery => write!(f, "the project is in recovery mode"),
            Self::Poisoned => write!(f, "an earlier flush failed; reopen the project"),
            Self::FolderMoved { expected, found } => write!(
                f,
                "the project folder was moved or replaced (expected {expected:?}, found {found:?})"
            ),
            Self::VolumeNotAllowed { volume, reason } => {
                write!(
                    f,
                    "volume type {:?} is not allowed: {reason}",
                    volume.fs_type
                )
            }
            Self::SyncFolder(m) => write!(f, "the project is inside a sync folder ({m})"),
            Self::LogSeq {
                log,
                requested,
                committed,
                appended,
            } => write!(
                f,
                "log {log}: cannot commit through {requested} \
                 (committed {committed:?}, appended {appended:?})"
            ),
            Self::Compaction {
                log,
                drop_through,
                reason,
            } => write!(
                f,
                "log {log}: cannot compact through {drop_through}: {reason}"
            ),
            Self::UnknownLog(l) => write!(f, "unknown log {l}"),
            Self::UnknownFile(p) => write!(f, "unknown file {p}"),
            Self::LogExists(l) => write!(f, "log {l} already exists"),
            Self::BlobMissing(b) => write!(f, "blob {b} is missing"),
            Self::Name(e) => write!(f, "invalid name: {e}"),
            Self::Conflict { path, reason } => write!(f, "{path}: {reason}"),
        }
    }
}

impl std::error::Error for Refusal {}

impl From<NameError> for Refusal {
    fn from(e: NameError) -> Self {
        Self::Name(e)
    }
}

/// The step of a commit (or heal) where a failure happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Writing temporaries and journal links. No live name had changed.
    Prepare,
    /// The first barrier.
    Barrier1,
    /// Renaming into place.
    Publish,
    /// The second barrier.
    Barrier2,
}

/// What a failure guarantees about the project on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureOutcome {
    /// No live name changed. The project is the old version.
    OldIntact,
    /// Some names had changed; they were rolled back from the journal. The
    /// project is the old version.
    OldIntactHealed,
    /// Rollback failed. The project opens as the old version, and the next
    /// open heals it.
    OldIntactNeedsHeal,
    /// The manifest rename was issued, and something after it failed.
    /// Durability is unknown: the project opens as the old or the new
    /// version, never as anything else. The store is poisoned; reopen it.
    OldOrNew,
}

/// A commit or heal that started writing and hit an I/O error.
#[derive(Debug)]
pub struct Failure {
    /// Where it happened.
    pub stage: Stage,
    /// What is guaranteed.
    pub outcome: FailureOutcome,
    /// The underlying error.
    pub cause: std::io::Error,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "write failed at {:?} ({:?}): {}",
            self.stage, self.outcome, self.cause
        )
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Why a commit did not happen, or did not finish.
#[derive(Debug)]
pub enum CommitError {
    /// Validation refused the commit. Nothing was written.
    Refused(Refusal),
    /// Writing started and failed. See [`Failure::outcome`].
    Failed(Failure),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "commit refused: {r}"),
            Self::Failed(e) => write!(f, "commit failed: {e}"),
        }
    }
}

impl std::error::Error for CommitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(r) => Some(r),
            Self::Failed(e) => Some(e),
        }
    }
}

impl From<Refusal> for CommitError {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

/// Why a project could not be created or opened.
#[derive(Debug)]
pub enum OpenError {
    /// There is no `.tapestry/manifest.json` or `manifest.prev.json`.
    NotAProject,
    /// `create` found an existing project.
    AlreadyAProject,
    /// Another writer holds the lock.
    Locked {
        /// The holder's record, if it could be read. On Windows the lock
        /// covers the whole file, so this is always `None` there.
        holder: Option<Box<LockRecord>>,
    },
    /// The manifest is from a newer format version.
    UnsupportedFormat {
        /// The version found.
        found: u64,
        /// The highest version this crate reads.
        supported: u32,
    },
    /// The folder may not hold a read-write project.
    Refused(Refusal),
    /// Healing at open failed. The project is unchanged or still healable.
    Heal(Failure),
    /// An I/O error.
    Io(std::io::Error),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAProject => write!(f, "not a tapestry-store project"),
            Self::AlreadyAProject => write!(f, "a project already exists here"),
            Self::Locked { holder: Some(h) } => write!(
                f,
                "the project is open in {} {} (pid {} on {})",
                h.app, h.app_version, h.pid, h.host
            ),
            Self::Locked { holder: None } => write!(f, "the project is open elsewhere"),
            Self::UnsupportedFormat { found, supported } => write!(
                f,
                "format version {found} is newer than the supported version {supported}"
            ),
            Self::Refused(r) => write!(f, "refused: {r}"),
            Self::Heal(e) => write!(f, "healing failed: {e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(r) => Some(r),
            Self::Heal(e) => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for OpenError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Refusal> for OpenError {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

/// Why a read failed.
#[derive(Debug)]
pub enum ReadError {
    /// The item is not in the manifest, or not on disk.
    Missing,
    /// The bytes do not hash to what the manifest or name records.
    Corrupt {
        /// The recorded hash.
        expected: Sha256,
        /// The hash of the bytes found.
        found: Sha256,
    },
    /// The bytes could not be decoded.
    Decode(String),
    /// An I/O error.
    Io(std::io::Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "missing"),
            Self::Corrupt { expected, found } => {
                write!(f, "corrupt: expected {expected}, found {found}")
            }
            Self::Decode(m) => write!(f, "cannot decode: {m}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ReadError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            Self::Missing
        } else {
            Self::Io(e)
        }
    }
}

/// Why a blob write failed.
#[derive(Debug)]
pub enum WriteError {
    /// Refused before writing.
    Refused(Refusal),
    /// An I/O error. No manifest refers to the partial blob.
    Io(std::io::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "write refused: {r}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for WriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(r) => Some(r),
            Self::Io(e) => Some(e),
        }
    }
}

impl From<std::io::Error> for WriteError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Refusal> for WriteError {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

/// Why an append failed.
#[derive(Debug)]
pub enum AppendError {
    /// Refused before writing.
    Refused(Refusal),
    /// The payload contains a line feed.
    PayloadHasNewline,
    /// An I/O error. The log may hold a torn line, which the next open cuts.
    Io(std::io::Error),
}

impl fmt::Display for AppendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "append refused: {r}"),
            Self::PayloadHasNewline => write!(f, "log payloads may not contain a line feed"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for AppendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(r) => Some(r),
            Self::Io(e) => Some(e),
            Self::PayloadHasNewline => None,
        }
    }
}

impl From<std::io::Error> for AppendError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Refusal> for AppendError {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

/// Why a set-aside failed.
#[derive(Debug)]
pub enum LogOpError {
    /// Refused before writing.
    Refused(Refusal),
    /// The requested sequence number is inside the committed prefix.
    WithinCommitted {
        /// The last committed sequence number.
        committed: Seq,
    },
    /// No record has the requested sequence number.
    NoSuchRecord {
        /// The requested sequence number.
        from: Seq,
        /// The last appended sequence number.
        last: Option<Seq>,
    },
    /// An I/O error. The tail is either still in the log, or saved in trash,
    /// or both; it is never lost.
    Io(std::io::Error),
}

impl fmt::Display for LogOpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "refused: {r}"),
            Self::WithinCommitted { committed } => {
                write!(f, "records up to {committed} are committed")
            }
            Self::NoSuchRecord { from, last } => {
                write!(f, "no record {from} (last appended {last:?})")
            }
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for LogOpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(r) => Some(r),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for LogOpError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Refusal> for LogOpError {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

/// Why garbage collection failed.
#[derive(Debug)]
pub enum GcError {
    /// Refused: read-only, recovery, poisoned, moved, or on a sync folder.
    Refused(Refusal),
    /// An I/O error. Every file is in place or in trash with its origin.
    Io(std::io::Error),
}

impl fmt::Display for GcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "gc refused: {r}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for GcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(r) => Some(r),
            Self::Io(e) => Some(e),
        }
    }
}

impl From<std::io::Error> for GcError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Refusal> for GcError {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

/// Why an export failed.
#[derive(Debug)]
pub enum ExportError {
    /// The target could not be created.
    Open(Box<OpenError>),
    /// The target's first commit did not happen.
    Commit(Box<CommitError>),
    /// An I/O error.
    Io(std::io::Error),
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open(e) => write!(f, "export target: {e}"),
            Self::Commit(e) => write!(f, "export commit: {e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open(e) => Some(e.as_ref()),
            Self::Commit(e) => Some(e.as_ref()),
            Self::Io(e) => Some(e),
        }
    }
}

impl From<std::io::Error> for ExportError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Why closing failed. The lock is released regardless; the next open
/// reports this writer as having died.
#[derive(Debug)]
pub enum CloseError {
    /// An I/O error while emptying the lock record.
    Io(std::io::Error),
}

impl fmt::Display for CloseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for CloseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
        }
    }
}

impl From<std::io::Error> for CloseError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
