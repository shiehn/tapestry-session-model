//! The uncommitted tail. Appends are written without an `fsync` per line.
//! A commit's prefix ends exactly at the sequence number the app gives.
//! Lines after it come back through `uncommitted(log)` so the app can
//! replay them. A power cut during appends keeps the committed prefix and a
//! prefix of the tail.

mod common;

use common::*;
use tapestry_store::sim::{CrashPolicy, SimIo, check_every_crash};
use tapestry_store::{AppendError, LogOpError, Mode, Refusal, Seq, Store};

const LOG: &str = "logs/edits.log";

/// A project with an empty log.
fn with_log() -> SimIo {
    let io = SimIo::default();
    let mut s = create(&io);
    commit(&mut s, |c| {
        c.create_log(ln(LOG));
    });
    s.close().unwrap();
    io
}

fn recs(range: std::ops::RangeInclusive<u64>) -> Vec<Rec> {
    range.map(|i| (i, format!("rec{i}").into_bytes())).collect()
}

#[test]
fn appends_without_a_commit_come_back_as_the_uncommitted_tail() {
    let io = with_log();
    let log = ln(LOG);
    let mut s = open(&io);
    for i in 1..=5 {
        assert_eq!(
            s.append(&log, format!("rec{i}").as_bytes()).unwrap(),
            Seq(i)
        );
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(2));
    });
    assert_eq!(s.append(&log, b"rec6").unwrap(), Seq(6));
    assert_eq!(s.last_committed(&log), Some(Seq(2)));
    assert_eq!(s.last_appended(&log), Some(Seq(6)));
    drop(s); // the app goes away without committing again

    let s = open(&io);
    assert_eq!(s.last_committed(&log), Some(Seq(2)));
    assert_eq!(s.last_appended(&log), Some(Seq(6)));
    assert_eq!(committed_records(&s, &log).unwrap(), recs(1..=2));
    assert_eq!(uncommitted_records(&s, &log).unwrap(), recs(3..=6));
}

#[test]
fn the_app_replays_the_tail_and_then_commits_it() {
    let io = with_log();
    let log = ln(LOG);
    let mut s = open(&io);
    for i in 1..=4 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    s.close().unwrap();

    let mut s = open(&io);
    let tail = s.uncommitted(&log).unwrap();
    assert_eq!(tail.len(), 4);
    let last = tail.last().map(|r| r.seq).unwrap();
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"replayed".to_vec())
            .commit_log(log.clone(), last);
    });
    s.close().unwrap();

    let s = open(&io);
    assert!(s.uncommitted(&log).unwrap().is_empty());
    assert_eq!(committed_records(&s, &log).unwrap(), recs(1..=4));
}

#[test]
fn payload_rules() {
    let io = with_log();
    let log = ln(LOG);
    let mut s = open(&io);
    assert_eq!(s.append(&log, b"\0\xff\r\x7f").unwrap(), Seq(1));
    assert_eq!(s.append(&log, b"").unwrap(), Seq(2));

    let before = io.raw_read(LOG);
    assert!(matches!(
        s.append(&log, b"a\nb"),
        Err(AppendError::PayloadHasNewline)
    ));
    assert!(matches!(
        s.append(&ln("logs/none.log"), b"x"),
        Err(AppendError::Refused(Refusal::UnknownLog(_)))
    ));
    assert_eq!(io.raw_read(LOG), before, "a refused append wrote");
    assert_eq!(s.last_appended(&log), Some(Seq(2)));
    s.close().unwrap();

    let s = open(&io);
    assert_eq!(
        uncommitted_records(&s, &log).unwrap(),
        vec![(1, b"\0\xff\r\x7f".to_vec()), (2, Vec::new())]
    );
}

#[test]
fn set_aside_checks_its_range() {
    let io = with_log();
    let log = ln(LOG);
    let mut s = open(&io);
    for i in 1..=6 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(2));
    });
    let before = io.raw_read(LOG);
    assert!(matches!(
        s.set_aside(&log, Seq(2)),
        Err(LogOpError::WithinCommitted { committed: Seq(2) })
    ));
    assert!(matches!(
        s.set_aside(&log, Seq(9)),
        Err(LogOpError::NoSuchRecord {
            from: Seq(9),
            last: Some(Seq(6))
        })
    ));
    assert_eq!(io.raw_read(LOG), before);

    let id = s.set_aside(&log, Seq(3)).unwrap();
    assert_eq!(s.last_appended(&log), Some(Seq(2)));
    assert!(s.uncommitted(&log).unwrap().is_empty());
    let entry = s
        .trash()
        .unwrap()
        .into_iter()
        .find(|e| e.id == id)
        .expect("the set-aside is in trash");
    assert_eq!(entry.kind, "log-tail");
    assert_eq!(entry.from_seq, Some(Seq(3)));
}

#[test]
fn a_power_cut_during_appends_keeps_the_prefix_and_a_prefix_of_the_tail() {
    let base = with_log();
    let log = ln(LOG);
    {
        let mut s = open(&base);
        for i in 1..=2 {
            s.append(&log, format!("rec{i}").as_bytes()).unwrap();
        }
        commit(&mut s, |c| {
            c.commit_log(log.clone(), Seq(2));
        });
    }
    let payloads: Vec<Vec<u8>> = (3..=5)
        .map(|i| format!("record number {i}").into_bytes())
        .collect();

    let report = check_every_crash(
        &base,
        CrashPolicy::default(),
        |io: &SimIo| {
            let mut s = open(io);
            io.settle();
            for p in &payloads {
                s.append(&log, p).unwrap();
            }
        },
        |_cut, state| {
            let (mut s, _) = Store::open(state.clone(), rw()).map_err(|e| format!("open: {e}"))?;
            if s.mode() != Mode::ReadWrite {
                return Err(format!("opened in {:?} mode", s.mode()));
            }
            let committed = committed_records(&s, &log)?;
            if committed != recs(1..=2) {
                return Err(format!("committed records changed: {committed:?}"));
            }
            let tail = uncommitted_records(&s, &log)?;
            for (i, (seq, payload)) in tail.iter().enumerate() {
                let want = 3 + i as u64;
                if *seq != want || payloads.get(i) != Some(payload) {
                    return Err(format!("tail record {i} is ({seq}, {payload:?})"));
                }
            }
            let next = 3 + tail.len() as u64;
            let got = s
                .append(&log, b"after")
                .map_err(|e| format!("append: {e}"))?;
            if got != Seq(next) {
                return Err(format!("next append got {got}, expected {next}"));
            }
            Ok(())
        },
    );
    report.assert_ok();
    assert!(report.states > 0);
}

#[test]
fn a_read_only_open_reports_the_tail_without_cutting_a_torn_line() {
    let io = with_log();
    let log = ln(LOG);
    let mut s = open(&io);
    for i in 1..=3 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(1));
    });
    s.close().unwrap();
    let mut bytes = io.raw_read(LOG).unwrap();
    bytes.extend_from_slice(b"4 00000000 torn");
    io.raw_write(LOG, &bytes);

    let (s, _) = Store::open(io.clone(), ro()).unwrap();
    assert_eq!(s.mode(), Mode::ReadOnly);
    assert_eq!(uncommitted_seqs(&s, &log).unwrap(), vec![2, 3]);
    drop(s);
    assert_eq!(io.raw_read(LOG), Some(bytes), "a read-only open never cuts");
}
