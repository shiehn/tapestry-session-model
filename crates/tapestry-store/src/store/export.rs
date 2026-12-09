//! Exporting a project into a fresh one: the way out of recovery mode.
//!
//! Export copies what it can salvage, in two commits on the target:
//!
//! 1. **Named files and blobs**, and every log created empty.
//! 2. **Log records,** with their sequence numbers kept.
//!
//! An item that cannot be read from the source is skipped and reported. An
//! error writing the target fails the export.

use std::io::{self, Read, Write};

use super::{Commit, Mode, Store};
use crate::error::{AppendError, CloseError, CommitError, ExportError, WriteError};
use crate::io::Io;
use crate::names::{BlobId, LogName, Seq};
use crate::options::OpenOptions;
use crate::report::{ExportReport, Problem};

/// The copy size for blobs.
const CHUNK: usize = 1 << 20;

fn write_err(e: WriteError) -> ExportError {
    match e {
        WriteError::Refused(r) => ExportError::Commit(Box::new(CommitError::Refused(r))),
        WriteError::Io(e) => ExportError::Io(e),
    }
}

fn commit_err(e: CommitError) -> ExportError {
    ExportError::Commit(Box::new(e))
}

impl<I: Io> Store<I> {
    /// Creates a new project in the folder `target` stands for, and copies
    /// into it everything this store can read.
    ///
    /// This works in every mode, including [`Mode::Recovery`].
    ///
    /// - **Named files** are copied after their size and SHA-256 check out,
    ///   at their path or in the journal.
    /// - **Blobs** are copied and checked against their names.
    /// - **Logs** keep their sequence numbers. Committed records are
    ///   committed in the target, and uncommitted records stay uncommitted.
    ///   In recovery mode every readable record is committed, because
    ///   nothing in the source verified.
    ///
    /// The target's lock is released when this returns. `opts` must be
    /// read-write options for the target.
    pub fn export_to<J: Io>(
        &self,
        target: J,
        opts: OpenOptions,
    ) -> Result<ExportReport, ExportError> {
        let mut out = Store::create(target, opts).map_err(|e| ExportError::Open(Box::new(e)))?;
        let mut report = ExportReport::default();

        let mut first = Commit::new();
        for (path, entry) in self.manifest.files() {
            match self.read_named(path, entry) {
                Ok(bytes) => {
                    first.write_file(path.clone(), bytes);
                    report.copied += 1;
                }
                Err(e) => report.skipped.push(Problem::File {
                    path: path.clone(),
                    reason: e.to_string(),
                }),
            }
        }
        let blobs: Vec<BlobId> = self.manifest.blobs().map(|(id, _)| id.clone()).collect();
        for id in blobs {
            match self.copy_blob(&id, &mut out)? {
                Ok(()) => {
                    first.add_blob(id);
                    report.copied += 1;
                }
                Err(reason) => report.skipped.push(Problem::Blob { id, reason }),
            }
        }
        for log in self.logs.keys() {
            first.create_log(log.clone());
        }
        out.commit(first).map_err(commit_err)?;

        let mut ends = Commit::new();
        for log in self.logs.keys() {
            if let Some(through) = self.copy_log(log, &mut out, &mut report)? {
                ends.commit_log(log.clone(), through);
            }
        }
        out.commit(ends).map_err(commit_err)?;
        out.close().map_err(|e| match e {
            CloseError::Io(e) => ExportError::Io(e),
        })?;
        Ok(report)
    }

