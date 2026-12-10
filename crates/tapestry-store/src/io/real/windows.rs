//! The real [`Io`] on Windows.
//!
//! The project folder is held open for the life of the `RealIo`. A
//! read-write `RealIo` holds it without `FILE_SHARE_DELETE`, so the folder
//! cannot be renamed or deleted while it is open. Every path is built from
//! the folder's canonical `\\?\` path.
//!
//! The `unsafe` in this module is confined to Win32 and NT calls that have
//! no safe wrapper in `std`. Each call carries its own proof of soundness.
#![allow(unsafe_code)]

use std::ffi::{OsString, c_void};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::mem::{MaybeUninit, offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Wdk::Storage::FileSystem::NtFlushBuffersFileEx;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_INFO_BY_HANDLE_CLASS, GetDriveTypeW, GetFileInformationByHandleEx,
    GetVolumeInformationByHandleW, GetVolumePathNameW, SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{scan_markers, wide_to_wtf8, wtf8_to_wide};
use crate::io::{Entry, Identity, Io, IoFile, Meta, RawPath, SyncMarker, VolumeInfo};
use crate::{Access, VolumePolicy};

// Access rights, share modes and flags (winnt.h, fileapi.h).
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const DELETE: u32 = 0x0001_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const FILE_SHARE_DELETE: u32 = 0x4;
const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

// File attributes and reparse tags.
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
const FILE_ATTRIBUTE_PINNED: u32 = 0x0008_0000;
const FILE_ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
const CLOUD_ATTRIBUTES: u32 = FILE_ATTRIBUTE_RECALL_ON_OPEN
    | FILE_ATTRIBUTE_PINNED
    | FILE_ATTRIBUTE_UNPINNED
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
/// Masks out the sub-tag nibble, so `IO_REPARSE_TAG_CLOUD_1` through
/// `_F` all match `IO_REPARSE_TAG_CLOUD`.
const IO_REPARSE_TAG_CLOUD_MASK: u32 = 0xFFFF_0FFF;

// Volume flags and drive types.
const FILE_SUPPORTS_HARD_LINKS: u32 = 0x0040_0000;
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_REMOTE: u32 = 4;

// FILE_INFO_BY_HANDLE_CLASS values.
const FILE_ATTRIBUTE_TAG_INFO_CLASS: FILE_INFO_BY_HANDLE_CLASS = 9;
const FILE_ID_INFO_CLASS: FILE_INFO_BY_HANDLE_CLASS = 18;
const FILE_DISPOSITION_INFO_EX_CLASS: FILE_INFO_BY_HANDLE_CLASS = 21;
const FILE_RENAME_INFO_EX_CLASS: FILE_INFO_BY_HANDLE_CLASS = 22;

// Rename and disposition flags.
const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;
const FILE_DISPOSITION_FLAG_DELETE: u32 = 0x1;
const FILE_DISPOSITION_FLAG_POSIX_SEMANTICS: u32 = 0x2;
const FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE: u32 = 0x10;

// Flush flags and NTSTATUS values.
const FLUSH_FLAGS_NO_SYNC: u32 = 0x2;
const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;
const STATUS_INVALID_DEVICE_REQUEST: i32 = 0xC000_0010_u32 as i32;
const STATUS_DISK_FULL: i32 = 0xC000_007F_u32 as i32;
const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;

// Win32 error codes.
const ERROR_INVALID_FUNCTION: i32 = 1;
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;
const ERROR_HANDLE_EOF: i32 = 38;
const ERROR_NOT_SUPPORTED: i32 = 50;
const ERROR_INVALID_PARAMETER: i32 = 87;

/// `FILE_ID_INFO`: a 64-bit volume serial number, then a 128-bit file id.
#[repr(C)]
struct FileIdInfo {
    volume_serial: u64,
    file_id: [u8; 16],
}

/// `FILE_ATTRIBUTE_TAG_INFO`.
#[repr(C)]
struct AttributeTagInfo {
    attributes: u32,
    reparse_tag: u32,
}

/// The fixed part of `FILE_RENAME_INFO`. In C the first member is a union
/// of a `BOOLEAN` and a `DWORD`, so it is 4 bytes wide; the flags variant is
/// used. The name follows the header and runs past the declared one
/// element.
#[repr(C)]
struct FileRenameInfo {
    flags: u32,
    root_directory: *mut c_void,
    file_name_length: u32,
    file_name: [u16; 1],
}

const _: () = assert!(size_of::<FileIdInfo>() == 24);
const _: () = assert!(size_of::<AttributeTagInfo>() == 8);
const _: () = assert!(align_of::<FileRenameInfo>() <= 8);
const FILE_ID_INFO_SIZE: u32 = size_of::<FileIdInfo>() as u32;
const ATTRIBUTE_TAG_INFO_SIZE: u32 = size_of::<AttributeTagInfo>() as u32;

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// Reports sharing and lock violations as `ResourceBusy`, which the store
/// retries.
fn busy(e: io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) => {
            io::Error::new(io::ErrorKind::ResourceBusy, e)
        }
        _ => e,
    }
}

