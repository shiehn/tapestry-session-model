//! The real [`Io`] on Unix: macOS and Linux.
//!
//! Every mutation is relative to a directory descriptor held on the project
//! folder: `openat`, `mkdirat`, `renameat`, `linkat` and `unlinkat`.
//!
//! Other Unix systems build, but report an unknown volume type, so the store
//! refuses read-write projects there.
//!
//! The only `unsafe` here is one call on Apple targets: `clonefileat(2)`,
//! which `rustix` does not wrap.

use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, Dir, Mode, OFlags};
use rustix::io::Errno;

use super::scan_markers;
use crate::io::{Entry, Identity, Io, IoFile, Meta, RawPath, SyncMarker, VolumeInfo};
use crate::{Access, LinuxFlush, VolumePolicy};

/// The real file system on Unix, rooted at one project folder.
#[derive(Debug)]
pub struct RealIo {
    /// A descriptor on the project folder. Every mutation is relative to it.
    root: File,
    /// The folder's canonical path when it was opened.
    real_path: PathBuf,
    /// Whether mutations are allowed.
    access: Access,
    /// Linux `SyncFs` mode: per-file and per-folder flushes are left to the
    /// barrier's `syncfs(2)`.
    syncfs: bool,
}

impl RealIo {
    /// Opens the existing project folder at `root`.
    ///
    /// The path is canonicalized and a descriptor is held on the folder
    /// until the `RealIo` is dropped. A [`Access::ReadOnly`] `RealIo` refuses
    /// every mutation, flush and barrier with `PermissionDenied`.
    /// `policy.linux_flush` selects the Linux flush mode; other platforms
    /// ignore it.
    pub fn open(root: &Path, access: Access, policy: &VolumePolicy) -> io::Result<Self> {
        let real_path = std::fs::canonicalize(root)?;
        let fd = rustix::fs::open(
            real_path.as_path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let syncfs = cfg!(any(target_os = "linux", target_os = "android"))
            && policy.linux_flush == LinuxFlush::SyncFs;
        Ok(Self {
            root: File::from(fd),
            real_path,
            access,
            syncfs,
        })
    }

    /// Like [`RealIo::open`], but first creates the folder and any missing
    /// parents when `access` is [`Access::ReadWrite`].
    pub fn create_and_open(root: &Path, access: Access, policy: &VolumePolicy) -> io::Result<Self> {
        if access == Access::ReadWrite {
            std::fs::create_dir_all(root)?;
        }
        Self::open(root, access, policy)
    }

    /// The project folder's canonical path, as resolved at open.
    pub fn root_path(&self) -> &Path {
        &self.real_path
    }

    /// Whether this `RealIo` may write.
    pub fn access(&self) -> Access {
        self.access
    }

    fn writable(&self) -> io::Result<()> {
        if self.access == Access::ReadOnly {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the project was opened read-only",
            ))
        } else {
            Ok(())
        }
    }

    fn file(&self, file: File) -> RealFile {
        RealFile {
            file,
            syncfs: self.syncfs,
        }
    }

    fn open_at(&self, p: &RawPath, flags: OFlags, mode: Mode) -> io::Result<File> {
        let fd = rustix::fs::openat(&self.root, rel(p)?, flags | OFlags::CLOEXEC, mode)?;
        Ok(File::from(fd))
    }

    fn open_dir(&self, p: &RawPath) -> io::Result<File> {
        self.open_at(p, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn clone_into(&self, src: &Path, dst: &RawPath) -> io::Result<bool> {
        let source = File::open(src)?;
        let mut dest = self.create_new(dst)?;
        if rustix::fs::ioctl_ficlone(&dest.file, &source).is_err() {
            drop(dest);
            self.remove_file(dst)?;
            return Ok(false);
        }
        dest.fsync()?;
        Ok(true)
    }

    #[cfg(target_vendor = "apple")]
    fn clone_into(&self, src: &Path, dst: &RawPath) -> io::Result<bool> {
        if !apple::clone_at(src, &self.root, rel(dst)?)? {
            return Ok(false);
        }
        let mut dest = self.open_write(dst)?;
        dest.fsync()?;
        Ok(true)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    fn clone_into(&self, _src: &Path, _dst: &RawPath) -> io::Result<bool> {
        Ok(false)
    }
}

/// Converts a [`RawPath`] to a path relative to the root descriptor.
///
/// The project folder becomes `.`. Absolute paths, `..` components and NUL
/// bytes are refused: any of them could reach outside the project folder.
fn rel(p: &RawPath) -> io::Result<&OsStr> {
    if p.is_root() {
        return Ok(OsStr::new("."));
    }
    let b = p.as_bytes();
    if b.starts_with(b"/") || b.contains(&0) || p.components().any(|c| c == b"..") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path escapes the project folder",
        ));
    }
    Ok(OsStr::from_bytes(b))
}

