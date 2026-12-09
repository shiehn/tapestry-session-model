//! Crash-state enumeration: which operations must survive, which may be
//! lost, and the distinct post-reboot states.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use super::fs::{Ino, Kind, NodeKind, SimFs, Tree, us};
use super::{CrashPolicy, SimConfig, SimIo};
use crate::hash::{Hasher, Sha256};

/// The operation did not survive.
const LOST: u8 = 0;
/// The operation survived whole.
const KEPT: u8 = 1;
/// Only the first page of a multi-page write survived.
const FIRST_PAGE: u8 = 2;
/// Only the last page of a multi-page write survived.
const LAST_PAGE: u8 = 3;

/// The first index after `k` whose operation matches `pred`.
fn first_after(ops: &[Kind], k: usize, pred: impl Fn(&Kind) -> bool) -> Option<usize> {
    (k + 1..ops.len()).find(|&i| pred(&ops[i]))
}

fn dir_fsync_after(ops: &[Kind], k: usize, dir: Ino) -> Option<usize> {
    first_after(
        ops,
        k,
        |o| matches!(o, Kind::FsyncDir { ino } if *ino == dir),
    )
}

/// For each operation, the index of the barrier after which it must
/// survive, or `None` if no such barrier is in the record.
pub(crate) fn forced_by(ops: &[Kind]) -> Vec<Option<usize>> {
    let n = ops.len();
    let mut next_barrier: Vec<Option<usize>> = vec![None; n + 1];
    for (i, op) in ops.iter().enumerate().rev() {
        next_barrier[i] = if matches!(op, Kind::Barrier) {
            Some(i)
        } else {
            next_barrier[i + 1]
        };
    }
    ops.iter()
        .enumerate()
        .map(|(k, op)| {
            let covering = match op {
                Kind::Write { ino, .. } | Kind::SetLen { ino, .. } => {
                    let ino = *ino;
                    first_after(ops, k, |o| matches!(o, Kind::Fsync { ino: f } if *f == ino))
                }
                Kind::Create { dir, .. } | Kind::Link { dir, .. } | Kind::Unlink { dir, .. } => {
                    dir_fsync_after(ops, k, *dir)
                }
                Kind::Rename {
                    from_dir, to_dir, ..
                } => {
                    let a = dir_fsync_after(ops, k, *from_dir)?;
                    let b = dir_fsync_after(ops, k, *to_dir)?;
                    Some(a.max(b))
                }
                _ => None,
            }?;
            next_barrier[covering + 1]
        })
        .collect()
}

/// How many outcomes an optional operation has; 0 for operations that are
/// not choices.
pub(crate) fn arity(op: &Kind, page: u64) -> u8 {
    match op {
        Kind::Write { offset, data, .. } => {
            let end = offset.saturating_add(data.len() as u64);
            let first = offset / page;
            let last = end.saturating_sub(1) / page;
            if last > first { 4 } else { 2 }
        }
        Kind::Create { .. }
        | Kind::Link { .. }
        | Kind::Rename { .. }
        | Kind::Unlink { .. }
        | Kind::SetLen { .. } => 2,
        _ => 0,
    }
}

fn bits(arity: u8) -> u64 {
    if arity > 2 { 2 } else { 1 }
}

