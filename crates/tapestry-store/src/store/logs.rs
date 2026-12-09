//! Logs: appending, reading committed records and the uncommitted tail,
//! and setting a tail aside.
//!
//! Appends are written to the OS at once, with no `fsync`, so a record
//! survives a process crash but not a power cut. A commit `fsync`s every
//! log whose committed prefix grows.

use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::sync::atomic::Ordering;

use super::{LogState, Mode, Store};
use crate::error::{AppendError, LogOpError, ReadError, Refusal};
use crate::hash::{Hasher, Sha256};
use crate::io::{Io, IoFile, RawPath};
use crate::logfmt::{self, LineSpan};
use crate::manifest::LogPrefix;
use crate::names::{LogName, Seq, TrashId};
use crate::volume::check_identity;

/// One log record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// Its sequence number.
    pub seq: Seq,
    /// Its payload, without framing.
    pub payload: Vec<u8>,
}

/// The committed records of a log, oldest first.
///
/// The committed prefix is read and its SHA-256 checked when this is made.
/// A line that does not parse ends the iteration with an error.
pub struct LogRecords<'a, I: Io> {
    bytes: Vec<u8>,
    pos: usize,
    expect: Option<Seq>,
    done: bool,
    _store: PhantomData<&'a Store<I>>,
}

impl<I: Io> fmt::Debug for LogRecords<'_, I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogRecords")
            .field("bytes", &self.bytes.len())
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

impl<I: Io> Iterator for LogRecords<'_, I> {
    type Item = Result<Record, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.pos >= self.bytes.len() {
            return None;
        }
        let rest = &self.bytes[self.pos..];
        let Some(nl) = rest.iter().position(|&b| b == b'\n') else {
            self.done = true;
            return Some(Err(ReadError::Decode(
                "the committed prefix ends mid-line".to_owned(),
            )));
        };
        match logfmt::parse_line(&rest[..nl]) {
            Ok((seq, payload)) if self.expect.is_none_or(|e| e == seq) => {
                let record = Record {
                    seq,
                    payload: payload.to_vec(),
                };
                self.pos += nl + 1;
                self.expect = Some(seq.plus_one());
                Some(Ok(record))
            }
            Ok((seq, _)) => {
                self.done = true;
                Some(Err(ReadError::Decode(format!(
                    "expected record {:?}, found {seq}",
                    self.expect
                ))))
            }
            Err(e) => {
                self.done = true;
                Some(Err(ReadError::Decode(e.to_string())))
            }
        }
    }
}

impl<F> LogState<F> {
    /// The state of a log that has just been created: nothing committed,
    /// no file yet, and record 1 next.
    pub(crate) fn fresh(read_path: RawPath) -> Self {
        Self {
            handle: None,
            exists: false,
            dir_dirty: false,
            committed: LogPrefix::empty(),
            committed_hasher: Hasher::new(),
            tail: Vec::new(),
            tail_lines: Vec::new(),
            end: 0,
            next_seq: Seq(1),
            read_path,
        }
    }
}

/// The payload of a tail line, taken from the in-memory tail.
fn tail_payload<'a, F>(st: &'a LogState<F>, sp: &LineSpan) -> &'a [u8] {
    let base = st.committed.bytes;
    let a = usize::try_from(sp.payload_start.saturating_sub(base)).unwrap_or(usize::MAX);
    let b = usize::try_from(sp.end.saturating_sub(1).saturating_sub(base)).unwrap_or(usize::MAX);
    st.tail.get(a..b).unwrap_or(&[])
}

impl<I: Io> Store<I> {
    /// Every log in the manifest.
    pub fn log_names(&self) -> impl Iterator<Item = &LogName> {
        self.logs.keys()
    }

