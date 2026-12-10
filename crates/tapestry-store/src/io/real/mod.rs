//! The real [`Io`](crate::io::Io) for macOS, Linux and Windows.
//!
//! # Durability primitives
//!
//! | | `IoFile::fsync` (hand to drive) | `Io::fsync_dir` | `Io::barrier` (drive cache durable) |
//! |---|---|---|---|
//! | **macOS** | `fsync(2)` | `fsync(2)` on the folder | `F_FULLFSYNC` on the project folder |
//! | **Linux, `PerFile`** | `fdatasync(2)` | `fsync(2)` on the folder | `fsync(2)` on the project folder |
//! | **Linux, `SyncFs`** | nothing; left to the barrier | nothing; left to the barrier | `syncfs(2)` |
//! | **Windows** | `NtFlushBuffersFileEx(FLUSH_FLAGS_NO_SYNC)` | the same on a folder handle | `FlushFileBuffers` on the project folder |
//!
//! **Linux, `PerFile`.** On ext4, XFS and btrfs, every `fsync` and
//! `fdatasync` also flushes the drive cache. A commit therefore flushes once
//! per file and folder involved, plus the two barriers.
//!
//! **Linux, `SyncFs`.** The barrier writes back every dirty page and folder
//! entry on the file system, then flushes the drive cache once. A commit
//! flushes exactly twice. `rustix` does not wrap `sync_file_range`, so data
//! is not handed over ahead of the barrier; the barrier does that work.
//!
//! **Windows.** If `NtFlushBuffersFileEx` refuses a handle, for example on
//! Windows 7, the store falls back to `FlushFileBuffers` for that flush. The
//! flush is still made, but it costs a full cache flush.
//!
//! **Unverified on real hardware.** It has not been tested with power cuts
//! whether `FLUSH_FLAGS_NO_SYNC` on a folder handle orders NTFS's rename and
//! link records before the barrier. The simulator checks the protocol, not
//! the platform.
//!
//! # Paths
//!
//! **Unix.** Every mutation is made relative to a descriptor held on the
//! project folder, opened when the store opened. A folder moved while open
//! never receives a write meant for another folder.
//!
//! **Windows.** The project folder is held open without `FILE_SHARE_DELETE`
//! by a read-write store, so it cannot be renamed or deleted while open. Paths
//! are built from the canonical `\\?\` form of the folder. A [`RawPath`]'s
//! WTF-8 bytes are converted to UTF-16 here, so any name Windows allows
//! round-trips.
//!
//! **Symbolic links.** The last component of a path is never followed. Links
//! in intermediate folders are.
//!
//! # Rename, link and delete
//!
//! **Unix.** `renameat`, `linkat` and `unlinkat`.
//!
//! **Windows.**
//! - Rename uses `SetFileInformationByHandle(FileRenameInfoEx)` with
//!   `REPLACE_IF_EXISTS | POSIX_SEMANTICS`. This succeeds over a target that
//!   others hold open with share-delete. Where `FileRenameInfoEx` is not
//!   supported, rename falls back to `std::fs::rename`, which is
//!   `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`.
//! - Delete uses `FileDispositionInfoEx` with POSIX semantics, falling back
//!   to `DeleteFileW`.
//! - Hard links use `CreateHardLinkW`.
//!
//! **Sharing violations.** A sharing violation from another program
//! (antivirus, indexer) is reported as `ErrorKind::ResourceBusy`. The store
//! retries those; this module does not.
//!
//! # Locks
//!
//! The writer lock is `std::fs::File::try_lock`: `flock(2)` on Unix and
//! `LockFileEx` over the whole file on Windows.
//!
//! **Windows: the lock record.** No other handle can read the lock file
//! while the lock is held, not even one in the same process. The writer
//! record must therefore be read and written through the lock handle. Another
//! process sees `OpenError::Locked { holder: None }`.
//!
//! # Copy-on-write import
//!
//! `Io::clone_from_external` clones with:
//! - `clonefileat(2)` on APFS;
//! - the `FICLONE` ioctl on Linux (btrfs, and XFS with reflink).
//!
//! On Windows it always returns `false`, so the store copies. ReFS block
//! cloning (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`) is not implemented in
//! version 1.
//!
//! [`RawPath`]: crate::io::RawPath

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::RealIo;
#[cfg(windows)]
pub use windows::RealIo;