/// Applies one operation with outcome `v`. `forced` says whether it had to
/// survive.
fn apply(t: &mut Tree, op: &Kind, v: u8, forced: bool, page: u64) {
    match op {
        Kind::Create {
            dir,
            name,
            ino,
            is_dir,
            at,
        } => {
            if v == KEPT {
                t.ensure_node(*ino, *is_dir, *at);
                t.insert_entry(*dir, name.clone(), *ino);
            }
        }
        Kind::Link {
            src_dir,
            src_name,
            dir,
            name,
            ino,
            at,
        } => {
            if v == KEPT && (forced || t.lookup(*src_dir, src_name) == Some(*ino)) {
                t.ensure_node(*ino, false, *at);
                t.insert_entry(*dir, name.clone(), *ino);
            }
        }
        Kind::Rename {
            from_dir,
            from_name,
            to_dir,
            to_name,
            ino,
            at,
        } => {
            if v != KEPT {
                return;
            }
            let present = t.lookup(*from_dir, from_name) == Some(*ino);
            if present {
                t.remove_entry(*from_dir, from_name);
            }
            if present || forced {
                t.ensure_node(*ino, false, *at);
                t.insert_entry(*to_dir, to_name.clone(), *ino);
            }
        }
        Kind::Unlink { dir, name, ino } => {
            if v == KEPT && t.lookup(*dir, name) == Some(*ino) {
                t.remove_entry(*dir, name);
            }
        }
        Kind::Write {
            ino,
            offset,
            data,
            at,
        } => {
            let offset = *offset;
            let end = offset + data.len() as u64;
            let range = match v {
                KEPT => Some((offset, end)),
                FIRST_PAGE => Some((offset, end.min((offset / page + 1) * page))),
                LAST_PAGE => Some((offset.max((end - 1) / page * page), end)),
                _ => None,
            };
            if let Some((lo, hi)) = range {
                let slice = &data[us(lo - offset)..us(hi - offset)];
                t.write_range(*ino, end, lo, slice, *at);
            }
        }
        Kind::SetLen { ino, len, at } => {
            if v == KEPT {
                t.set_len(*ino, *len, *at);
            }
        }
        Kind::Fsync { .. } | Kind::FsyncDir { .. } | Kind::Barrier | Kind::Note => {}
    }
}

/// Replays `ops` onto `base` with one outcome per operation.
pub(crate) fn replay(base: &Tree, ops: &[Kind], vals: &[u8], forced: &[bool], page: u64) -> Tree {
    let mut t = base.clone();
    for ((op, &v), &f) in ops.iter().zip(vals).zip(forced) {
        apply(&mut t, op, v, f, page);
    }
    t
}

/// A digest of everything a reopened store could observe: reachable
/// paths, contents, modification times, and which paths share an inode.
pub(crate) fn fingerprint(t: &Tree) -> Sha256 {
    let mut h = Hasher::new();
    let mut ids: BTreeMap<Ino, u64> = BTreeMap::new();
    t.walk(|path, ino, node, first| {
        let next = ids.len() as u64;
        let id = *ids.entry(ino).or_insert(next);
        h.update(&(path.len() as u64).to_le_bytes());
        h.update(path);
        h.update(&id.to_le_bytes());
        if first {
            h.update(&node.mtime_ms.to_le_bytes());
            match &node.kind {
                NodeKind::File(b) => {
                    h.update(b"f");
                    h.update(&(b.len() as u64).to_le_bytes());
                    h.update(b);
                }
                NodeKind::Dir(_) => h.update(b"d"),
            }
        }
    });
    h.finish()
}

/// A small deterministic generator (SplitMix64).
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

enum Mode {
    Exhaustive { counter: Vec<u8>, done: bool },
    Sampled { step: u64, rng: SplitMix },
}

/// The outcomes still to visit at one crash point.
struct Cursor {
    cut: usize,
    forced: Vec<bool>,
    choice_ops: Vec<usize>,
    arities: Vec<u8>,
    mode: Mode,
}

impl Cursor {
    fn next_values(&mut self, samples: u32) -> Option<Vec<u8>> {
        let n = self.arities.len();
        match &mut self.mode {
            Mode::Exhaustive { counter, done } => {
                if *done {
                    return None;
                }
                let out = counter.clone();
                let mut i = 0;
                loop {
                    if i == counter.len() {
                        *done = true;
                        break;
                    }
                    counter[i] += 1;
                    if counter[i] < self.arities[i] {
                        break;
                    }
                    counter[i] = 0;
                    i += 1;
                }
                Some(out)
            }
            Mode::Sampled { step, rng } => {
                let n64 = n as u64;
                let total = 2 + 2 * n64 + u64::from(samples);
                if *step >= total {
                    return None;
                }
                let s = *step;
                *step += 1;
                let v = if s == 0 {
                    vec![LOST; n]
                } else if s == 1 {
                    vec![KEPT; n]
                } else if s < 2 + n64 {
                    let mut v = vec![KEPT; n];
                    v[us(s - 2)] = LOST;
                    v
                } else if s < 2 + 2 * n64 {
                    let mut v = vec![LOST; n];
                    v[us(s - 2 - n64)] = KEPT;
                    v
                } else {
                    self.arities
                        .iter()
                        .map(|&a| (rng.next() % u64::from(a)) as u8)
                        .collect()
                };
                Some(v)
            }
        }
    }
}

