//! Healing at open.
//!
//! `open` builds a [`HealPlan`]; `heal` carries it out with the barrier
//! budget documented on `HealPlan`:
//!
//! - **An empty plan** writes nothing.
//! - **Torn cuts and stray temporaries only** cost one barrier, or none
//!   when nothing is torn.
//! - **Restores from the journal, or a regenerated manifest,** cost two
//!   barriers.
//!
//! # Restores
//!
//! A restore hard-links the journal entry to a fresh temporary beside its
//! path and renames it into place. A temporary name already in
//! use, for example one left by the crashed commit being healed, is
//! skipped; strays are removed only at the end.
//!
//! Journal entries are never modified, with one exception: a restored log
//! that also has a torn tail is truncated through its temporary, which
//! shares the journal entry's inode. Only bytes after the committed prefix
//! are cut, so the entry still holds the prefix its name records.
//!
//! # Generations
//!
//! A regenerated manifest gets a generation above every one named in the
//! folder, and it is durable before any stray is removed. Temporaries of a
//! heal that does not regenerate carry the manifest's own generation, so
//! a crashed heal never leaves a generation behind.
//!
//! # Repeating a heal
//!
//! A crash during heal leaves the same choice for the next open:
//! - every object the chosen manifest names is still at its path or in the
//!   journal;
//! - `manifest.json` is the chosen content or still fails to verify;
//! - `manifest.prev.json` is never relinked.
//!
//! So heal can always run again.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use super::{HealPlan, JournalCheck, Store};
use crate::error::{Failure, FailureOutcome, Stage};
use crate::hash::Sha256;
use crate::io::{Io, IoFile, RawPath};
use crate::layout::{self, raw};
use crate::names::{LogName, META_DIR};
use crate::report::{HealAction, OpenReport};
use crate::trash::{Origin, TrashKind};

/// Turns an I/O error into a heal failure at `stage`.
fn at(stage: Stage, outcome: FailureOutcome) -> impl FnOnce(io::Error) -> Failure {
    move |cause| Failure {
        stage,
        outcome,
        cause,
    }
}

fn parent(p: &RawPath) -> RawPath {
    p.parent().unwrap_or_default()
}

impl<I: Io> Store<I> {
    /// Carries out a heal plan. See [`HealPlan`] for the rules and the
    /// barrier budget.
    ///
    /// On failure, the temporaries this heal made are removed on a
    /// best-effort basis. Only those: a stray is never touched before the
    /// barriers. The folder still opens as the same version, and the next
    /// open heals again.
    pub(crate) fn heal(&mut self, plan: &HealPlan, report: &mut OpenReport) -> Result<(), Failure> {
        let structural = !plan.restore_files.is_empty()
            || !plan.restore_logs.is_empty()
            || plan.regenerate
            || plan.evidence.is_some();
        if structural {
            let mut temps = Vec::new();
            if let Err(f) = self.heal_full(plan, report, &mut temps) {
                for t in &temps {
                    let _ = self.io.remove_file(t);
                }
                return Err(f);
            }
        } else if !plan.torn.is_empty() {
            for (log, offset) in &plan.torn {
                self.cut_torn(&RawPath::from(log), *offset)
                    .map_err(at(Stage::Prepare, FailureOutcome::OldIntact))?;
            }
            self.barrier()
                .map_err(at(Stage::Barrier1, FailureOutcome::OldIntact))?;
        }
        self.remove_strays(&plan.stray_temps, report);
        Ok(())
    }