use std::io;
use std::path::Path;

/// The size in bytes passed with a `FILE_RENAME_INFO` whose target is
/// `units` UTF-16 code units long: the header up to the name, the name, and
/// a terminating NUL, and never less than the structure itself.
///
/// `FileNameLength` excludes the NUL, but the size must include it, or the
/// system can read past the name. `None` if the size overflows.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn rename_info_size(header: usize, struct_size: usize, units: usize) -> Option<usize> {
    let name = units.checked_mul(2)?;
    Some(header.checked_add(name)?.checked_add(2)?.max(struct_size))
}

use crate::io::SyncMarker;
use crate::volume::{is_marker_entry, path_marker};

/// Adds the marker entries found directly in `dir` to `out`.
fn marker_entries(dir: &Path, extra: &[String], out: &mut Vec<SyncMarker>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_marker_entry(name, extra) {
            continue;
        }
        // `~/.dropbox` is Dropbox's configuration folder. Only a `.dropbox`
        // file marks a synced folder.
        if name == ".dropbox" && entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        out.push(SyncMarker::Entry(name.to_owned()));
    }
    Ok(())
}

/// Collects sync markers for the project folder at `real_path` and each of
/// its ancestors.
///
/// It checks three things:
/// - the path itself, against the known provider roots;
/// - the entries of each folder, against the marker names;
/// - whatever `per_dir` checks for each folder, such as extended attributes
///   or Windows file attributes.
///
/// An error listing the project folder is returned. Errors listing an
/// ancestor are ignored, because some ancestors are not listable.
pub(super) fn scan_markers(
    real_path: &Path,
    extra: &[String],
    mut per_dir: impl FnMut(&Path, &mut Vec<SyncMarker>),
) -> io::Result<Vec<SyncMarker>> {
    let mut out = Vec::new();
    if let Some(m) = path_marker(&real_path.to_string_lossy()) {
        out.push(m);
    }
    for (depth, dir) in real_path.ancestors().enumerate() {
        let listed = marker_entries(dir, extra, &mut out);
        if depth == 0 {
            listed?;
        }
        per_dir(dir, &mut out);
    }
    Ok(out)
}

// ───────────── Linux mount table and file-system types (pure) ─────────────

/// One line of `/proc/self/mountinfo`.
#[cfg(any(target_os = "linux", target_os = "android", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Mount {
    /// The mount point, unescaped, as raw bytes.
    pub(super) point: Vec<u8>,
    /// The file-system type, for example `ext4` or `fuse.sshfs`.
    pub(super) fs_type: String,
    /// The per-mount options followed by the super-block options.
    pub(super) options: Vec<String>,
}

/// Undoes the octal escapes (`\040` and so on) used in `mountinfo`.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn unescape_mount(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && let Some(d) = b.get(i + 1..i + 4)
            && d.iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (u32::from(d[0] - b'0') << 6)
                | (u32::from(d[1] - b'0') << 3)
                | u32::from(d[2] - b'0');
            if let Ok(byte) = u8::try_from(v) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// Parses one `mountinfo` line.
///
/// The format is `id parent major:minor root point options [optional...] -
/// fstype source superoptions`.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn parse_mount_line(line: &str) -> Option<Mount> {
    let (left, right) = line.split_once(" - ")?;
    let fields: Vec<&str> = left.split(' ').collect();
    let point = fields.get(4)?;
    let mount_opts = fields.get(5)?;
    let mut rest = right.split(' ');
    let fs_type = rest.next()?;
    let _source = rest.next()?;
    let super_opts = rest.next().unwrap_or("");
    Some(Mount {
        point: unescape_mount(point),
        fs_type: fs_type.to_owned(),
        options: mount_opts
            .split(',')
            .chain(super_opts.split(','))
            .filter(|o| !o.is_empty())
            .map(str::to_owned)
            .collect(),
    })
}

