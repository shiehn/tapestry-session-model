//! Options for opening a project and for garbage collection, with their
//! defaults.

use std::time::Duration;

/// The default number of records a log keeps after a horizon compaction.
///
/// `Commit::apply_horizon` compacts a log that holds at least twice this
/// many committed records down to the newest `horizon` records.
pub const DEFAULT_HORIZON: u64 = 1_000;

/// The default grace period for garbage collection and for trash: 24 hours.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// The default byte cap for the trash folder: 2 GiB.
pub const DEFAULT_TRASH_CAP: u64 = 2 * 1024 * 1024 * 1024;

/// Whether a store may write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Access {
    /// Take the writer lock, heal if needed, and allow commits.
    #[default]
    ReadWrite,
    /// Never write, never lock, and work on any volume.
    ReadOnly,
}

/// The application that holds a project open, recorded in the lock file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppInfo {
    /// The application's name.
    pub name: String,
    /// The application's version.
    pub version: String,
}

impl AppInfo {
    /// Makes an application record.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }
}

impl Default for AppInfo {
    fn default() -> Self {
        Self::new("unknown", "0.0.0")
    }
}

/// How the real `Io` makes data durable on Linux. Other platforms ignore it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinuxFlush {
    /// Each file and directory is `fsync`ed. On ext4, XFS and btrfs every
    /// `fsync` also flushes the drive cache, so a commit flushes the cache
    /// once per file and directory involved, plus two barriers. Errors are
    /// reported per file.
    #[default]
    PerFile,
    /// File data is handed over with `sync_file_range`, and each barrier is
    /// `syncfs(2)`. A commit then flushes the drive cache exactly twice, but
    /// a barrier also waits for unrelated dirty data on the same file system.
    /// Its error reporting is reliable only from Linux 5.8.
    SyncFs,
}

/// Which volumes a read-write project may live on, beyond the built-in
/// allowlist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumePolicy {
    /// Allow ZFS. It honours `fsync`, but it is off by default because its
    /// behaviour depends on pool settings (`sync=disabled` defeats it).
    pub allow_zfs: bool,
    /// The flush mode on Linux.
    pub linux_flush: LinuxFlush,
}

/// Options for creating or opening a project.
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    /// Read-write or read-only.
    pub access: Access,
    /// The application, recorded in the lock file.
    pub app: AppInfo,
    /// Volume rules.
    pub volume_policy: VolumePolicy,
    /// More folder or file names that mark a sync folder when found in the
    /// project folder or any of its ancestors.
    pub extra_sync_markers: Vec<String>,
}

impl OpenOptions {
    /// Read-write options for `app`.
    pub fn read_write(app: AppInfo) -> Self {
        Self {
            access: Access::ReadWrite,
            app,
            ..Self::default()
        }
    }

    /// Read-only options for `app`.
    pub fn read_only(app: AppInfo) -> Self {
        Self {
            access: Access::ReadOnly,
            app,
            ..Self::default()
        }
    }

    /// Whether these options open read-only.
    pub fn is_read_only(&self) -> bool {
        self.access == Access::ReadOnly
    }
}

/// Options for garbage collection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GcOptions {
    /// How old an unreferenced file must be before it moves to trash, and
    /// how old a trash entry must be before it is deleted.
    pub grace: Duration,
    /// The trash byte cap.
    ///
    /// The cap never deletes an entry younger than the grace period.
    /// Entries at least the grace period old are deleted anyway, so the cap
    /// cannot free anything further. When trash is still over the cap,
    /// `GcReport::over_cap` is set so the app can tell the user.
    pub trash_cap_bytes: u64,
    /// Also treat any 64-digit lowercase hex token in any log line as a
    /// reference. Off by default: the app supplies its references through
    /// `References`.
    pub scan_logs_for_hashes: bool,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            grace: DEFAULT_GRACE,
            trash_cap_bytes: DEFAULT_TRASH_CAP,
            scan_logs_for_hashes: false,
        }
    }
}