    /// The two-barrier heal.
    ///
    /// Each temporary it makes is pushed to `temps` once it exists.
    fn heal_full(
        &mut self,
        plan: &HealPlan,
        report: &mut OpenReport,
        temps: &mut Vec<RawPath>,
    ) -> Result<(), Failure> {
        use FailureOutcome::{OldIntact, OldIntactNeedsHeal, OldOrNew};

        let generation = if plan.regenerate {
            self.next_generation()
        } else {
            self.manifest.generation
        };
        let mut dirs: BTreeSet<RawPath> = BTreeSet::new();
        let mut renames: Vec<(RawPath, RawPath)> = Vec::new();

        if let Some(bytes) = &plan.evidence {
            let origin = Origin {
                at_ms: self.now_ms(),
                kind: TrashKind::Manifest,
                path: layout::MANIFEST.as_bytes().to_vec(),
                sha256: Sha256::of(bytes),
                size: bytes.len() as u64,
                log: None,
                from_seq: None,
            };
            let id = self
                .write_trash_entry(&origin, bytes)
                .map_err(at(Stage::Prepare, OldIntact))?;
            report.healed.push(HealAction::ManifestToTrash(id));
        }

        for (path, sha) in &plan.restore_files {
            let target = RawPath::from(path);
            let t = self
                .stage_link(
                    &layout::journal_file(sha),
                    &target,
                    generation,
                    &mut dirs,
                    temps,
                )
                .map_err(at(Stage::Prepare, OldIntact))?;
            renames.push((t, target));
            report
                .healed
                .push(HealAction::RestoredFromJournal(path.as_str().to_owned()));
        }

        let torn: BTreeMap<&LogName, u64> = plan.torn.iter().map(|(l, o)| (l, *o)).collect();
        let mut restored: BTreeSet<&LogName> = BTreeSet::new();
        for (log, sha) in &plan.restore_logs {
            let target = RawPath::from(log);
            let t = self
                .stage_link(
                    &layout::journal_log(log, sha),
                    &target,
                    generation,
                    &mut dirs,
                    temps,
                )
                .map_err(at(Stage::Prepare, OldIntact))?;
            if let Some(&offset) = torn.get(log) {
                self.cut_torn(&t, offset)
                    .map_err(at(Stage::Prepare, OldIntact))?;
            }
            renames.push((t, target));
            restored.insert(log);
            report
                .healed
                .push(HealAction::RestoredFromJournal(log.as_str().to_owned()));
        }
        for (log, offset) in &plan.torn {
            if !restored.contains(log) {
                self.cut_torn(&RawPath::from(log), *offset)
                    .map_err(at(Stage::Prepare, OldIntact))?;
            }
        }

        let mut new_manifest = None;
        if plan.regenerate {
            let next = self.manifest.successor(generation);
            let target = raw(layout::MANIFEST);
            let bytes = next.to_bytes();
            let t = self
                .write_temp(&target, generation, &bytes, temps)
                .map_err(at(Stage::Prepare, OldIntact))?;
            self.link_journal(
                &t,
                &layout::journal_manifest(generation),
                JournalCheck::Name,
            )
            .map_err(at(Stage::Prepare, OldIntact))?;
            dirs.insert(raw(META_DIR));
            dirs.insert(raw(layout::JOURNAL_MANIFESTS));
            report.healed.push(HealAction::Regenerated {
                from: self.manifest.generation,
                to: generation,
            });
            new_manifest = Some((t, next));
        }

        for d in &dirs {
            self.fsync_dir(d).map_err(at(Stage::Prepare, OldIntact))?;
        }
        self.barrier().map_err(at(Stage::Barrier1, OldIntact))?;

        for (t, target) in &renames {
            self.rename_retry(t, target)
                .map_err(at(Stage::Publish, OldIntactNeedsHeal))?;
        }
        let after = match new_manifest {
            Some((t, next)) => {
                self.rename_retry(&t, &raw(layout::MANIFEST))
                    .map_err(at(Stage::Publish, OldIntactNeedsHeal))?;
                self.manifest = next;
                OldOrNew
            }
            None => OldIntactNeedsHeal,
        };
        for d in &dirs {
            self.fsync_dir(d).map_err(at(Stage::Publish, after))?;
        }
        self.barrier().map_err(at(Stage::Barrier2, after))?;
        Ok(())
    }

    /// Links a journal entry to a fresh temporary beside `target`, creating
    /// the folders above it. The folders whose entries change are added to
    /// `dirs`, and the temporary to `temps`.
    fn stage_link(
        &mut self,
        journal: &RawPath,
        target: &RawPath,
        generation: u64,
        dirs: &mut BTreeSet<RawPath>,
        temps: &mut Vec<RawPath>,
    ) -> io::Result<RawPath> {
        dirs.extend(self.ensure_parent_dirs(target)?);
        dirs.insert(parent(target));
        self.link_temp(journal, target, generation, temps)
    }

    /// Cuts a log file at `offset` and `fsync`s it. No barrier.
    fn cut_torn(&mut self, path: &RawPath, offset: u64) -> io::Result<()> {
        let mut f = self.io.open_write(path)?;
        if f.size()? > offset {
            f.set_len(offset)?;
        }
        self.fsync_file(&mut f)
    }