fn file_mode() -> Mode {
    Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH
}

fn dir_mode() -> Mode {
    Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH
}

fn identity_of(m: &std::fs::Metadata) -> Identity {
    Identity {
        volume: m.dev(),
        file: u128::from(m.ino()),
    }
}

fn system_time(secs: i128, nanos: i128) -> SystemTime {
    let nanos = u32::try_from(nanos.clamp(0, 999_999_999)).unwrap_or(0);
    if secs >= 0 {
        u64::try_from(secs)
            .ok()
            .and_then(|s| UNIX_EPOCH.checked_add(Duration::new(s, nanos)))
            .unwrap_or(UNIX_EPOCH)
    } else {
        u64::try_from(-secs)
            .ok()
            .and_then(|s| UNIX_EPOCH.checked_sub(Duration::from_secs(s)))
            .and_then(|t| t.checked_add(Duration::from_nanos(u64::from(nanos))))
            .unwrap_or(UNIX_EPOCH)
    }
}

/// Converts a `stat` result.
///
/// Field types differ between platforms and back ends (`st_dev` is `i32` on
/// macOS and `u64` on Linux, for example). Every field therefore goes
/// through `i128::from`, which accepts each of them without a lossy or
/// redundant cast.
fn meta_from_stat(st: &rustix::fs::Stat) -> Meta {
    let mode = i128::from(st.st_mode);
    let is_dir = mode & 0o170_000 == 0o040_000;
    let len = if is_dir {
        0
    } else {
        u64::try_from(i128::from(st.st_size)).unwrap_or(0)
    };
    Meta {
        len,
        modified: system_time(i128::from(st.st_mtime), i128::from(st.st_mtime_nsec)),
        is_dir,
        identity: Identity {
            volume: i128::from(st.st_dev) as u64,
            file: i128::from(st.st_ino) as u128,
        },
    }
}

fn is_absent(e: Errno) -> bool {
    e == Errno::NOENT || e == Errno::NOTDIR
}

/// Hands a file's data to the drive, without flushing the drive cache where
/// the platform allows that.
fn hand_file_to_drive(file: &File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        // Plain fsync(2). std's `sync_all` would issue F_FULLFSYNC.
        rustix::fs::fsync(file).map_err(io::Error::from)
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // fdatasync(2) also covers the file's size.
        file.sync_data()
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    {
        file.sync_all()
    }
}

