//! The [`Io`] trait: the only way the store touches storage.
//!
//! Every mutation goes through it: create, write, `fsync`, barrier, rename,
//! link, remove, truncate, list and lock. Read-only probes go through it too
//! (metadata, identity, volume information, sync markers and the clock), so
//! that the simulator in `crate::sim` can control them.
//!
//! Paths are [`RawPath`]s relative to the project folder, with `/` as the
//! separator. The empty path is the project folder itself.

use std::fmt;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use crate::names::{FilePath, LogName};

#[cfg(all(feature = "real-io", any(unix, windows)))]
mod real;
#[cfg(all(feature = "real-io", any(unix, windows)))]
pub use real::RealIo;

/// A path relative to the project folder, as raw bytes: bytes on Unix,
/// WTF-8 on Windows. It round-trips any name the platform allows.
///
/// Components are separated by `/`, with no leading or trailing `/`. The
/// empty path is the project folder.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RawPath(Vec<u8>);

impl RawPath {
    /// The project folder.
    pub fn root() -> Self {
        Self(Vec::new())
    }

    /// Wraps raw bytes. The caller keeps to the rules above.
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The bytes, by value.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    /// The path as UTF-8, if it is.
    pub fn to_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    /// Whether this is the project folder.
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// Appends one or more `/`-separated components.
    pub fn join(&self, rel: &str) -> Self {
        self.join_bytes(rel.as_bytes())
    }

    /// Appends one or more `/`-separated components given as bytes.
    pub fn join_bytes(&self, rel: &[u8]) -> Self {
        if rel.is_empty() {
            return self.clone();
        }
        if self.0.is_empty() {
            return Self(rel.to_vec());
        }
        let mut v = Vec::with_capacity(self.0.len() + 1 + rel.len());
        v.extend_from_slice(&self.0);
        v.push(b'/');
        v.extend_from_slice(rel);
        Self(v)
    }

    /// The folder holding this path, or `None` for the project folder.
    pub fn parent(&self) -> Option<Self> {
        if self.0.is_empty() {
            return None;
        }
        Some(match self.0.iter().rposition(|&b| b == b'/') {
            Some(i) => Self(self.0[..i].to_vec()),
            None => Self::root(),
        })
    }

    /// The last component. Empty for the project folder.
    pub fn file_name(&self) -> &[u8] {
        match self.0.iter().rposition(|&b| b == b'/') {
            Some(i) => &self.0[i + 1..],
            None => &self.0,
        }
    }

    /// The components, in order.
    pub fn components(&self) -> impl Iterator<Item = &[u8]> {
        self.0.split(|&b| b == b'/').filter(|c| !c.is_empty())
    }

    /// Whether `prefix` is this path or one of its ancestors.
    pub fn starts_with(&self, prefix: &RawPath) -> bool {
        prefix.0.is_empty()
            || (self.0.starts_with(&prefix.0)
                && (self.0.len() == prefix.0.len() || self.0[prefix.0.len()] == b'/'))
    }
}

impl From<&str> for RawPath {
    fn from(s: &str) -> Self {
        Self(s.as_bytes().to_vec())
    }
}

impl From<String> for RawPath {
    fn from(s: String) -> Self {
        Self(s.into_bytes())
    }
}

impl From<&FilePath> for RawPath {
    fn from(p: &FilePath) -> Self {
        Self::from(p.as_str())
    }
}

impl From<&LogName> for RawPath {
    fn from(l: &LogName) -> Self {
        Self::from(l.as_str())
    }
}

impl fmt::Debug for RawPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RawPath({:?})", String::from_utf8_lossy(&self.0))
    }
}

impl fmt::Display for RawPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str(".")
        } else {
            f.write_str(&String::from_utf8_lossy(&self.0))
        }
    }
}

/// A file or folder's identity: device and inode on Unix, volume serial and
/// 128-bit file id on Windows.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Identity {
    /// The device or volume.
    pub volume: u64,
    /// The inode or file id.
    pub file: u128,
}