/// Hands a file's or folder's data and metadata to the drive without
/// flushing the drive cache.
///
/// Falls back to `FlushFileBuffers` where `FLUSH_FLAGS_NO_SYNC` is not
/// supported. That fallback flushes the cache too: it is correct but slower.
fn flush_no_sync(file: &File) -> io::Result<()> {
    let mut iosb = MaybeUninit::<IO_STATUS_BLOCK>::zeroed();
    // SAFETY:
    // - `file` owns an open handle that stays valid for the whole call,
    //   because `file` outlives it.
    // - No flush parameters are passed (a null pointer and size 0), which
    //   the API documents as valid for `FLUSH_FLAGS_NO_SYNC`.
    // - `iosb` is writable, properly aligned storage of exactly an
    //   `IO_STATUS_BLOCK`. The kernel fills it in, and it is never read.
    // - The handle was opened for synchronous I/O, so the call completes
    //   before it returns and nothing writes to `iosb` afterwards.
    let status = unsafe {
        NtFlushBuffersFileEx(
            file.as_raw_handle(),
            FLUSH_FLAGS_NO_SYNC,
            std::ptr::null(),
            0,
            iosb.as_mut_ptr(),
        )
    };
    if status >= 0 {
        return Ok(());
    }
    match status {
        STATUS_INVALID_PARAMETER | STATUS_NOT_SUPPORTED | STATUS_INVALID_DEVICE_REQUEST => {
            file.sync_all()
        }
        STATUS_DISK_FULL => Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "disk full while flushing",
        )),
        _ => Err(io::Error::other(format!(
            "NtFlushBuffersFileEx failed with NTSTATUS {:#010x}",
            status as u32
        ))),
    }
}

/// The identity of an open file or folder.
fn file_id(file: &File) -> io::Result<Identity> {
    let mut info = FileIdInfo {
        volume_serial: 0,
        file_id: [0; 16],
    };
    // SAFETY:
    // - `file` owns a handle that is valid for the call.
    // - `info` is a live, aligned `FileIdInfo`, whose layout (u64 followed by
    //   16 bytes, 24 bytes in all) matches `FILE_ID_INFO`. The size passed is
    //   exactly its size, so the call writes only inside it.
    // - Every bit pattern is a valid value for its fields.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ID_INFO_CLASS,
            (&raw mut info).cast::<c_void>(),
            FILE_ID_INFO_SIZE,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Identity {
        volume: info.volume_serial,
        file: u128::from_le_bytes(info.file_id),
    })
}