    /// Removes stray temporaries. Best effort; each one removed is counted.
    fn remove_strays(&self, temps: &[RawPath], report: &mut OpenReport) {
        for t in temps {
            if self.io.remove_file(t).is_ok() {
                report.stray_temps_removed += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::io::IoFile as _;
    use crate::layout;
    use crate::names::{FilePath, LogName, Seq};
    use crate::options::{AppInfo, OpenOptions};
    use crate::report::{HealAction, LogCut, ManifestChoice};
    use crate::sim::SimIo;
    use crate::store::{Commit, Store};

    fn rw() -> OpenOptions {
        OpenOptions::read_write(AppInfo::new("test", "1.0"))
    }

    fn fp(s: &str) -> FilePath {
        FilePath::new(s).unwrap()
    }

    #[test]
    fn restores_a_named_file_from_the_journal() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let mut c = Commit::new();
        c.write_file(fp("clips/a.json"), b"A".to_vec());
        s.commit(c).unwrap();
        s.close().unwrap();

        io.raw_remove("clips/a.json");
        let (s, r) = Store::open(io.clone(), rw()).unwrap();
        assert_eq!(r.used, Some(ManifestChoice::Current));
        assert!(
            r.healed
                .contains(&HealAction::RestoredFromJournal("clips/a.json".into()))
        );
        assert_eq!(r.barriers, 2);
        assert_eq!(io.raw_read("clips/a.json"), Some(b"A".to_vec()));
        assert_eq!(s.generation(), 2, "a restore alone keeps the generation");
        drop(s);

        let (_s, r) = Store::open(io, rw()).unwrap();
        assert!(r.healed.is_empty());
        assert_eq!(r.barriers, 0);
    }

    #[test]
    fn cuts_a_torn_tail_with_one_barrier() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let l = LogName::new("logs/e.log").unwrap();
        let mut c = Commit::new();
        c.create_log(l.clone());
        s.commit(c).unwrap();
        s.append(&l, b"x").unwrap();
        s.append(&l, b"y").unwrap();
        let mut c = Commit::new();
        c.commit_log(l.clone(), Seq(2));
        s.commit(c).unwrap();
        s.close().unwrap();

        let mut bytes = io.raw_read(l.as_str()).unwrap();
        let full = bytes.len();
        bytes.extend_from_slice(b"3 0000");
        io.raw_write(l.as_str(), &bytes);

        let (mut s, r) = Store::open(io.clone(), rw()).unwrap();
        assert_eq!(
            r.log_cuts,
            vec![LogCut::Torn {
                log: l.clone(),
                bytes: 6
            }]
        );
        assert_eq!(r.barriers, 1);
        assert_eq!(io.raw_read(l.as_str()).map(|b| b.len()), Some(full));
        assert_eq!(s.append(&l, b"z").unwrap(), Seq(3));
    }

    #[test]
    fn falls_back_and_regenerates() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let mut c = Commit::new();
        c.write_file(fp("session.json"), b"v2".to_vec());
        s.commit(c).unwrap();
        s.close().unwrap();

        assert!(io.raw_corrupt(layout::MANIFEST, 3));
        let (s, r) = Store::open(io.clone(), rw()).unwrap();
        assert_eq!(r.used, Some(ManifestChoice::Previous));
        assert!(
            r.healed
                .contains(&HealAction::Regenerated { from: 1, to: 3 })
        );
        assert!(
            r.healed
                .iter()
                .any(|a| matches!(a, HealAction::ManifestToTrash(_)))
        );
        assert_eq!(r.barriers, 2);
        assert_eq!(s.generation(), 3);
        assert!(s.manifest().file(&fp("session.json")).is_none());
        drop(s);

        let (s, r) = Store::open(io.clone(), rw()).unwrap();
        assert_eq!(r.used, Some(ManifestChoice::Current));
        assert_eq!(s.generation(), 3);
        drop(s);

        let mut lock =
            crate::io::Io::open_read(&io, &crate::io::RawPath::from(layout::LOCK)).unwrap();
        assert_eq!(
            lock.size().unwrap(),
            0,
            "a clean close empties the lock record"
        );
    }
}
