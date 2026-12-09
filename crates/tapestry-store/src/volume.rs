//! Which volumes may hold a live project, sync-folder detection, and folder
//! identity checks. Everything here is pure; the `Io` gathers the facts.
//!
//! # Allowed file systems (read-write)
//!
//! | Platform | Allowed | Notes |
//! |---|---|---|
//! | macOS | `apfs`; `hfs` when journaled | Local only. |
//! | Linux | `ext4`, `xfs`, `btrfs`; `zfs` with `VolumePolicy::allow_zfs` | Refused when mounted `nobarrier` or `barrier=0`. |
//! | Windows | `ntfs`; `refs` when it supports hard links | Local only. NTFS on removable drives is allowed, because Windows disables write caching on them by default. |
//!
//! Everything else is refused, including:
//! - network file systems (NFS, SMB, AFP, WebDAV);
//! - FAT-family volumes (FAT, FAT32, exFAT);
//! - user-space file systems (FUSE, macFUSE, FSKit);
//! - overlayfs, tmpfs and 9p (including WSL drvfs);
//! - Linux `ntfs3`.
//!
//! A read-only open works on any volume.
//!
//! The real `Io` reports each platform's native type name: `apfs` and `hfs`
//! on macOS, the name mapped from `f_type` on Linux, and the
//! `GetVolumeInformation` name on Windows. The names do not collide across
//! platforms, so one allowlist serves all three.

use crate::error::Refusal;
use crate::io::{Identity, SyncMarker, VolumeInfo};
use crate::options::VolumePolicy;

fn volume_problem(v: &VolumeInfo, policy: &VolumePolicy) -> Option<&'static str> {
    if !v.local {
        return Some("network or remote volumes cannot guarantee durability");
    }
    if v.flush_disabled {
        return Some("drive-cache flushes are disabled on this volume");
    }
    if !v.hard_links {
        return Some("the volume does not support hard links");
    }
    match v.fs_type.to_ascii_lowercase().as_str() {
        "apfs" | "ext4" | "xfs" | "btrfs" | "ntfs" | "refs" => None,
        "hfs" if v.journaled => None,
        "hfs" => Some("HFS+ without journaling"),
        "zfs" if policy.allow_zfs => None,
        "zfs" => Some("ZFS is allowed only with VolumePolicy::allow_zfs"),
        _ => Some("file system is not on the allowlist"),
    }
}

/// Refuses a volume that may not hold a live project.
pub(crate) fn check_volume(v: &VolumeInfo, policy: &VolumePolicy) -> Result<(), Refusal> {
    match volume_problem(v, policy) {
        None => Ok(()),
        Some(reason) => Err(Refusal::VolumeNotAllowed {
            volume: v.clone(),
            reason,
        }),
    }
}

/// Refuses when any sync marker was found.
pub(crate) fn check_sync(markers: &[SyncMarker]) -> Result<(), Refusal> {
    match markers.first() {
        None => Ok(()),
        Some(m) => Err(Refusal::SyncFolder(m.clone())),
    }
}

/// Refuses when the folder is no longer the one opened. Both the held
/// handle and the path must still name the identity seen at open.
pub(crate) fn check_identity(
    expected: Identity,
    by_handle: Identity,
    by_path: Option<Identity>,
) -> Result<(), Refusal> {
    if by_handle == expected && by_path == Some(expected) {
        Ok(())
    } else {
        Err(Refusal::FolderMoved {
            expected,
            found: by_path,
        })
    }
}

/// Entry names that mark a sync folder when found in the project folder or
/// any ancestor.
#[cfg(all(feature = "real-io", any(unix, windows)))]
pub(crate) const MARKER_ENTRIES: &[&str] = &[
    ".dropbox",
    ".dropbox.cache",
    ".stfolder",
    ".stignore",
    ".sync",
    ".tresorit",
];

/// Whether an entry name marks a sync folder. This includes the Nextcloud
/// and ownCloud journal databases (`.sync_*.db`, `._sync_*.db`) and any
/// name in `extra`.
#[cfg(all(feature = "real-io", any(unix, windows)))]
pub(crate) fn is_marker_entry(name: &str, extra: &[String]) -> bool {
    MARKER_ENTRIES.contains(&name)
        || extra.iter().any(|e| e == name)
        || ((name.starts_with(".sync_") || name.starts_with("._sync_")) && name.ends_with(".db"))
}

/// Path fragments that place a folder inside a cloud provider's tree:
/// iCloud Drive, and File Provider roots (Dropbox, OneDrive, Google Drive,
/// Box) on macOS.
#[cfg(all(feature = "real-io", any(unix, windows)))]
pub(crate) const PATH_MARKERS: &[&str] = &["/Library/Mobile Documents/", "/Library/CloudStorage/"];