/// Every distinct post-reboot state reachable from a crash window, with the
/// crash point that first produced it. Made by [`SimIo::crash_states`].
pub struct CrashStates {
    base: Tree,
    ops: Vec<Kind>,
    forced_by: Vec<Option<usize>>,
    offset: usize,
    cfg: SimConfig,
    clock_ms: u64,
    next_ino: Ino,
    pid: u32,
    page: u64,
    policy: CrashPolicy,
    cut: usize,
    cursor: Option<Cursor>,
    seen: HashSet<Sha256>,
    sampled: bool,
    points: usize,
    candidates: u64,
}

impl CrashStates {
    pub(crate) fn new(fs: &SimFs, since: usize, policy: CrashPolicy, pid: u32) -> Self {
        let ops = fs.pending.clone();
        let start = (since.max(fs.settled_at) - fs.settled_at).min(ops.len());
        Self {
            forced_by: forced_by(&ops),
            base: fs.base.clone(),
            ops,
            offset: fs.settled_at,
            cfg: fs.cfg.clone(),
            clock_ms: fs.clock_ms,
            next_ino: fs.live.next_ino,
            pid,
            page: u64::from(fs.cfg.page_size.max(1)),
            policy,
            cut: start,
            cursor: None,
            seen: HashSet::new(),
            sampled: false,
            points: 0,
            candidates: 0,
        }
    }

    /// Whether any crash point so far was sampled rather than enumerated.
    pub fn sampled(&self) -> bool {
        self.sampled
    }

    /// How many crash points have been started so far.
    pub fn crash_points(&self) -> usize {
        self.points
    }

    /// How many states have been generated so far, before deduplication.
    pub fn candidates(&self) -> u64 {
        self.candidates
    }

    fn start_cut(&mut self, cut: usize) -> Cursor {
        let forced: Vec<bool> = self.forced_by[..cut]
            .iter()
            .map(|j| j.is_some_and(|j| j < cut))
            .collect();
        let mut choice_ops = Vec::new();
        let mut arities = Vec::new();
        for (k, (op, &f)) in self.ops[..cut].iter().zip(&forced).enumerate() {
            let a = arity(op, self.page);
            if a > 0 && !f {
                choice_ops.push(k);
                arities.push(a);
            }
        }
        let total_bits: u64 = arities.iter().map(|&a| bits(a)).sum();
        let mode = if total_bits <= u64::from(self.policy.max_optional) {
            Mode::Exhaustive {
                counter: vec![0; arities.len()],
                done: false,
            }
        } else {
            self.sampled = true;
            Mode::Sampled {
                step: 0,
                rng: SplitMix(self.policy.seed ^ (cut as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93)),
            }
        };
        Cursor {
            cut,
            forced,
            choice_ops,
            arities,
            mode,
        }
    }

    fn make_sim(&self, tree: &Tree) -> SimIo {
        let mut t = tree.pruned();
        t.next_ino = t.next_ino.max(self.next_ino);
        SimIo {
            fs: Arc::new(Mutex::new(SimFs::rebooted(
                self.cfg.clone(),
                t,
                self.clock_ms,
            ))),
            pid: self.pid,
        }
    }
}

impl Iterator for CrashStates {
    type Item = (usize, SimIo);

