//! Failures: an I/O error part-way through a commit.
//!
//! - A full disk at every space-using step leaves the old project. The
//!   store stays usable, and the same commit succeeds once there is room.
//!   The simulated disk stays full until the test frees space with
//!   `SimIo::clear_faults`, as a real disk stays full until something is
//!   deleted.
//! - An `fsync` or barrier error at any point poisons the store until it is
//!   reopened. The project opens as old, or as old or new once
//!   the manifest rename was issued (`OldOrNew`).
//! - A commit issues exactly two barriers.

mod common;

use common::*;
use tapestry_store::sim::{Fault, Op, SimIo};
use tapestry_store::{
    AppendError, BlobId, CommitError, CommitOutcome, Failure, FailureOutcome, Refusal, Seq, Sha256,
    Stage, Store, WriteError,
};

const LOG: &str = "logs/edits.log";
/// No commit here makes anywhere near this many operations.
const LIMIT: usize = 1_000;

/// `session.json`, `clips/c1.json`, and a log with records 1 to 4,
/// committed through 2.
fn base() -> SimIo {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.create_log(log.clone())
            .write_file(fp("session.json"), b"v1".to_vec())
            .write_file(fp("clips/c1.json"), b"c1".to_vec());
    });
    for i in 1..=4 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(2));
    });
    s.close().unwrap();
    io
}

/// A commit that uses every kind of change: a rewrite, a file in a new
/// folder, a removal, a log extension and a compaction.
fn the_commit(s: &mut Store<SimIo>) -> Result<CommitOutcome, CommitError> {
    let mut c = s.begin();
    c.write_file(fp("session.json"), b"v2".to_vec())
        .write_file(fp("clips/new/c2.json"), b"c2".to_vec())
        .remove_file(fp("clips/c1.json"))
        .commit_log(ln(LOG), Seq(4))
        .compact_log(ln(LOG), Seq(1));
    s.commit(c)
}

/// The base, its old and new versions, and every record it held before.
fn versions() -> (SimIo, Snapshot, Snapshot, Records) {
    let io = base();
    let (old, old_all) = read_only_view(&io);
    let after = io.fork();
    {
        let mut s = open(&after);
        the_commit(&mut s).expect("the commit without faults");
    }
    let (new, _) = read_only_view(&after);
    assert_ne!(old, new);
    (io, old, new, old_all)
}

/// Runs the commit on a fresh fork with `fault(n)` injected, for
/// n = 0, 1, 2, … until it succeeds because `n` is past every operation it
/// makes. Calls `on_failure` for each failure, and returns the first `n`
/// that succeeded.
fn every_fault(
    base: &SimIo,
    fault: impl Fn(usize) -> Fault,
    mut on_failure: impl FnMut(usize, &SimIo, Store<SimIo>, Failure),
) -> usize {
    for n in 0..LIMIT {
        let io = base.fork();
        let mut s = open(&io);
        io.settle();
        io.inject(fault(n));
        match the_commit(&mut s) {
            Ok(CommitOutcome::Committed { .. }) => return n,
            Ok(CommitOutcome::Unchanged) => panic!("fault {n}: the commit changed nothing"),
            Err(CommitError::Refused(r)) => panic!("fault {n}: refused instead of failed: {r}"),
            Err(CommitError::Failed(f)) => on_failure(n, &io, s, f),
        }
    }
    panic!("the commit still failed with fault index {LIMIT}");
}

/// Every record held before is still there, except those the version
/// reached dropped by its own compaction (`the_commit` drops through 1).
fn assert_records_kept(n: usize, old_all: &Records, all: &Records, reached_new: bool) {
    for (log, recs) in old_all {
        for r in recs {
            if reached_new && log.as_str() == LOG && r.0 <= 1 {
                continue;
            }
            assert!(
                all.get(log).is_some_and(|h| h.contains(r)),
                "fault {n}: log {log} lost record {}",
                r.0
            );
        }
    }
}

#[test]
fn a_full_disk_at_every_write_leaves_the_old_project() {
    let (base, old, new, old_all) = versions();
    let mut failures = 0usize;
    let past = every_fault(&base, Fault::NoSpaceAt, |n, io, mut s, f| {
        failures += 1;
        assert_ne!(
            f.outcome,
            FailureOutcome::OldOrNew,
            "fault {n}: ENOSPC only hits space-using steps, all before the manifest rename: {f}"
        );
        assert!(
            !s.is_poisoned(),
            "fault {n}: a full disk is not a flush failure"
        );

        let (snap, all) = read_only_view(io);
        assert_eq!(snap, old, "fault {n}: {f}");
        assert_records_kept(n, &old_all, &all, false);

        // Room again. The simulated disk stays full until space is freed,
        // so free it before retrying.
        io.clear_faults();
        if f.outcome == FailureOutcome::OldIntact {
            the_commit(&mut s)
                .unwrap_or_else(|e| panic!("fault {n}: retry on the same store: {e}"));
            drop(s);
        } else {
            drop(s);
            let mut s = open(io);
            the_commit(&mut s).unwrap_or_else(|e| panic!("fault {n}: retry after reopening: {e}"));
        }
        reopen(io);
        assert!(
            !io.raw_files().iter().any(|p| p.contains(".~tps.")),
            "fault {n}: temporaries survived a reopen"
        );
        let (snap, _) = read_only_view(io);
        assert_eq!(snap, new, "fault {n}: the retried commit");
    });
    assert!(past > 0, "the commit wrote nothing that could fail");
    assert_eq!(failures, past);
}