/// Hands a folder's entries to the drive.
fn hand_dir_to_drive(dir: &File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        rustix::fs::fsync(dir).map_err(io::Error::from)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        dir.sync_all()
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn syncfs(root: &File) -> io::Result<()> {
    rustix::fs::syncfs(root).map_err(io::Error::from)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn syncfs(root: &File) -> io::Result<()> {
    root.sync_all()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn volume_info(root: &File, real_path: &Path) -> io::Result<VolumeInfo> {
    let st = rustix::fs::fstatfs(root)?;
    // `f_type` is `i64`, `u32` or `i32` depending on the architecture. Magic
    // numbers are 32 bits, so the low 32 bits are compared in every case.
    let magic = i128::from(st.f_type) as u32;
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mount = super::find_mount(&mountinfo, real_path.as_os_str().as_bytes());
    let removable = linux_removable(root.metadata()?.dev());
    Ok(super::linux_volume(magic, mount.as_ref(), removable))
}

/// Reads the removable flag of the block device `dev` from sysfs, checking
/// the partition first and then its disk. This is best effort: `false` when
/// it cannot be read, for example for btrfs's anonymous devices.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn linux_removable(dev: u64) -> bool {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    let base = format!("/sys/dev/block/{major}:{minor}");
    for p in [format!("{base}/removable"), format!("{base}/../removable")] {
        if let Ok(s) = std::fs::read_to_string(&p) {
            return s.trim() == "1";
        }
    }
    false
}

#[cfg(target_vendor = "apple")]
fn volume_info(root: &File, _real_path: &Path) -> io::Result<VolumeInfo> {
    const MNT_REMOVABLE: u64 = 0x0000_0200;
    const MNT_LOCAL: u64 = 0x0000_1000;
    const MNT_JOURNALED: u64 = 0x0080_0000;
    let st = rustix::fs::fstatfs(root)?;
    let name: Vec<u8> = st
        .f_fstypename
        .iter()
        .map(|&c| u8::from_ne_bytes(c.to_ne_bytes()))
        .take_while(|&b| b != 0)
        .collect();
    let fs_type = String::from_utf8_lossy(&name).to_ascii_lowercase();
    let flags = u64::from(st.f_flags);
    let hard_links = !matches!(fs_type.as_str(), "msdos" | "exfat");
    let journaled = fs_type == "apfs" || flags & MNT_JOURNALED != 0;
    Ok(VolumeInfo {
        fs_type,
        local: flags & MNT_LOCAL != 0,
        removable: flags & MNT_REMOVABLE != 0,
        hard_links,
        flush_disabled: false,
        journaled,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn volume_info(_root: &File, _real_path: &Path) -> io::Result<VolumeInfo> {
    Ok(VolumeInfo {
        fs_type: "unknown".to_owned(),
        local: true,
        removable: false,
        hard_links: true,
        flush_disabled: false,
        journaled: false,
    })
}

/// Adds the sync-client extended attributes on `dir` to `out`. This is best
/// effort: any error means no attributes.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn xattr_markers(dir: &Path, out: &mut Vec<SyncMarker>) {
    use crate::volume::is_marker_xattr;

    // rustix takes the names as bytes.
    let mut buf: Vec<u8> = vec![0; 64 * 1024];
    let Ok(n) = rustix::fs::llistxattr(dir, &mut buf[..]) else {
        return;
    };
    let bytes = &buf[..n.min(buf.len())];
    for name in bytes.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        if let Ok(name) = std::str::from_utf8(name)
            && is_marker_xattr(name)
        {
            out.push(SyncMarker::Xattr(name.to_owned()));
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn xattr_markers(_dir: &Path, _out: &mut Vec<SyncMarker>) {}

impl Io for RealIo {
    type File = RealFile;
    type Lock = RealLock;

    fn root_identity_by_handle(&self) -> io::Result<Identity> {
        Ok(identity_of(&self.root.metadata()?))
    }

    fn root_identity_by_path(&self) -> io::Result<Option<Identity>> {
        match std::fs::metadata(&self.real_path) {
            Ok(m) => Ok(Some(identity_of(&m))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn volume(&self) -> io::Result<VolumeInfo> {
        volume_info(&self.root, &self.real_path)
    }

    fn sync_markers(&self, extra: &[String]) -> io::Result<Vec<SyncMarker>> {
        scan_markers(&self.real_path, extra, xattr_markers)
    }

    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn host_name(&self) -> String {
        rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned()
    }

    fn process_id(&self) -> u32 {
        std::process::id()
    }

    fn metadata(&self, p: &RawPath) -> io::Result<Option<Meta>> {
        match rustix::fs::statat(&self.root, rel(p)?, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => Ok(Some(meta_from_stat(&st))),
            Err(e) if is_absent(e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn list(&self, dir: &RawPath) -> io::Result<Vec<Entry>> {
        let fd = self.open_dir(dir)?;
        let mut out = Vec::new();
        for entry in Dir::read_from(&fd)? {
            let entry = entry?;
            let name = entry.file_name();
            let bytes = name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            match rustix::fs::statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => out.push(Entry {
                    name: RawPath::new(bytes.to_vec()),
                    meta: meta_from_stat(&st),
                }),
                // Removed between the listing and the stat.
                Err(e) if is_absent(e) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(out)
    }

    fn open_read(&self, p: &RawPath) -> io::Result<RealFile> {
        let f = self.open_at(p, OFlags::RDONLY | OFlags::NOFOLLOW, Mode::empty())?;
        Ok(self.file(f))
    }

    fn create_new(&self, p: &RawPath) -> io::Result<RealFile> {
        self.writable()?;
        let f = self.open_at(
            p,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
            file_mode(),
        )?;
        Ok(self.file(f))
    }

    fn open_write(&self, p: &RawPath) -> io::Result<RealFile> {
        self.writable()?;
        let f = self.open_at(p, OFlags::RDWR | OFlags::NOFOLLOW, Mode::empty())?;
        Ok(self.file(f))
    }

    fn create_dir(&self, p: &RawPath) -> io::Result<()> {
        self.writable()?;
        rustix::fs::mkdirat(&self.root, rel(p)?, dir_mode())?;
        Ok(())
    }

    fn rename(&self, from: &RawPath, to: &RawPath) -> io::Result<()> {
        self.writable()?;
        rustix::fs::renameat(&self.root, rel(from)?, &self.root, rel(to)?)?;
        Ok(())
    }

    fn link(&self, existing: &RawPath, new: &RawPath) -> io::Result<()> {
        self.writable()?;
        rustix::fs::linkat(
            &self.root,
            rel(existing)?,
            &self.root,
            rel(new)?,
            AtFlags::empty(),
        )?;
        Ok(())
    }

    fn remove_file(&self, p: &RawPath) -> io::Result<()> {
        self.writable()?;
        rustix::fs::unlinkat(&self.root, rel(p)?, AtFlags::empty())?;
        Ok(())
    }

    fn remove_dir(&self, p: &RawPath) -> io::Result<()> {
        self.writable()?;
        rustix::fs::unlinkat(&self.root, rel(p)?, AtFlags::REMOVEDIR)?;
        Ok(())
    }

    fn fsync_dir(&self, dir: &RawPath) -> io::Result<()> {
        self.writable()?;
        if self.syncfs {
            return Ok(());
        }
        if dir.is_root() {
            hand_dir_to_drive(&self.root)
        } else {
            hand_dir_to_drive(&self.open_dir(dir)?)
        }
    }

    fn barrier(&self) -> io::Result<()> {
        self.writable()?;
        if self.syncfs {
            syncfs(&self.root)
        } else {
            // F_FULLFSYNC on Apple targets; fsync(2) elsewhere.
            self.root.sync_all()
        }
    }

    fn try_lock(&self, p: &RawPath) -> io::Result<Option<RealLock>> {
        self.writable()?;
        let f = self.open_at(
            p,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW,
            file_mode(),
        )?;
        match f.try_lock() {
            Ok(()) => Ok(Some(RealLock { file: self.file(f) })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    fn clone_from_external(&self, src: &Path, dst: &RawPath) -> io::Result<bool> {
        self.writable()?;
        self.clone_into(src, dst)
    }
}

/// An open file on a [`RealIo`]. Reads and writes are positional.
#[derive(Debug)]
pub struct RealFile {
    file: File,
    syncfs: bool,
}

impl IoFile for RealFile {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        FileExt::read_at(&self.file, buf, offset)
    }

    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        FileExt::write_all_at(&self.file, buf, offset)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn fsync(&mut self) -> io::Result<()> {
        if self.syncfs {
            Ok(())
        } else {
            hand_file_to_drive(&self.file)
        }
    }

    fn size(&mut self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
}

/// The writer lock on a [`RealIo`]: a `flock(2)`ed handle on the lock file.
/// The lock is released when this is dropped, or when the process dies.
#[derive(Debug)]
pub struct RealLock {
    file: RealFile,
}

impl IoFile for RealLock {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read_at(offset, buf)
    }

    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.file.write_all_at(offset, buf)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn fsync(&mut self) -> io::Result<()> {
        self.file.fsync()
    }

    fn size(&mut self) -> io::Result<u64> {
        self.file.size()
    }
}

impl Drop for RealLock {
    fn drop(&mut self) {
        // Closing the descriptor releases the lock too. Unlocking first
        // makes the release immediate even if the descriptor was duplicated.
        let _ = self.file.file.unlock();
    }
}

/// `clonefileat(2)`, the one call here that needs `unsafe`.
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
mod apple {
    use std::ffi::{CString, OsStr, c_char, c_int};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const AT_FDCWD: c_int = -2;
    const EXDEV: i32 = 18;
    const EINVAL: i32 = 22;
    const ENOTSUP: i32 = 45;

    unsafe extern "C" {
        /// In libSystem since macOS 10.12. Fails with `EEXIST` if `dst`
        /// exists.
        fn clonefileat(
            src_dirfd: c_int,
            src: *const c_char,
            dst_dirfd: c_int,
            dst: *const c_char,
            flags: u32,
        ) -> c_int;
    }

    /// Clones `src` to `dst`, relative to `dst_dir`. Returns `false`, having
    /// written nothing, when the volume cannot clone between the two paths.
    pub(super) fn clone_at(src: &Path, dst_dir: &File, dst: &OsStr) -> io::Result<bool> {
        let src = CString::new(src.as_os_str().as_bytes())?;
        let dst = CString::new(dst.as_bytes())?;
        // SAFETY:
        // - `src` and `dst` are NUL-terminated strings that live until the
        //   end of this function, so both pointers are valid for the whole
        //   call. The callee only reads them.
        // - `dst_dir` is a borrowed, open descriptor, valid for the call.
        //   `AT_FDCWD` is the documented value for "relative to the working
        //   directory".
        // - The declaration matches the prototype in <sys/clonefile.h>:
        //   `int clonefileat(int, const char *, int, const char *, uint32_t)`.
        // - Flags 0 asks for no optional behaviour.
        let r =
            unsafe { clonefileat(AT_FDCWD, src.as_ptr(), dst_dir.as_raw_fd(), dst.as_ptr(), 0) };
        if r == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(ENOTSUP | EXDEV | EINVAL) => Ok(false),
            _ => Err(e),
        }
    }
}