    fn next(&mut self) -> Option<(usize, SimIo)> {
        loop {
            let mut cursor = match self.cursor.take() {
                Some(c) => c,
                None => {
                    if self.cut > self.ops.len() {
                        return None;
                    }
                    self.points += 1;
                    let c = self.start_cut(self.cut);
                    self.cut += 1;
                    c
                }
            };
            let Some(values) = cursor.next_values(self.policy.samples) else {
                continue;
            };
            self.candidates += 1;
            let cut = cursor.cut;
            let mut vals = vec![KEPT; cut];
            for (&k, &v) in cursor.choice_ops.iter().zip(&values) {
                vals[k] = v;
            }
            let tree = replay(
                &self.base,
                &self.ops[..cut],
                &vals,
                &cursor.forced,
                self.page,
            );
            self.cursor = Some(cursor);
            if !self.seen.insert(fingerprint(&tree)) {
                continue;
            }
            return Some((self.offset + cut, self.make_sim(&tree)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::fs::ROOT;

    fn create(dir: Ino, name: &str, ino: Ino) -> Kind {
        Kind::Create {
            dir,
            name: name.as_bytes().to_vec(),
            ino,
            is_dir: false,
            at: 0,
        }
    }

    #[test]
    fn forced_needs_fsync_then_barrier() {
        let ops = vec![
            create(ROOT, "a", 5),
            Kind::Write {
                ino: 5,
                offset: 0,
                data: b"x".to_vec(),
                at: 0,
            },
            Kind::Barrier,
            Kind::Fsync { ino: 5 },
            Kind::FsyncDir { ino: ROOT },
            Kind::Barrier,
        ];
        let f = forced_by(&ops);
        assert_eq!(f[0], Some(5));
        assert_eq!(f[1], Some(5));
        assert_eq!(f[2], None);
    }

    #[test]
    fn rename_needs_both_folders() {
        let ops = vec![
            Kind::Rename {
                from_dir: 2,
                from_name: b"t".to_vec(),
                to_dir: 3,
                to_name: b"a".to_vec(),
                ino: 9,
                at: 0,
            },
            Kind::FsyncDir { ino: 3 },
            Kind::Barrier,
            Kind::FsyncDir { ino: 2 },
            Kind::Barrier,
        ];
        assert_eq!(forced_by(&ops)[0], Some(4));
    }

    #[test]
    fn optional_link_follows_its_source() {
        let mut t = Tree::new(0);
        let link = Kind::Link {
            src_dir: ROOT,
            src_name: b"a".to_vec(),
            dir: ROOT,
            name: b"b".to_vec(),
            ino: 7,
            at: 0,
        };
        apply(&mut t, &link, KEPT, false, 4096);
        assert_eq!(t.lookup(ROOT, b"b"), None);
        apply(&mut t, &link, KEPT, true, 4096);
        assert_eq!(t.lookup(ROOT, b"b"), Some(7));
    }

    #[test]
    fn arities() {
        let w = |offset: u64, len: usize| Kind::Write {
            ino: 1,
            offset,
            data: vec![0; len],
            at: 0,
        };
        assert_eq!(arity(&w(0, 4), 4), 2);
        assert_eq!(arity(&w(3, 2), 4), 4);
        assert_eq!(arity(&Kind::Barrier, 4), 0);
    }

    #[test]
    fn fingerprint_sees_link_sharing() {
        let mut shared = Tree::new(0);
        shared.write_range(5, 1, 0, b"x", 0);
        shared.insert_entry(ROOT, b"a".to_vec(), 5);
        shared.insert_entry(ROOT, b"b".to_vec(), 5);
        let mut copies = Tree::new(0);
        copies.write_range(5, 1, 0, b"x", 0);
        copies.write_range(6, 1, 0, b"x", 0);
        copies.insert_entry(ROOT, b"a".to_vec(), 5);
        copies.insert_entry(ROOT, b"b".to_vec(), 6);
        assert_ne!(fingerprint(&shared), fingerprint(&copies));
    }
}