/// Whether `path` is at or below the mount point `point`.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn is_under(path: &[u8], point: &[u8]) -> bool {
    point == b"/"
        || path == point
        || (path.starts_with(point) && path.get(point.len()) == Some(&b'/'))
}

/// The mount that holds `path`: the deepest mount point above it. Among
/// mounts on the same point, the last one listed wins, because it hides the
/// others.
#[cfg(any(target_os = "linux", target_os = "android", test))]
pub(super) fn find_mount(mountinfo: &str, path: &[u8]) -> Option<Mount> {
    mountinfo
        .lines()
        .filter_map(parse_mount_line)
        .filter(|m| is_under(path, &m.point))
        .max_by_key(|m| m.point.len())
}

/// The name for a Linux `statfs` magic number, or `None` if unknown.
///
/// - `ext` covers ext2, ext3 and ext4, which share a magic number; the mount
///   table tells them apart.
/// - NTFS drivers are named `ntfs-linux`, so they never match the Windows
///   `ntfs` entry on the allowlist.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn linux_fs_name(magic: u32) -> Option<&'static str> {
    Some(match magic {
        0xEF53 => "ext",
        0x5846_5342 => "xfs",
        0x9123_683E => "btrfs",
        0x2FC1_2FC1 => "zfs",
        0xF2F5_2010 => "f2fs",
        0x6969 => "nfs",
        0x517B => "smb",
        0xFF53_4D42 => "cifs",
        0xFE53_4D42 => "smb2",
        0x0102_1997 => "9p",
        0x00C3_6400 => "ceph",
        0x5346_414F => "afs",
        0x7375_7245 => "coda",
        0x6573_5546 => "fuse",
        0x4D44 => "vfat",
        0x2011_BAB0 => "exfat",
        0x5346_544E => "ntfs-linux",
        0x0102_1994 => "tmpfs",
        0x8584_58F6 => "ramfs",
        0x794C_7630 => "overlayfs",
        0xF15F => "ecryptfs",
        _ => return None,
    })
}

/// File-system names that are network file systems.
#[cfg(any(target_os = "linux", target_os = "android", test))]
const LINUX_NETWORK: &[&str] = &["nfs", "smb", "cifs", "smb2", "9p", "ceph", "afs", "coda"];

/// Builds a Linux volume description from the `statfs` magic number, the
/// mount holding the folder, and the removable flag from sysfs.
#[cfg(any(target_os = "linux", target_os = "android", test))]
pub(super) fn linux_volume(
    magic: u32,
    mount: Option<&Mount>,
    removable: bool,
) -> crate::io::VolumeInfo {
    let mount_type = mount.map(|m| m.fs_type.as_str());
    let fs_type = match (linux_fs_name(magic), mount_type) {
        (Some("ext"), Some(t @ ("ext2" | "ext3" | "ext4"))) => t.to_owned(),
        (Some(name), _) => name.to_owned(),
        (None, Some(t)) => format!("unknown:{t}"),
        (None, None) => format!("unknown:{magic:#x}"),
    };
    let remote_mount = mount_type.is_some_and(|t| {
        [
            "nfs",
            "cifs",
            "smb",
            "9p",
            "ceph",
            "fuse.sshfs",
            "glusterfs",
            "lustre",
        ]
        .iter()
        .any(|p| t.starts_with(p))
    });
    let local = !LINUX_NETWORK.contains(&fs_type.as_str()) && !remote_mount;
    let flush_disabled = mount.is_some_and(|m| {
        m.options
            .iter()
            .any(|o| o == "nobarrier" || o == "barrier=0")
    });
    let hard_links = !matches!(fs_type.as_str(), "vfat" | "exfat");
    let journaled = fs_type != "ext2";
    crate::io::VolumeInfo {
        fs_type,
        local,
        removable,
        hard_links,
        flush_disabled,
        journaled,
    }
}