    /// Copies one blob into `out`.
    ///
    /// - The outer error is a failure writing the target.
    /// - The inner error is why the source could not be read.
    fn copy_blob<J: Io>(
        &self,
        id: &BlobId,
        out: &mut Store<J>,
    ) -> Result<Result<(), String>, ExportError> {
        let mut reader = match self.open_blob(id) {
            Ok(r) => r,
            Err(e) => return Ok(Err(e.to_string())),
        };
        let mut writer = out.blob_writer(&id.store, &id.ext).map_err(write_err)?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    writer.abort();
                    return Ok(Err(e.to_string()));
                }
            };
            writer.write_all(&buf[..n])?;
        }
        let got = writer.finish().map_err(write_err)?;
        if got != *id {
            return Ok(Err(format!("the bytes read hash to {}", got.hash)));
        }
        Ok(Ok(()))
    }

    /// Copies one log's records into `out`, keeping their sequence numbers.
    /// Returns the record the target should commit through, if any.
    fn copy_log<J: Io>(
        &self,
        log: &LogName,
        out: &mut Store<J>,
        report: &mut ExportReport,
    ) -> Result<Option<Seq>, ExportError> {
        let mut records = Vec::new();
        let mut intact = true;
        match self.committed(log) {
            Ok(iter) => {
                for r in iter {
                    match r {
                        Ok(rec) => records.push(rec),
                        Err(e) => {
                            intact = false;
                            report.skipped.push(Problem::Log {
                                log: log.clone(),
                                reason: e.to_string(),
                            });
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                intact = false;
                report.skipped.push(Problem::Log {
                    log: log.clone(),
                    reason: e.to_string(),
                });
            }
        }
        let committed_count = records.len();
        // After a broken committed record, the tail would not follow on.
        if intact {
            match self.uncommitted(log) {
                Ok(tail) => records.extend(tail),
                Err(e) => report.skipped.push(Problem::Log {
                    log: log.clone(),
                    reason: e.to_string(),
                }),
            }
        }
        report.copied += 1;
        let Some(first) = records.first() else {
            return Ok(None);
        };
        if let Some(st) = out.logs.get_mut(log) {
            st.next_seq = first.seq;
        }

        let mut last = None;
        for rec in &records {
            match out.append(log, &rec.payload) {
                Ok(seq) => last = Some(seq),
                Err(AppendError::Io(e)) => return Err(ExportError::Io(e)),
                Err(e) => {
                    report.skipped.push(Problem::Log {
                        log: log.clone(),
                        reason: e.to_string(),
                    });
                    break;
                }
            }
        }
        let desired = if self.mode == Mode::Recovery {
            records.last().map(|r| r.seq)
        } else {
            committed_count
                .checked_sub(1)
                .and_then(|i| records.get(i))
                .map(|r| r.seq)
        };
        Ok(desired.zip(last).map(|(d, l)| d.min(l)))
    }
}

#[cfg(test)]
mod tests {
    use crate::names::{BlobExt, BlobStore, FilePath, LogName, Seq};
    use crate::options::{AppInfo, OpenOptions};
    use crate::sim::SimIo;
    use crate::store::{Commit, Store};

    fn rw() -> OpenOptions {
        OpenOptions::read_write(AppInfo::new("test", "1.0"))
    }

    #[test]
    fn export_round_trip_keeps_numbers() {
        let io = SimIo::default();
        let mut s = Store::create(io, rw()).unwrap();
        let l = LogName::new("logs/edits.log").unwrap();
        let mut c = Commit::new();
        c.create_log(l.clone());
        s.commit(c).unwrap();
        for i in 1..=5u64 {
            s.append(&l, i.to_string().as_bytes()).unwrap();
        }
        let id = s
            .put_blob(
                &BlobStore::new("audio").unwrap(),
                &BlobExt::new("wav").unwrap(),
                b"wave",
            )
            .unwrap();
        let mut c = Commit::new();
        c.write_file(FilePath::new("session.json").unwrap(), b"{}\n".to_vec())
            .add_blob(id.clone())
            .commit_log(l.clone(), Seq(4))
            .compact_log(l.clone(), Seq(2));
        s.commit(c).unwrap();

        let target = SimIo::default();
        let r = s.export_to(target.clone(), rw()).unwrap();
        assert!(r.skipped.is_empty(), "{:?}", r.skipped);
        assert_eq!(r.copied, 3);

        let (t, _) = Store::open(target, rw()).unwrap();
        assert_eq!(
            t.read_file(&FilePath::new("session.json").unwrap())
                .unwrap(),
            b"{}\n"
        );
        assert_eq!(
            t.open_blob(&id).unwrap().read_to_end_verified().unwrap(),
            b"wave"
        );
        let seqs: Vec<u64> = t.committed(&l).unwrap().map(|r| r.unwrap().seq.0).collect();
        assert_eq!(seqs, vec![3, 4]);
        let tail: Vec<u64> = t.uncommitted(&l).unwrap().iter().map(|r| r.seq.0).collect();
        assert_eq!(tail, vec![5]);
    }
}
