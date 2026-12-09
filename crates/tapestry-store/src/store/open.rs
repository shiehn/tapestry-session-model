//! Creating and opening a project.
//!
//! Opening runs these steps in order:
//!
//! 1. **Probe** the folder: its volume and sync markers.
//! 2. **Take the lock** (read-write only).
//! 3. **Choose a manifest:** the first one that verifies.
//! 4. **Load each log's state.**
//! 5. **Decide what to heal.**
//!
//! Healing is carried out by `heal`. Broken log lines found after the
//! committed prefix are then saved to trash and cut.
//!
//! # Generations
//!
//! The high-water mark is the highest generation named anywhere: either
//! manifest, any `journal/m` entry, any temporary. When it is above the
//! chosen manifest's generation, heal writes the manifest under a new
//! generation before removing any stray. So after every
//! read-write open, `manifest.json` records a generation at least as high
//! as every generation that ever existed in this folder.

use std::io;
#[cfg(all(feature = "real-io", any(unix, windows)))]
use std::path::Path;

use super::verify::{self, Loaded, Source, Verified};
use super::{HealPlan, JournalCheck, LogState, Mode, Store, unix_ms};
use crate::error::{OpenError, Refusal};
use crate::io::{Identity, Io, IoFile, RawPath, is_not_found, read_file_opt};
use crate::layout::{self, raw};
use crate::logfmt::ScanEnd;
use crate::manifest::{LogPrefix, Manifest};
use crate::names::{LogName, META_DIR, Seq};
use crate::options::OpenOptions;
use crate::report::{LockRecord, LogCut, ManifestChoice, OpenReport, RecoveryReport};
use crate::volume::{check_sync, check_volume};
use crate::{CRATE_VERSION, FORMAT_VERSION};

/// The manifest an open settled on, with what verification found.
type Choice = Option<(ManifestChoice, Verified)>;

/// Generations and temporaries found in the folder.
#[derive(Debug, Default)]
struct Generations {
    /// The highest generation named in `journal/m`.
    journal_high: u64,
    /// The highest generation named by a temporary.
    temp_high: u64,
    /// Every temporary, sorted.
    temps: Vec<RawPath>,
}

fn exists<I: Io>(io: &I, p: &str) -> io::Result<bool> {
    Ok(io.metadata(&raw(p))?.is_some())
}

/// Refuses a folder whose volume is not allowed or that is in a sync
/// folder.
fn probe_folder<I: Io>(io: &I, opts: &OpenOptions) -> Result<(), OpenError> {
    let volume = io.volume()?;
    check_volume(&volume, &opts.volume_policy)?;
    let markers = io.sync_markers(&opts.extra_sync_markers)?;
    check_sync(&markers)?;
    Ok(())
}

/// The lock holder's record, read through a separate handle. This is best
/// effort, and always `None` on Windows.
fn read_holder<I: Io>(io: &I) -> Option<Box<LockRecord>> {
    read_file_opt(io, &raw(layout::LOCK))
        .ok()
        .flatten()
        .and_then(|b| LockRecord::from_bytes(&b))
        .map(Box::new)
}

/// The record left by the last writer, read through the lock handle.
/// `None` when the file is empty (a clean close) or unparseable.
fn read_record<L: IoFile>(lock: &mut L) -> Option<LockRecord> {
    let bytes = lock.read_all().ok()?;
    if bytes.is_empty() {
        return None;
    }
    LockRecord::from_bytes(&bytes)
}

/// Writes this writer's record through the lock handle and `fsync`s it.
/// The lock file is not truth, so no barrier is spent on it.
fn write_record<I: Io>(io: &I, opts: &OpenOptions, lock: &mut I::Lock) -> io::Result<()> {
    let record = LockRecord {
        pid: io.process_id(),
        host: io.host_name(),
        app: opts.app.name.clone(),
        app_version: opts.app.version.clone(),
        crate_version: CRATE_VERSION.to_owned(),
        opened_at_ms: unix_ms(io.now()),
    };
    let bytes = record.to_bytes();
    lock.set_len(0)?;
    lock.write_all_at(0, &bytes)?;
    lock.fsync()
}