/// Opens a file or folder for attribute queries only. This never conflicts
/// with other handles' share modes and does not follow reparse points.
fn open_attributes(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn identity_by_path(path: &Path) -> io::Result<Identity> {
    file_id(&open_attributes(path)?)
}

fn meta_from(m: &std::fs::Metadata, identity: Identity) -> Meta {
    Meta {
        len: if m.is_dir() { 0 } else { m.len() },
        modified: m.modified().unwrap_or(UNIX_EPOCH),
        is_dir: m.is_dir(),
        identity,
    }
}

/// The reparse tag of the file or folder at `path`.
fn reparse_tag(path: &Path) -> io::Result<u32> {
    let file = open_attributes(path)?;
    let mut info = AttributeTagInfo {
        attributes: 0,
        reparse_tag: 0,
    };
    // SAFETY:
    // - `file` owns a handle that is valid for the call.
    // - `info` is a live, aligned `AttributeTagInfo` laid out like
    //   `FILE_ATTRIBUTE_TAG_INFO` (two `u32`s). The size passed is exactly
    //   its size.
    // - Every bit pattern is a valid value for its fields.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ATTRIBUTE_TAG_INFO_CLASS,
            (&raw mut info).cast::<c_void>(),
            ATTRIBUTE_TAG_INFO_SIZE,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.reparse_tag)
}

/// Adds the cloud-file markers on `dir` to `out`: Cloud Files attributes
/// and Cloud Files reparse tags. This is best effort.
fn attribute_markers(dir: &Path, out: &mut Vec<SyncMarker>) {
    let Ok(m) = std::fs::symlink_metadata(dir) else {
        return;
    };
    let attrs = m.file_attributes();
    if attrs & CLOUD_ATTRIBUTES != 0 {
        out.push(SyncMarker::Attribute(attrs & CLOUD_ATTRIBUTES));
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && let Ok(tag) = reparse_tag(dir)
        && tag & IO_REPARSE_TAG_CLOUD_MASK == IO_REPARSE_TAG_CLOUD
    {
        out.push(SyncMarker::Attribute(tag));
    }
}

/// The drive type (`GetDriveTypeW`) of the volume holding `path`, or `None`
/// if it cannot be found.
fn drive_type(path: &[u16]) -> Option<u32> {
    let mut input = path.to_vec();
    input.push(0);
    let mut buf = [0u16; 1024];
    // SAFETY:
    // - `input` is NUL-terminated and lives for the call; the callee only
    //   reads it.
    // - `buf` is writable, and the length passed is its length in UTF-16
    //   units, so the call writes only inside it.
    let ok = unsafe { GetVolumePathNameW(input.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0)?;
    let mut volume = buf[..end].to_vec();
    // `GetDriveTypeW` expects `C:\`, not `\\?\C:\`.
    let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
    if volume.starts_with(&verbatim) && volume.get(5) == Some(&u16::from(b':')) {
        volume.drain(..verbatim.len());
    }
    volume.push(0);
    // SAFETY: `volume` is NUL-terminated and lives for the call; the callee
    // only reads it.
    Some(unsafe { GetDriveTypeW(volume.as_ptr()) })
}

/// Renames with POSIX semantics, replacing any existing target. This
/// succeeds even when the target is open elsewhere with share-delete.
fn rename_posix(from: &Path, to: &Path) -> io::Result<()> {
    let source = OpenOptions::new()
        .access_mode(DELETE | SYNCHRONIZE)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(from)?;
    let target: Vec<u16> = to.as_os_str().encode_wide().collect();
    let name_bytes = target
        .len()
        .checked_mul(2)
        .ok_or_else(|| invalid("target path too long"))?;
    let name_bytes_u32 = u32::try_from(name_bytes).map_err(|_| invalid("target path too long"))?;
    let header = offset_of!(FileRenameInfo, file_name);
    // The size passed includes a terminating NUL after the name, which the
    // zeroed buffer supplies. `FileNameLength` excludes it. Without it the
    // system can read past the name: on NTFS a rename then created targets
    // named after the path plus stray bytes, depending on the path's length.
    let total = super::rename_info_size(header, size_of::<FileRenameInfo>(), target.len())
        .ok_or_else(|| invalid("target path too long"))?;
    let total_u32 = u32::try_from(total).map_err(|_| invalid("target path too long"))?;
    let mut buf: Vec<u64> = vec![0; total.div_ceil(8)];
    let base = buf.as_mut_ptr().cast::<u8>();
    let info = base.cast::<FileRenameInfo>();
    // SAFETY:
    // - `buf` holds at least `total` bytes, all zero-initialised.
    // - It is aligned to 8, which is at least `align_of::<FileRenameInfo>()`
    //   (checked at compile time above).
    // - The three header fields lie within the first
    //   `size_of::<FileRenameInfo>()` bytes, which is at most `total`. They
    //   are written through raw place projections, so no reference to the
    //   buffer is created.
    // - The name is copied to `base + header`: `target.len()` UTF-16 units,
    //   ending at `header + name_bytes`, which is less than `total`; the two
    //   bytes after it stay zero, the terminating NUL.
    // - `header` is even, so the destination is aligned for `u16`.
    // - `target` is a separate allocation, so the copy does not overlap.
    // - All pointers derive from `buf.as_mut_ptr()`, so they carry
    //   provenance over the whole buffer.
    unsafe {
        (&raw mut (*info).flags)
            .write(FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS);
        (&raw mut (*info).root_directory).write(std::ptr::null_mut());
        (&raw mut (*info).file_name_length).write(name_bytes_u32);
        std::ptr::copy_nonoverlapping(
            target.as_ptr(),
            base.add(header).cast::<u16>(),
            target.len(),
        );
    }
    // SAFETY:
    // - `source` owns a handle opened with `DELETE` access, valid for the
    //   call.
    // - `base` points at `total_u32` initialised bytes laid out as
    //   `FILE_RENAME_INFO`, which is what `FileRenameInfoEx` expects. `buf`
    //   outlives the call.
    // - The callee only reads the buffer.
    let ok = unsafe {
        SetFileInformationByHandle(
            source.as_raw_handle(),
            FILE_RENAME_INFO_EX_CLASS,
            base.cast::<c_void>().cast_const(),
            total_u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    drop(source);
    match err.raw_os_error() {
        Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION) => {
            std::fs::rename(from, to)
        }
        _ => Err(err),
    }
}

/// Deletes a file with POSIX semantics: the name disappears at once, even
/// if others hold the file open with share-delete.
fn remove_posix(path: &Path) -> io::Result<()> {
    let file = OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if file.metadata()?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::IsADirectory, "is a folder"));
    }
    let flags: u32 = FILE_DISPOSITION_FLAG_DELETE
        | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
        | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE;
    // SAFETY:
    // - `file` owns a handle opened with `DELETE` access, valid for the call.
    // - `FILE_DISPOSITION_INFO_EX` is a single `ULONG`. `flags` is a live,
    //   aligned `u32`, and the size passed is 4.
    // - The callee only reads it.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO_EX_CLASS,
            (&raw const flags).cast::<c_void>(),
            4,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    drop(file);
    match err.raw_os_error() {
        Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION) => {
            std::fs::remove_file(path)
        }
        _ => Err(err),
    }
}

