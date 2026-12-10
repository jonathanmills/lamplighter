// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/entry_processor/entry_proc_impl.c (the
// pipeline's stages, workers and termination), entry_proc_tools.c (the id
// constraints) and entry_proc_hash.c (Copyright (C) CEA/DAM, CeCILL-C).

//! The entry processor: operations go through the pipeline's stages in
//! the order they were pushed, worked on by `nb_threads` workers, each
//! with its own list manager connection, as in C:
//! - each stage keeps its operations in order; an operation done with a
//!   stage moves on only with those before it (move_stage_entries);
//! - a sequential stage works on one operation at a time; a parallel one
//!   on as many as it has threads for (max_thread_count);
//! - at a stage with an id constraint (GET_INFO_DB), an operation waits
//!   until those before it on the same id, or the same parent and name,
//!   have left the pipeline;
//! - DB_APPLY batches the consecutive compatible operations waiting there;
//! - at most `max_pending_operations` are in the pipeline (Push waits).
//!
//! C locks each stage and the work queue separately; here one mutex holds
//! the stages, and the work (the stage functions) runs outside it.

use lamplighter_config::reload::setting;
use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lamplighter_config::attrs::*;
use lamplighter_config::logs::{self, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::scancfg::*;
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::lmgr::{Lmgr, OPIDX_GET, OPIDX_INSERT, OPIDX_RM, OPIDX_UPDATE};

use crate::pipeline::{Ctx, Next, Op, STAGE_DB_APPLY};
use crate::ENTRYPROC_TAG;

/// STAGE_FLAG_FORCE_SEQ: set at run time, when an operation with no id
/// is the only one at a stage with an id constraint
const STAGE_FLAG_FORCE_SEQ: u32 = 0x02;

/// terminate_flag
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Terminate {
    None,
    Flush,
    Break,
}

/// An operation in the pipeline (entry_proc_op_t's pipeline fields)
struct Slot {
    /// the operation, None while a worker has it
    op: Option<Op>,
    /// pipeline_stage: the stage it is at, or done with when it waits in
    /// an earlier stage's list
    stage: usize,
    being_processed: bool,
    /// entry_id_is_set
    id: Option<EntryId>,
    id_is_referenced: bool,
    /// the parent and name it was registered with (name_is_referenced)
    name_ref: Option<(EntryId, Vec<u8>)>,
    /// timestamp.start_processing_time
    start: Instant,
}

/// list_by_stage_t
#[derive(Default)]
struct StageList {
    entries: VecDeque<usize>,
    nb_threads: u32,
    nb_unprocessed: u32,
    nb_current: u32,
    nb_processed: u32,
    total_processed: u64,
    nb_batches: u64,
    total_batched: u64,
    total_time: Duration,
}

/// The constraints of an id hash (C's id_hash): the operations in order
/// for each key, and how many fall in each of C's slots (for the
/// statistics)
struct IdHash<K> {
    lists: HashMap<K, VecDeque<usize>>,
    slot_counts: Vec<u32>,
}

impl<K: std::hash::Hash + Eq> IdHash<K> {
    fn new(size: usize) -> IdHash<K> {
        IdHash { lists: HashMap::new(), slot_counts: vec![0; size] }
    }

    fn add(&mut self, key: K, slot: usize, idx: usize, at_head: bool) {
        let l = self.lists.entry(key).or_default();
        if at_head {
            l.push_front(idx);
        } else {
            l.push_back(idx);
        }
        self.slot_counts[slot] += 1;
    }

    fn del(&mut self, key: &K, slot: usize, idx: usize) {
        if let Some(l) = self.lists.get_mut(key) {
            if let Some(p) = l.iter().position(|&x| x == idx) {
                l.remove(p);
                self.slot_counts[slot] -= 1;
            }
            if l.is_empty() {
                self.lists.remove(key);
            }
        }
    }

    fn first(&self, key: &K) -> Option<usize> {
        self.lists.get(key).and_then(|l| l.front().copied())
    }

    /// id_hash_stats
    fn stats(&self, what: &str) -> String {
        let total: u32 = self.slot_counts.iter().sum();
        let min = self.slot_counts.iter().copied().min().unwrap_or(0);
        let max = self.slot_counts.iter().copied().max().unwrap_or(0);
        let avg = total as f64 / self.slot_counts.len() as f64;
        format!("{what}: {total} (hash min={min}/max={max}/avg={avg:.1})")
    }
}

/// max_count_to_hash_size
fn hash_size(max_count: u32) -> usize {
    const PRIMES: [u32; 13] = [7919, 15187, 32119, 64157, 128021, 256019, 512009, 999983, 2000003, 4006007, 8004091,
                               16000463, 32000251];
    PRIMES[..PRIMES.len() - 1].iter().copied().find(|&p| max_count <= p).unwrap_or(PRIMES[PRIMES.len() - 1]) as usize
}

/// id_hash64: the Murmur3 finalizer of fs_key ^ inode (FID: seq ^ oid)
fn id_hash64(id: &EntryId) -> u64 {
    #[cfg(not(feature = "fid"))]
    let mut k = id.fs_key ^ id.inode;
    #[cfg(feature = "fid")]
    let mut k = id.seq ^ id.oid as u64;
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51afd7ed558ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ceb9fe1a85ec53);
    k ^= k >> 33;
    k
}