/// What a volume reports about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeInfo {
    /// The file system type's native name, for example `apfs`, `ext4` or
    /// `ntfs`.
    pub fs_type: String,
    /// Whether the volume is local rather than remote.
    pub local: bool,
    /// Whether the volume is on removable media.
    pub removable: bool,
    /// Whether the volume supports hard links.
    pub hard_links: bool,
    /// Whether drive-cache flushes are disabled, for example by `nobarrier`.
    pub flush_disabled: bool,
    /// Whether the file system is journaled. Only HFS+ can be unjournaled.
    pub journaled: bool,
}

impl VolumeInfo {
    /// A local, fixed, journaled volume of type `fs_type` with hard links
    /// and working flushes.
    pub fn local(fs_type: &str) -> Self {
        Self {
            fs_type: fs_type.to_owned(),
            local: true,
            removable: false,
            hard_links: true,
            flush_disabled: false,
            journaled: true,
        }
    }
}

/// Evidence that a folder is inside a cloud or sync folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncMarker {
    /// The folder's real path is under a provider's root.
    PathPrefix(String),
    /// The folder or an ancestor has this extended attribute.
    Xattr(String),
    /// The folder or an ancestor has these Windows file attributes, or a
    /// Cloud Files reparse tag.
    Attribute(u32),
    /// The folder or an ancestor contains this entry.
    Entry(String),
}

impl fmt::Display for SyncMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PathPrefix(p) => write!(f, "path under {p:?}"),
            Self::Xattr(x) => write!(f, "extended attribute {x:?}"),
            Self::Attribute(a) => write!(f, "file attributes {a:#x}"),
            Self::Entry(e) => write!(f, "marker entry {e:?}"),
        }
    }
}

/// Metadata of one file or folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    /// Size in bytes; 0 for folders.
    pub len: u64,
    /// Last modification time.
    pub modified: SystemTime,
    /// Whether it is a folder.
    pub is_dir: bool,
    /// Its identity.
    pub identity: Identity,
}

/// One entry of a folder listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The entry's name: a single component.
    pub name: RawPath,
    /// Its metadata.
    pub meta: Meta,
}

/// An open file. Reads and writes are positional; there is no cursor.
pub trait IoFile: Send {
    /// Reads up to `buf.len()` bytes at `offset`. Returns 0 at end of file.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    /// Writes all of `buf` at `offset`, extending the file if needed.
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;

    /// Truncates or extends the file to `len` bytes.
    fn set_len(&mut self, len: u64) -> io::Result<()>;

    /// Hands the file's data and size to the drive. This does not make them
    /// durable until a barrier follows. An error here poisons the store.
    fn fsync(&mut self) -> io::Result<()>;

    /// The file's current size in bytes.
    fn size(&mut self) -> io::Result<u64>;

    /// Fills `buf` from `offset`, failing with `UnexpectedEof` at end of
    /// file.
    fn read_exact_at(&mut self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            match self.read_at(offset, buf) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "file ended early",
                    ));
                }
                Ok(n) => {
                    buf = &mut std::mem::take(&mut buf)[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Reads `len` bytes at `offset`.
    fn read_range(&mut self, offset: u64, len: u64) -> io::Result<Vec<u8>> {
        let n = usize::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "range too large"))?;
        let mut buf = vec![0u8; n];
        self.read_exact_at(offset, &mut buf)?;
        Ok(buf)
    }

    /// Reads the whole file.
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        let len = self.size()?;
        self.read_range(0, len)
    }
}