/// The real file system on Windows, rooted at one project folder.
#[derive(Debug)]
pub struct RealIo {
    /// A handle on the project folder. A read-write `RealIo` opens it
    /// without `FILE_SHARE_DELETE`.
    root: File,
    /// The folder's canonical `\\?\` path.
    real_path: PathBuf,
    /// The same path as UTF-16.
    root_wide: Vec<u16>,
    /// Whether mutations are allowed.
    access: Access,
}

impl RealIo {
    /// Opens the existing project folder at `root`.
    ///
    /// The path is canonicalized and a handle is held on the folder until
    /// the `RealIo` is dropped.
    /// - A read-write `RealIo` holds the folder without `FILE_SHARE_DELETE`,
    ///   so it cannot be moved while open.
    /// - A read-only `RealIo` allows that, and refuses every mutation, flush
    ///   and barrier with `PermissionDenied`.
    ///
    /// `policy` has no effect on Windows.
    pub fn open(root: &Path, access: Access, _policy: &VolumePolicy) -> io::Result<Self> {
        let real_path = std::fs::canonicalize(root)?;
        let mut opts = OpenOptions::new();
        opts.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        match access {
            Access::ReadWrite => {
                opts.access_mode(GENERIC_READ | GENERIC_WRITE)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
            }
            Access::ReadOnly => {
                opts.access_mode(GENERIC_READ).share_mode(SHARE_ALL);
            }
        }
        let root_file = opts.open(&real_path)?;
        if !root_file.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "the project path is not a folder",
            ));
        }
        let root_wide = real_path.as_os_str().encode_wide().collect();
        Ok(Self {
            root: root_file,
            real_path,
            root_wide,
            access,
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

    /// The absolute path of `p`.
    ///
    /// Each component is converted from WTF-8. Components that could escape
    /// the folder (`.`, `..`) or name an alternate data stream (`:`) are
    /// refused.
    fn full(&self, p: &RawPath) -> io::Result<PathBuf> {
        let backslash = u16::from(b'\\');
        let mut w = self.root_wide.clone();
        for c in p.components() {
            if c == b"." || c == b".." {
                return Err(invalid("path escapes the project folder"));
            }
            let part = wtf8_to_wide(c).ok_or_else(|| invalid("path is not WTF-8"))?;
            if part
                .iter()
                .any(|&u| u == 0 || u == backslash || u == u16::from(b':'))
            {
                return Err(invalid("path component contains a reserved character"));
            }
            if w.last() != Some(&backslash) {
                w.push(backslash);
            }
            w.extend_from_slice(&part);
        }
        Ok(PathBuf::from(OsString::from_wide(&w)))
    }

    fn open_dir_for_flush(&self, dir: &RawPath) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(GENERIC_READ | GENERIC_WRITE)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(self.full(dir)?)
    }
}