/// Checks a resolved real path against [`PATH_MARKERS`].
#[cfg(all(feature = "real-io", any(unix, windows)))]
pub(crate) fn path_marker(real_path: &str) -> Option<SyncMarker> {
    let normal = real_path.replace('\\', "/");
    let with_slash = format!("{}/", normal.trim_end_matches('/'));
    PATH_MARKERS
        .iter()
        .find(|m| with_slash.contains(*m))
        .map(|m| SyncMarker::PathPrefix((*m).to_owned()))
}

/// Extended-attribute name prefixes set by sync clients. On Linux, user
/// attributes carry a `user.` prefix, which is stripped before comparing.
#[cfg(all(feature = "real-io", unix))]
pub(crate) const XATTR_PREFIXES: &[&str] = &[
    "com.apple.fileprovider.",
    "com.apple.icloud.",
    "com.dropbox.",
];

/// Attributes under those prefixes that say the opposite: the folder is
/// excluded from sync (`com.apple.fileprovider.ignore#P`, which macOS sets on
/// a folder the user keeps out of iCloud, and Cargo on its build folders).
#[cfg(all(feature = "real-io", unix))]
pub(crate) const XATTR_EXCLUSIONS: &[&str] = &["com.apple.fileprovider.ignore#P"];

/// Whether an extended attribute name marks a sync folder.
#[cfg(all(feature = "real-io", unix))]
pub(crate) fn is_marker_xattr(name: &str) -> bool {
    let name = name.strip_prefix("user.").unwrap_or(name);
    !XATTR_EXCLUSIONS.contains(&name) && XATTR_PREFIXES.iter().any(|p| name.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist() {
        let policy = VolumePolicy::default();
        for fs in ["apfs", "ext4", "xfs", "btrfs", "ntfs", "refs", "hfs"] {
            assert!(
                check_volume(&VolumeInfo::local(fs), &policy).is_ok(),
                "{fs}"
            );
        }
        for fs in [
            "msdos", "exfat", "vfat", "nfs", "smbfs", "fuse", "tmpfs", "ntfs3", "zfs",
        ] {
            assert!(
                check_volume(&VolumeInfo::local(fs), &policy).is_err(),
                "{fs}"
            );
        }
        let zfs = VolumePolicy {
            allow_zfs: true,
            ..VolumePolicy::default()
        };
        assert!(check_volume(&VolumeInfo::local("zfs"), &zfs).is_ok());
    }

    #[test]
    fn volume_flags() {
        let policy = VolumePolicy::default();
        let remote = VolumeInfo {
            local: false,
            ..VolumeInfo::local("ext4")
        };
        assert!(check_volume(&remote, &policy).is_err());
        let nobarrier = VolumeInfo {
            flush_disabled: true,
            ..VolumeInfo::local("ext4")
        };
        assert!(check_volume(&nobarrier, &policy).is_err());
        let unjournaled = VolumeInfo {
            journaled: false,
            ..VolumeInfo::local("hfs")
        };
        assert!(check_volume(&unjournaled, &policy).is_err());
    }

    #[test]
    fn identity() {
        let a = Identity { volume: 1, file: 2 };
        let b = Identity { volume: 1, file: 3 };
        assert!(check_identity(a, a, Some(a)).is_ok());
        assert!(check_identity(a, a, Some(b)).is_err());
        assert!(check_identity(a, a, None).is_err());
        assert!(check_identity(a, b, Some(a)).is_err());
    }

    #[test]
    fn sync_markers() {
        assert!(check_sync(&[]).is_ok());
        assert!(check_sync(&[SyncMarker::Entry(".dropbox".into())]).is_err());
    }

    #[cfg(all(feature = "real-io", any(unix, windows)))]
    #[test]
    fn marker_helpers() {
        assert!(is_marker_entry(".stfolder", &[]));
        assert!(is_marker_entry(".sync_abc123.db", &[]));
        assert!(is_marker_entry(".mysync", &[".mysync".to_owned()]));
        assert!(!is_marker_entry("session.json", &[]));
        assert!(path_marker("/Users/a/Library/Mobile Documents/com~apple~CloudDocs/P").is_some());
        assert!(path_marker("/Users/a/Library/CloudStorage").is_some());
        assert!(path_marker("/Users/a/Music/P").is_none());
    }

    #[cfg(all(feature = "real-io", unix))]
    #[test]
    fn xattr_helper() {
        assert!(is_marker_xattr("com.apple.fileprovider.fpfs#P"));
        assert!(is_marker_xattr("user.com.dropbox.attributes"));
        assert!(!is_marker_xattr("com.apple.quarantine"));
        // Excluded from sync: not a sync folder, under either spelling.
        assert!(!is_marker_xattr("com.apple.fileprovider.ignore#P"));
        assert!(!is_marker_xattr("user.com.apple.fileprovider.ignore#P"));
        // The rest of that family still marks one.
        assert!(is_marker_xattr("com.apple.fileprovider.ignore"));
        assert!(is_marker_xattr("com.apple.fileprovider.dir#N"));
    }
}