    /// Appends one record and returns its sequence number.
    ///
    /// The bytes are written to the OS at once, with no `fsync`. The
    /// record becomes durable when a commit's [`Commit::commit_log`]
    /// covers it.
    ///
    /// The log must already be in the manifest; see
    /// [`Commit::create_log`]. An append checks the mode, poisoning and
    /// the folder's identity, but not the volume or sync markers, which
    /// every commit checks.
    ///
    /// [`Commit::commit_log`]: crate::Commit::commit_log
    /// [`Commit::create_log`]: crate::Commit::create_log
    pub fn append(&mut self, log: &LogName, payload: &[u8]) -> Result<Seq, AppendError> {
        if payload.contains(&b'\n') {
            return Err(AppendError::PayloadHasNewline);
        }
        self.check_append()?;
        let path = RawPath::from(log);
        let Some(st) = self.logs.get(log) else {
            return Err(Refusal::UnknownLog(log.clone()).into());
        };
        let (exists, has_handle, end) = (st.exists, st.handle.is_some(), st.end);
        let opened = if !exists {
            self.ensure_parent_dirs(&path)?;
            Some((self.io.create_new(&path)?, true))
        } else if !has_handle {
            let mut f = self.io.open_write(&path)?;
            let size = f.size()?;
            if size < end {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the log file is shorter than its records",
                )
                .into());
            }
            if size > end {
                // Bytes left by an earlier failed append.
                f.set_len(end)?;
            }
            Some((f, false))
        } else {
            None
        };
        let Some(st) = self.logs.get_mut(log) else {
            return Err(Refusal::UnknownLog(log.clone()).into());
        };
        if let Some((f, created)) = opened {
            st.handle = Some(f);
            if created {
                st.exists = true;
                st.dir_dirty = true;
            }
        }
        let seq = st.next_seq;
        let line = logfmt::encode_line(seq, payload);
        let start = st.end;
        let Some(h) = st.handle.as_mut() else {
            return Err(io::Error::other("the log has no open handle").into());
        };
        if let Err(e) = h.write_all_at(start, &line) {
            let _ = h.set_len(start);
            return Err(e.into());
        }
        let len = line.len() as u64;
        st.tail_lines.push(LineSpan {
            seq,
            start,
            payload_start: start + (line.len() - 1 - payload.len()) as u64,
            end: start + len,
        });
        st.tail.extend_from_slice(&line);
        st.end = start + len;
        st.next_seq = seq.plus_one();
        Ok(seq)
    }

    /// The last sequence number in the log, committed or not.
    pub fn last_appended(&self, log: &LogName) -> Option<Seq> {
        self.logs.get(log).and_then(LogState::last_appended)
    }

    /// The last committed sequence number.
    pub fn last_committed(&self, log: &LogName) -> Option<Seq> {
        self.logs.get(log).and_then(|st| st.committed.last)
    }

    /// The committed records, oldest first.
    ///
    /// The committed prefix is read into memory and its SHA-256 checked.
    /// [`ReadError::Corrupt`] means it changed on disk since open.
    pub fn committed(&self, log: &LogName) -> Result<LogRecords<'_, I>, ReadError> {
        let st = self.logs.get(log).ok_or(ReadError::Missing)?;
        let bytes = if st.committed.bytes == 0 {
            Vec::new()
        } else {
            self.io
                .open_read(&st.read_path)?
                .read_range(0, st.committed.bytes)?
        };
        let found = Sha256::of(&bytes);
        if found != st.committed.sha256 {
            return Err(ReadError::Corrupt {
                expected: st.committed.sha256,
                found,
            });
        }
        Ok(LogRecords {
            bytes,
            pos: 0,
            expect: st.committed.first,
            done: false,
            _store: PhantomData,
        })
    }

    /// The records after the committed prefix, oldest first.
    ///
    /// After an open, these are records that were appended but not covered
    /// by the manifest in force. Replay them into the model loaded from the
    /// named files, or set them aside with [`Store::set_aside`].
    pub fn uncommitted(&self, log: &LogName) -> Result<Vec<Record>, ReadError> {
        let st = self.logs.get(log).ok_or(ReadError::Missing)?;
        Ok(st
            .tail_lines
            .iter()
            .map(|sp| Record {
                seq: sp.seq,
                payload: tail_payload(st, sp).to_vec(),
            })
            .collect())
    }

    /// Moves the uncommitted records from `from` onwards into trash, then
    /// cuts the log there.
    ///
    /// The steps are:
    /// 1. Copy the exact bytes into trash.
    /// 2. Barrier.
    /// 3. Truncate the log.
    /// 4. Barrier.
    ///
    /// So the cut never becomes durable without the saved copy. The next
    /// append gets sequence number `from` again.
    pub fn set_aside(&mut self, log: &LogName, from: Seq) -> Result<TrashId, LogOpError> {
        self.check_writable()?;
        let st = self
            .logs
            .get(log)
            .ok_or_else(|| Refusal::UnknownLog(log.clone()))?;
        if let Some(c) = st.committed.last
            && from <= c
        {
            return Err(LogOpError::WithinCommitted { committed: c });
        }
        let Some(span) = st.tail_lines.iter().find(|s| s.seq == from) else {
            return Err(LogOpError::NoSuchRecord {
                from,
                last: st.last_appended(),
            });
        };
        let offset = span.start;
        Ok(self.save_tail_and_cut(log, offset, from)?)
    }

    /// The cheap checks made before every append: mode, poisoning and the
    /// folder's identity.
    fn check_append(&self) -> Result<(), Refusal> {
        match self.mode {
            Mode::ReadOnly => return Err(Refusal::ReadOnly),
            Mode::Recovery => return Err(Refusal::Recovery),
            Mode::ReadWrite => {}
        }
        if self.poisoned {
            return Err(Refusal::Poisoned);
        }
        let found = self.io.root_identity_by_path().ok().flatten();
        let by_handle = self.io.root_identity_by_handle().ok();
        let ok = !self.moved.load(Ordering::Relaxed)
            && by_handle.is_some_and(|h| check_identity(self.identity, h, found).is_ok());
        if !ok {
            self.moved.store(true, Ordering::Relaxed);
            return Err(Refusal::FolderMoved {
                expected: self.identity,
                found,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CommitError;
    use crate::options::{AppInfo, OpenOptions};
    use crate::sim::{Op, SimIo};
    use crate::store::Commit;

    fn rw() -> OpenOptions {
        OpenOptions::read_write(AppInfo::new("test", "1.0"))
    }

    fn setup() -> (SimIo, Store<SimIo>, LogName) {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let l = LogName::new("logs/edits.log").unwrap();
        let mut c = Commit::new();
        c.create_log(l.clone());
        s.commit(c).unwrap();
        (io, s, l)
    }

    fn seqs(s: &Store<SimIo>, l: &LogName) -> Vec<u64> {
        s.committed(l).unwrap().map(|r| r.unwrap().seq.0).collect()
    }

    #[test]
    fn append_commit_reopen() {
        let (io, mut s, l) = setup();
        for i in 1..=3u64 {
            assert_eq!(s.append(&l, format!("e{i}").as_bytes()).unwrap(), Seq(i));
        }
        let mut c = Commit::new();
        c.commit_log(l.clone(), Seq(2));
        s.commit(c).unwrap();
        assert_eq!(s.last_committed(&l), Some(Seq(2)));
        assert_eq!(s.last_appended(&l), Some(Seq(3)));
        assert_eq!(
            s.uncommitted(&l).unwrap(),
            vec![Record {
                seq: Seq(3),
                payload: b"e3".to_vec()
            }]
        );
        drop(s);

        let (s, r) = Store::open(io, rw()).unwrap();
        assert!(r.log_cuts.is_empty());
        assert_eq!(seqs(&s, &l), vec![1, 2]);
        assert_eq!(s.uncommitted(&l).unwrap().len(), 1);
    }

    #[test]
    fn bad_appends_and_commit_points() {
        let (_io, mut s, l) = setup();
        assert!(matches!(
            s.append(&l, b"a\nb"),
            Err(AppendError::PayloadHasNewline)
        ));
        s.append(&l, b"x").unwrap();
        let mut c = Commit::new();
        c.commit_log(l.clone(), Seq(5));
        assert!(matches!(
            s.commit(c),
            Err(CommitError::Refused(Refusal::LogSeq { .. }))
        ));
        let other = LogName::new("other.log").unwrap();
        assert!(matches!(
            s.append(&other, b"x"),
            Err(AppendError::Refused(Refusal::UnknownLog(_)))
        ));
    }

    #[test]
    fn set_aside_saves_then_cuts_and_reuses_numbers() {
        let (io, mut s, l) = setup();
        for _ in 0..3 {
            s.append(&l, b"x").unwrap();
        }
        let mut c = Commit::new();
        c.commit_log(l.clone(), Seq(1));
        s.commit(c).unwrap();
        assert!(matches!(
            s.set_aside(&l, Seq(1)),
            Err(LogOpError::WithinCommitted { committed: Seq(1) })
        ));
        assert!(matches!(
            s.set_aside(&l, Seq(9)),
            Err(LogOpError::NoSuchRecord { .. })
        ));
        let m = io.mark();
        let id = s.set_aside(&l, Seq(2)).unwrap();
        let ops = io.trace_since(m);
        assert_eq!(ops.iter().filter(|o| matches!(o, Op::Barrier)).count(), 2);
        assert!(s.uncommitted(&l).unwrap().is_empty());
        assert_eq!(s.append(&l, b"y").unwrap(), Seq(2));
        let saved = io.raw_read(&format!(".tapestry/trash/{id}/item")).unwrap();
        assert_eq!(saved.iter().filter(|&&b| b == b'\n').count(), 2);
    }

    #[test]
    fn compaction_keeps_tail_and_numbering() {
        let (io, mut s, l) = setup();
        for i in 1..=5u64 {
            s.append(&l, i.to_string().as_bytes()).unwrap();
        }
        let mut c = Commit::new();
        c.commit_log(l.clone(), Seq(4))
            .compact_log(l.clone(), Seq(2));
        s.commit(c).unwrap();
        let p = *s.manifest().log(&l).unwrap();
        assert_eq!((p.first, p.last), (Some(Seq(3)), Some(Seq(4))));
        assert_eq!(seqs(&s, &l), vec![3, 4]);
        assert_eq!(s.uncommitted(&l).unwrap()[0].seq, Seq(5));
        assert_eq!(s.append(&l, b"6").unwrap(), Seq(6));
        let mut c = Commit::new();
        c.commit_log(l.clone(), Seq(6));
        s.commit(c).unwrap();
        drop(s);

        let (s, r) = Store::open(io, rw()).unwrap();
        assert!(r.healed.is_empty());
        assert_eq!(seqs(&s, &l), vec![3, 4, 5, 6]);
    }

    #[test]
    fn compaction_range_and_horizon() {
        let (_io, mut s, l) = setup();
        for _ in 0..4 {
            s.append(&l, b"x").unwrap();
        }
        let mut c = Commit::new();
        c.commit_log(l.clone(), Seq(4));
        s.commit(c).unwrap();
        let mut c = Commit::new();
        c.compact_log(l.clone(), Seq(4));
        assert!(matches!(
            s.commit(c),
            Err(CommitError::Refused(Refusal::Compaction { .. }))
        ));
        let mut c = Commit::new();
        c.apply_horizon(&s, 2);
        s.commit(c).unwrap();
        assert_eq!(seqs(&s, &l), vec![3, 4]);
    }

    #[test]
    fn remove_log() {
        let (io, mut s, l) = setup();
        s.append(&l, b"x").unwrap();
        assert!(io.raw_exists(l.as_str()));
        let mut c = Commit::new();
        c.remove_log(l.clone());
        s.commit(c).unwrap();
        assert!(!io.raw_exists(l.as_str()));
        assert!(s.manifest().log(&l).is_none());
        assert!(matches!(
            s.append(&l, b"x"),
            Err(AppendError::Refused(Refusal::UnknownLog(_)))
        ));
    }
}