// ───────────────────────── WTF-8 (pure) ─────────────────────────

/// Decodes WTF-8 (UTF-8 that may also encode lone surrogates) to UTF-16.
/// Returns `None` for bytes that are not WTF-8.
#[cfg(any(windows, test))]
pub(super) fn wtf8_to_wide(b: &[u8]) -> Option<Vec<u16>> {
    const MIN: [u32; 5] = [0, 0, 0x80, 0x800, 0x1_0000];
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c0 = u32::from(b[i]);
        let (mut cp, n) = if c0 < 0x80 {
            (c0, 1)
        } else if c0 & 0xE0 == 0xC0 {
            (c0 & 0x1F, 2)
        } else if c0 & 0xF0 == 0xE0 {
            (c0 & 0x0F, 3)
        } else if c0 & 0xF8 == 0xF0 {
            (c0 & 0x07, 4)
        } else {
            return None;
        };
        for k in 1..n {
            let c = u32::from(*b.get(i + k)?);
            if c & 0xC0 != 0x80 {
                return None;
            }
            cp = (cp << 6) | (c & 0x3F);
        }
        if cp < MIN[n] || cp > 0x10_FFFF {
            return None;
        }
        if cp >= 0x1_0000 {
            let v = cp - 0x1_0000;
            out.push(0xD800 | (v >> 10) as u16);
            out.push(0xDC00 | (v & 0x3FF) as u16);
        } else {
            out.push(cp as u16);
        }
        i += n;
    }
    Some(out)
}