impl Io for RealIo {
    type File = RealFile;
    type Lock = RealLock;

    fn root_identity_by_handle(&self) -> io::Result<Identity> {
        file_id(&self.root)
    }

    fn root_identity_by_path(&self) -> io::Result<Option<Identity>> {
        match identity_by_path(&self.real_path) {
            Ok(id) => Ok(Some(id)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn volume(&self) -> io::Result<VolumeInfo> {
        let mut fs_name = [0u16; 261];
        let mut flags = 0u32;
        // SAFETY:
        // - `self.root` owns a handle that is valid for the call.
        // - The volume name, serial number and maximum component length are
        //   not requested; the API documents null pointers and size 0 as
        //   valid for them.
        // - `flags` is a live `u32`.
        // - `fs_name` is writable, and the size passed is its length in
        //   UTF-16 units (the documented maximum, MAX_PATH + 1).
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                self.root.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut flags,
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let end = fs_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fs_name.len());
        let fs_type = String::from_utf16_lossy(&fs_name[..end]);
        let unc: Vec<u16> = r"\\?\UNC\".encode_utf16().collect();
        let drive = drive_type(&self.root_wide);
        Ok(VolumeInfo {
            fs_type,
            local: !self.root_wide.starts_with(&unc) && drive != Some(DRIVE_REMOTE),
            removable: drive == Some(DRIVE_REMOVABLE),
            hard_links: flags & FILE_SUPPORTS_HARD_LINKS != 0,
            flush_disabled: false,
            journaled: true,
        })
    }

    fn sync_markers(&self, extra: &[String]) -> io::Result<Vec<SyncMarker>> {
        let mut out = scan_markers(&self.real_path, extra, attribute_markers)?;
        for var in ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
            if let Some(value) = std::env::var_os(var)
                && let Ok(root) = std::fs::canonicalize(&value)
                && self.real_path.starts_with(&root)
            {
                out.push(SyncMarker::PathPrefix(root.to_string_lossy().into_owned()));
            }
        }
        Ok(out)
    }

    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn host_name(&self) -> String {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_owned())
    }

    fn process_id(&self) -> u32 {
        std::process::id()
    }