#[test]
fn an_fsync_error_at_every_point_poisons_the_store() {
    let (base, old, new, old_all) = versions();
    let mut saw_prepare = false;
    let mut saw_old_or_new = false;
    every_fault(&base, Fault::EioAtFsync, |n, io, mut s, f| {
        assert!(s.is_poisoned(), "fault {n}: an fsync error must poison");
        let mut c = s.begin();
        c.write_file(fp("x.json"), b"x".to_vec());
        assert!(matches!(
            s.commit(c),
            Err(CommitError::Refused(Refusal::Poisoned))
        ));
        assert!(matches!(
            s.put_blob(&audio(), &wav(), b"b"),
            Err(WriteError::Refused(Refusal::Poisoned))
        ));
        assert!(matches!(
            s.append(&ln(LOG), b"y"),
            Err(AppendError::Refused(Refusal::Poisoned))
        ));
        drop(s);

        let (snap, all) = read_only_view(io);
        match f.outcome {
            FailureOutcome::OldOrNew => {
                saw_old_or_new = true;
                assert!(
                    matches!(f.stage, Stage::Publish | Stage::Barrier2),
                    "fault {n}: {f}"
                );
                assert!(snap == old || snap == new, "fault {n}: {f}");
            }
            _ => {
                if f.stage == Stage::Prepare {
                    saw_prepare = true;
                    assert_eq!(f.outcome, FailureOutcome::OldIntact, "fault {n}");
                }
                assert_eq!(snap, old, "fault {n}: {f}");
            }
        }
        assert_records_kept(n, &old_all, &all, snap == new);

        // Reopening clears the poison.
        let mut s = open(io);
        assert!(!s.is_poisoned());
        commit(&mut s, |c| {
            c.write_file(fp("after.json"), b"ok".to_vec());
        });
    });
    assert!(saw_prepare, "no fsync failed before the first barrier");
    assert!(saw_old_or_new, "no fsync failed after the manifest rename");
}

#[test]
fn a_commit_issues_exactly_two_barriers_and_each_failure_is_reported_by_stage() {
    let (base, old, new, _) = versions();

    let counted = base.fork();
    let mut s = open(&counted);
    counted.settle();
    let mark = counted.mark();
    the_commit(&mut s).unwrap();
    let barriers = counted
        .trace_since(mark)
        .iter()
        .filter(|op| matches!(op, Op::Barrier))
        .count();
    assert_eq!(barriers, 2);
    drop(s);

    let mut seen = Vec::new();
    let past = every_fault(&base, Fault::EioAtBarrier, |n, io, s, f| {
        assert!(s.is_poisoned(), "fault {n}");
        drop(s);
        let (snap, _) = read_only_view(io);
        match f.outcome {
            FailureOutcome::OldIntact => assert_eq!(snap, old, "fault {n}"),
            FailureOutcome::OldOrNew => assert!(snap == old || snap == new, "fault {n}"),
            other => panic!("fault {n}: unexpected outcome {other:?}"),
        }
        seen.push((f.stage, f.outcome));
    });
    assert_eq!(past, 2);
    assert_eq!(
        seen,
        vec![
            (Stage::Barrier1, FailureOutcome::OldIntact),
            (Stage::Barrier2, FailureOutcome::OldOrNew),
        ]
    );
}

#[test]
fn a_full_disk_during_a_blob_write_leaves_no_blob() {
    let base = base();
    let bytes = b"a recording that does not fit";
    let id = BlobId::new(audio(), Sha256::of(bytes), wav());
    for n in 0..LIMIT {
        let io = base.fork();
        let mut s = open(&io);
        io.settle();
        let before = s.manifest().clone();
        io.inject(Fault::NoSpaceAt(n));
        match s.put_blob(&audio(), &wav(), bytes) {
            Ok(got) => {
                assert_eq!(got, id);
                assert!(n > 0, "a blob write uses space");
                return;
            }
            Err(WriteError::Io(_)) => {
                assert!(
                    !io.raw_exists(&id.path()),
                    "fault {n}: a partial blob is visible"
                );
                assert_eq!(s.manifest(), &before, "fault {n}");
                assert!(!s.is_poisoned(), "fault {n}");

                // Room again: free the simulated disk, then retry.
                io.clear_faults();
                assert_eq!(s.put_blob(&audio(), &wav(), bytes).unwrap(), id);
                assert_eq!(io.raw_read(&id.path()).as_deref(), Some(&bytes[..]));
            }
            Err(e) => panic!("fault {n}: {e}"),
        }
    }
    panic!("the blob write still failed with fault index {LIMIT}");
}
