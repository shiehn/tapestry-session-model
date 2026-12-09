//! What opens, GC and exports report back to the app.

use std::time::SystemTime;

use crate::canonical::{self, Value};
use crate::hash::Sha256;
use crate::names::{BlobId, FilePath, LogName, Seq, TrashId};

/// Which manifest an open used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestChoice {
    /// `manifest.json` verified.
    Current,
    /// `manifest.json` did not verify; `manifest.prev.json` did.
    Previous,
}

/// What happened during an open.
#[derive(Debug, Default)]
pub struct OpenReport {
    /// The manifest used. `None` means recovery mode.
    pub used: Option<ManifestChoice>,
    /// The last writer died while holding the lock; this is its record.
    pub previous_writer: Option<LockRecord>,
    /// What healing did.
    pub healed: Vec<HealAction>,
    /// Log tails cut at open.
    pub log_cuts: Vec<LogCut>,
    /// Stray temporaries removed.
    pub stray_temps_removed: usize,
    /// Why neither manifest verified, in recovery mode.
    pub recovery: Option<RecoveryReport>,
    /// Blobs the manifest lists that are missing or have the wrong size.
    /// They never cause recovery mode; the app should warn about them.
    pub missing_media: Vec<BlobId>,
    /// How many barriers the open issued.
    pub barriers: u8,
}

/// One action taken while healing at open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealAction {
    /// A named file or log that verified only in the journal was put back
    /// at this path.
    RestoredFromJournal(String),
    /// The manifest was rewritten under a new generation.
    Regenerated {
        /// The generation of the manifest used.
        from: u64,
        /// The new generation.
        to: u64,
    },
    /// An unreadable `manifest.json` was kept in trash as evidence.
    ManifestToTrash(TrashId),
}

/// A log tail cut at open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogCut {
    /// A final line without a line feed was cut.
    Torn {
        /// The log.
        log: LogName,
        /// How many bytes were cut.
        bytes: u64,
    },
    /// A broken line was found after the committed prefix. Everything from
    /// it to the end of the file was saved in trash, then cut.
    Broken {
        /// The log.
        log: LogName,
        /// The sequence number the broken line should have had.
        at: Seq,
        /// Where the cut bytes were saved.
        saved: TrashId,
        /// Records that the other manifest had committed but are lost,
        /// as an inclusive range. Only set after falling back to the
        /// previous manifest.
        lost_committed: Option<(Seq, Seq)>,
    },
}

/// Why each manifest failed to verify, in recovery mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Problems with `manifest.json`.
    pub current: Vec<Problem>,
    /// Problems with `manifest.prev.json`.
    pub previous: Vec<Problem>,
}

/// One reason a manifest did not verify, or an item could not be exported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The manifest file does not exist.
    Missing,
    /// The manifest could not be read or parsed.
    Unreadable(String),
    /// The manifest's checksum does not match its contents.
    BadChecksum,
    /// The manifest is from a newer format version.
    UnsupportedFormat(u64),
    /// A named file is missing or does not match.
    File {
        /// The file.
        path: FilePath,
        /// Why.
        reason: String,
    },
    /// A log's committed prefix is missing or does not match.
    Log {
        /// The log.
        log: LogName,
        /// Why.
        reason: String,
    },
    /// A blob is missing or does not match.
    Blob {
        /// The blob.
        id: BlobId,
        /// Why.
        reason: String,
    },
}

/// The writer recorded in the lock file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockRecord {
    /// The writer's process id.
    pub pid: u32,
    /// The writer's host name.
    pub host: String,
    /// The writer's application.
    pub app: String,
    /// The writer's application version.
    pub app_version: String,
    /// The writer's version of this crate.
    pub crate_version: String,
    /// When the writer opened the project, in Unix milliseconds.
    pub opened_at_ms: u64,
}

impl LockRecord {
    /// The record as canonical JSON.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        canonical::to_vec(&Value::object([
            ("app", Value::from(self.app.as_str())),
            ("app_version", Value::from(self.app_version.as_str())),
            ("crate_version", Value::from(self.crate_version.as_str())),
            ("host", Value::from(self.host.as_str())),
            ("opened_at_ms", Value::from(self.opened_at_ms)),
            ("pid", Value::from(self.pid)),
        ]))
    }

    /// Parses a record. Returns `None` for anything malformed.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let v = canonical::from_slice(bytes).ok()?;
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        Some(Self {
            pid: u32::try_from(v.get("pid")?.as_u64()?).ok()?,
            host: s("host")?,
            app: s("app")?,
            app_version: s("app_version")?,
            crate_version: s("crate_version")?,
            opened_at_ms: v.get("opened_at_ms")?.as_u64()?,
        })
    }
}

/// What garbage collection did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReport {
    /// Unreferenced files moved to trash.
    pub trashed: Vec<TrashId>,
    /// Trash entries deleted for age.
    pub deleted: usize,
    /// Trashed blobs that were referenced again and put back.
    pub restored: Vec<BlobId>,
    /// Bytes left in trash.
    pub trash_bytes: u64,
    /// Trash is over its byte cap, and nothing more could be deleted
    /// without breaking the grace period.
    pub over_cap: bool,
}

/// One trash entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashEntry {
    /// Its id.
    pub id: TrashId,
    /// `blob`, `file`, `log-tail` or `manifest`.
    pub kind: String,
    /// The original path, relative to the project, as raw bytes.
    pub origin: Vec<u8>,
    /// The item's size in bytes.
    pub size: u64,
    /// The item's SHA-256.
    pub sha256: Sha256,
    /// When the entry was made.
    pub at: SystemTime,
    /// For log tails: the log.
    pub log: Option<LogName>,
    /// For log tails: the first sequence number in the tail.
    pub from_seq: Option<Seq>,
}

/// What an export copied.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExportReport {
    /// Items copied into the new project.
    pub copied: usize,
    /// Items that could not be salvaged.
    pub skipped: Vec<Problem>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_record_round_trip() {
        let r = LockRecord {
            pid: 4242,
            host: "desk".into(),
            app: "Loom".into(),
            app_version: "2.1".into(),
            crate_version: "0.1.0".into(),
            opened_at_ms: 1_700_000_000_000,
        };
        let bytes = r.to_bytes();
        assert!(canonical::is_canonical(&bytes));
        assert_eq!(LockRecord::from_bytes(&bytes), Some(r));
        assert_eq!(LockRecord::from_bytes(b""), None);
        assert_eq!(LockRecord::from_bytes(b"{}"), None);
    }
}