    fn metadata(&self, p: &RawPath) -> io::Result<Option<Meta>> {
        let path = self.full(p)?;
        let m = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        match identity_by_path(&path) {
            Ok(id) => Ok(Some(meta_from(&m, id))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn list(&self, dir: &RawPath) -> io::Result<Vec<Entry>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(self.full(dir)?)? {
            let entry = entry?;
            let name: Vec<u16> = entry.file_name().encode_wide().collect();
            // `DirEntry::metadata` does not follow reparse points on Windows.
            let m = match entry.metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let id = match identity_by_path(&entry.path()) {
                Ok(id) => id,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            out.push(Entry {
                name: RawPath::new(wide_to_wtf8(&name)),
                meta: meta_from(&m, id),
            });
        }
        Ok(out)
    }

    fn open_read(&self, p: &RawPath) -> io::Result<RealFile> {
        // std's default share mode includes `FILE_SHARE_DELETE`, so our
        // readers never block a rename over the file.
        let file = OpenOptions::new()
            .read(true)
            .open(self.full(p)?)
            .map_err(busy)?;
        Ok(RealFile { file })
    }

    fn create_new(&self, p: &RawPath) -> io::Result<RealFile> {
        self.writable()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.full(p)?)
            .map_err(busy)?;
        Ok(RealFile { file })
    }

    fn open_write(&self, p: &RawPath) -> io::Result<RealFile> {
        self.writable()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.full(p)?)
            .map_err(busy)?;
        Ok(RealFile { file })
    }

    fn create_dir(&self, p: &RawPath) -> io::Result<()> {
        self.writable()?;
        std::fs::create_dir(self.full(p)?).map_err(busy)
    }

    fn rename(&self, from: &RawPath, to: &RawPath) -> io::Result<()> {
        self.writable()?;
        rename_posix(&self.full(from)?, &self.full(to)?).map_err(busy)
    }

    fn link(&self, existing: &RawPath, new: &RawPath) -> io::Result<()> {
        self.writable()?;
        std::fs::hard_link(self.full(existing)?, self.full(new)?).map_err(busy)
    }

    fn remove_file(&self, p: &RawPath) -> io::Result<()> {
        self.writable()?;
        remove_posix(&self.full(p)?).map_err(busy)
    }

    fn remove_dir(&self, p: &RawPath) -> io::Result<()> {
        self.writable()?;
        std::fs::remove_dir(self.full(p)?).map_err(busy)
    }

    fn fsync_dir(&self, dir: &RawPath) -> io::Result<()> {
        self.writable()?;
        if dir.is_root() {
            flush_no_sync(&self.root)
        } else {
            flush_no_sync(&self.open_dir_for_flush(dir)?)
        }
    }

    fn barrier(&self) -> io::Result<()> {
        self.writable()?;
        // FlushFileBuffers on the project folder's handle, which was opened
        // with write access. This sends a cache flush to the device.
        self.root.sync_all()
    }

    fn try_lock(&self, p: &RawPath) -> io::Result<Option<RealLock>> {
        self.writable()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.full(p)?)
            .map_err(busy)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(RealLock {
                file: RealFile { file },
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }
}

/// An open file on a [`RealIo`]. Reads and writes are positional.
#[derive(Debug)]
pub struct RealFile {
    file: File,
}

impl IoFile for RealFile {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        match self.file.seek_read(buf, offset) {
            Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF) => Ok(0),
            r => r,
        }
    }

    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            match self.file.seek_write(&buf[done..], offset + done as u64) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "write returned zero bytes",
                    ));
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn fsync(&mut self) -> io::Result<()> {
        flush_no_sync(&self.file)
    }

    fn size(&mut self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
}

/// The writer lock on a [`RealIo`]: a handle holding `LockFileEx` over the
/// whole lock file.
///
/// No other handle can read the file while it is held, so the writer record
/// must be read and written through this handle. The lock is released when
/// this is dropped, or when the process dies.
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
        // Windows releases a lock asynchronously after its handle closes.
        // Unlocking first makes the release immediate.
        let _ = self.file.file.unlock();
    }
}
