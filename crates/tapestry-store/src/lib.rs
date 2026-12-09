//! Crash-safe storage for document projects.
//!
//! `tapestry-store` keeps a project folder made of:
//!
//! - **named files:** small documents replaced whole;
//! - **blobs:** content-addressed media, written once;
//! - **logs:** append-only records with consecutive sequence numbers;
//! - **a manifest:** the truth about all of the above.
//!
//! A [`Commit`] makes a set of changes durable together, or not at all. A
//! power cut, a crash or a full disk at any instant leaves a project that opens
//! as the last committed version or the one before it. The on-disk format is
//! documented in [`format`](mod@format).
//!
//! # The commit protocol
//!
//! **Prepare (no live name changes).**
//! 1. Write each changed file to a temporary beside it and `fsync` it.
//! 2. Hard-link both the outgoing and the incoming version of each changed file
//!    into the journal.
//! 3. Link the current manifest to a temporary for `manifest.prev.json`.
//! 4. Write the new manifest to a temporary and `fsync` the directories
//!    involved.
//!
//! **Barrier 1.**
//!
//! **Publish.** Rename everything into place, the manifest last, and `fsync`
//! the directories.
//!
//! **Barrier 2.**
//!
//! **Prune.** Remove journal entries that neither manifest names.
//!
//! # Barriers and flushes per platform
//!
//! **macOS.** A plain `fsync` hands data to the drive, and a barrier is
//! `F_FULLFSYNC` on the project folder. A commit flushes the drive cache
//! exactly twice.
//!
//! **Linux,** with the default [`LinuxFlush::PerFile`] mode. Every `fsync` on
//! an allowed file system (ext4, XFS, btrfs) already flushes the drive cache,
//! and a barrier is an `fsync` of the project folder. A commit therefore issues
//! `w + e + c + 1 + 2d + 2` cache flushes, where:
//!
//! | Term | Meaning |
//! |---|---|
//! | `w` | named files written |
//! | `e` | logs extended |
//! | `c` | logs compacted |
//! | `1` | the manifest |
//! | `d` | directories involved, each `fsync`ed twice |
//! | `2` | the two barriers |
//!
//! With [`LinuxFlush::SyncFs`], file data is handed over with
//! `sync_file_range` and each barrier is `syncfs(2)`, which gives exactly two
//! flushes. The cost is that a barrier also waits for unrelated dirty data on
//! the same file system.
//!
//! **Windows.** A plain flush is `NtFlushBuffersFileEx` with
//! `FLUSH_FLAGS_NO_SYNC`, and a barrier is `FlushFileBuffers` on the project
//! folder. **Unverified:** whether a no-sync flush of a directory handle orders
//! NTFS's rename and link records before the barrier has not been tested on
//! real hardware with power cuts. The simulator checks the protocol, not the
//! platform.
//!
//! **Drives that ignore flush commands** defeat every guarantee here. No
//! software can detect them.
//!
//! # Modules
//!
//! - [`io`]: the [`io::Io`] trait through which every mutation passes, and
//!   the real implementation behind the `real-io` feature.
//! - [`sim`]: a simulated file system with a power-loss model, for
//!   crash testing.
//! - [`canonical`]: canonical JSON.
#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod canonical;
pub mod io;
pub mod sim;

#[doc = include_str!("../FORMAT.md")]
pub mod format {}

mod error;
mod hash;
mod layout;
mod logfmt;
mod manifest;
mod names;
mod options;
mod report;
mod store;
mod trash;
mod volume;

pub use crate::error::{
    AppendError, CloseError, CommitError, ExportError, Failure, FailureOutcome, GcError,
    LogOpError, OpenError, ReadError, Refusal, Stage, WriteError,
};
pub use crate::hash::Sha256;
pub use crate::manifest::{FileEntry, LogPrefix, Manifest};
pub use crate::names::{BlobExt, BlobId, BlobStore, FilePath, LogName, NameError, Seq, TrashId};
pub use crate::options::{
    Access, AppInfo, DEFAULT_GRACE, DEFAULT_HORIZON, DEFAULT_TRASH_CAP, GcOptions, LinuxFlush,
    OpenOptions, VolumePolicy,
};
pub use crate::report::{
    ExportReport, GcReport, HealAction, LockRecord, LogCut, ManifestChoice, OpenReport, Problem,
    RecoveryReport, TrashEntry,
};
pub use crate::store::{
    BlobReader, BlobWriter, Commit, CommitOutcome, LogRecords, Mode, Plan, Record, Ref, References,
    Store,
};

/// The on-disk format version this crate writes, and the highest it reads.
pub const FORMAT_VERSION: u32 = 1;

/// This crate's version, as recorded in manifests and lock files.
pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