/// g_str_hash (djb2, on signed chars)
fn g_str_hash(s: &[u8]) -> u32 {
    let mut h: u32 = 5381;
    for &c in lamplighter_config::cstr(s) {
        h = (h << 5).wrapping_add(h).wrapping_add(c as i8 as i32 as u32);
    }
    h
}

/// The pipeline's state (C's stage lists, counters and id hashes)
struct State {
    slots: Vec<Option<Slot>>,
    free: Vec<usize>,
    stages: Vec<StageList>,
    /// entry_proc_pipeline[].stage_flags (FORCE_SEQ is set at run time)
    flags: Vec<u32>,
    nb_waiting_threads: u32,
    terminate: Terminate,
    nb_finished_threads: u32,
    id_hash: IdHash<EntryId>,
    name_hash: IdHash<(EntryId, Vec<u8>)>,
    /// each worker's list manager counters (worker_params[].lmgr.nbop)
    nbop: Vec<[u32; 4]>,
}

/// The entry processor (EntryProcessor_*)
pub struct EntryProcessor<'a> {
    pub ctx: Ctx<'a>,
    state: Mutex<State>,
    /// work_avail_cond
    work_avail: Condvar,
    /// terminate_cond
    terminate_cond: Condvar,
    /// pipeline_token (max_pending_operations), if limited
    tokens: Option<(Mutex<u32>, Condvar)>,
    /// waiting_db_op (the special operation of a scan's end)
    db_op_wait: (Mutex<bool>, Condvar),
}

impl<'a> EntryProcessor<'a> {
    /// EntryProcessor_Init (the workers start with `start`)
    pub fn new(mut ctx: Ctx<'a>) -> EntryProcessor<'a> {
        let ep = ctx.ep;
        let cfg = |msg: String| logs::display(&ctx.log, LVL_FULL, "EntryProc_Config", msg.as_bytes());
        cfg(format!("nb_threads={}", ep.nb_thread));
        cfg(format!("max_batch_size={}", ep.max_batch_size));
        for st in &ep.pipeline {
            if st.flags & STAGE_FLAG_SEQUENTIAL != 0 {
                cfg(format!("{}: sequential", st.name));
            } else if st.flags & STAGE_FLAG_PARALLEL != 0 {
                cfg(format!("{}: parallel", st.name));
            } else if st.flags & STAGE_FLAG_MAX_THREADS != 0 {
                cfg(format!("{}: {} threads max", st.name, st.max_thread_count));
            }
        }
        if ctx.match_classes && ctx.pols.filesets.is_empty() {
            logs::display(&ctx.log, LVL_EVENT, ENTRYPROC_TAG,
                b"No fileclass defined in configuration, disabling fileclass matching.");
            ctx.match_classes = false;
        }
        let size = hash_size(ep.max_pending_operations);
        let state = State {
            slots: Vec::new(),
            free: Vec::new(),
            stages: ep.pipeline.iter().map(|_| StageList::default()).collect(),
            flags: ep.pipeline.iter().map(|s| s.flags).collect(),
            nb_waiting_threads: 0,
            terminate: Terminate::None,
            nb_finished_threads: 0,
            id_hash: IdHash::new(size),
            name_hash: IdHash::new(size),
            nbop: vec![[0; 4]; ep.nb_thread as usize],
        };
        let tokens = (ep.max_pending_operations > 0).then(|| (Mutex::new(ep.max_pending_operations), Condvar::new()));
        EntryProcessor { ctx, state: Mutex::new(state), work_avail: Condvar::new(), terminate_cond: Condvar::new(), tokens,
                         db_op_wait: (Mutex::new(false), Condvar::new()) }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.ctx.log, level, ENTRYPROC_TAG, msg);
    }