/// Storage for one project folder. Every mutation the store makes goes
/// through this trait.
///
/// Error conventions:
/// - A missing path is `NotFound`.
/// - `create_new` and `link` onto an existing name are `AlreadyExists`.
/// - `create_dir` on an existing folder is `AlreadyExists`.
pub trait Io: Send + 'static {
    /// An open file.
    type File: IoFile;
    /// The locked handle on the lock file. The lock is held until it is
    /// dropped.
    type Lock: IoFile;

    // ── Probes (read-only) ──

    /// The identity of the held handle on the project folder.
    fn root_identity_by_handle(&self) -> io::Result<Identity>;
    /// The identity found now at the project folder's path, if anything is
    /// there.
    fn root_identity_by_path(&self) -> io::Result<Option<Identity>>;
    /// The volume holding the project folder.
    fn volume(&self) -> io::Result<VolumeInfo>;
    /// Sync markers on the project folder and its ancestors. `extra` names
    /// more marker entries.
    fn sync_markers(&self, extra: &[String]) -> io::Result<Vec<SyncMarker>>;
    /// The current time.
    fn now(&self) -> SystemTime;
    /// The host name, for the lock record.
    fn host_name(&self) -> String;
    /// The process id, for the lock record.
    fn process_id(&self) -> u32;
    /// Metadata, or `None` if nothing is at `p`. Symbolic links are not
    /// followed.
    fn metadata(&self, p: &RawPath) -> io::Result<Option<Meta>>;
    /// The entries of the folder `dir`, without `.` and `..`, in no
    /// particular order.
    fn list(&self, dir: &RawPath) -> io::Result<Vec<Entry>>;
    /// Opens an existing file for reading.
    fn open_read(&self, p: &RawPath) -> io::Result<Self::File>;

    // ── Mutations ──

    /// Creates a new, empty file for reading and writing. Fails if the name
    /// exists.
    fn create_new(&self, p: &RawPath) -> io::Result<Self::File>;
    /// Opens an existing file for reading and writing, without truncating
    /// it.
    fn open_write(&self, p: &RawPath) -> io::Result<Self::File>;
    /// Creates a folder.
    fn create_dir(&self, p: &RawPath) -> io::Result<()>;
    /// Renames `from` to `to`, atomically replacing any file at `to`.
    fn rename(&self, from: &RawPath, to: &RawPath) -> io::Result<()>;
    /// Makes `new` a hard link to `existing`.
    fn link(&self, existing: &RawPath, new: &RawPath) -> io::Result<()>;
    /// Removes a file.
    fn remove_file(&self, p: &RawPath) -> io::Result<()>;
    /// Removes an empty folder.
    fn remove_dir(&self, p: &RawPath) -> io::Result<()>;
    /// Hands the folder's entries (creates, renames, links, removals) to
    /// the drive. An error here poisons the store.
    fn fsync_dir(&self, dir: &RawPath) -> io::Result<()>;
    /// Makes everything handed to the drive durable. An error here poisons
    /// the store.
    fn barrier(&self) -> io::Result<()>;
    /// Takes the exclusive writer lock on `p`, creating the file if needed.
    /// Returns `None` if another process holds it.
    fn try_lock(&self, p: &RawPath) -> io::Result<Option<Self::Lock>>;
    /// Copies a file from outside the project to `dst` by copy-on-write
    /// cloning, if the volume supports it. Returns `false` when cloning is
    /// not possible and nothing was written.
    fn clone_from_external(&self, _src: &Path, _dst: &RawPath) -> io::Result<bool> {
        Ok(false)
    }
}

/// Whether an error means "no such file or folder".
pub(crate) fn is_not_found(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

/// Reads a whole file.
pub(crate) fn read_file<I: Io>(io: &I, p: &RawPath) -> io::Result<Vec<u8>> {
    io.open_read(p)?.read_all()
}

/// Reads a whole file, or `None` if it does not exist.
pub(crate) fn read_file_opt<I: Io>(io: &I, p: &RawPath) -> io::Result<Option<Vec<u8>>> {
    match read_file(io, p) {
        Ok(b) => Ok(Some(b)),
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_path_navigation() {
        let p = RawPath::from("a/b/c.json");
        assert_eq!(p.file_name(), b"c.json");
        assert_eq!(p.parent(), Some(RawPath::from("a/b")));
        assert_eq!(RawPath::from("top").parent(), Some(RawPath::root()));
        assert_eq!(RawPath::root().parent(), None);
        assert_eq!(RawPath::root().join("x/y"), RawPath::from("x/y"));
        assert_eq!(RawPath::from("x").join(""), RawPath::from("x"));
        assert_eq!(p.components().count(), 3);
        assert_eq!(RawPath::root().components().count(), 0);
        assert!(p.starts_with(&RawPath::from("a/b")));
        assert!(!p.starts_with(&RawPath::from("a/bc")));
        assert!(p.starts_with(&RawPath::root()));
        assert_eq!(RawPath::root().to_string(), ".");
    }
}