/// Encodes UTF-16, which may hold lone surrogates, as WTF-8.
#[cfg(any(windows, test))]
pub(super) fn wide_to_wtf8(w: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(w.len());
    for r in char::decode_utf16(w.iter().copied()) {
        match r {
            Ok(c) => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            Err(e) => {
                let u = e.unpaired_surrogate();
                out.extend_from_slice(&[
                    0xE0 | (u >> 12) as u8,
                    0x80 | ((u >> 6) & 0x3F) as u8,
                    0x80 | (u & 0x3F) as u8,
                ]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::io::{Io, IoFile, RawPath, read_file};
    use crate::{Access, VolumePolicy};

    fn scratch(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!(
            "tapestry-store-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn p(s: &str) -> RawPath {
        RawPath::from(s)
    }

    #[test]
    fn wtf8_round_trips_lone_surrogates() {
        let samples: [&[u16]; 4] = [
            &[0x61, 0xE9, 0x20AC],
            &[0xD83C, 0xDFB5],
            &[0xD800, 0x61],
            &[0x61, 0xDFFF],
        ];
        for w in samples {
            let bytes = wide_to_wtf8(w);
            assert_eq!(wtf8_to_wide(&bytes).as_deref(), Some(w));
        }
        assert_eq!(wide_to_wtf8(&[0xD83C, 0xDFB5]), "🎵".as_bytes());
        assert_eq!(wtf8_to_wide(&[0xC0, 0x80]), None, "overlong");
        assert_eq!(wtf8_to_wide(&[0xE2, 0x82]), None, "truncated");
        assert_eq!(wtf8_to_wide(&[0xFF]), None);
    }

    const MOUNTINFO: &str = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw,errors=remount-ro
40 22 0:35 / /home rw,relatime shared:2 - btrfs /dev/sda2 rw,space_cache
41 40 0:36 / /home/a/My\\040Music rw - nfs4 srv:/m rw,vers=4.2
42 22 0:37 / /data rw - xfs /dev/sdb1 rw,nobarrier
43 22 0:38 / /data rw - ext4 /dev/sdc1 rw";

    #[test]
    fn mountinfo_lookup() {
        let m = find_mount(MOUNTINFO, b"/home/a/project").unwrap();
        assert_eq!(m.fs_type, "btrfs");
        let m = find_mount(MOUNTINFO, b"/home/a/My Music/p").unwrap();
        assert_eq!(m.fs_type, "nfs4");
        assert_eq!(m.point, b"/home/a/My Music");
        let m = find_mount(MOUNTINFO, b"/data/x").unwrap();
        assert_eq!(
            m.fs_type, "ext4",
            "the later mount on /data hides the earlier"
        );
        let m = find_mount(MOUNTINFO, b"/homework").unwrap();
        assert_eq!(m.fs_type, "ext4", "/homework is not under /home");
        assert!(m.options.contains(&"errors=remount-ro".to_owned()));
    }

    #[test]
    fn linux_volume_rules() {
        let mounts = |path: &[u8]| find_mount(MOUNTINFO, path);
        let v = linux_volume(0xEF53, mounts(b"/x").as_ref(), false);
        assert_eq!(v.fs_type, "ext4");
        assert!(v.local && !v.flush_disabled);
        let v = linux_volume(0x6969, mounts(b"/home/a/My Music").as_ref(), false);
        assert!(!v.local);
        let nobarrier = find_mount(
            "42 22 0:37 / /data rw - xfs /dev/sdb1 rw,nobarrier",
            b"/data/p",
        );
        let v = linux_volume(0x5846_5342, nobarrier.as_ref(), false);
        assert!(v.flush_disabled);
        let v = linux_volume(0x5346_544E, None, true);
        assert_eq!(v.fs_type, "ntfs-linux");
        assert!(v.removable);
        assert_eq!(linux_volume(0xEF53, None, false).fs_type, "ext");
        assert_eq!(linux_volume(0x1234, None, false).fs_type, "unknown:0x1234");
        assert!(!linux_volume(0x4D44, None, false).hard_links);
    }

    #[test]
    fn dropbox_config_folder_is_not_a_marker() {
        let dir = scratch("markers");
        std::fs::create_dir(dir.join(".dropbox")).unwrap();
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join(".dropbox"), b"").unwrap();
        std::fs::write(sub.join(".mine"), b"").unwrap();

        let top = scan_markers(&dir, &[], |_, _| {}).unwrap();
        assert!(!top.contains(&SyncMarker::Entry(".dropbox".into())));

        let inner = scan_markers(&sub, &[".mine".to_owned()], |_, _| {}).unwrap();
        assert!(inner.contains(&SyncMarker::Entry(".dropbox".into())));
        assert!(inner.contains(&SyncMarker::Entry(".mine".into())));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// On Windows the rename passes the target's length to the system, which
    /// once let it read past the name at some path lengths. Renaming to every
    /// name length over a wide range, each target must exist under exactly
    /// its name, with nothing else beside it.
    #[test]
    fn renamed_targets_have_exactly_their_names_at_every_length() {
        let dir = scratch("rename-lengths");
        let io = RealIo::open(&dir, Access::ReadWrite, &VolumePolicy::default()).unwrap();
        let mut f = io.create_new(&p("start")).unwrap();
        f.write_all_at(0, b"x").unwrap();
        drop(f);
        let mut from = "start".to_owned();
        for len in 1..=160 {
            let to = format!("{}{}", "n".repeat(len - 1), len % 10);
            io.rename(&p(&from), &p(&to)).unwrap();
            let names: Vec<RawPath> = io
                .list(&RawPath::root())
                .unwrap()
                .into_iter()
                .map(|e| e.name)
                .collect();
            assert_eq!(
                names,
                vec![p(&to)],
                "after renaming to a name of {len} characters"
            );
            from = to;
        }
        drop(io);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn real_io_smoke() {
        let dir = scratch("smoke");
        let io = RealIo::open(&dir, Access::ReadWrite, &VolumePolicy::default()).unwrap();
        let id = io.root_identity_by_handle().unwrap();
        assert_eq!(io.root_identity_by_path().unwrap(), Some(id));
        io.volume().unwrap();
        io.sync_markers(&[]).unwrap();

        io.create_dir(&p("d")).unwrap();
        assert_eq!(
            io.create_dir(&p("d")).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        let mut f = io.create_new(&p("d/a")).unwrap();
        f.write_all_at(0, b"hello").unwrap();
        f.write_all_at(5, b" world").unwrap();
        f.fsync().unwrap();
        assert_eq!(f.size().unwrap(), 11);
        drop(f);
        assert_eq!(
            io.create_new(&p("d/a")).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );

        io.link(&p("d/a"), &p("d/b")).unwrap();
        io.rename(&p("d/b"), &p("c")).unwrap();
        io.fsync_dir(&p("d")).unwrap();
        io.fsync_dir(&RawPath::root()).unwrap();
        io.barrier().unwrap();
        assert_eq!(read_file(&io, &p("c")).unwrap(), b"hello world");

        let a = io.metadata(&p("d/a")).unwrap().unwrap();
        let c = io.metadata(&p("c")).unwrap().unwrap();
        assert_eq!(a.identity, c.identity, "hard links share an identity");
        assert_eq!(a.len, 11);
        assert!(io.metadata(&RawPath::root()).unwrap().unwrap().is_dir);
        assert!(io.metadata(&p("missing")).unwrap().is_none());

        let mut names: Vec<RawPath> = io
            .list(&RawPath::root())
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        names.sort();
        assert_eq!(names, vec![p("c"), p("d")]);

        let mut w = io.open_write(&p("c")).unwrap();
        w.set_len(5).unwrap();
        drop(w);
        assert_eq!(read_file(&io, &p("d/a")).unwrap(), b"hello");

        assert_eq!(
            io.rename(&p("d/../c"), &p("e")).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );

        let src = dir.join("outside.bin");
        std::fs::write(&src, b"sample").unwrap();
        if io.clone_from_external(&src, &p("cloned")).unwrap() {
            assert_eq!(read_file(&io, &p("cloned")).unwrap(), b"sample");
            io.remove_file(&p("cloned")).unwrap();
        } else {
            assert!(
                io.metadata(&p("cloned")).unwrap().is_none(),
                "false means nothing written"
            );
        }

        io.remove_file(&p("c")).unwrap();
        io.remove_file(&p("d/a")).unwrap();
        io.remove_dir(&p("d")).unwrap();

        let lock = io.try_lock(&p("lock")).unwrap().expect("first lock");
        let other = RealIo::open(&dir, Access::ReadWrite, &VolumePolicy::default()).unwrap();
        assert!(other.try_lock(&p("lock")).unwrap().is_none());
        drop(lock);
        assert!(other.try_lock(&p("lock")).unwrap().is_some());

        let ro = RealIo::open(&dir, Access::ReadOnly, &VolumePolicy::default()).unwrap();
        assert_eq!(
            ro.create_new(&p("z")).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            ro.barrier().unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );

        drop((io, other, ro));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod rename_size_tests {
    use super::rename_info_size;

    /// `FILE_RENAME_INFO` on 64-bit Windows: the name at offset 20, the
    /// structure 24 bytes. On 32-bit: 12 and 16.
    const LAYOUTS: [(usize, usize); 2] = [(20, 24), (12, 16)];

    #[test]
    fn the_size_always_counts_a_terminating_nul_after_the_name() {
        for (header, size) in LAYOUTS {
            for units in 0..=400 {
                let total = rename_info_size(header, size, units).unwrap();
                let end_of_name = header + 2 * units;
                assert!(
                    total >= end_of_name + 2,
                    "units {units}: no room for the NUL"
                );
                assert_eq!(total, (end_of_name + 2).max(size), "units {units}");
            }
        }
    }

    #[test]
    fn a_short_name_still_passes_the_whole_structure() {
        assert_eq!(rename_info_size(20, 24, 0), Some(24));
        assert_eq!(rename_info_size(20, 24, 1), Some(24));
        assert_eq!(rename_info_size(20, 24, 2), Some(26));
    }

    #[test]
    fn an_overflowing_size_is_refused() {
        assert_eq!(rename_info_size(20, 24, usize::MAX / 2 + 1), None);
        assert_eq!(rename_info_size(usize::MAX - 1, 24, 0), None);
    }
}
