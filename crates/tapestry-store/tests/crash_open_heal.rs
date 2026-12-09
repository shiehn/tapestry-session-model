//! Crash tests over opens that heal: restores from the journal, a fallback
//! to the previous manifest with regeneration, torn and broken log tails,
//! stray temporaries, and a crashed create. A crash during heal must leave
//! the same choice for the next open.

mod common;

use common::*;
use tapestry_store::sim::{CrashPolicy, SimIo, check_every_crash};
use tapestry_store::{HealAction, LogCut, ManifestChoice, Mode, OpenError, Seq, Store};

const LOG: &str = "logs/edits.log";

/// A project whose log holds records 1 to 4, committed through 2. Returns
/// the byte length of the committed prefix.
fn project_with_log() -> (SimIo, u64) {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.create_log(log.clone());
    });
    for i in 1..=4 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"S".to_vec())
            .commit_log(log.clone(), Seq(2));
    });
    let end = s.manifest().log(&log).unwrap().bytes;
    s.close().unwrap();
    (io, end)
}

#[test]
fn heal_that_restores_from_the_journal() {
    let io = SimIo::default();
    let mut s = create(&io);
    commit(&mut s, |c| {
        c.write_file(fp("clips/a.json"), b"A".to_vec())
            .write_file(fp("session.json"), b"S".to_vec());
    });
    s.close().unwrap();
    assert!(io.raw_remove("clips/a.json"));

    let checked = crash_check(&io, CrashPolicy::default(), &reopen);
    assert_eq!(checked.old, checked.new);
    assert_eq!(checked.new.files["clips/a.json"], b"A");

    let (_s, r) = Store::open(io.fork(), rw()).unwrap();
    assert!(
        r.healed
            .contains(&HealAction::RestoredFromJournal("clips/a.json".to_owned()))
    );
    assert_eq!(r.barriers, 2);
}

#[test]
fn heal_after_falling_back_regenerates_the_manifest() {
    let io = SimIo::default();
    let mut s = create(&io);
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"v1".to_vec());
    });
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"v2".to_vec());
    });
    s.close().unwrap();
    assert!(io.raw_corrupt(".tapestry/manifest.json", 3));

    let checked = crash_check(&io, CrashPolicy::default(), &reopen);
    assert_eq!(checked.old, checked.new);
    assert_eq!(checked.new.files["session.json"], b"v1");

    let (s, r) = Store::open(io.fork(), rw()).unwrap();
    assert_eq!(r.used, Some(ManifestChoice::Previous));
    assert!(
        r.healed
            .iter()
            .any(|a| matches!(a, HealAction::Regenerated { .. }))
    );
    assert!(
        s.generation() > 3,
        "generation 3 was the unreadable manifest"
    );
}

#[test]
fn a_torn_tail_is_cut() {
    let (io, _) = project_with_log();
    let torn = b"5 0123abcd half a rec";
    let mut bytes = io.raw_read(LOG).unwrap();
    bytes.extend_from_slice(torn);
    io.raw_write(LOG, &bytes);
    let log = ln(LOG);
    let check = |s: &Store<SimIo>| -> Result<(), String> {
        let seqs = uncommitted_seqs(s, &log)?;
        if seqs == [3, 4] {
            Ok(())
        } else {
            Err(format!("uncommitted records {seqs:?}"))
        }
    };

    let checked = crash_check_with(&io, CrashPolicy::default(), &reopen, &no_raw_check, &check);
    assert_eq!(checked.old, checked.new);

    let (_s, r) = Store::open(io.fork(), rw()).unwrap();
    assert!(matches!(
        r.log_cuts.as_slice(),
        [LogCut::Torn { bytes, .. }] if *bytes == torn.len() as u64
    ));
    assert_eq!(r.barriers, 1);
}