/// Finds the highest generation in `journal/m` and every temporary in the
/// folder.
///
/// The walk skips `.tapestry/journal`, `trash` and `cache`, and does not
/// follow symbolic links. No temporary is ever made in those folders.
fn scan_generations<I: Io>(io: &I) -> io::Result<Generations> {
    let mut g = Generations::default();
    match io.list(&raw(layout::JOURNAL_MANIFESTS)) {
        Ok(entries) => {
            for e in entries {
                if let Some(gen_) = e.name.to_str().and_then(layout::parse_journal_manifest) {
                    g.journal_high = g.journal_high.max(gen_);
                }
            }
        }
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    let skip: Vec<RawPath> = [layout::TRASH, layout::CACHE, layout::JOURNAL]
        .into_iter()
        .map(raw)
        .collect();
    let mut stack = vec![RawPath::root()];
    while let Some(dir) = stack.pop() {
        let entries = match io.list(&dir) {
            Ok(e) => e,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        for e in entries {
            let path = dir.join_bytes(e.name.as_bytes());
            if layout::is_temp(e.name.as_bytes()) {
                if !e.meta.is_dir {
                    if let Some(gen_) = layout::temp_generation(e.name.as_bytes()) {
                        g.temp_high = g.temp_high.max(gen_);
                    }
                    g.temps.push(path);
                }
            } else if e.meta.is_dir && !skip.contains(&path) {
                stack.push(path);
            }
        }
    }
    g.temps.sort();
    Ok(g)
}

/// Tries `manifest.json`, then `manifest.prev.json`.
fn choose<I: Io>(io: &I, current: &Loaded, previous: &Loaded) -> (Choice, RecoveryReport) {
    match verify::verify_loaded(io, current) {
        Ok(v) => (
            Some((ManifestChoice::Current, v)),
            RecoveryReport::default(),
        ),
        Err(cur) => match verify::verify_loaded(io, previous) {
            Ok(v) => (
                Some((ManifestChoice::Previous, v)),
                RecoveryReport {
                    current: cur,
                    previous: Vec::new(),
                },
            ),
            Err(prev) => (
                None,
                RecoveryReport {
                    current: cur,
                    previous: prev,
                },
            ),
        },
    }
}

impl<I: Io> Store<I> {
    /// Creates a new, empty project in the folder `io` stands for.
    ///
    /// The folder may hold other files, but not a project. The new
    /// project's manifest is made durable with two barriers before this
    /// returns. The store holds the writer lock.
    ///
    /// # Errors
    ///
    /// - [`OpenError::Refused`] for read-only options, a volume that is
    ///   not allowed, or a sync folder.
    /// - [`OpenError::AlreadyAProject`] if a project exists here.
    /// - [`OpenError::Locked`] if another writer holds the lock.
    ///
    /// A crashed or failed create leaves no project, and can simply be run
    /// again. Its generation starts above any it finds in the folder.
    pub fn create(io: I, opts: OpenOptions) -> Result<Self, OpenError> {
        if opts.is_read_only() {
            return Err(OpenError::Refused(Refusal::ReadOnly));
        }
        let identity = io.root_identity_by_handle()?;
        probe_folder(&io, &opts)?;
        let mut store = Store::assemble(io, opts, Mode::ReadWrite, Manifest::empty(0), identity);
        match store.io.create_dir(&raw(META_DIR)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let Some(mut lock) = store.io.try_lock(&raw(layout::LOCK))? else {
            return Err(OpenError::Locked {
                holder: read_holder(&store.io),
            });
        };
        if exists(&store.io, layout::MANIFEST)? || exists(&store.io, layout::PREV_MANIFEST)? {
            // The lock is released without touching its record, so a dead
            // writer's record survives for the next open to report.
            return Err(OpenError::AlreadyAProject);
        }
        write_record(&store.io, &store.opts, &mut lock)?;
        store.lock = Some(lock);
        store.ensure_skeleton()?;

        let gens = scan_generations(&store.io)?;
        let generation = gens.journal_high.max(gens.temp_high).saturating_add(1);
        store.manifest = Manifest::empty(generation);
        store.high_water = generation;

        let target = raw(layout::MANIFEST);
        let bytes = store.manifest.to_bytes();
        let mut temps = Vec::new();
        let temp = store.write_temp(&target, generation, &bytes, &mut temps)?;
        store.link_journal(
            &temp,
            &layout::journal_manifest(generation),
            JournalCheck::Name,
        )?;
        store.fsync_dir(&RawPath::root())?;
        for d in layout::SKELETON {
            store.fsync_dir(&raw(d))?;
        }
        store.barrier()?;
        store.io.rename(&temp, &target)?;
        store.fsync_dir(&raw(META_DIR))?;
        store.barrier()?;
        Ok(store)
    }

    /// Opens an existing project.
    ///
    /// # Choosing a manifest
    ///
    /// `manifest.json` is used if it verifies; otherwise
    /// `manifest.prev.json`. If neither verifies, the store opens in
    /// [`Mode::Recovery`], and [`OpenReport::recovery`] says why.
    ///
    /// # Read-write opens
    ///
    /// A read-write open takes the writer lock. If the last writer died
    /// holding it, its record is in [`OpenReport::previous_writer`]. The
    /// open then heals the folder:
    ///
    /// - It puts back anything that verified only in the journal.
    /// - It cuts torn log tails.
    /// - After falling back to the previous manifest, or when a crash left
    ///   a higher generation in a name, it rewrites the manifest under a
    ///   new generation.
    /// - It removes stray temporaries.
    /// - A broken log line after the committed prefix is saved to trash,
    ///   and the log is cut there; see [`LogCut::Broken`].
    ///
    /// [`OpenReport::barriers`] counts the barriers issued. A clean folder
    /// costs none.
    ///
    /// # Read-only opens
    ///
    /// A read-only open never writes and works on any volume. It reads
    /// from the journal where needed, reports torn tails without cutting
    /// them, and leaves broken tails out of its view.
    ///
    /// # Missing media
    ///
    /// Blobs that are missing or have the wrong size never cause recovery
    /// mode. They are listed in [`OpenReport::missing_media`].
    pub fn open(io: I, opts: OpenOptions) -> Result<(Self, OpenReport), OpenError> {
        let read_only = opts.is_read_only();
        let identity = io.root_identity_by_handle()?;
        if !read_only {
            probe_folder(&io, &opts)?;
        }
        if !exists(&io, layout::MANIFEST)? && !exists(&io, layout::PREV_MANIFEST)? {
            return Err(OpenError::NotAProject);
        }
        let mut report = OpenReport::default();
        let mut lock = None;
        if !read_only {
            let Some(mut l) = io.try_lock(&raw(layout::LOCK))? else {
                return Err(OpenError::Locked {
                    holder: read_holder(&io),
                });
            };
            report.previous_writer = read_record(&mut l);
            lock = Some(l);
        }

        let current = verify::load(&io, layout::MANIFEST);
        if let Some(found) = current.unsupported() {
            return Err(OpenError::UnsupportedFormat {
                found,
                supported: FORMAT_VERSION,
            });
        }
        let previous = verify::load(&io, layout::PREV_MANIFEST);
        let (chosen, problems) = choose(&io, &current, &previous);
        let Some((choice, verified)) = chosen else {
            // Recovery writes nothing: the lock is released without
            // touching its record.
            drop(lock);
            report.recovery = Some(problems);
            return Ok(Self::open_recovery(
                io, opts, identity, &current, &previous, report,
            ));
        };

        let Verified {
            manifest,
            files_in_journal,
            logs,
            missing_media,
        } = verified;
        let mode = if read_only {
            Mode::ReadOnly
        } else {
            Mode::ReadWrite
        };
        let mut store = Store::assemble(io, opts, mode, manifest, identity);
        store.previous = previous.manifest().cloned();
        let named_high = [current.manifest(), previous.manifest()]
            .into_iter()
            .flatten()
            .map(Manifest::generation)
            .max()
            .unwrap_or(0)
            .max(store.manifest.generation);
        store.high_water = named_high;

        let other = match choice {
            ManifestChoice::Current => None,
            ManifestChoice::Previous => current.manifest(),
        };
        let mut torn = Vec::new();
        let mut broken = Vec::new();
        let mut restore_logs = Vec::new();
        for (log, found) in logs {
            let Some(prefix) = store.manifest.log(&log).copied() else {
                continue;
            };
            let read_path = match found.source {
                Source::Journal if read_only => layout::journal_log(&log, &prefix.sha256),
                Source::Journal => {
                    restore_logs.push((log.clone(), prefix.sha256));
                    RawPath::from(&log)
                }
                Source::Path => RawPath::from(&log),
            };
            let expected = prefix.last.map_or(Seq(1), Seq::plus_one);
            let (state, end) = LogState::load(
                prefix,
                &found.bytes,
                found.exists,
                Some(expected),
                read_path,
            );
            match end {
                ScanEnd::Clean => {}
                ScanEnd::Torn { offset } => {
                    report.log_cuts.push(LogCut::Torn {
                        log: log.clone(),
                        bytes: (found.bytes.len() as u64).saturating_sub(offset),
                    });
                    torn.push((log.clone(), offset));
                }
                ScanEnd::Broken { offset, .. } => {
                    let at = state.next_seq;
                    let lost = other
                        .and_then(|m| m.log(&log))
                        .and_then(|p| p.last)
                        .filter(|&last| last >= at)
                        .map(|last| (at, last));
                    broken.push((log.clone(), offset, at, lost));
                }
            }
            store.logs.insert(log, state);
        }
        report.used = Some(choice);
        report.missing_media = missing_media;
        if read_only {
            return Ok((store, report));
        }

        if let Some(mut l) = lock {
            write_record(&store.io, &store.opts, &mut l)?;
            store.lock = Some(l);
        }
        let before = store.barriers;
        store.ensure_skeleton()?;
        let gens = scan_generations(&store.io)?;
        store.high_water = named_high.max(gens.journal_high).max(gens.temp_high);
        let plan = HealPlan {
            restore_files: files_in_journal,
            restore_logs,
            torn,
            // A generation is never reused: once heal is done, the manifest at `manifest.json`
            // records the highest generation named anywhere, so removing a
            // stray never removes the last record of a generation.
            regenerate: choice == ManifestChoice::Previous
                || store.high_water > store.manifest.generation,
            evidence: match choice {
                ManifestChoice::Previous => current.bytes().map(<[u8]>::to_vec),
                ManifestChoice::Current => None,
            },
            stray_temps: gens.temps,
        };
        store.heal(&plan, &mut report).map_err(OpenError::Heal)?;
        for (log, offset, at, lost_committed) in broken {
            let saved = store.save_tail_and_cut(&log, offset, at)?;
            report.log_cuts.push(LogCut::Broken {
                log,
                at,
                saved,
                lost_committed,
            });
        }
        report.barriers = u8::try_from(store.barriers - before).unwrap_or(u8::MAX);
        Ok((store, report))
    }

    /// Builds a recovery-mode store.
    ///
    /// The store's view is the current manifest if it parses, else the
    /// previous one, else an empty manifest. A log whose committed prefix
    /// does not verify is shown with nothing committed and every readable
    /// line as its tail.
    fn open_recovery(
        io: I,
        opts: OpenOptions,
        identity: Identity,
        current: &Loaded,
        previous: &Loaded,
        report: OpenReport,
    ) -> (Self, OpenReport) {
        let view = current
            .manifest()
            .or(previous.manifest())
            .cloned()
            .unwrap_or_else(|| Manifest::empty(0));
        let mut store = Store::assemble(io, opts, Mode::Recovery, view, identity);
        store.previous = previous.manifest().cloned();
        let logs: Vec<(LogName, LogPrefix)> = store
            .manifest
            .logs()
            .map(|(l, p)| (l.clone(), *p))
            .collect();
        for (log, prefix) in logs {
            let (found, ok) = verify::read_log_best_effort(&store.io, &log, &prefix);
            let read_path = match found.source {
                Source::Journal => layout::journal_log(&log, &prefix.sha256),
                Source::Path => RawPath::from(&log),
            };
            let (state, _) = if ok {
                let expected = prefix.last.map_or(Seq(1), Seq::plus_one);
                LogState::load(
                    prefix,
                    &found.bytes,
                    found.exists,
                    Some(expected),
                    read_path,
                )
            } else {
                LogState::load(
                    LogPrefix::empty(),
                    &found.bytes,
                    found.exists,
                    None,
                    read_path,
                )
            };
            store.logs.insert(log, state);
        }
        (store, report)
    }
}

#[cfg(all(feature = "real-io", any(unix, windows)))]
impl Store<crate::io::RealIo> {
    /// Creates a new project in the folder at `path`, creating the folder
    /// if needed. See [`Store::create`].
    pub fn create_at(path: &Path, opts: OpenOptions) -> Result<Self, OpenError> {
        let io = crate::io::RealIo::create_and_open(path, opts.access, &opts.volume_policy)?;
        Self::create(io, opts)
    }

    /// Opens the project in the folder at `path`. A missing folder is
    /// [`OpenError::NotAProject`]. See [`Store::open`].
    pub fn open_at(path: &Path, opts: OpenOptions) -> Result<(Self, OpenReport), OpenError> {
        let io = crate::io::RealIo::open(path, opts.access, &opts.volume_policy).map_err(|e| {
            if is_not_found(&e) {
                OpenError::NotAProject
            } else {
                OpenError::Io(e)
            }
        })?;
        Self::open(io, opts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::VolumeInfo;
    use crate::options::AppInfo;
    use crate::report::HealAction;
    use crate::sim::SimIo;

    fn rw() -> OpenOptions {
        OpenOptions::read_write(AppInfo::new("test", "1.0"))
    }

    fn ro() -> OpenOptions {
        OpenOptions::read_only(AppInfo::new("test", "1.0"))
    }

    #[test]
    fn create_then_open_clean() {
        let io = SimIo::default();
        let s = Store::create(io.clone(), rw()).unwrap();
        assert_eq!(s.generation(), 1);
        assert_eq!(s.mode(), Mode::ReadWrite);
        assert!(!io.raw_read(layout::LOCK).unwrap().is_empty());
        s.close().unwrap();
        assert_eq!(io.raw_read(layout::LOCK), Some(Vec::new()));

        let (s, r) = Store::open(io.clone(), rw()).unwrap();
        assert_eq!(r.used, Some(ManifestChoice::Current));
        assert!(r.previous_writer.is_none());
        assert!(r.healed.is_empty());
        assert_eq!(r.barriers, 0);
        assert_eq!(s.generation(), 1);
        assert!(io.is_locked(layout::LOCK));
        drop(s);
        assert!(!io.is_locked(layout::LOCK));
    }

    #[test]
    fn create_refuses_an_existing_project() {
        let io = SimIo::default();
        drop(Store::create(io.clone(), rw()).unwrap());
        assert!(matches!(
            Store::create(io.clone(), rw()),
            Err(OpenError::AlreadyAProject)
        ));
        assert!(matches!(
            Store::create(io, ro()),
            Err(OpenError::Refused(Refusal::ReadOnly))
        ));
    }

    #[test]
    fn empty_folder_is_not_a_project() {
        let io = SimIo::default();
        assert!(matches!(
            Store::open(io.clone(), rw()),
            Err(OpenError::NotAProject)
        ));
        assert!(matches!(Store::open(io, ro()), Err(OpenError::NotAProject)));
    }

    #[test]
    fn second_writer_is_locked_out_but_readers_are_not() {
        let io = SimIo::default();
        let _writer = Store::create(io.clone(), rw()).unwrap();
        let other = io.with_process_id(7);
        match Store::open(other.clone(), rw()) {
            Err(OpenError::Locked { holder: Some(h) }) => {
                assert_eq!(h.pid, 4242);
                assert_eq!(h.app, "test");
            }
            r => panic!("expected Locked, got {r:?}"),
        }
        let (reader, _) = Store::open(other, ro()).unwrap();
        assert_eq!(reader.mode(), Mode::ReadOnly);
    }

    #[test]
    fn dead_writer_is_reported() {
        let io = SimIo::default();
        let s = Store::create(io.clone(), rw()).unwrap();
        std::mem::forget(s);
        io.kill_process();
        let (_s, r) = Store::open(io.with_process_id(9), rw()).unwrap();
        let w = r.previous_writer.expect("the dead writer's record");
        assert_eq!(w.pid, 4242);
        assert_eq!(w.host, "sim-host");
    }

    #[test]
    fn unreadable_manifests_mean_recovery() {
        let io = SimIo::default();
        drop(Store::create(io.clone(), rw()).unwrap());
        io.raw_write(layout::MANIFEST, b"garbage");
        let (s, r) = Store::open(io.clone(), rw()).unwrap();
        assert_eq!(s.mode(), Mode::Recovery);
        assert_eq!(r.used, None);
        let rec = r.recovery.expect("recovery report");
        assert!(!rec.current.is_empty());
        assert_eq!(rec.previous, vec![crate::report::Problem::Missing]);
        assert_eq!(s.check_writable(), Err(Refusal::Recovery));
        assert!(!io.is_locked(layout::LOCK), "recovery holds no lock");
    }

    #[test]
    fn volume_refused_for_writers_only() {
        let io = SimIo::default();
        drop(Store::create(io.clone(), rw()).unwrap());
        io.set_volume(VolumeInfo::local("exfat"));
        assert!(matches!(
            Store::open(io.clone(), rw()),
            Err(OpenError::Refused(Refusal::VolumeNotAllowed { .. }))
        ));
        assert!(Store::open(io, ro()).is_ok());
    }

    #[test]
    fn a_stray_above_the_manifest_forces_a_new_generation_first() {
        let io = SimIo::default();
        Store::create(io.clone(), rw()).unwrap().close().unwrap();
        let stray = layout::temp_beside(&RawPath::from("session.json"), 7, 1);
        io.raw_write(stray.to_str().unwrap(), b"x");

        let (s, r) = Store::open(io.clone(), rw()).unwrap();
        assert!(
            r.healed
                .contains(&HealAction::Regenerated { from: 1, to: 8 })
        );
        assert_eq!(r.stray_temps_removed, 1);
        assert_eq!(s.generation(), 8);
        assert!(!io.raw_exists(stray.to_str().unwrap()));
        drop(s);

        let (s, r) = Store::open(io, rw()).unwrap();
        assert!(r.healed.is_empty());
        assert_eq!(s.generation(), 8);
    }

    #[test]
    fn a_journal_generation_above_the_manifest_is_made_current() {
        let io = SimIo::default();
        Store::create(io.clone(), rw()).unwrap().close().unwrap();
        let j = layout::journal_manifest(9);
        io.raw_write(j.to_str().unwrap(), b"");
        let (s, r) = Store::open(io, rw()).unwrap();
        assert!(
            r.healed
                .contains(&HealAction::Regenerated { from: 1, to: 10 })
        );
        assert_eq!(s.generation(), 10);
    }
}