    /// Start the workers (EntryProcessor_Init's pthread_create loop).
    pub fn start<'s>(&'s self, scope: &'s std::thread::Scope<'s, '_>) {
        for i in 0..self.ctx.ep.nb_thread {
            scope.spawn(move || self.worker(i));
        }
    }

    // --- the id constraints (entry_proc_tools.c) ---------------------------------------------

    fn id_slot(&self, st: &State, id: &EntryId) -> usize {
        (id_hash64(id) % st.id_hash.slot_counts.len() as u64) as usize
    }

    fn name_slot(&self, st: &State, parent: &EntryId, name: &[u8]) -> usize {
        ((id_hash64(parent) ^ g_str_hash(name) as u64) % st.name_hash.slot_counts.len() as u64) as usize
    }

    /// The operation's parent and name, if it has both
    fn name_key(st: &State, idx: usize) -> Option<(EntryId, Vec<u8>)> {
        let a: &AttrSet = &st.slots[idx].as_ref()?.op.as_ref()?.fs_attrs;
        (a.has(ATTR_INDEX_PARENT_ID) && a.has(ATTR_INDEX_NAME))
            .then(|| (a.parent_id, lamplighter_config::cstr(&a.name).to_vec()))
    }

    /// id_constraint_register
    fn id_register(&self, st: &mut State, idx: usize, at_head: bool) {
        let Some(id) = st.slots[idx].as_ref().and_then(|s| s.id) else { return };
        let slot = self.id_slot(st, &id);
        st.id_hash.add(id, slot, idx, at_head);
        let key = Self::name_key(st, idx);
        let s = st.slots[idx].as_mut().expect("slot");
        s.id_is_referenced = true;
        if let Some(key) = key {
            let slot = self.name_slot(st, &key.0, &key.1);
            st.name_hash.add(key.clone(), slot, idx, at_head);
            st.slots[idx].as_mut().expect("slot").name_ref = Some(key);
        }
    }

    /// id_constraint_is_first_op
    fn id_is_first_op(&self, st: &State, idx: usize) -> bool {
        let s = st.slots[idx].as_ref().expect("slot");
        let id = s.id.expect("id");
        let mut is_first = -1;
        if let Some(first) = st.id_hash.first(&id) {
            if first == idx {
                is_first = 1;
            } else {
                is_first = 0;
                self.display_tag(LVL_FULL, "IdConstraint",
                    format!("Pending operation with the same id: {} (scan_op). next op: scan_op", id.to_str()));
            }
        }
        if is_first == 0 {
            return false;
        }
        if is_first == -1 && s.id_is_referenced {
            panic!("Registered operation was not found in id_constraint hash");
        }
        if let Some((parent, name)) = Self::name_key(st, idx) {
            if let Some(first) = st.name_hash.first(&(parent, name.clone())) {
                if first == idx {
                    is_first = 1;
                } else {
                    is_first = 0;
                    self.display_tag(LVL_FULL, "IdConstraint", format!(
                        "Pending operation with the same parent/name: {}/{} (scan_op). next op: scan_op",
                        parent.to_str(), String::from_utf8_lossy(&name)));
                }
            }
        }
        is_first == 1
    }

    /// id_constraint_unregister
    fn id_unregister(&self, st: &mut State, idx: usize) {
        let s = st.slots[idx].as_mut().expect("slot");
        let Some(id) = s.id else { return };
        if !s.id_is_referenced {
            return;
        }
        s.id_is_referenced = false;
        let name_ref = s.name_ref.take();
        let slot = self.id_slot(st, &id);
        st.id_hash.del(&id, slot, idx);
        if let Some(key) = name_ref {
            let slot = self.name_slot(st, &key.0, &key.1);
            st.name_hash.del(&key, slot, idx);
        }
    }

    fn display_tag(&self, level: i32, tag: &str, msg: String) {
        logs::display(&self.ctx.log, level, tag, msg.as_bytes());
    }

    // --- the pipeline (entry_proc_impl.c) ---------------------------------------------------

    /// EntryProcessor_Push: the operation enters at its stage (`stage`),
    /// or at the first earlier stage that is not empty, to keep the order.
    pub fn push(&self, op: Op, stage: usize) {
        if let Some((m, cv)) = &self.tokens {
            let mut n = m.lock().unwrap_or_else(|e| e.into_inner());
            while *n == 0 {
                n = cv.wait(n).unwrap_or_else(|e| e.into_inner());
            }
            *n -= 1;
        }
        let mut st = self.lock();
        let mut insert_stage = stage;
        for i in 0..=stage {
            if !st.stages[i].entries.is_empty() {
                insert_stage = i;
                break;
            }
        }
        let slot = Slot { id: op.entry_id, op: Some(op), stage, being_processed: false, id_is_referenced: false,
                          name_ref: None, start: Instant::now() };
        let idx = match st.free.pop() {
            Some(i) => {
                st.slots[i] = Some(slot);
                i
            }
            None => {
                st.slots.push(Some(slot));
                st.slots.len() - 1
            }
        };
        if st.flags[insert_stage] & STAGE_FLAG_ID_CONSTRAINT != 0 && st.slots[idx].as_ref().is_some_and(|s| s.id.is_some()) {
            self.id_register(&mut st, idx, false);
        }
        st.stages[insert_stage].entries.push_back(idx);
        if insert_stage < stage {
            st.stages[insert_stage].nb_processed += 1;
        } else {
            st.stages[insert_stage].nb_unprocessed += 1;
        }
        if st.nb_waiting_threads > 0 {
            self.work_avail.notify_one();
        }
    }

    /// move_stage_entries: the operations at the head of a stage that are
    /// done with it go to the next stage they need (or the first earlier
    /// one that is not empty). Returns how many moved.
    fn move_stage_entries(&self, st: &mut State, src: usize) -> u32 {
        let nstages = st.stages.len();
        if src + 1 >= nstages {
            return 0;
        }
        let entries = &st.stages[src].entries;
        let Some(&first) = entries.front() else { return 0 };
        let s = st.slots[first].as_ref().expect("slot");
        if s.being_processed || s.stage <= src {
            return 0;
        }
        let mut stage_min = s.stage;
        let mut count = 1usize;
        for &idx in entries.iter().skip(1) {
            let s = st.slots[idx].as_ref().expect("slot");
            if !s.being_processed && s.stage > src {
                stage_min = stage_min.min(s.stage);
                count += 1;
            } else {
                break;
            }
        }
        let rem: Vec<usize> = st.stages[src].entries.drain(..count).collect();
        st.stages[src].nb_processed -= count as u32;
        let mut insert_stage = stage_min;
        for i in src + 1..=stage_min {
            // make sure this stage has correctly been flushed
            if !st.stages[i].entries.is_empty() {
                self.move_stage_entries(st, i);
            }
            if !st.stages[i].entries.is_empty() {
                insert_stage = i;
                break;
            }
        }
        if st.flags[insert_stage] & STAGE_FLAG_ID_CONSTRAINT != 0 {
            for &idx in &rem {
                let s = st.slots[idx].as_ref().expect("slot");
                if !s.id_is_referenced && s.id.is_some() {
                    self.id_register(st, idx, false);
                }
            }
        }
        for &idx in &rem {
            if insert_stage < st.slots[idx].as_ref().expect("slot").stage {
                st.stages[insert_stage].nb_processed += 1;
            } else {
                st.stages[insert_stage].nb_unprocessed += 1;
            }
        }
        st.stages[insert_stage].entries.extend(rem);
        count as u32
    }

    /// Take an operation (or a batch) at stage `i`: tag it and count it.
    fn take(st: &mut State, i: usize, idx: usize) {
        let pl = &mut st.stages[i];
        pl.nb_unprocessed -= 1;
        pl.nb_current += 1;
        st.slots[idx].as_mut().expect("slot").being_processed = true;
    }

    /// next_work_avail: operations to work on, and whether the pipeline
    /// is empty
    fn next_work_avail(&self, st: &mut State) -> (Option<Vec<usize>>, bool) {
        if st.terminate == Terminate::Break {
            return (None, false);
        }
        let mut empty = true;
        let mut tot_entries: u32 = 0;
        let ep = self.ctx.ep;
        for i in (0..st.stages.len()).rev() {
            {
                let pl = &st.stages[i];
                tot_entries += pl.nb_current + pl.nb_unprocessed + pl.nb_processed;
                if pl.nb_unprocessed == 0 {
                    continue;
                }
            }
            let flags = st.flags[i];
            if flags & STAGE_FLAG_SEQUENTIAL != 0 {
                if st.stages[i].nb_threads != 0 {
                    empty = false;
                    continue;
                }
                let entries: Vec<usize> = st.stages[i].entries.iter().copied().collect();
                for idx in entries {
                    empty = false;
                    let s = st.slots[idx].as_ref().expect("slot");
                    if s.stage != i {
                        continue;
                    }
                    if flags & STAGE_FLAG_ID_CONSTRAINT != 0 && s.id.is_some() && !self.id_is_first_op(st, idx) {
                        self.display(LVL_FULL,
                            b"=============== Not the first unprocessed operation for this id ============");
                        return (None, empty);
                    }
                    if s.being_processed {
                        self.display(LVL_MAJOR, b"Error: INCONSISTENCY: nb_threads running this step is 0 whereas an \
                            entry is being processed !!!");
                        return (None, empty);
                    }
                    Self::take(st, i, idx);
                    st.stages[i].nb_threads += 1;
                    return (Some(vec![idx]), empty);
                }
            } else if flags & (STAGE_FLAG_MAX_THREADS | STAGE_FLAG_PARALLEL) != 0 {
                let max = ep.pipeline[i].max_thread_count;
                if max != 0 && st.stages[i].nb_threads >= max {
                    empty = false;
                    continue;
                }
                if flags & STAGE_FLAG_FORCE_SEQ != 0 {
                    continue;
                }
                let entries: Vec<usize> = st.stages[i].entries.iter().copied().collect();
                for (pos, &idx) in entries.iter().enumerate() {
                    empty = false;
                    let (has_id, stage, bp, referenced) = {
                        let s = st.slots[idx].as_ref().expect("slot");
                        (s.id.is_some(), s.stage, s.being_processed, s.id_is_referenced)
                    };
                    if !has_id && flags & STAGE_FLAG_ID_CONSTRAINT != 0 {
                        // not past this operation, unless it is the first and
                        // nothing else is in this stage or the later ones
                        if pos == 0 && tot_entries - st.stages[i].nb_unprocessed == 0 {
                            st.flags[i] |= STAGE_FLAG_FORCE_SEQ;
                        } else {
                            break;
                        }
                    }
                    if flags & STAGE_FLAG_ID_CONSTRAINT != 0 && has_id {
                        if stage > i || bp {
                            if !referenced {
                                self.display(LVL_MAJOR, b"WARNING: Unregistered operation at higher stage");
                                self.id_register(st, idx, false);
                            }
                            continue;
                        }
                        if !self.id_is_first_op(st, idx) {
                            continue;
                        }
                    } else if bp || stage > i {
                        continue;
                    }
                    Self::take(st, i, idx);
                    st.stages[i].nb_threads += 1;
                    let mut list = vec![idx];
                    // only DB_APPLY has a batch function
                    // (entry_proc_conf.max_batch_size: a reload changes it)
                    let max_batch = setting::max_batch_size(ep.max_batch_size);
                    if max_batch > 1 && i == STAGE_DB_APPLY {
                        let mut batch_mask = st.slots[idx].as_ref().and_then(|s| s.op.as_ref())
                            .map(|o| o.fs_attrs.mask).unwrap_or(AttrMask::NULL);
                        for &next in &entries[pos + 1..] {
                            if list.len() >= max_batch as usize {
                                break;
                            }
                            let s = st.slots[next].as_ref().expect("slot");
                            if s.being_processed || s.stage != i {
                                break;
                            }
                            let first = st.slots[idx].as_ref().and_then(|s| s.op.as_ref()).expect("op");
                            let nop = s.op.as_ref().expect("op");
                            if self.ctx.dbop_is_batchable(first, nop, &mut batch_mask) {
                                Self::take(st, i, next);
                                list.push(next);
                            } else {
                                break;
                            }
                        }
                    }
                    return (Some(list), empty);
                }
            } else {
                self.display(LVL_CRIT, b"Error: stage flag not specified !!!");
                return (None, empty);
            }
        }
        (None, empty)
    }

    /// EntryProcessor_GetNextOp: operations to work on (taken out of their
    /// slots), or None once the pipeline terminates
    fn get_next_op(&self) -> Option<(Vec<usize>, Vec<Op>, usize)> {
        let mut st = self.lock();
        st.nb_waiting_threads += 1;
        let list = loop {
            let (r, empty) = self.next_work_avail(&mut st);
            if let Some(l) = r {
                break l;
            }
            if st.terminate == Terminate::Break || (st.terminate == Terminate::Flush && empty) {
                st.nb_waiting_threads -= 1;
                if st.nb_waiting_threads > 0 {
                    self.work_avail.notify_one();
                }
                return None;
            }
            st = self.work_avail.wait(st).unwrap_or_else(|e| e.into_inner());
        };
        st.nb_waiting_threads -= 1;
        if st.nb_waiting_threads > 0 {
            self.work_avail.notify_one();
        }
        let now = Instant::now();
        let stage = st.slots[list[0]].as_ref().expect("slot").stage;
        let ops = list.iter().map(|&idx| {
            let s = st.slots[idx].as_mut().expect("slot");
            s.start = now;
            s.op.take().expect("op")
        }).collect();
        Some((list, ops, stage))
    }

    /// EntryProcessor_AcknowledgeBatch: the operations go to `next` (or
    /// leave the pipeline)
    fn acknowledge(&self, list: &[usize], ops: Vec<Op>, next: Next, worker: usize, nbop: [u32; 4]) {
        let mut st = self.lock();
        st.nbop[worker] = nbop;
        let curr = st.slots[list[0]].as_ref().expect("slot").stage;
        let elapsed = st.slots[list[0]].as_ref().expect("slot").start.elapsed();
        let count = list.len() as u32;
        {
            let pl = &mut st.stages[curr];
            pl.nb_processed += count;
            pl.nb_current -= count;
            pl.total_processed += count as u64;
            if count > 1 {
                pl.nb_batches += 1;
                pl.total_batched += count as u64;
            }
            pl.nb_threads -= 1;
            pl.total_time += elapsed;
        }
        let remove = next == Next::Remove;
        let mut ops = ops;
        for (&idx, op) in list.iter().zip(ops.iter_mut()) {
            // an UNLINK whose FID came from the database: the id is
            // registered at the head of its constraint list, and the stage
            // it blocked (FORCE_SEQ) goes on (EntryProcessor_Unblock)
            if std::mem::take(&mut op.unblock) {
                if op.entry_id.is_some() && st.slots[idx].as_ref().is_some_and(|s| s.id.is_none()) {
                    st.slots[idx].as_mut().expect("slot").id = op.entry_id;
                    self.id_register(&mut st, idx, true);
                }
                st.flags[crate::pipeline::STAGE_GET_INFO_DB] &= !STAGE_FLAG_FORCE_SEQ;
            }
        }
        for (&idx, op) in list.iter().zip(ops) {
            if let Next::Stage(n) = next {
                let s = st.slots[idx].as_mut().expect("slot");
                if s.stage >= n {
                    logs::display(&self.ctx.log, LVL_CRIT, ENTRYPROC_TAG, format!(
                        "CRITICAL: entry is already in a higher pipeline stage {} >= {n} !!!", s.stage).as_bytes());
                    panic!("Entry is already in a higher pipeline stage.");
                }
                s.being_processed = false;
                s.stage = n;
                // EntryProcessor_SetEntryId (GET_FID): the id constraint is
                // registered when the operation reaches a stage with one
                if s.id.is_none() {
                    s.id = op.entry_id;
                }
                s.op = Some(op);
            } else {
                st.slots[idx].as_mut().expect("slot").being_processed = false;
                st.stages[curr].nb_processed -= 1;
                if let Some(p) = st.stages[curr].entries.iter().position(|&x| x == idx) {
                    st.stages[curr].entries.remove(p);
                }
                if st.slots[idx].as_ref().expect("slot").id_is_referenced {
                    self.id_unregister(&mut st, idx);
                }
            }
        }
        let nb_moved = self.move_stage_entries(&mut st, curr);
        if (remove || nb_moved > 0 || self.ctx.ep.pipeline[curr].max_thread_count != 0) && st.nb_waiting_threads > 0 {
            self.work_avail.notify_one();
        }
        if remove {
            for &idx in list {
                st.slots[idx] = None;
                st.free.push(idx);
            }
            drop(st);
            if let Some((m, cv)) = &self.tokens {
                let mut n = m.lock().unwrap_or_else(|e| e.into_inner());
                *n += count;
                drop(n);
                for _ in 0..count {
                    cv.notify_one();
                }
            }
        }
    }

    /// entry_proc_worker_thr
    fn worker(&self, index: u32) {
        self.display(LVL_FULL, format!("Starting pipeline worker thread #{index}").as_bytes());
        let mut lmgr = match Lmgr::init_access(self.ctx.lmgr_cfg, &self.ctx.log) {
            Ok(l) => l,
            Err(_) => {
                self.display(LVL_CRIT, format!("Pipeline worker #{index} could not connect to ListMgr. Exiting.")
                    .as_bytes());
                std::process::exit(1);
            }
        };
        while let Some((list, mut ops, stage)) = self.get_next_op() {
            let next = if ops.len() == 1 {
                let op = &mut ops[0];
                match op.gc.take() {
                    Some(gc) => {
                        if self.ctx.diff_pipeline() {
                            self.ctx.diff_report_rm(&mut lmgr, &gc, |lmgr| self.db_special_op_callback(lmgr, gc.what));
                        } else {
                            self.ctx.rm_old_entries(&mut lmgr, &gc, |lmgr| self.db_special_op_callback(lmgr, gc.what));
                        }
                        Next::Remove
                    }
                    None => self.ctx.run_stage(&mut lmgr, stage, op),
                }
            } else {
                self.ctx.run_batch(&mut lmgr, &mut ops)
            };
            self.acknowledge(&list, ops, next, index as usize, lmgr.nbop);
        }
        if self.lock().terminate == Terminate::None {
            self.display(LVL_CRIT, b"Error: EntryProcessor_GetNextOp returned NULL but no termination signal has \
                been received!!!");
        }
        // ListMgr_CloseAccess: commit, then close
        let _ = lmgr.flush_commit();
        let nbop = lmgr.nbop;
        drop(lmgr);
        {
            let mut st = self.lock();
            st.nbop[index as usize] = nbop;
            st.nb_finished_threads += 1;
            self.terminate_cond.notify_one();
        }
        self.display(LVL_DEBUG, format!("Pipeline worker thread #{index} terminated").as_bytes());
    }

    /// db_special_op_callback (fs_scan.c): the end-of-scan operation is done
    fn db_special_op_callback(&self, lmgr: &mut Lmgr, what: &str) {
        logs::display(&self.ctx.log, LVL_VERB, crate::FSSCAN_TAG,
            format!("Callback from database for operation '{what}'").as_bytes());
        let _ = lmgr.set_var(lamplighter_listmgr::lmgr::vars::LAST_SCAN_PROCESSING_END_TIME,
            crate::now().to_string().as_bytes());
        let (m, cv) = &self.db_op_wait;
        *m.lock().unwrap_or_else(|e| e.into_inner()) = false;
        cv.notify_one();
    }

    /// The pipeline's last stage (RM_OLD_ENTRIES, or the diff's
    /// REPORT_RM), where the end-of-scan operation goes
    pub fn last_stage(&self) -> usize {
        self.ctx.ep.pipeline.len() - 1
    }

    /// set_db_wait_flag, push the special operation, wait_for_db_callback
    pub fn push_special_and_wait(&self, op: Op, stage: usize) {
        let (m, cv) = &self.db_op_wait;
        *m.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.push(op, stage);
        let mut w = m.lock().unwrap_or_else(|e| e.into_inner());
        while *w {
            w = cv.wait(w).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// count_nb_ops
    fn count_nb_ops(st: &State) -> u32 {
        st.stages.iter().map(|s| s.nb_current + s.nb_unprocessed + s.nb_processed).sum()
    }

    /// EntryProcessor_Terminate: wait for the workers to process every
    /// operation (`flush`) or the current ones, then the statistics
    pub fn terminate(&self, flush: bool) {
        let mut st = self.lock();
        let want = if flush { Terminate::Flush } else { Terminate::Break };
        if st.terminate < want {
            st.terminate = want;
        }
        self.display(LVL_DEBUG, format!("EntryProcessor shutdown mode: {}",
            if st.terminate == Terminate::Break { "BREAK" } else { "FLUSH" }).as_bytes());
        self.work_avail.notify_all();
        let n = self.ctx.ep.nb_thread;
        while st.nb_finished_threads < n {
            if st.terminate == Terminate::Flush {
                self.display(LVL_VERB, format!("Waiting for entry processor pipeline flush: still {} operations to be \
                    done, {} threads running", Self::count_nb_ops(&st), n - st.nb_finished_threads).as_bytes());
            } else {
                self.display(LVL_VERB, format!("Waiting for current operations to end: still {} threads running",
                    n - st.nb_finished_threads).as_bytes());
            }
            st = self.terminate_cond.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        drop(st);
        self.display(LVL_EVENT, b"Pipeline successfully flushed");
        self.dump_current_stages();
    }

    /// EntryProcessor_DumpCurrentStages
    pub fn dump_current_stages(&self) {
        let log = &self.ctx.log;
        let s = |level: i32, msg: String| logs::display(log, level, "STATS", msg.as_bytes());
        let mut st = self.lock();
        let mut pending = false;
        if log.debug_level() >= LVL_MAJOR {
            s(LVL_MAJOR, "==== EntryProcessor Pipeline Stats ===".into());
            s(LVL_MAJOR, format!("Idle threads: {}", st.nb_waiting_threads));
            s(LVL_MAJOR, st.id_hash.stats("Id constraints count"));
            s(LVL_MAJOR, st.name_hash.stats("Name constraints count"));
            s(LVL_MAJOR, format!("{:<18} | Wait | Curr | Done |     Total | ms/op |", "Stage"));
            for (i, pl) in st.stages.iter_mut().enumerate() {
                let name = self.ctx.ep.pipeline[i].name;
                let name = name.split_once('_').map(|(_, n)| n).unwrap_or(name);
                let tpe = if pl.total_processed != 0 {
                    pl.total_time.as_secs_f64() * 1000.0 / pl.total_processed as f64
                } else {
                    0.0
                };
                let mut line = format!("{i:2}: {name:<14} |{:5} | {:4} | {:4} | {:9} | {tpe:5.2} |", pl.nb_unprocessed,
                    pl.nb_current, pl.nb_processed, pl.total_processed);
                if pl.nb_batches > 0 {
                    let pct = if pl.total_processed != 0 {
                        100.0 * pl.total_batched as f32 / pl.total_processed as f32
                    } else {
                        0.0
                    };
                    line.push_str(&format!(" {pct:.2}% batched (avg batch size: {:.1})",
                        pl.total_batched as f32 / pl.nb_batches as f32));
                }
                s(LVL_MAJOR, line);
                // per period
                pl.total_time = Duration::ZERO;
                pl.total_processed = 0;
                pl.total_batched = 0;
                pl.nb_batches = 0;
                if !pl.entries.is_empty() {
                    pending = true;
                }
            }
            let mut n = [0u32; 4];
            for w in &st.nbop {
                for k in 0..4 {
                    n[k] = n[k].wrapping_add(w[k]);
                }
            }
            s(LVL_MAJOR, format!("DB ops: get={}/ins={}/upd={}/rm={}", n[OPIDX_GET], n[OPIDX_INSERT], n[OPIDX_UPDATE],
                n[OPIDX_RM]));
        }
        if log.debug_level() >= LVL_EVENT && pending {
            s(LVL_EVENT, "--- Pipeline stage details ---".into());
            for i in 0..st.stages.len() {
                let (Some(&first), Some(&last)) = (st.stages[i].entries.front(), st.stages[i].entries.back()) else {
                    continue;
                };
                if first != last {
                    self.print_op_stats(&st, first, i, "first");
                    self.print_op_stats(&st, last, i, "last");
                } else {
                    self.print_op_stats(&st, first, i, "(1 op)");
                }
            }
        }
    }

    /// print_op_stats
    fn print_op_stats(&self, st: &State, idx: usize, stage: usize, what: &str) {
        let Some(s) = st.slots[idx].as_ref() else { return };
        let name = self.ctx.ep.pipeline[stage].name;
        let name = name.split_once('_').map(|(_, n)| n).unwrap_or(name);
        let status = if s.being_processed {
            "processing"
        } else if s.stage < stage {
            "ERROR: entry at previous stage!!!"
        } else if s.stage == stage {
            "waiting"
        } else {
            "done"
        };
        let path = s.op.as_ref().and_then(|o| crate::pipeline::fs_or_db(o, ATTR_INDEX_FULLPATH).map(|a| a.fullpath.clone()));
        let msg = match (path, s.id) {
            (Some(p), _) => format!("{name:<14}: {what}: {}, status={status}", String::from_utf8_lossy(
                lamplighter_config::cstr(&p))),
            (None, Some(id)) => format!("{name:<14}: {what}: {}, status={status}", id.to_str()),
            (None, None) => format!("{name:<14}: {what}: special op, status={status}"),
        };
        logs::display(&self.ctx.log, LVL_EVENT, "STATS", msg.as_bytes());
    }
}