#[test]
fn a_broken_tail_is_saved_before_it_is_cut() {
    let (io, end) = project_with_log();
    let bytes = io.raw_read(LOG).unwrap();
    let start = usize::try_from(end).unwrap();
    let nl = start + bytes[start..].iter().position(|&b| b == b'\n').unwrap();
    // The last payload byte of record 3: '3' becomes '2', so its CRC fails.
    assert!(io.raw_corrupt(LOG, (nl - 1) as u64));
    let tail = io.raw_read(LOG).unwrap()[start..].to_vec();
    let log = ln(LOG);

    let raw = |state: &SimIo| -> Result<(), String> {
        if tail_preserved(state, LOG, &tail) {
            Ok(())
        } else {
            Err("the broken tail is neither in the log nor in trash".to_owned())
        }
    };
    let check = |s: &Store<SimIo>| -> Result<(), String> {
        let seqs = uncommitted_seqs(s, &log)?;
        if seqs.is_empty() {
            Ok(())
        } else {
            Err(format!("uncommitted records {seqs:?} after a broken line"))
        }
    };
    let checked = crash_check_with(&io, CrashPolicy::default(), &reopen, &raw, &check);
    assert_eq!(checked.old, checked.new);

    let (s, r) = Store::open(io.fork(), rw()).unwrap();
    assert!(matches!(
        r.log_cuts.as_slice(),
        [LogCut::Broken {
            at: Seq(3),
            lost_committed: None,
            ..
        }]
    ));
    let entries = s.trash().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.kind == "log-tail" && e.from_seq == Some(Seq(3)))
    );
}

#[test]
fn a_stray_temporary_with_a_high_generation_is_never_reused() {
    let io = SimIo::default();
    let mut s = create(&io);
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"S".to_vec());
    });
    s.close().unwrap();
    io.raw_write(
        ".tapestry/.manifest.json.~tps.99.00000000000000ff",
        b"partial",
    );
    let check = |s: &Store<SimIo>| -> Result<(), String> {
        if s.generation() > 99 {
            Ok(())
        } else {
            Err(format!("generation {} is not above 99", s.generation()))
        }
    };

    let checked = crash_check_with(&io, CrashPolicy::default(), &reopen, &no_raw_check, &check);
    assert_eq!(checked.old, checked.new);

    let (_s, r) = Store::open(io.fork(), rw()).unwrap();
    assert_eq!(r.stray_temps_removed, 1);
    assert!(
        r.healed
            .iter()
            .any(|a| matches!(a, HealAction::Regenerated { to: 100, .. }))
    );
}

#[test]
fn a_crashed_create_leaves_no_project_or_an_empty_one() {
    let base = SimIo::default();
    let report = check_every_crash(
        &base,
        CrashPolicy::default(),
        |io: &SimIo| drop(create(io)),
        |_cut, state| {
            let mut store = match Store::open(state.clone(), rw()) {
                Ok((s, _)) => {
                    if s.mode() != Mode::ReadWrite || s.manifest().files().count() != 0 {
                        return Err(format!("unexpected project: {s:?}"));
                    }
                    s
                }
                Err(OpenError::NotAProject) => {
                    Store::create(state.clone(), rw()).map_err(|e| format!("create again: {e}"))?
                }
                Err(e) => return Err(format!("open: {e}")),
            };
            let mut c = store.begin();
            c.write_file(fp("session.json"), b"S".to_vec());
            store
                .commit(c)
                .map(|_| ())
                .map_err(|e| format!("commit: {e}"))
        },
    );
    report.assert_ok();
    assert!(report.states > 0);
}

/// A journal entry can survive a power cut without its data. The next commit
/// that journals the same version must replace it, never trust it.
#[test]
fn a_journal_entry_whose_data_was_lost_is_replaced() {
    let io = SimIo::default();
    let mut s = create(&io);
    commit(&mut s, |c| {
        c.write_file(fp("clips/a.json"), b"OLD".to_vec());
    });
    s.close().unwrap();

    // The entry the manifest names for "OLD" now holds other bytes, on its own inode.
    let entry = format!(
        ".tapestry/journal/f/{}",
        tapestry_store::Sha256::of(b"OLD").to_hex()
    );
    assert!(
        io.raw_remove(&entry),
        "the entry for the outgoing version exists"
    );
    io.raw_write(&entry, b"XYZ");

    let mut s = open(&io);
    commit(&mut s, |c| {
        c.write_file(fp("clips/a.json"), b"NEW".to_vec());
    });
    assert_eq!(
        io.raw_read(&entry).as_deref(),
        Some(&b"OLD"[..]),
        "the outgoing version is journaled with its real bytes"
    );
    s.close().unwrap();
    assert_eq!(io.raw_read("clips/a.json").as_deref(), Some(&b"NEW"[..]));
}
