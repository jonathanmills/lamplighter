// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/policies/policy_run.c (run_policy and
// what it calls), src/policies/policy_sched.c, src/modules/common_sched.c
// (max_per_run), src/modules/sched_ratelimit.c (rate_limit),
// src/common/queue.c (the workers' queue), src/common/rbh_params.c (the
// action parameters' table) and src/common/lustre_tools.c (BlocksOnOST)
// (Copyright (C) CEA/DAM, CeCILL-C).

//! A policy run (stage 6c, doc/RUST-POLICY-RUNS.md): the candidates read
//! from the database (the scope, the target, the rules and `ignore`
//! statements as SQL; sorted, in requests of `db_request_limit` entries),
//! queued to the worker threads, which check each entry again (on the
//! filesystem, as `pre_sched_match`/`post_sched_match` say), match it to
//! a rule, pass it through the schedulers, and act on it.
//!
//! The policies on deleted entries take their candidates from SOFT_RM
//! (6f). A dry run never reaches an action (`policy_action`, one place,
//! decides it); the actions are in actions.rs.

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use lamplighter_config::attrs::*;
use lamplighter_config::boolexpr::{BoolOp, LRU_ATTR_NONE};
use lamplighter_config::cat;
use lamplighter_config::cvt::{format_duration_float, format_file_size};
use lamplighter_config::logs::{self, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::{UPDT_ALWAYS, UPDT_NEVER};
use lamplighter_config::policies::{Action, Params, SORT_ASC};
use lamplighter_config::runcfg::{SchedConfig, MS_AUTO_ALL, MS_AUTO_ATTRS, MS_CACHE_ONLY, MS_FORCE_UPDT, MS_NONE};
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::filter::{self, Cmp, FValue, Filter, FILTER_FLAG_ALLOW_NULL, FILTER_FLAG_BEGIN_BLOCK,
                                  FILTER_FLAG_END_BLOCK, FILTER_FLAG_NOT, FILTER_FLAG_NOT_BEGIN, FILTER_FLAG_NOT_END,
                                  FILTER_FLAG_OR};
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::get::{Iter, IterOpt};
use lamplighter_listmgr::lmgr::Lmgr;
use lamplighter_listmgr::matching::{self, Match, MatchCtx, TimeMod};
use lamplighter_listmgr::rc::*;
use lamplighter_listmgr::report::Sort;
use lamplighter_listmgr::schema::{is_read_only_field, POSIX_ATTR_MASK};

use crate::policy::{Counters, PolicyInfo, RunTarget, RUNFLG_DRY_RUN, RUNFLG_FORCE_RUN, RUNFLG_IGNORE_POL,
                    RUNFLG_NO_LIMIT};

/// policy_run.c's TAG
const TAG: &str = "PolicyRun";
/// CHECK_QUEUE_INTERVAL
const CHECK_QUEUE_INTERVAL: i64 = 1;
const DEV_BSIZE: u64 = 512;

// --- action status (run_policies.h) ------------------------------------------

pub const AS_OK: usize = 0;
pub const AS_ACCESSED: usize = 1;
pub const AS_MOVED: usize = 2;
pub const AS_WHITELISTED: usize = 3;
pub const AS_OUT_OF_SCOPE: usize = 4;
pub const AS_NO_POLICY: usize = 5;
pub const AS_BAD_TYPE: usize = 6;
pub const AS_ALREADY: usize = 8;
pub const AS_NOT_SCHEDULED: usize = 9;
pub const AS_MISSING_MD: usize = 10;
pub const AS_STAT_FAILURE: usize = 11;
pub const AS_ERROR: usize = 12;
pub const AS_ABORT: usize = 13;
pub const AS_ENUM_COUNT: usize = 14;

/// action_status_descr
pub const ACTION_STATUS_DESCR: [&str; AS_ENUM_COUNT] = [
    "action successful", "accessed since last update", "moved or deleted since last update", "whitelisted/ignored",
    "out of scope", "no matching rule", "entry type out of scope", "entry is in use/busy", "action already running",
    "skipped by scheduler", "incomplete metadata", "stat failure", "action error", "action aborted"];

/// action_feedback_t
pub const AF_NBR_OK: usize = 0;
pub const AF_NBR_NOK: usize = 1;
pub const AF_VOL_OK: usize = 2;
pub const AF_VOL_NOK: usize = 3;
pub const AF_TARGETED_OK: usize = 4;
pub const AF_TARGETED_NOK: usize = 5;
pub const AF_BLOCKS_OK: usize = 6;
pub const AF_BLOCKS_NOK: usize = 7;
pub const AF_ENUM_COUNT: usize = 8;

/// sched_status_e
pub const SCHED_OK: i32 = 0;
pub const SCHED_DELAY: i32 = 1;
pub const SCHED_SKIP_ENTRY: i32 = 2;
pub const SCHED_STOP_RUN: i32 = 3;
pub const SCHED_KILL_RUN: i32 = 4;

/// post_action_e
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PostAction {
    None,
    Update,
    /// one name of the entry removed (PA_RM_ONE)
    RmOne,
    /// the entry removed, all its names (PA_RM_ALL)
    RmAll,
    /// not C's: the path no longer named the entry the run checked (it
    /// was replaced after the check), nothing done; the entry is skipped
    /// and tagged invalid
    NotSame,
}

/// struct policy_iter: the candidates, from ENTRIES (IT_LIST) or, for the
/// policies on deleted entries, from SOFT_RM (IT_RMD)
enum PIter {
    List(Iter),
    Rmd(lamplighter_listmgr::get::RmList),
}

impl PIter {
    #[allow(clippy::too_many_arguments)]
    fn open(lmgr: &mut Lmgr, s: &lamplighter_listmgr::schema::Schema, deleted: bool, f: &mut Filter, sort: (u32, Sort),
            opt: IterOpt, mask: AttrMask, numbers: bool) -> Result<PIter, i32> {
        if deleted {
            lamplighter_listmgr::get::RmList::new(lmgr, s, Some(f), Some(sort), numbers).map(PIter::Rmd)
        } else {
            Iter::new_ext(lmgr, s, Some(f), Some(sort), Some(opt), mask, numbers).map(PIter::List)
        }
    }

    fn next(&mut self, lmgr: &mut Lmgr, s: &lamplighter_listmgr::schema::Schema, numbers: bool)
        -> Result<Option<(EntryId, AttrSet)>, i32> {
        match self {
            PIter::List(i) => i.next(lmgr, s, numbers),
            PIter::Rmd(i) => i.next(lmgr, s, numbers),
        }
    }

    /// iter_result_count: None for SOFT_RM (the entries returned count)
    fn result_count(&self) -> Option<u32> {
        match self {
            PIter::List(i) => Some(i.result_count() as u32),
            PIter::Rmd(_) => None,
        }
    }

    /// iter_cursor
    fn cursor(&self) -> Result<EntryId, i32> {
        match self {
            PIter::List(i) => i.cursor(),
            PIter::Rmd(_) => Err(DB_NOT_SUPPORTED),
        }
    }
}

// --- the workers' queue (queue.c) ----------------------------------------------

/// queue_item_t
pub struct QItem {
    pub id: EntryId,
    pub attrs: AttrSet,
    pub targeted: u64,
}

#[derive(Default)]
struct QState {
    items: VecDeque<QItem>,
    status: [u32; AS_ENUM_COUNT],
    feedback: [u64; AF_ENUM_COUNT],
    last_submitted: i64,
    last_unqueued: i64,
    last_ack: i64,
    nb_thr_waiting: u32,
}

/// entry_queue_t
pub struct Queue {
    size: usize,
    st: Mutex<QState>,
    not_empty: Condvar,
    not_full: Condvar,
}

/// RetrieveQueueStats
#[derive(Clone, Copy, Default)]
pub struct QueueStats {
    pub nb_thr_waiting: u32,
    pub nb_items: u32,
    pub last_submitted: i64,
    pub last_unqueued: i64,
    pub last_ack: i64,
    pub status: [u32; AS_ENUM_COUNT],
    pub feedback: [u64; AF_ENUM_COUNT],
}

impl Queue {
    pub fn new(size: u32) -> Queue {
        Queue { size: size.max(1) as usize, st: Mutex::new(QState::default()), not_empty: Condvar::new(),
                not_full: Condvar::new() }
    }

    /// Queue_Insert: waits for a free place
    fn insert(&self, item: QItem) {
        let mut st = lock(&self.st);
        while st.items.len() >= self.size {
            st = self.not_full.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.items.push_back(item);
        st.last_submitted = crate::now();
        self.not_empty.notify_one();
    }

    /// Queue_Get: waits for an entry
    fn get(&self) -> QItem {
        let mut st = lock(&self.st);
        st.nb_thr_waiting += 1;
        while st.items.is_empty() {
            st = self.not_empty.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.nb_thr_waiting -= 1;
        let item = st.items.pop_front().expect("not empty");
        st.last_unqueued = crate::now();
        self.not_full.notify_one();
        item
    }

    /// Queue_Acknowledge
    fn ack(&self, status: usize, feedback: &[u64; AF_ENUM_COUNT]) {
        let mut st = lock(&self.st);
        st.status[status] += 1;
        for (a, b) in st.feedback.iter_mut().zip(feedback) {
            *a += b;
        }
        st.last_ack = crate::now();
    }

    pub fn stats(&self) -> QueueStats {
        let st = lock(&self.st);
        QueueStats { nb_thr_waiting: st.nb_thr_waiting, nb_items: st.items.len() as u32,
                     last_submitted: st.last_submitted, last_unqueued: st.last_unqueued, last_ack: st.last_ack,
                     status: st.status, feedback: st.feedback }
    }
}

fn ack_count(t: &[u32; AS_ENUM_COUNT]) -> u32 {
    t.iter().sum()
}

/// skipped: AS_ACCESSED to AS_ALREADY
fn skipped_count(t: &[u32; AS_ENUM_COUNT]) -> u32 {
    t[AS_ACCESSED..=AS_ALREADY].iter().sum()
}

/// errors: AS_MISSING_MD to AS_ERROR
fn error_count(t: &[u32; AS_ENUM_COUNT]) -> u32 {
    t[AS_MISSING_MD..=AS_ERROR].iter().sum()
}

// --- the action parameters (rbh_params.c: a GLib hash table) --------------------

#[repr(C)]
struct GHashTableIter {
    dummy1: *mut c_void,
    dummy2: *mut c_void,
    dummy3: *mut c_void,
    dummy4: c_int,
    dummy5: c_int,
    dummy6: *mut c_void,
}

#[link(name = "glib-2.0")]
extern "C" {
    fn g_str_hash(v: *const c_void) -> u32;
    fn g_str_equal(a: *const c_void, b: *const c_void) -> c_int;
    fn g_hash_table_new_full(hash: unsafe extern "C" fn(*const c_void) -> u32,
                             eq: unsafe extern "C" fn(*const c_void, *const c_void) -> c_int,
                             key_destroy: Option<unsafe extern "C" fn(*mut c_void)>,
                             value_destroy: Option<unsafe extern "C" fn(*mut c_void)>) -> *mut c_void;
    fn g_hash_table_replace(t: *mut c_void, k: *mut c_void, v: *mut c_void) -> c_int;
    fn g_hash_table_lookup(t: *mut c_void, k: *const c_void) -> *mut c_void;
    fn g_hash_table_iter_init(it: *mut GHashTableIter, t: *mut c_void);
    fn g_hash_table_iter_next(it: *mut GHashTableIter, k: *mut *mut c_void, v: *mut *mut c_void) -> c_int;
    fn g_hash_table_destroy(t: *mut c_void);
}

unsafe extern "C" fn c_free(p: *mut c_void) {
    libc::free(p)
}

/// action_params_t: C's table (g_str_hash), so that the parameters are
/// listed, and substituted, in C's order
pub struct ParamTable(*mut c_void);

// SAFETY: the table is owned by one entry's context at a time
unsafe impl Send for ParamTable {}

impl ParamTable {
    pub fn new() -> ParamTable {
        ParamTable(std::ptr::null_mut())
    }

    /// rbh_param_set(override=true)
    pub fn set(&mut self, k: &[u8], v: &[u8]) {
        let (Ok(k), Ok(v)) = (CString::new(lamplighter_config::cstr(k)), CString::new(lamplighter_config::cstr(v)))
        else {
            return;
        };
        // SAFETY: a table of strdup'ed strings, freed by the table
        unsafe {
            if self.0.is_null() {
                self.0 = g_hash_table_new_full(g_str_hash, g_str_equal, Some(c_free), Some(c_free));
            }
            g_hash_table_replace(self.0, libc::strdup(k.as_ptr()) as *mut c_void,
                                 libc::strdup(v.as_ptr()) as *mut c_void);
        }
    }

    /// rbh_param_get
    pub fn get(&self, k: &[u8]) -> Option<Vec<u8>> {
        if self.0.is_null() {
            return None;
        }
        let k = CString::new(lamplighter_config::cstr(k)).ok()?;
        // SAFETY: the table's values are C strings
        unsafe {
            let v = g_hash_table_lookup(self.0, k.as_ptr() as *const c_void);
            if v.is_null() {
                None
            } else {
                Some(std::ffi::CStr::from_ptr(v as *const c_char).to_bytes().to_vec())
            }
        }
    }

    /// The pairs, in the table's order (rbh_params_foreach)
    pub fn entries(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut out = Vec::new();
        if self.0.is_null() {
            return out;
        }
        // SAFETY: iterating the table's C strings
        unsafe {
            let mut it: GHashTableIter = std::mem::zeroed();
            g_hash_table_iter_init(&mut it, self.0);
            let (mut k, mut v) = (std::ptr::null_mut(), std::ptr::null_mut());
            while g_hash_table_iter_next(&mut it, &mut k, &mut v) != 0 {
                out.push((std::ffi::CStr::from_ptr(k as *const c_char).to_bytes().to_vec(),
                          std::ffi::CStr::from_ptr(v as *const c_char).to_bytes().to_vec()));
            }
        }
        out
    }

    /// rbh_params_copy from the configuration's parameters
    pub fn copy_params(&mut self, p: &Params) {
        for (k, v) in p {
            self.set(k, v);
        }
    }

    /// rbh_params_serialize(RBH_PARAM_CSV): "k=v, k2=v2", commas escaped
    pub fn serialize(&self) -> Vec<u8> {
        self.serialize_ext(false)
    }

    /// rbh_params_serialize(RBH_PARAM_CSV [| RBH_PARAM_COMPACT]): with
    /// `compact`, "k=v,k2=v2"
    pub fn serialize_ext(&self, compact: bool) -> Vec<u8> {
        self.serialize_excl(compact, &[])
    }

    /// the same, without the parameters named in `exclude`
    /// (rbh_params_serialize's exclude set)
    pub fn serialize_excl(&self, compact: bool, exclude: &[&[u8]]) -> Vec<u8> {
        let esc = |s: &[u8]| -> Vec<u8> {
            let mut o = Vec::new();
            for &c in s {
                if c == b',' {
                    o.push(b'\\');
                }
                o.push(c);
            }
            o
        };
        let mut out = Vec::new();
        for (k, v) in self.entries() {
            if exclude.contains(&k.as_slice()) {
                continue;
            }
            if !out.is_empty() {
                out.extend_from_slice(if compact { b",".as_slice() } else { b", " });
            }
            out.extend_from_slice(&cat!(esc(&k), b"=", esc(&v)));
        }
        out
    }
}

impl Default for ParamTable {
    fn default() -> ParamTable {
        ParamTable::new()
    }
}

impl Drop for ParamTable {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: our table
            unsafe { g_hash_table_destroy(self.0) };
        }
    }
}

// --- schedulers (policy_sched.c, common_sched.c, sched_ratelimit.c) -------------

/// sched_tbf_state
struct Tbf {
    count_capacity: i32,
    size_capacity: i64,
    refill_period: i32,
    max_wait_counts: i32,
    refill: libc::timespec,
    count_tokens: i32,
    wait_counts: i32,
    size_tokens: i64,
}

fn getclock() -> libc::timespec {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime into our struct
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_COARSE, &mut ts) };
    ts
}

/// timediff: milliseconds from `a` to `b`
fn timediff(a: &libc::timespec, b: &libc::timespec) -> i64 {
    (b.tv_sec - a.tv_sec) as i64 * 1000 + (b.tv_nsec - a.tv_nsec) as i64 / 1_000_000
}

enum SchedKind {
    /// common.max_per_run
    MaxPerRun { max_count: AtomicU64, max_vol: AtomicU64, count: AtomicU64, vol: AtomicU64 },
    /// common.rate_limit
    RateLimit(Mutex<Tbf>),
}

/// struct sched_res_t
pub struct SchedRes {
    kind: SchedKind,
    queue: Mutex<VecDeque<Box<Ectx>>>,
    cv: Condvar,
    terminate: AtomicBool,
}

impl SchedRes {
    /// sched_init (the scheduler's sched_init_func)
    pub fn new(cfg: &SchedConfig) -> Option<SchedRes> {
        let kind = match *cfg {
            SchedConfig::MaxPerRun { max_count, max_vol } => SchedKind::MaxPerRun {
                max_count: AtomicU64::new(max_count), max_vol: AtomicU64::new(max_vol), count: AtomicU64::new(0),
                vol: AtomicU64::new(0),
            },
            SchedConfig::RateLimit { count_capacity, size_capacity, refill_period, max_wait_counts } => {
                // (sched_tbf_init: the default tokens until the first reset)
                SchedKind::RateLimit(Mutex::new(Tbf {
                    count_capacity, size_capacity, refill_period, max_wait_counts, refill: getclock(),
                    count_tokens: 100, wait_counts: 3600, size_tokens: 0,
                }))
            }
            SchedConfig::Sleeper { .. } => return None,
        };
        Some(SchedRes { kind, queue: Mutex::new(VecDeque::new()), cv: Condvar::new(), terminate: AtomicBool::new(false) })
    }

    /// sched_reset_func
    fn reset(&self) {
        match &self.kind {
            SchedKind::MaxPerRun { count, vol, .. } => {
                count.store(0, Ordering::SeqCst);
                vol.store(0, Ordering::SeqCst);
            }
            SchedKind::RateLimit(t) => {
                let mut t = lock(t);
                t.count_tokens = t.count_capacity;
                t.size_tokens = t.size_capacity;
                t.wait_counts = t.max_wait_counts;
                t.refill = getclock();
            }
        }
    }

    /// sched_schedule, for an entry with these attributes: SCHED_OK (go
    /// on with the entry), or another status
    fn schedule(&self, pol: &PolicyInfo, a: &AttrSet) -> i32 {
        let log = &pol.env.log;
        match &self.kind {
            SchedKind::MaxPerRun { max_count, max_vol, count, vol } => {
                let (mc, mv) = (max_count.load(Ordering::SeqCst), max_vol.load(Ordering::SeqCst));
                if mc != 0 && count.load(Ordering::SeqCst) >= mc {
                    logs::display(log, LVL_VERB, "max_per_run", format!("Max count reached ({mc}): stopping policy run")
                        .as_bytes());
                    return SCHED_STOP_RUN;
                }
                if mv != 0 && vol.load(Ordering::SeqCst) >= mv {
                    logs::display(log, LVL_VERB, "max_per_run", format!("Max volume reached ({mv}): stopping policy \
                        run").as_bytes());
                    return SCHED_STOP_RUN;
                }
                count.fetch_add(1, Ordering::SeqCst);
                if a.has(ATTR_INDEX_SIZE) {
                    vol.fetch_add(a.size, Ordering::SeqCst);
                }
                logs::display(log, LVL_DEBUG, "max_per_run", format!("Scheduling next step (curr counters: count={}, \
                    vol={})", count.load(Ordering::SeqCst), vol.load(Ordering::SeqCst)).as_bytes());
                SCHED_OK
            }
            SchedKind::RateLimit(t) => {
                let mut t = lock(t);
                let mut force_release = false;
                let now = getclock();
                if timediff(&t.refill, &now) >= t.refill_period as i64 {
                    t.count_tokens = t.count_capacity;
                    t.size_tokens += t.size_capacity;
                    if t.size_tokens > t.size_capacity {
                        t.size_tokens = t.size_capacity;
                    }
                    if t.max_wait_counts > 0 && t.wait_counts <= 0 {
                        force_release = true;
                        logs::display(log, LVL_DEBUG, "rate_limit", b"Delayed too many actions, releasing scheduler");
                    }
                    t.refill = now;
                }
                if !force_release && t.count_capacity > 0 && t.count_tokens <= 0 {
                    logs::display(log, LVL_DEBUG, "rate_limit", format!("Throttling after {} actions per {}ms \
                        happened", t.count_capacity, t.refill_period).as_bytes());
                    t.wait_counts -= 1;
                    return SCHED_DELAY;
                }
                if !force_release && t.size_capacity > 0 && t.size_tokens <= 0 {
                    logs::display(log, LVL_DEBUG, "rate_limit", &cat!(b"Throttling after ",
                        format_file_size(t.size_capacity as u64), format!(" per {}ms happened", t.refill_period)
                        .as_bytes()));
                    t.wait_counts -= 1;
                    return SCHED_DELAY;
                }
                t.wait_counts = t.max_wait_counts;
                if t.count_capacity > 0 {
                    t.count_tokens -= 1;
                }
                if t.size_capacity > 0 && a.has(ATTR_INDEX_SIZE) {
                    t.size_tokens -= a.size as i64;
                }
                SCHED_OK
            }
        }
    }
}

// --- the run's state ------------------------------------------------------------

/// action_summary_t
#[derive(Clone, Copy, Debug, Default)]
pub struct Summary {
    pub policy_start: i64,
    pub last_report: i64,
    pub action_ctr: Counters,
    pub skipped: u32,
    pub errors: u32,
}

/// policy_param_t
#[derive(Clone, Debug)]
pub struct RunParam {
    pub target: RunTarget,
    pub target_ctr: Counters,
    pub time_mod: Option<TimeMod>,
    pub action_params: Option<Params>,
}

/// What policy_info_t holds for a run
pub struct RunState {
    pub queue: Queue,
    pub progress: Mutex<Summary>,
    pub first_eligible: AtomicI64,
    pub stopping: AtomicBool,
    pub time_mod: Mutex<Option<TimeMod>>,
    pub trigger_params: Mutex<Option<Params>>,
    pub sched: Vec<SchedRes>,
}

impl RunState {
    pub fn new(queue_size: u32, sched: Vec<SchedRes>) -> RunState {
        RunState { queue: Queue::new(queue_size), progress: Mutex::new(Summary::default()),
                   first_eligible: AtomicI64::new(0), stopping: AtomicBool::new(false), time_mod: Mutex::new(None),
                   trigger_params: Mutex::new(None), sched }
    }
}

/// entry_context_t
pub struct Ectx {
    pub(crate) item: QItem,
    pub(crate) rule: Option<usize>,
    pub(crate) fileset: Option<usize>,
    pub(crate) fresh: AttrSet,
    prev: AttrSet,
    pub(crate) params: ParamTable,
    pub(crate) after_action: PostAction,
    time_save: i64,
    curr_sched: usize,
}

/// pass_status_e
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Eol,
    Limit,
    Aborted,
    Error,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn m(i: u32) -> u32 {
    mask(i)
}

fn match_source2str(m: i32) -> &'static str {
    match m {
        MS_NONE => "none",
        MS_CACHE_ONLY => "cache_only",
        MS_AUTO_ATTRS => "auto_update_attrs",
        MS_AUTO_ALL => "auto_update_all",
        MS_FORCE_UPDT => "force_update",
        _ => "?",
    }
}

/// need_update
fn need_update(method: i32, stdattr: u32) -> bool {
    method == MS_FORCE_UPDT || (method == MS_AUTO_ALL && stdattr != 0)
        || (method == MS_AUTO_ATTRS
            && stdattr & !(m(ATTR_INDEX_FULLPATH) | m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID)) != 0)
}

/// counter_reached_limit
fn reached_limit(c: &Counters, l: &Counters) -> bool {
    (l.count != 0 && c.count >= l.count) || (l.vol != 0 && c.vol >= l.vol) || (l.blocks != 0 && c.blocks >= l.blocks)
        || (l.targeted != 0 && c.targeted >= l.targeted)
}

/// counter_not_reached
pub fn not_reached(c: &Counters, t: &Counters) -> bool {
    (t.count != 0 && c.count < t.count) || (t.vol != 0 && c.vol < t.vol) || (t.blocks != 0 && c.blocks < t.blocks)
        || (t.targeted != 0 && c.targeted < t.targeted)
}

fn add(dst: &mut Counters, src: &Counters) {
    dst.count += src.count;
    dst.vol += src.vol;
    dst.blocks += src.blocks;
    dst.targeted += src.targeted;
}

/// BlocksOnOST: the blocks of a file on one OST. (C computed the stripes
/// left after the OST's index as unsigned: for a file with fewer full
/// stripes than the OST's index, that wrapped around to a huge count.
/// The OST then holds nothing of the file, or its last partial stripe.)
#[cfg_attr(not(feature = "lustre"), allow(dead_code))]
fn blocks_on_ost(log: &logs::LogState, blocks: u64, ost: u32, a: &AttrSet) -> u64 {
    let si = &a.stripe_info;
    if blocks == 0 || si.stripe_size == 0 {
        return 0;
    }
    let ssize = si.stripe_size as u64;
    if ssize % DEV_BSIZE != 0 {
        logs::display(log, LVL_CRIT, "BlocksOnOST", format!("Unexpected stripe_size value {ssize}: not a multiple of \
            DEV_BSIZE ({DEV_BSIZE})").as_bytes());
        return 0;
    }
    let Some(index) = (0..si.stripe_count as usize).find(|&i| a.stripe_items.get(i).is_some_and(|s| s.ost_idx == ost))
    else {
        return 0;
    };
    let count = si.stripe_count as u64;
    let full = blocks * DEV_BSIZE / ssize;
    let last = blocks * DEV_BSIZE % ssize;
    let index = index as u64;
    if full < index {
        return 0;
    }
    let mut match_full = (full - index) / count;
    let mut extra = 0;
    if (full - index) % count > 0 {
        match_full += 1;
    } else {
        extra = last.div_ceil(DEV_BSIZE);
    }
    match_full * (ssize / DEV_BSIZE) + extra
}

// the scheduler callback's database connection (one per thread)
thread_local! {
    static SCHED_DB: std::cell::RefCell<Option<Lmgr>> = const { std::cell::RefCell::new(None) };
}

impl PolicyInfo {
    fn rs(&self) -> &RunState {
        &self.run
    }

    fn dry_run(&self) -> bool {
        self.flags & RUNFLG_DRY_RUN != 0
    }

    fn ignore_policies(&self) -> bool {
        self.flags & RUNFLG_IGNORE_POL != 0
    }

    fn stopping(&self) -> bool {
        self.rs().stopping.load(Ordering::SeqCst)
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    pub(crate) fn numbers(&self) -> bool {
        self.env.g.uid_gid_as_numbers
    }

    fn mctx<'a>(&'a self, no_warning: bool, time_mod: Option<&'a TimeMod>) -> MatchCtx<'a> {
        MatchCtx { log: &self.env.log, uid_gid_as_numbers: self.numbers(), smi: self.descr.status_mgr, no_warning,
                   fs_path: &self.env.g.fs_path, reg: Some(self.env.schema.reg), time_mod }
    }

    /// policy_ack
    fn ack(&self, status: usize, a: &AttrSet, targeted: u64) {
        let mut fb = [0u64; AF_ENUM_COUNT];
        let size = if a.has(ATTR_INDEX_SIZE) { a.size } else { 0 };
        let blocks = if a.has(ATTR_INDEX_BLOCKS) { a.blocks } else { 0 };
        if status == AS_OK {
            fb[AF_NBR_OK] = 1;
            fb[AF_VOL_OK] = size;
            fb[AF_TARGETED_OK] = targeted;
            fb[AF_BLOCKS_OK] = blocks;
        } else {
            fb[AF_NBR_NOK] = 1;
            fb[AF_VOL_NOK] = size;
            fb[AF_TARGETED_NOK] = targeted;
            fb[AF_BLOCKS_NOK] = blocks;
        }
        self.rs().queue.ack(status, &fb);
    }

    /// get_sort_attr: the entry's value of the sort attribute, or -1
    fn get_sort_attr(&self, a: &AttrSet) -> i64 {
        let attr = lock(&self.config).lru_sort_attr;
        if attr == LRU_ATTR_NONE || !a.has(attr) {
            return -1;
        }
        if attr & ATTR_INDEX_FLG_SMINFO != 0 {
            let v = a.sm_info_of(attr & !ATTR_INDEX_FLG_SMINFO).unwrap_or(b"");
            return lamplighter_config::cvt::scan_int(v).1 as u32 as i32 as i64;
        }
        match attr {
            ATTR_INDEX_CREATION_TIME => a.creation_time as u32 as i32 as i64,
            ATTR_INDEX_LAST_MOD => a.last_mod as u32 as i32 as i64,
            ATTR_INDEX_LAST_ACCESS => a.last_access as u32 as i32 as i64,
            ATTR_INDEX_RM_TIME => a.rm_time as i32 as i64,
            ATTR_INDEX_SIZE => a.size as u32 as i32 as i64,
            _ => -1,
        }
    }

    /// set_max_time_attrs
    fn set_max_time_attrs(&self, a: &mut AttrSet, value: i64) {
        let attr = lock(&self.config).lru_sort_attr;
        let v = value as u64;
        let level = match attr {
            ATTR_INDEX_RM_TIME => 4,
            ATTR_INDEX_LAST_ACCESS => 3,
            ATTR_INDEX_LAST_MOD => 2,
            ATTR_INDEX_CREATION_TIME => 1,
            ATTR_INDEX_SIZE => {
                a.mask.set_index(ATTR_INDEX_SIZE);
                a.size = v;
                return;
            }
            _ if attr & ATTR_INDEX_FLG_SMINFO != 0 => {
                let k = (attr & !ATTR_INDEX_FLG_SMINFO) as usize;
                if a.sm_info.len() <= k {
                    a.sm_info.resize(k + 1, None);
                }
                a.sm_info[k] = Some((value as i32).to_string().into_bytes());
                a.mask.set_index(attr);
                return;
            }
            _ => panic!("Unsupported LRU sort attribute"),
        };
        if level >= 4 {
            a.mask.set_index(ATTR_INDEX_RM_TIME);
            a.rm_time = v as u32;
        }
        if level >= 3 {
            a.mask.set_index(ATTR_INDEX_LAST_ACCESS);
            a.last_access = v;
        }
        if level >= 2 {
            a.mask.set_index(ATTR_INDEX_LAST_MOD);
            a.last_mod = v;
        }
        a.mask.set_index(ATTR_INDEX_CREATION_TIME);
        a.creation_time = v;
    }

    /// sort_attr_name (pol_attrindex2name)
    fn sort_attr_name(&self) -> String {
        let attr = lock(&self.config).lru_sort_attr;
        attr_name(self, attr)
    }

    /// heuristic_end_of_list
    fn heuristic_end_of_list(&self, last_time: i64) -> bool {
        if self.ignore_policies() {
            return false;
        }
        if last_time <= 1 || last_time > crate::now() {
            return false;
        }
        let mut void = AttrSet::default();
        self.set_max_time_attrs(&mut void, last_time);
        let tm = *lock(&self.rs().time_mod);
        let ctx = self.mctx(false, tm.as_ref());
        if matching::policy_match_all(&ctx, self.env.pols, self.descr, &EntryId::default(), &void) == Match::NoMatch {
            self.display(LVL_DEBUG, format!("Optimization: entries with {} later than {} cannot match any policy \
                condition. Stop retrieving DB entries.", self.sort_attr_name(), last_time as u64).as_bytes());
            true
        } else {
            false
        }
    }

    /// check_limit
    fn check_limit(&self, ok: &Counters, errors: u32, limit: &Counters) -> bool {
        if self.flags & RUNFLG_NO_LIMIT != 0 {
            return false;
        }
        if reached_limit(ok, limit) {
            return true;
        }
        let total = ok.count + errors as u64;
        if total == 0 {
            return false;
        }
        let (pct_cfg, min) = {
            let c = lock(&self.config);
            (c.suspend_error_pct, c.suspend_error_min)
        };
        if pct_cfg > 0.0 && min > 0 && errors >= min {
            let pct = 100.0 * (errors as f32) as f64 / (total as f32) as f64;
            if pct >= pct_cfg {
                self.display(LVL_EVENT, format!("error count {errors} >= {min}, error rate {}% >= {} => suspending \
                    policy run", crate::policy::f2(pct), crate::policy::f2(pct_cfg)).as_bytes());
                return true;
            }
        }
        false
    }

    /// queue_stats2counters: (ok, nok, ack, errors, skipped)
    fn stats2counters(fb0: &[u64; AF_ENUM_COUNT], fb1: &[u64; AF_ENUM_COUNT], st0: &[u32; AS_ENUM_COUNT],
                      st1: &[u32; AS_ENUM_COUNT]) -> (Counters, Counters, u32, u32, u32) {
        let ok = Counters { count: fb1[AF_NBR_OK] - fb0[AF_NBR_OK], vol: fb1[AF_VOL_OK] - fb0[AF_VOL_OK],
                            blocks: fb1[AF_BLOCKS_OK] - fb0[AF_BLOCKS_OK],
                            targeted: fb1[AF_TARGETED_OK] - fb0[AF_TARGETED_OK] };
        let nok = Counters { count: fb1[AF_NBR_NOK] - fb0[AF_NBR_NOK], vol: fb1[AF_VOL_NOK] - fb0[AF_VOL_NOK],
                             blocks: fb1[AF_BLOCKS_NOK] - fb0[AF_BLOCKS_NOK],
                             targeted: fb1[AF_TARGETED_NOK] - fb0[AF_TARGETED_NOK] };
        (ok, nok, ack_count(st1) - ack_count(st0), error_count(st1) - error_count(st0),
         skipped_count(st1) - skipped_count(st0))
    }

    /// adaptive_check_delay_us
    fn adaptive_check_delay_us(&self, start: i64, processed: u64, in_flight: u64) -> u64 {
        const MSEC: u64 = 1000;
        const SEC: u64 = 1_000_000;
        let mut spent = SEC.wrapping_mul((crate::now() - start) as u64);
        if spent == 0 {
            spent = 100 * MSEC;
        }
        let delay = if processed > 0 {
            let per = spent / processed;
            let d = per * in_flight / 10;
            self.env.display(LVL_FULL, "adaptive_check_delay_us", format!("{processed} entries processed @ {} ms/ent, \
                {in_flight} in flight => check delay = 10% x {} ms = {} ms", crate::policy::f2((per as f32 / MSEC as f32)
                as f64), per * in_flight / MSEC, d / MSEC).as_bytes());
            d
        } else {
            self.env.display(LVL_FULL, "adaptive_check_delay_us", format!("No entry processed, {in_flight} in flight \
                => check delay = 10% x {} ms", spent / MSEC).as_bytes());
            spent / 10
        };
        delay.clamp(10 * MSEC, SEC)
    }

    /// check_queue_limit: whether the run must stop enqueuing
    fn check_queue_limit(&self, pushed: &Counters, fb0: &[u64; AF_ENUM_COUNT], st0: &[u32; AS_ENUM_COUNT],
                         target: &Counters) -> bool {
        loop {
            let s = self.rs().queue.stats();
            let (mut ok, nok, ack, mut errors, mut skipped) = Self::stats2counters(fb0, &s.feedback, st0, &s.status);
            let mut in_flight = *pushed;
            in_flight.count = in_flight.count.wrapping_sub(ack as u64);
            in_flight.vol = in_flight.vol.wrapping_sub(ok.vol + nok.vol);
            in_flight.blocks = in_flight.blocks.wrapping_sub(ok.blocks + nok.blocks);
            in_flight.targeted = in_flight.targeted.wrapping_sub(ok.targeted + nok.targeted);
            {
                let p = lock(&self.rs().progress);
                add(&mut ok, &p.action_ctr);
                skipped += p.skipped;
                errors += p.errors;
            }
            if self.check_limit(&ok, errors, target) {
                return true;
            }
            if in_flight.count == 0 {
                self.display(LVL_FULL, b"queue is empty");
                return false;
            }
            let mut pot = in_flight;
            add(&mut pot, &ok);
            self.display(LVL_FULL, format!("requests: OK + in flight = {}", pot.count).as_bytes());
            if self.check_limit(&pot, errors, target) {
                let start = lock(&self.rs().progress).policy_start;
                let d = self.adaptive_check_delay_us(start, ok.count + errors as u64 + skipped as u64, in_flight.count);
                self.display(LVL_DEBUG, format!("Limit potentially reached ({} requests successful, {} requests in \
                    queue, volume: {} done, {} in flight), waiting {}ms before re-checking.", ok.count, in_flight.count,
                    ok.vol, in_flight.vol, d / 1000).as_bytes());
                std::thread::sleep(std::time::Duration::from_micros(d));
                continue;
            }
            return false;
        }
    }

    /// report_progress
    fn report_progress(&self, cur: Option<(&[u64; AF_ENUM_COUNT], &[u64; AF_ENUM_COUNT], &[u32; AS_ENUM_COUNT],
                                         &[u32; AS_ENUM_COUNT])>) {
        let (mut ctr, mut errors, mut skipped) = match cur {
            Some((f0, f1, s0, s1)) => {
                let (ok, _, _, e, sk) = Self::stats2counters(f0, f1, s0, s1);
                (ok, e, sk)
            }
            None => (Counters::default(), 0, 0),
        };
        let (start, last) = {
            let p = lock(&self.rs().progress);
            add(&mut ctr, &p.action_ctr);
            skipped += p.skipped;
            errors += p.errors;
            (p.policy_start, p.last_report)
        };
        let interval = lock(&self.config).report_interval;
        if crate::now() - last >= interval {
            let spent = (crate::now() - start) as u32;
            if spent == 0 {
                return;
            }
            self.display(LVL_MAJOR, &cat!(b"Policy is running (started ", lamplighter_config::cvt::format_duration(
                spent as i64), format!(" ago): {} actions succeeded ({}/sec); volume: ", ctr.count,
                crate::policy::f2((ctr.count as f32 / spent as f32) as f64)).as_bytes(), format_file_size(ctr.vol),
                b" (", format_file_size(ctr.vol / spent as u64), format!("/sec); skipped: {skipped}; errors: {errors}")
                .as_bytes()));
            lock(&self.rs().progress).last_report = crate::now();
        }
    }

    /// wait_queue_empty
    fn wait_queue_empty(&self, submitted: u64, fb0: &[u64; AF_ENUM_COUNT], st0: &[u32; AS_ENUM_COUNT],
                        long_sleep: bool) -> ([u64; AF_ENUM_COUNT], [u32; AS_ENUM_COUNT]) {
        loop {
            let s = self.rs().queue.stats();
            let last_activity = s.last_submitted.max(s.last_unqueued).max(s.last_ack);
            let in_flight = (submitted + ack_count(st0) as u64).wrapping_sub(ack_count(&s.status) as u64) as u32;
            if s.nb_items > 0 || in_flight > 0 {
                let timeout = lock(&self.config).action_timeout;
                if timeout != 0 && crate::now() - last_activity > timeout {
                    self.display(LVL_MAJOR, format!("Policy run time-out: {in_flight} actions inactive for {}s",
                        (crate::now() - last_activity) as u32).as_bytes());
                    return (s.feedback, s.status);
                }
                self.report_progress(Some((fb0, &s.feedback, st0, &s.status)));
                self.display(LVL_DEBUG, format!("Waiting for the end of current pass: still {in_flight} entries in \
                    flight ({} in queue, {} being processed). Last action {}s ago.", s.nb_items,
                    in_flight.wrapping_sub(s.nb_items), (crate::now() - last_activity) as u32).as_bytes());
                if long_sleep {
                    crate::rh_sleep(CHECK_QUEUE_INTERVAL);
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(1000));
                }
            } else {
                self.display(LVL_DEBUG, b"End of current pass");
                return (s.feedback, s.status);
            }
        }
    }

    /// update_pass_stats
    fn update_pass_stats(&self, st0: &[u32; AS_ENUM_COUNT], st1: &[u32; AS_ENUM_COUNT], fb0: &[u64; AF_ENUM_COUNT],
                         fb1: &[u64; AF_ENUM_COUNT]) {
        let mut p = lock(&self.rs().progress);
        p.action_ctr.count += fb1[AF_NBR_OK] - fb0[AF_NBR_OK];
        p.action_ctr.vol += fb1[AF_VOL_OK] - fb0[AF_VOL_OK];
        p.action_ctr.blocks += fb1[AF_BLOCKS_OK] - fb0[AF_BLOCKS_OK];
        p.action_ctr.targeted += fb1[AF_TARGETED_OK] - fb0[AF_TARGETED_OK];
        p.skipped += skipped_count(st1) - skipped_count(st0);
        p.errors += error_count(st1) - error_count(st0);
    }

    // --- the request ---------------------------------------------------------

    fn fctx<'a>(&'a self, time_mod: Option<&'a TimeMod>) -> (filter::Ctx<'a, 'static>, bool) {
        (filter::Ctx { schema: self.env.schema, log: &self.env.log, fs_path: &self.env.g.fs_path,
                       smi: self.descr.status_mgr, time_mod }, self.numbers())
    }

    /// db_attr_mask
    fn db_attr_mask(&self, param: &RunParam) -> AttrMask {
        let env = self.env;
        let mut mk = AttrMask::NULL;
        // the entry's name and parent, for ListMgr_Remove to remove that
        // name. (C read them in FID builds only: in a POSIX build, an
        // entry removed by a policy left its name in NAMES for good, and a
        // hard link removed left both names, after a warning.)
        mk.std |= m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID);
        mk.std |= m(ATTR_INDEX_FULLPATH);
        if !self.descr.manage_deleted {
            if env.updt.md.when != UPDT_NEVER && env.updt.md.when != UPDT_ALWAYS {
                mk.std |= m(ATTR_INDEX_MD_UPDATE);
            }
            if cfg!(feature = "fid") && env.updt.path.when != UPDT_NEVER && env.updt.path.when != UPDT_ALWAYS {
                mk.std |= m(ATTR_INDEX_PATH_UPDATE);
            }
        }
        let lru = lock(&self.config).lru_sort_attr;
        if lru != LRU_ATTR_NONE {
            mk.set_index(lru);
        }
        mk.std |= m(ATTR_INDEX_SIZE);
        if param.target_ctr.blocks != 0 || param.target_ctr.targeted != 0 {
            mk.std |= m(ATTR_INDEX_BLOCKS);
        }
        if cfg!(feature = "lustre") && matches!(param.target, RunTarget::Pool(_) | RunTarget::Ost(_)) {
            mk.std |= m(ATTR_INDEX_STRIPE_INFO) | m(ATTR_INDEX_STRIPE_ITEMS);
        }
        mk = mk.or(&self.descr.scope_mask);
        mk = mk.or(&self.attrs_for_status(mk.status, false));
        mk = mk.or(&self.descr.run_attr_mask);
        mk = mk.or(&self.action_sm_mask());
        mk = mk.or(&env.pols.global_fileset_mask);
        if self.descr.manage_deleted {
            if let Some(smi) = self.descr.status_mgr {
                mk = mk.or(&env.schema.reg.smi(smi).softrm_table_mask);
            }
        }
        if mk.std & m(ATTR_INDEX_DEPTH) != 0 {
            mk.std |= m(ATTR_INDEX_FULLPATH);
        }
        mk
    }

    /// The status managers' attributes that the actions' commands and
    /// parameters name: "{checksum.output}", or "{output}" for the
    /// policy's own status manager. (C's params_mask knows only the
    /// standard placeholders: these values were never read from the
    /// database and were always empty, so lamplighter-cksum.sh without
    /// xattrs never saw the previous checksum and never found a change.
    /// Fixed.)
    fn action_sm_mask(&self) -> AttrMask {
        let mut mk = AttrMask::NULL;
        let reg = self.env.schema.reg;
        let own = self.descr.status_mgr.map(|si| reg.smi(si));
        let mut texts: Vec<Vec<u8>> = Vec::new();
        let add_action = |a: &Action, texts: &mut Vec<Vec<u8>>| {
            if let Action::Command(c) = a {
                texts.extend(c.iter().cloned());
            }
        };
        {
            let c = lock(&self.config);
            add_action(&c.action, &mut texts);
            texts.extend(c.action_params.iter().map(|(_, v)| v.clone()));
        }
        for r in &self.descr.rules {
            add_action(&r.action, &mut texts);
            texts.extend(r.params.iter().map(|(_, v)| v.clone()));
        }
        let pol = self.descr.name.to_ascii_lowercase();
        for fs in &self.env.pols.filesets {
            if let Some(fp) = fs.params.get(&pol) {
                texts.extend(fp.iter().map(|(_, v)| v.clone()));
            }
        }
        for t in &texts {
            let mut rest = t.as_slice();
            while let Some(o) = rest.iter().position(|&c| c == b'{') {
                rest = &rest[o + 1..];
                let Some(e) = rest.iter().position(|&c| c == b'}') else { break };
                let name = &rest[..e];
                for (k, info) in reg.attrs.iter().enumerate() {
                    let unprefixed = own.is_some_and(|o| info.smi == o.smi_index) && info.def.user_name.as_bytes() == name;
                    if info.user_attr_name == name || unprefixed {
                        mk.set_index(ATTR_INDEX_FLG_SMINFO | k as u32);
                    }
                }
                rest = &rest[e + 1..];
            }
        }
        mk
    }

    /// updt_attr_mask
    fn updt_attr_mask(&self) -> AttrMask {
        let mut mk = AttrMask::NULL;
        let lru = lock(&self.config).lru_sort_attr;
        if lru != LRU_ATTR_NONE {
            mk.set_index(lru);
        }
        mk = mk.or(&self.descr.scope_mask);
        mk = mk.or(&self.attrs_for_status(mk.status, true));
        mk = mk.or(&self.descr.run_attr_mask);
        if mk.std & m(ATTR_INDEX_DEPTH) != 0 {
            mk.std |= m(ATTR_INDEX_FULLPATH);
        }
        mk
    }

    /// attrs_for_status_mask
    fn attrs_for_status(&self, status: u32, fresh: bool) -> AttrMask {
        let mut out = AttrMask::NULL;
        for (i, smi) in self.env.schema.reg.instances.iter().enumerate() {
            if status & (1 << i) != 0 {
                out = out.or(if fresh { &smi.status_mask_fresh } else { &smi.status_mask_cached });
            }
        }
        out
    }

    /// entry2tgt_amount: Err when it cannot be told
    fn entry2tgt_amount(&self, param: &RunParam, a: &AttrSet) -> Result<Counters, ()> {
        let mut c = Counters { count: 1, ..Default::default() };
        if a.has(ATTR_INDEX_SIZE) {
            c.vol = a.size;
        } else if a.has(ATTR_INDEX_BLOCKS) {
            c.vol = a.blocks * DEV_BSIZE;
        }
        if a.has(ATTR_INDEX_BLOCKS) {
            c.blocks = a.blocks;
        }
        if param.target_ctr.targeted != 0 {
            if cfg!(feature = "lustre") {
                if let RunTarget::Pool(_) = param.target {
                    c.targeted = a.blocks;
                    return Ok(c);
                }
            }
            match param.target {
                RunTarget::Ost(i) if cfg!(feature = "lustre") => {
                    c.targeted = blocks_on_ost(&self.env.log, c.blocks, i, a);
                }
                RunTarget::None => {}
                _ => {
                    logs::display(&self.env.log, LVL_CRIT, "PolicyRun", b"unsupported targeted limit != OST");
                    return Err(());
                }
            }
        }
        Ok(c)
    }

    /// check_scan_done: Err(ENOENT) when no scan was ever done
    fn check_scan_done(&self, lmgr: &mut Lmgr) -> Result<(), i32> {
        if self.flags & RUNFLG_FORCE_RUN != 0 {
            return Ok(());
        }
        match lmgr.get_var(lamplighter_listmgr::lmgr::vars::LAST_SCAN_END_TIME) {
            Err(_) => {
                self.display(LVL_MAJOR, b"Full FS Scan has never been done. Policy ordering would be done on a partial \
                    list (use --force to apply the policy anyway).");
                Err(libc::ENOENT)
            }
            Ok(v) => {
                let t = lamplighter_config::cvt::scan_int(&v).1 as libc::time_t;
                // SAFETY: localtime_r into our struct
                let tm = unsafe {
                    let mut tm: libc::tm = std::mem::zeroed();
                    libc::localtime_r(&t, &mut tm);
                    tm
                };
                let head = if cfg!(feature = "changelogs") {
                    "Building policy list - last full FS Scan:"
                } else {
                    "Building policy list from last full FS Scan:"
                };
                self.display(LVL_EVENT, format!("{head} {:04}/{:02}/{:02} {:02}:{:02}:{:02}", 1900 + tm.tm_year,
                    tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec).as_bytes());
                Ok(())
            }
        }
    }

    /// set_target_filter
    fn set_target_filter(&self, param: &RunParam, f: &mut Filter, mk: &mut AttrMask) -> Result<(), i32> {
        let l = &self.env.log;
        let wild = |n: &[u8]| n.iter().any(|&c| c == b'*' || c == b'?');
        let like = |n: &[u8]| if wild(n) { Cmp::Like } else { Cmp::Equal };
        match &param.target {
            RunTarget::Fs | RunTarget::None => {
                self.display(LVL_MAJOR, b"Starting policy run");
                Ok(())
            }
            RunTarget::Ost(i) => {
                self.display(LVL_MAJOR, format!("Starting policy run on OST #{i}").as_bytes());
                mk.std |= m(ATTR_INDEX_STRIPE_INFO) | m(ATTR_INDEX_STRIPE_ITEMS);
                f.add(l, ATTR_INDEX_STRIPE_ITEMS, Cmp::Equal, FValue::Int(*i as i64), 0)
            }
            RunTarget::Pool(n) => {
                self.display(LVL_MAJOR, &cat!(b"Starting policy run on pool '", n, b"'"));
                mk.std |= m(ATTR_INDEX_STRIPE_INFO) | m(ATTR_INDEX_STRIPE_ITEMS);
                f.add(l, ATTR_INDEX_STRIPE_INFO, like(n), FValue::Str(Some(n.clone())), 0)
            }
            RunTarget::Projid(i) => {
                self.display(LVL_MAJOR, format!("Starting policy run on project #{i} files").as_bytes());
                mk.std |= m(ATTR_INDEX_PROJID);
                f.add(l, ATTR_INDEX_PROJID, Cmp::Equal, FValue::Int(*i as i64), 0)
            }
            RunTarget::User(n) | RunTarget::Group(n) => {
                let user = matches!(param.target, RunTarget::User(_));
                let (what, idx) = if user { ("user", ATTR_INDEX_UID) } else { ("group", ATTR_INDEX_GID) };
                self.display(LVL_MAJOR, &cat!(b"Starting policy run on '", n, format!("' {what} files").as_bytes()));
                mk.set_index(idx);
                let v = crate::policy::owner_value(l, self.numbers(), n, !user).map_err(|_| libc::EINVAL)?;
                f.add(l, idx, like(n), v, 0)
            }
            RunTarget::Class(n) => {
                self.display(LVL_MAJOR, &cat!(b"Starting policy run on fileclass '", n, b"'"));
                mk.set_index(ATTR_INDEX_FILECLASS);
                f.add(l, ATTR_INDEX_FILECLASS, like(n), FValue::Str(Some(n.clone())), 0)
            }
            RunTarget::File(_) => panic!("ERROR: file target type is supposed to be handled in a different function"),
        }
    }

    /// count_valid_rules
    fn count_valid_rules(&self, fc: &filter::Ctx, numbers: bool) -> usize {
        let recheck = lock(&self.config).recheck_ignored_entries;
        self.descr.rules.iter().filter(|r| {
            filter::cond2sql_ok(fc, &r.condition, numbers)
                || (!recheck && r.targets.iter().any(|&t| self.env.pols.filesets[t].matchable))
        }).count()
    }

    /// set_rule_filters
    fn set_rule_filters(&self, f: &mut Filter, fc: &filter::Ctx, numbers: bool) {
        let l = &self.env.log;
        if self.count_valid_rules(fc, numbers) == 0 {
            return;
        }
        let recheck = lock(&self.config).recheck_ignored_entries;
        let allow = if self.descr.manage_deleted { FILTER_FLAG_ALLOW_NULL } else { 0 };
        f.add_block(FILTER_FLAG_BEGIN_BLOCK);
        let mut actual = 0;
        for r in &self.descr.rules {
            let cond_valid = filter::cond2sql_ok(fc, &r.condition, numbers);
            let tc = if recheck { 0 } else { r.targets.iter().filter(|&&t| self.env.pols.filesets[t].matchable).count() };
            if !cond_valid && tc == 0 {
                continue;
            }
            f.add_block(if actual == 0 { FILTER_FLAG_BEGIN_BLOCK } else { FILTER_FLAG_BEGIN_BLOCK | FILTER_FLAG_OR });
            actual += 1;
            if cond_valid && filter::convert_boolexpr(fc, &r.condition, f, allow, BoolOp::And, numbers).is_err() {
                self.display(LVL_DEBUG, &cat!(b"Could not convert condition of rule '", r.id, b"' to simple filter."));
                if tc == 0 {
                    actual -= 1;
                    f.items.pop();
                    continue;
                }
            }
            if tc > 0 {
                if tc > 1 {
                    f.add_block(FILTER_FLAG_BEGIN_BLOCK);
                }
                let mut first = true;
                for &t in &r.targets {
                    let fs = &self.env.pols.filesets[t];
                    if fs.matchable {
                        let _ = f.add(l, ATTR_INDEX_FILECLASS, Cmp::Equal, FValue::Str(Some(fs.id.clone())),
                                      if first { 0 } else { FILTER_FLAG_OR });
                        first = false;
                    }
                }
                if tc > 1 {
                    f.add_block(FILTER_FLAG_END_BLOCK);
                }
            }
            f.add_block(FILTER_FLAG_END_BLOCK);
        }
        if actual > 0 {
            f.add_block(FILTER_FLAG_END_BLOCK);
        } else {
            f.items.pop();
        }
    }

    /// set_ignore_filters
    fn set_ignore_filters(&self, f: &mut Filter, fc: &filter::Ctx, numbers: bool) {
        let l = &self.env.log;
        if lock(&self.config).recheck_ignored_entries {
            return;
        }
        for (i, &fs) in self.descr.ignore_list.iter().enumerate() {
            let flags = if i == 0 { FILTER_FLAG_NOT_BEGIN | FILTER_FLAG_NOT_END } else { FILTER_FLAG_NOT };
            let _ = f.add(l, ATTR_INDEX_FILECLASS, Cmp::Equal, FValue::Str(Some(self.env.pols.filesets[fs].id.clone())),
                          flags);
        }
        for (i, w) in self.descr.whitelist.iter().enumerate() {
            let flags = if self.descr.manage_deleted && i == 0 {
                FILTER_FLAG_ALLOW_NULL | FILTER_FLAG_NOT
            } else {
                FILTER_FLAG_NOT
            };
            if filter::convert_boolexpr(fc, &w.expr, f, flags, BoolOp::And, numbers).is_err() {
                self.display(LVL_DEBUG, b"Could not convert 'ignore' rule to simple filter.");
                self.display(LVL_EVENT, b"Warning: 'ignore' rule is too complex and may affect policy run performance");
            }
        }
    }

    /// set_optim_filter
    fn set_optim_filter(&self, f: &mut Filter) {
        let (lru, order) = {
            let c = lock(&self.config);
            (c.lru_sort_attr, c.lru_sort_order)
        };
        let first = self.rs().first_eligible.load(Ordering::SeqCst);
        if lru == LRU_ATTR_NONE || first == 0 {
            return;
        }
        let comp = if order == SORT_ASC { Cmp::MoreThan } else { Cmp::LessThan };
        let _ = f.add(&self.env.log, lru, comp, FValue::Int(first as u32 as i64), 0);
        let sort_char = if order == SORT_ASC { ">=" } else { "<=" };
        let date = if lru == ATTR_INDEX_SIZE {
            (first as u64).to_string().into_bytes()
        } else {
            crate::policy::strftime(first)
        };
        self.display(LVL_EVENT, &cat!(format!("Optimization: considering entries with {} {sort_char} ",
            self.sort_attr_name()).as_bytes(), date));
    }

    /// execute_prepost_run_command: 0, or an error
    fn prepost_command(&self, cmd: Option<&Vec<Vec<u8>>>, pre: &str) -> i32 {
        use lamplighter_tools::exec;
        let Some(cmd) = cmd else { return 0 };
        let descr = format!("{pre}_run_command '{}'", String::from_utf8_lossy(&cmd[0]));
        let fs = lock(&self.env.fs).clone();
        let ctx = self.subst_ctx(None, None, &[], &fs.fsname, None);
        match exec::subst_shell_params(&ctx, cmd, &descr) {
            Err(_) => {
                self.display(LVL_MAJOR, &cat!(format!("Invalid {pre}_run_command: ").as_bytes(), cmd.join(&b' ')));
                -libc::EINVAL
            }
            Ok(c) => {
                self.display(LVL_MAJOR, &cat!(format!("Executing {pre}_run_command: ").as_bytes(), c.join(&b' ')));
                let log = self.env.log.clone();
                let rc = exec::execute_shell_command_cb(&self.env.log, &c,
                    &mut |stream, line| exec::cb_stderr_to_log(&log, LVL_EVENT, stream, line));
                if rc != 0 {
                    self.display(LVL_CRIT, format!("{pre}_run_command failed: {}", crate::strerror(-rc)).as_bytes());
                }
                rc
            }
        }
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn subst_ctx<'a>(&'a self, id: Option<&'a EntryId>, attrs: Option<&'a AttrSet>,
                     addl: &'a [(&'a [u8], Option<&'a [u8]>)], fsname: &'a [u8],
                     user: Option<&'a dyn Fn(&[u8]) -> Option<Vec<u8>>>) -> lamplighter_tools::exec::SubstCtx<'a> {
        lamplighter_tools::exec::SubstCtx { log: &self.env.log, reg: self.env.schema.reg, id, attrs, addl, fsname,
            fs_path: &self.env.g.fs_path, cfg_path: &self.env.cfg_path, user, smi: self.descr.status_mgr }
    }

    /// run_policy: 0, or an error (ENOENT: no list, ECANCELED: aborted)
    pub fn run_policy(&self, param: &RunParam, lmgr: &mut Lmgr) -> (i32, Summary) {
        *lock(&self.rs().time_mod) = param.time_mod;
        *lock(&self.rs().trigger_params) = param.action_params.clone();
        self.aborted.store(false, Ordering::SeqCst);
        self.rs().stopping.store(false, Ordering::SeqCst);
        *lock(&self.rs().progress) = Summary::default();
        if let RunTarget::File(path) = &param.target {
            return self.single_file_run(lmgr, param, path);
        }
        lock(&self.rs().progress).policy_start = crate::now();
        let summary = |s: &Self| *lock(&s.rs().progress);
        // (an early error: C returns no summary)
        if let Err(rc) = self.check_scan_done(lmgr) {
            return (rc, Summary::default());
        }
        let mut attr_mask = self.db_attr_mask(param);
        let (lru, order, db_limit, pre_cmd, post_cmd) = {
            let c = lock(&self.config);
            (c.lru_sort_attr, c.lru_sort_order, c.db_request_limit, c.pre_run_command.clone(), c.post_run_command.clone())
        };
        let sort = (lru, if order == SORT_ASC { Sort::Asc } else { Sort::Desc });
        let mut f = Filter::default();
        let (fc, numbers) = self.fctx(param.time_mod.as_ref());
        // the scope
        self.display(LVL_FULL, b"Converting scope to DB filter...");
        let allow = if self.descr.manage_deleted { FILTER_FLAG_ALLOW_NULL } else { 0 };
        if filter::convert_boolexpr(&fc, &self.descr.scope, &mut f, allow, BoolOp::And, numbers).is_err() {
            self.display(LVL_DEBUG, b"Could not convert policy scope to simple filter.");
            self.display(LVL_EVENT, b"Warning: scope definition is too complex and may affect policy run performance");
        }
        if !self.descr.manage_deleted {
            let _ = f.add(&self.env.log, ATTR_INDEX_INVALID, Cmp::Equal, FValue::Int(0), FILTER_FLAG_ALLOW_NULL);
        }
        if self.set_target_filter(param, &mut f, &mut attr_mask).is_err() {
            return (-1, Summary::default());
        }
        logs::flush_all();
        if !self.ignore_policies() {
            self.set_ignore_filters(&mut f, &fc, numbers);
            self.set_rule_filters(&mut f, &fc, numbers);
        }
        self.set_optim_filter(&mut f);
        let mut opt = IterOpt { list_count_max: if self.descr.manage_deleted { 0 } else { db_limit },
                                ..Default::default() };
        let mut it = match PIter::open(lmgr, self.env.schema, self.descr.manage_deleted, &mut f, sort, opt, attr_mask,
                                       numbers) {
            Ok(it) => Some(it),
            Err(_) => {
                self.display(LVL_CRIT, b"Error retrieving list of candidates from database. Policy run cancelled.");
                return (-1, Summary::default());
            }
        };
        lock(&self.rs().progress).last_report = crate::now();
        for (i, s) in self.rs().sched.iter().enumerate() {
            if !lock(&s.queue).is_empty() {
                logs::display(&self.env.log, LVL_MAJOR, "sched_reinit", b"Trying to reinitialize a non-empty queue");
                self.display(LVL_CRIT, format!("Failed to reinitialize scheduler #{i}").as_bytes());
                return (-libc::EINVAL, summary(self));
            }
            s.reset();
            s.terminate.store(false, Ordering::SeqCst);
        }
        if self.prepost_command(pre_cmd.as_ref(), "pre") != 0 {
            self.display(LVL_CRIT, b"Aborting policy run because pre_run_commmand failed");
            return (libc::ECANCELED, summary(self));
        }
        // in case the policy raises alerts
        lamplighter_config::logs::start_alert_batching(&self.env.g.fs_path);
        let (mut last_sort_time, mut nb_returned, mut total_returned) = (0i64, 0u32, 0u32);
        let mut rc;
        loop {
            self.report_progress(None);
            let st = self.fill_workers_queue(param, lmgr, &mut it, &mut opt, sort, &mut f, attr_mask,
                                             &mut last_sort_time, &mut nb_returned, &mut total_returned);
            rc = match st {
                Pass::Eol | Pass::Limit => 0,
                Pass::Aborted => libc::ECANCELED,
                Pass::Error => -1,
            };
            if st != Pass::Limit {
                break;
            }
            let p = summary(self);
            if self.check_limit(&p.action_ctr, p.errors, &param.target_ctr) {
                break;
            }
        }
        drop(it);
        lamplighter_config::logs::end_alert_batching(&self.env.log);
        let s = summary(self);
        self.prepost_command(post_cmd.as_ref(), "post");
        (rc, s)
    }

    /// fill_workers_queue
    #[allow(clippy::too_many_arguments)]
    fn fill_workers_queue(&self, param: &RunParam, lmgr: &mut Lmgr, it: &mut Option<PIter>, opt: &mut IterOpt,
                          sort: (u32, Sort), f: &mut Filter, attr_mask: AttrMask, last_sort_time: &mut i64,
                          cur_count: &mut u32, total_count: &mut u32) -> Pass {
        let s0 = self.rs().queue.stats();
        let (fb0, st0) = (s0.feedback, s0.status);
        let mut pushed = Counters::default();
        let mut st = Pass::Limit;
        let numbers = self.numbers();
        let (lru, order) = {
            let c = lock(&self.config);
            (c.lru_sort_attr, c.lru_sort_order)
        };
        loop {
            let next = match it.as_mut() {
                Some(i) => i.next(lmgr, self.env.schema, numbers),
                None => Ok(None),
            };
            if self.is_aborted() || self.stopping() {
                self.display(LVL_MAJOR, format!("Policy run {}, stop enqueuing requests.",
                    if self.is_aborted() { "aborted" } else { "stopping" }).as_bytes());
                st = if self.is_aborted() { Pass::Aborted } else { Pass::Eol };
                break;
            }
            let (id, attrs) = match next {
                Ok(Some(e)) => e,
                Ok(None) => {
                    // end of this request
                    let i = it.as_ref().expect("an iterator");
                    let selected = i.result_count().unwrap_or(*cur_count);
                    let cursor = match i.cursor() {
                        Ok(c) => Some(c),
                        Err(DB_NOT_SUPPORTED) => None,
                        Err(DB_NOT_EXISTS) if selected == 0 => None,
                        Err(DB_NOT_EXISTS) => {
                            self.display(LVL_CRIT, format!("Could not retrieve primary-key cursor after {selected} \
                                selected entries").as_bytes());
                            return Pass::Error;
                        }
                        Err(DB_INVALID_ARG) => {
                            self.display(LVL_CRIT, b"Invalid argument while retrieving primary-key cursor");
                            return Pass::Error;
                        }
                        Err(rc) => {
                            self.display(LVL_CRIT, format!("Unexpected error {rc} while retrieving primary-key cursor")
                                .as_bytes());
                            return Pass::Error;
                        }
                    };
                    *total_count += *cur_count;
                    if selected == 0 || opt.list_count_max == 0 || selected < opt.list_count_max {
                        self.display(LVL_FULL, format!("End of list ({} entries returned)", *total_count).as_bytes());
                        st = Pass::Eol;
                        break;
                    }
                    if lru != LRU_ATTR_NONE && self.heuristic_end_of_list(*last_sort_time) {
                        st = Pass::Eol;
                        break;
                    }
                    *it = None;
                    self.wait_queue_empty(pushed.count, &fb0, &st0, false);
                    opt.cursor = cursor;
                    let start = lock(&self.rs().progress).policy_start;
                    if !self.descr.manage_deleted && f.add_or_replace(&self.env.log, ATTR_INDEX_MD_UPDATE,
                        Cmp::LessThanStrict, FValue::Int(start as u32 as i64), FILTER_FLAG_ALLOW_NULL).is_err() {
                        return Pass::Error;
                    }
                    if lru != LRU_ATTR_NONE {
                        let comp = if order == SORT_ASC { Cmp::MoreThan } else { Cmp::LessThan };
                        if f.add_or_replace(&self.env.log, lru, comp, FValue::Int(*last_sort_time as u32 as i64),
                                            FILTER_FLAG_ALLOW_NULL).is_err() {
                            return Pass::Error;
                        }
                        self.display(LVL_DEBUG, format!("Performing new request with a limit of {} entries and {} {} \
                            {} and md_update < {start} ", opt.list_count_max, self.sort_attr_name(),
                            if order == SORT_ASC { ">=" } else { "<=" }, *last_sort_time as i32).as_bytes());
                    } else if let Some(c) = cursor {
                        self.display(LVL_DEBUG, format!("Performing new request with a limit of {} entries, id > {} \
                            and md_update < {start} ", opt.list_count_max, c.to_str()).as_bytes());
                    } else {
                        self.display(LVL_DEBUG, format!("Performing new request with a limit of {} entries and \
                            md_update < {start} ", opt.list_count_max).as_bytes());
                    }
                    *cur_count = 0;
                    match PIter::open(lmgr, self.env.schema, self.descr.manage_deleted, f, sort, *opt, attr_mask,
                                      numbers) {
                        Ok(i) => *it = Some(i),
                        Err(rc) => {
                            self.display(LVL_CRIT, format!("Error {rc} retrieving list of candidates from database. \
                                Policy run cancelled.").as_bytes());
                            return Pass::Error;
                        }
                    }
                    continue;
                }
                Err(rc) => {
                    self.display(LVL_CRIT, format!("Error {rc} getting next entry of iterator").as_bytes());
                    st = Pass::Error;
                    break;
                }
            };
            *cur_count += 1;
            let v = self.get_sort_attr(&attrs);
            if v != -1 {
                *last_sort_time = v;
            }
            let Ok(amount) = self.entry2tgt_amount(param, &attrs) else {
                self.display(LVL_MAJOR, format!("Failed to determine target amount for entry {}", id.to_str()).as_bytes());
                if self.check_queue_limit(&pushed, &fb0, &st0, &param.target_ctr) {
                    break;
                }
                continue;
            };
            self.rs().queue.insert(QItem { id, attrs, targeted: amount.targeted });
            add(&mut pushed, &amount);
            if self.check_queue_limit(&pushed, &fb0, &st0, &param.target_ctr) {
                break;
            }
        }
        let (fb1, st1) = self.wait_queue_empty(pushed.count, &fb0, &st0, true);
        self.update_pass_stats(&st0, &st1, &fb0, &fb1);
        st
    }

    /// single_file_run
    fn single_file_run(&self, lmgr: &mut Lmgr, param: &RunParam, path: &[u8]) -> (i32, Summary) {
        let s0 = self.rs().queue.stats();
        {
            let mut p = lock(&self.rs().progress);
            p.policy_start = crate::now();
            p.last_report = p.policy_start;
        }
        let id = match lock(&self.env.fs).path2id(&self.env.log, path) {
            Ok(id) => id,
            Err(rc) => return (rc, Summary::default()),
        };
        let mut attrs = AttrSet { mask: self.db_attr_mask(param), ..Default::default() };
        if let Err(rc) = lamplighter_listmgr::get::get(lmgr, self.env.schema, &id, &mut attrs, self.numbers()) {
            if rc == DB_NOT_EXISTS {
                self.display(LVL_MAJOR, &cat!(path, b": this entry is not known in database"));
            }
            return (libc::EINVAL, Summary::default());
        }
        self.process_entry(lmgr, QItem { id, attrs, targeted: 0 });
        let s1 = self.rs().queue.stats();
        self.update_pass_stats(&s0.status, &s1.status, &s0.feedback, &s1.feedback);
        (0, *lock(&self.rs().progress))
    }

    // --- an entry --------------------------------------------------------------

    /// update_entry
    fn update_entry(&self, lmgr: &mut Lmgr, id: &EntryId, a: &AttrSet) {
        let env = self.env;
        let mut tmp = a.clone();
        matching::match_classes(&env.log, env.schema, env.pols, &env.g.fs_path, self.numbers(), id, &mut tmp, None);
        tmp.mask.std &= !(m(ATTR_INDEX_STRIPE_INFO) | m(ATTR_INDEX_STRIPE_ITEMS));
        for i in 0..32 {
            if is_read_only_field(i) {
                tmp.mask.std &= !m(i);
            }
        }
        tmp.mask.std &= !m(ATTR_INDEX_CREATION_TIME);
        if let Err(rc) = lamplighter_listmgr::write::update(lmgr, env.schema, id, &tmp, self.numbers()) {
            logs::display(&env.log, LVL_CRIT, TAG, format!("Error {rc} updating entry in database.").as_bytes());
        }
    }

    /// invalidate_entry
    fn invalidate_entry(&self, lmgr: &mut Lmgr, id: &EntryId) {
        let mut a = AttrSet::default();
        a.mask.set_index(ATTR_INDEX_INVALID);
        a.invalid = true;
        if let Err(rc) = lamplighter_listmgr::write::update(lmgr, self.env.schema, id, &a, self.numbers()) {
            self.display(LVL_CRIT, format!("Error {rc} tagging entry as invalid in database.").as_bytes());
        }
    }

    /// check_current_actions: the entries whose status is the policy's
    /// status_current (with an action timeout, only those not updated for
    /// that long), read again from the filesystem and updated in the
    /// database: (the actions finished, the entries checked)
    pub(crate) fn check_current_actions(&self, lmgr: &mut Lmgr) -> Result<(u32, u32), i32> {
        let env = self.env;
        // nothing for the policies on deleted entries
        if self.descr.manage_deleted {
            return Ok((0, 0));
        }
        let (Some(current), Some(si)) = (self.descr.status_current, self.descr.status_mgr) else {
            return Ok((0, 0));
        };
        let numbers = self.numbers();
        // the path, the scope's attributes and what the statuses need
        let mut mask = AttrMask::NULL;
        mask.set_index(ATTR_INDEX_FULLPATH);
        mask.set_index(ATTR_INDEX_PATH_UPDATE);
        mask = mask.or(&self.descr.scope_mask);
        mask = mask.or(&self.attrs_for_status(mask.status, false));
        let mut f = Filter::default();
        let timeout = lock(&self.config).action_timeout;
        if timeout > 0 {
            let _ = f.add(&env.log, ATTR_INDEX_MD_UPDATE, Cmp::LessThan, FValue::Int(crate::now() - timeout),
                          FILTER_FLAG_ALLOW_NULL);
        }
        let _ = f.add(&env.log, ATTR_INDEX_FLG_STATUS | si, Cmp::Equal, FValue::Str(Some(current.as_bytes().to_vec())),
                      0);
        let _ = f.add(&env.log, ATTR_INDEX_INVALID, Cmp::NotEqual, FValue::Int(1), FILTER_FLAG_ALLOW_NULL);
        let mut it = match Iter::new_ext(lmgr, env.schema, Some(&mut f), None, None, mask, numbers) {
            Ok(it) => it,
            Err(_) => {
                self.display(LVL_CRIT, b"Error retrieving the list of current actions.Recovery cancelled.");
                return Err(-1);
            }
        };
        let (mut total, mut finished) = (0u32, 0u32);
        let rc = loop {
            let (id, attrs) = match it.next(lmgr, env.schema, numbers) {
                Ok(Some(x)) => x,
                Ok(None) => break DB_END_OF_LIST,
                Err(rc) => break rc,
            };
            total += 1;
            let path = lamplighter_config::cstr(&attrs.fullpath).to_vec();
            if attrs.has(ATTR_INDEX_FULLPATH) {
                self.display(LVL_VERB, &cat!(b"Updating status of '", path.as_slice(), b"'..."));
            }
            // the entry read again (fresh attributes, whatever the policy says)
            let item = QItem { id: id.clone(), attrs: attrs.clone(), targeted: 0 };
            let mut new = attrs;
            if self.check_entry(lmgr, &item, &mut new, MS_FORCE_UPDT) == AS_OK {
                let k = si as usize;
                if new.mask.status & (1 << k) != 0 {
                    let st = new.status.get(k).cloned().flatten().unwrap_or_default();
                    if st != current.as_bytes() {
                        self.display(LVL_EVENT, &cat!(b"status of '", path.as_slice(), b"' changed: now '",
                            st.as_slice(), b"'"));
                        finished += 1;
                    } else {
                        self.display(LVL_EVENT, &cat!(b"status of '", path.as_slice(), b"' is still '",
                            st.as_slice(), b"'"));
                    }
                }
                self.update_entry(lmgr, &id, &new);
            }
        };
        if rc != DB_END_OF_LIST {
            self.display(LVL_CRIT, format!("Error {rc} getting next entry of iterator").as_bytes());
            return Err(-1);
        }
        Ok((finished, total))
    }

    /// The check of the outstanding actions, at the start and every
    /// check_actions_interval (trigger_check_thr's)
    pub(crate) fn check_outstanding(&self, lmgr: &mut Lmgr) {
        self.display(LVL_EVENT, b"Checking status of outstanding actions...");
        match self.check_current_actions(lmgr) {
            Err(_) => self.display(LVL_CRIT, b"Error checking outstanding action status"),
            Ok((reset, total)) => self.display(LVL_EVENT,
                format!("{reset} actions finished / {total} total").as_bytes()),
        }
    }

    /// check_entry: the entry's attributes read again, as `method` says
    fn check_entry(&self, lmgr: &mut Lmgr, item: &QItem, new: &mut AttrSet, method: i32) -> usize {
        let env = self.env;
        if method == MS_NONE || method == MS_CACHE_ONLY {
            return AS_OK;
        }
        let updt = self.updt_attr_mask();
        let mut updated = false;
        self.display(LVL_FULL, format!("Updating info about {}", item.id.to_str()).as_bytes());
        // a path to reach it
        #[cfg(feature = "fid")]
        let stat_path = lock(&env.fs).fid_path(&item.id);
        #[cfg(not(feature = "fid"))]
        let stat_path = if item.attrs.has(ATTR_INDEX_FULLPATH) {
            item.attrs.fullpath.clone()
        } else {
            self.display(LVL_DEBUG, b"No path to access entry. Tagging it invalid.");
            self.invalidate_entry(lmgr, &item.id);
            return AS_MISSING_MD;
        };
        // the database's creation time wins
        if item.attrs.has(ATTR_INDEX_CREATION_TIME) {
            new.mask.set_index(ATTR_INDEX_CREATION_TIME);
            new.creation_time = item.attrs.creation_time;
        }
        if need_update(method, updt.std & POSIX_ATTR_MASK) {
            self.display(LVL_FULL, format!("Updating POSIX info of {}", item.id.to_str()).as_bytes());
            let st = match lstat(&stat_path) {
                Ok(st) => st,
                Err(e) => {
                    self.display(LVL_DEBUG, &cat!(b"lstat() failed on ", stat_path, b". Skipping it."));
                    self.invalidate_entry(lmgr, &item.id);
                    return if e == libc::ENOENT { AS_MOVED } else { AS_STAT_FAILURE };
                }
            };
            #[cfg(not(feature = "fid"))]
            {
                let fs_key = lock(&env.fs).fs_key;
                if st.st_ino as u64 != item.id.inode || fs_key != item.id.fs_key {
                    logs::display(&env.log, LVL_DEBUG, "check_posix_id", &cat!(b"Inode of ", stat_path,
                        format!(" changed: old=<{},{}>, new=<{},{}>. Tagging it invalid.", item.id.inode, item.id.fs_key,
                        st.st_ino, fs_key).as_bytes()));
                    self.invalidate_entry(lmgr, &item.id);
                    return AS_MOVED;
                }
            }
            lamplighter_listmgr::attrset::stat2attrs(&st, new, self.numbers(),
                lamplighter_config::reload::setting::last_access_only_atime(env.g.last_access_only_atime));
            updated = true;
            #[cfg(feature = "lustre")]
            if env.g.lustre_projid {
                self.display(LVL_FULL, format!("Updating lustre projid of {}", item.id.to_str()).as_bytes());
                let rc = lamplighter_listmgr::lustre::project_get_id(&env.log, &stat_path);
                if rc < 0 {
                    self.display(LVL_MAJOR, &cat!(b"Failed to get lustre projid for ", stat_path,
                        format!(": error {rc}").as_bytes()));
                } else {
                    self.display(LVL_FULL, format!("Updating projid of {}: projid={rc}", item.id.to_str()).as_bytes());
                    new.mask.set_index(ATTR_INDEX_PROJID);
                    new.projid = rc as u32;
                }
            }
        }
        if need_update(method, updt.std & (m(ATTR_INDEX_FULLPATH) | m(ATTR_INDEX_NAME))) {
            self.display(LVL_FULL, format!("Updating path info of {}", item.id.to_str()).as_bytes());
            #[cfg(feature = "fid")]
            {
                let mount = lock(&env.fs).mount_point.clone();
                match crate::path_check_update(&env.log, &mount, &item.id, &stat_path, new, &updt) {
                    crate::PathCheck::Updated => updated = true,
                    crate::PathCheck::NoChange => {}
                    crate::PathCheck::Orphan => return AS_MOVED,
                }
            }
        }
        lamplighter_listmgr::attrset::merge(env.schema, new, &item.attrs, false);
        // the status, when the scope depends on it
        if let Some(si) = self.descr.status_mgr {
            let smi = env.schema.reg.smi(si);
            if crate::status::has_get_status(smi) && need_update(method, updt.status & (1 << smi.smi_index)) {
                self.display(LVL_FULL, format!("Updating status info of {}", item.id.to_str()).as_bytes());
                let live = lamplighter_config::reload::sm_configs();
                let cfg = live.as_deref().unwrap_or(&env.sm_cfgs).get(si as usize).cloned()
                    .unwrap_or(lamplighter_config::smcfg::SmConfig::None);
                let input = new.clone();
                let rc = crate::status::get_status(&env.log, smi, &cfg, &item.id, &stat_path, &env.g.fs_path, &input,
                                                   new);
                if rc == -libc::ENOTSUP {
                    self.display(LVL_DEBUG, format!("Entry {} ignored by {} status manager: skipping it.",
                        item.id.to_str(), smi.sm.name).as_bytes());
                    return AS_BAD_TYPE;
                } else if rc != 0 {
                    self.display(LVL_MAJOR, format!("Failed to get status for {} ({} status manager): error {rc}",
                        item.id.to_str(), smi.sm.name).as_bytes());
                    return AS_ERROR;
                }
                updated = true;
            }
        }
        if updated {
            if lamplighter_listmgr::get::generate_target(env.schema, &env.log, new, &updt) != 0 {
                self.display(LVL_DEBUG, b"Failed to compute generated fields");
            }
            new.mask.set_index(ATTR_INDEX_MD_UPDATE);
            new.md_update = crate::now() as u32;
        }
        AS_OK
    }

    /// check_entry_times
    fn check_entry_times(&self, lmgr: &mut Lmgr, id: &EntryId, old: &AttrSet, new: &AttrSet) -> usize {
        let lru = lock(&self.config).lru_sort_attr;
        if self.descr.manage_deleted {
            if lru == ATTR_INDEX_RM_TIME && !old.has(ATTR_INDEX_RM_TIME) {
                self.display(LVL_VERB, b"rm_time attribute is not set for deleted entry: skipping it");
                return AS_MISSING_MD;
            }
            return AS_OK;
        }
        if lru != LRU_ATTR_NONE {
            let (v1, v2) = (self.get_sort_attr(old), self.get_sort_attr(new));
            if v1 == -1 || v2 == -1 {
                self.display(LVL_VERB, format!("Cannot determine if sort criteria value changed (missing attribute \
                    '{}'): skipping entry.", self.sort_attr_name()).as_bytes());
                self.update_entry(lmgr, id, new);
                return AS_MISSING_MD;
            } else if v1 != v2 {
                self.display(LVL_DEBUG, &cat!(old.fullpath.as_slice(),
                    b" has been accessed/modified since last md update. Skipping entry."));
                self.update_entry(lmgr, id, new);
                return AS_ACCESSED;
            }
            if (lru == ATTR_INDEX_LAST_ACCESS || lru == ATTR_INDEX_LAST_MOD) && old.has(ATTR_INDEX_SIZE)
                && new.has(ATTR_INDEX_SIZE) && old.size != new.size {
                self.display(LVL_DEBUG, &cat!(old.fullpath.as_slice(),
                    b" has been modified since last md update (size changed). Skipping entry."));
                self.update_entry(lmgr, id, new);
                return AS_ACCESSED;
            }
        }
        AS_OK
    }

    /// refresh_and_match_entry
    fn refresh_and_match(&self, lmgr: &mut Lmgr, e: &mut Ectx, method: i32) -> usize {
        let env = self.env;
        self.display(LVL_FULL, &cat!(b"Checking if entry ", e.item.attrs.fullpath.as_slice(),
            format!(" matches policy rules (mode={})", match_source2str(method)).as_bytes()));
        if !self.descr.manage_deleted {
            let rc = self.check_entry(lmgr, &e.item, &mut e.fresh, method);
            if rc != AS_OK {
                return rc;
            }
        }
        lamplighter_listmgr::attrset::merge(env.schema, &mut e.fresh, &e.item.attrs, false);
        let path = e.fresh.fullpath.clone();
        let tag = self.descr.name.clone();
        e.fresh.mask.set_index(ATTR_INDEX_INVALID);
        e.fresh.invalid = false;
        // still in the scope?
        let sctx = self.mctx(self.descr.manage_deleted, None);
        match matching::entry_matches(&sctx, &e.item.id, &e.fresh, &self.descr.scope) {
            Match::Match => {}
            Match::NoMatch => {
                self.display(LVL_DEBUG, &cat!(b"Entry ", path, b" doesn't match scope of policy '", tag, b"'."));
                if !self.descr.manage_deleted {
                    self.update_entry(lmgr, &e.item.id, &e.fresh);
                }
                return AS_OUT_OF_SCOPE;
            }
            _ => {
                if !self.descr.manage_deleted {
                    self.display(LVL_MAJOR, &cat!(b"Warning: cannot determine if entry ", path,
                        b" matches the scope of policy '", tag, b"': skipping it."));
                    self.update_entry(lmgr, &e.item.id, &e.fresh);
                    return AS_MISSING_MD;
                }
                self.display(LVL_DEBUG, &cat!(b"Cannot determine if entry ", path, b" matches the scope of policy '",
                    tag, b"'. Continuing anyway."));
            }
        }
        if !self.ignore_policies() && method != MS_NONE {
            let wctx = self.mctx(false, None);
            let (wm, fs) = matching::is_whitelisted(&wctx, env.pols, self.descr, &e.item.id, &e.fresh);
            e.fileset = fs;
            if wm == Match::Match {
                let what = fs.map_or(b"(ignore rule)".to_vec(), |f| env.pols.filesets[f].id.clone());
                self.display(LVL_DEBUG, &cat!(b"Entry ", path, b" matches ignored target ", what, b"."));
                if !self.descr.manage_deleted {
                    self.update_entry(lmgr, &e.item.id, &e.fresh);
                }
                return AS_WHITELISTED;
            } else if wm != Match::NoMatch {
                self.display(LVL_MAJOR, &cat!(b"Warning: cannot determine if entry ", path,
                    b" is whitelisted: skipping it."));
                if !self.descr.manage_deleted {
                    self.update_entry(lmgr, &e.item.id, &e.fresh);
                }
                return AS_MISSING_MD;
            }
            let rc = self.check_entry_times(lmgr, &e.item.id, &e.item.attrs, &e.fresh);
            if rc != AS_OK {
                return rc;
            }
        }
        let rctx = self.mctx(false, None);
        match matching::policy_case(&rctx, env.pols, self.descr, &e.item.id, &e.fresh) {
            None => {
                e.rule = None;
                e.fileset = None;
                self.display(LVL_DEBUG, &cat!(b"Entry ", path, b" matches no policy rule"));
                if !self.descr.manage_deleted {
                    self.update_entry(lmgr, &e.item.id, &e.fresh);
                }
                return AS_NO_POLICY;
            }
            Some((r, fs)) => {
                e.rule = Some(r);
                e.fileset = fs;
            }
        }
        if self.ignore_policies() || method == MS_NONE {
            return AS_OK;
        }
        let rule = &self.descr.rules[e.rule.expect("a rule")];
        let tm = *lock(&self.rs().time_mod);
        let cctx = self.mctx(false, tm.as_ref());
        match matching::entry_matches(&cctx, &e.item.id, &e.fresh, &rule.condition) {
            Match::Match => {
                self.display(LVL_DEBUG, &cat!(b"Entry ", path, b" matches the condition for policy rule '", rule.id,
                    b"'."));
                AS_OK
            }
            Match::NoMatch => {
                self.display(LVL_DEBUG, &cat!(b"Entry ", path, b" doesn't match condition for policy rule '", rule.id,
                    b"'"));
                if !self.descr.manage_deleted {
                    self.update_entry(lmgr, &e.item.id, &e.fresh);
                }
                AS_WHITELISTED
            }
            _ => {
                self.display(LVL_MAJOR, &cat!(b"Warning: cannot determine if entry ", path,
                    b" matches the condition for policy rule '", rule.id, b"': skipping it."));
                if !self.descr.manage_deleted {
                    self.update_entry(lmgr, &e.item.id, &e.fresh);
                }
                AS_MISSING_MD
            }
        }
    }

    /// build_action_params: Err on a substitution that fails
    fn build_action_params(&self, e: &mut Ectx) -> Result<(), ()> {
        let env = self.env;
        let mut p = ParamTable::new();
        p.copy_params(&lock(&self.config).action_params);
        if let Some(t) = lock(&self.rs().trigger_params).as_ref() {
            p.copy_params(t);
        }
        let rule = e.rule.map(|r| &self.descr.rules[r]);
        if let Some(r) = rule {
            p.copy_params(&r.params);
        }
        let fileset = e.fileset.map(|f| &env.pols.filesets[f]);
        if let Some(fs) = fileset {
            if let Some(fp) = fs.params.get(&self.descr.name.to_ascii_lowercase()) {
                p.copy_params(fp);
            }
        }
        let mut addl: Vec<(&[u8], Option<&[u8]>)> = Vec::new();
        if let Some(r) = rule {
            addl.push((b"rule", Some(&r.id)));
        }
        if let Some(fs) = fileset {
            addl.push((b"fileclass", Some(&fs.id)));
        }
        let fsname = lock(&env.fs).fsname.clone();
        for (k, v) in p.entries() {
            let descr = format!("parameter {}='{}'", String::from_utf8_lossy(&k), String::from_utf8_lossy(&v));
            let new = {
                let user = |name: &[u8]| p.get(name);
                let ctx = self.subst_ctx(Some(&e.item.id), Some(&e.fresh), &addl, &fsname, Some(&user));
                lamplighter_tools::exec::subst_params_ext(&ctx, &v, &descr, false, false)
            };
            let Some(new) = new else { return Err(()) };
            p.set(&k, &new);
        }
        e.params = p;
        Ok(())
    }

    /// policy_action: 0 or an error. A dry run stops here: no action is
    /// reached.
    fn policy_action(&self, e: &mut Ectx, method: i32) -> i32 {
        e.after_action = if method == MS_NONE || method == MS_CACHE_ONLY { PostAction::None } else { PostAction::Update };
        let report = lock(&self.config).report_actions;
        self.display(if report { LVL_EVENT } else { LVL_DEBUG }, &cat!(
            format!("{}Executing policy action on: {} (", if self.dry_run() { "(dry-run) " } else { "" },
            e.item.id.nobrace()).as_bytes(), e.fresh.fullpath.as_slice(), b")"));
        if self.env.log.debug_level() >= LVL_DEBUG {
            self.display(LVL_DEBUG, &cat!(format!("{}: action_params: ", e.item.id.to_str()).as_bytes(),
                e.params.serialize()));
        }
        if self.dry_run() {
            return 0;
        }
        let action = match e.rule.map(|r| &self.descr.rules[r].action) {
            Some(a) if *a != Action::Unset => a.clone(),
            _ => lock(&self.config).action.clone(),
        };
        self.run_action(e, &action)
    }

    /// log_action_success
    fn log_action_success(&self, a: &AttrSet, rule: Option<usize>, fileset: Option<usize>, sort_time: i64) {
        let report = lock(&self.config).report_actions;
        if self.env.log.debug_level() < LVL_DEBUG && !report {
            return;
        }
        let lru = lock(&self.config).lru_sort_attr;
        let rule_id = rule.map_or(b"(null)".to_vec(), |r| self.descr.rules[r].id.clone());
        let mut s = cat!(self.descr.name.as_slice(), b" success for '", a.fullpath.as_slice(), b"', matching rule '",
            rule_id, b"'");
        if let Some(f) = fileset {
            s.extend_from_slice(&cat!(b" (fileset=", self.env.pols.filesets[f].id.as_slice(), b")"));
        }
        if lru != LRU_ATTR_NONE {
            if sort_time > 0 {
                s.extend_from_slice(&cat!(format!(", {} ", self.sort_attr_name()).as_bytes(),
                    format_duration_float(crate::now() - sort_time), b" ago"));
            } else {
                s.extend_from_slice(format!(", {} <none>", self.sort_attr_name()).as_bytes());
            }
        }
        let size = format_file_size(a.size);
        let stripes = if cfg!(feature = "lustre") && a.has(ATTR_INDEX_STRIPE_ITEMS) {
            Some(if a.stripe_items.is_empty() {
                b"(none)".to_vec()
            } else {
                a.stripe_items.iter().map(|x| format!("ost#{}: {}", x.ost_idx, x.obj_id as u32))
                    .collect::<Vec<_>>().join(", ").into_bytes()
            })
        } else {
            None
        };
        self.display(LVL_DEBUG, &cat!(s.as_slice(), b", size=", size, if stripes.is_some() { b" stored on ".as_slice() }
            else { b"" }, stripes.as_deref().unwrap_or(b"")));
        if report {
            s.extend_from_slice(format!(" | size={}", a.size).as_bytes());
            if lru != LRU_ATTR_NONE {
                s.extend_from_slice(format!(", {}={}", self.sort_attr_name(), sort_time as u32).as_bytes());
            }
            if let Some(st) = &stripes {
                s.extend_from_slice(&cat!(b", stripes=", st));
            }
            logs::report(&self.env.log, &s);
        }
    }

    /// action_fini
    fn action_fini(&self, rc: i32, lmgr: &mut Lmgr, e: Box<Ectx>) {
        if rc != 0 {
            let err = if rc < 0 { crate::strerror(-rc) } else { "command execution failed".to_string() };
            self.display(LVL_DEBUG, &cat!(b"Error applying action on entry ", e.fresh.fullpath.as_slice(), b": ",
                err.as_bytes()));
            if !self.descr.manage_deleted {
                self.update_entry(lmgr, &e.item.id, &e.fresh);
            }
            self.ack(AS_ERROR, &e.item.attrs, e.item.targeted);
            return;
        }
        // (not C's) the action found another entry at the path: nothing
        // was done, the entry is skipped and tagged invalid (the next scan
        // or changelog record puts it right)
        if e.after_action == PostAction::NotSame {
            if !self.descr.manage_deleted {
                self.invalidate_entry(lmgr, &e.item.id);
            }
            self.ack(AS_MOVED, &e.item.attrs, e.item.targeted);
            return;
        }
        self.log_action_success(&e.prev, e.rule, e.fileset, e.time_save);
        let removed = |s: &Self, r: Result<(), i32>| if let Err(rc) = r {
            s.display(LVL_CRIT, format!("Error {rc} removing entry from database.").as_bytes());
        };
        if self.descr.manage_deleted {
            // the other actions are ignored for removed entries
            if matches!(e.after_action, PostAction::RmOne | PostAction::RmAll) {
                removed(self, lamplighter_listmgr::remove::soft_remove_discard(lmgr, &e.item.id));
            }
        } else {
            match e.after_action {
                PostAction::None | PostAction::NotSame => {}
                PostAction::Update => self.update_entry(lmgr, &e.item.id, &e.fresh),
                PostAction::RmOne => {
                    // the last name: from the database's attributes
                    let last = e.prev.has(ATTR_INDEX_NLINK) && e.prev.nlink <= 1;
                    removed(self, lamplighter_listmgr::write::remove(lmgr, &e.item.id, Some(&e.item.attrs), last));
                }
                PostAction::RmAll => {
                    removed(self, lamplighter_listmgr::write::remove(lmgr, &e.item.id, Some(&e.item.attrs), true));
                }
            }
        }
        self.ack(AS_OK, &e.fresh, e.item.targeted);
    }

    /// update_first_eligible
    fn update_first_eligible(&self, v: i64) {
        let order = lock(&self.config).lru_sort_order;
        let fe = &self.rs().first_eligible;
        let cur = fe.load(Ordering::SeqCst);
        if cur == 0 || (order == SORT_ASC && v < cur) || (order != SORT_ASC && v > cur) {
            fe.store(v, Ordering::SeqCst);
        }
    }

    /// process_entry
    pub(crate) fn process_entry(&self, lmgr: &mut Lmgr, item: QItem) {
        if self.is_aborted() || self.stopping() {
            let aborted = self.is_aborted();
            self.display(LVL_FULL, format!("Policy run {}: skipping pending requests",
                if aborted { "aborted" } else { "stopping" }).as_bytes());
            self.ack(if aborted { AS_ABORT } else { AS_NOT_SCHEDULED }, &item.attrs, item.targeted);
            return;
        }
        let (nsched, pre, post) = {
            let c = lock(&self.config);
            (c.schedulers.len(), c.pre_sched_match, c.post_sched_match)
        };
        let method = if nsched > 0 { pre } else { pre.max(post) };
        let mut e = Box::new(Ectx { item, rule: None, fileset: None, fresh: AttrSet::default(), prev: AttrSet::default(),
                                    params: ParamTable::new(), after_action: PostAction::None, time_save: 0,
                                    curr_sched: 0 });
        let rc = self.refresh_and_match(lmgr, &mut e, method);
        if rc != AS_OK {
            self.ack(rc, &e.item.attrs, e.item.targeted);
            return;
        }
        let v = self.get_sort_attr(&e.item.attrs);
        if v != -1 {
            self.update_first_eligible(v);
        }
        e.time_save = v;
        if self.build_action_params(&mut e).is_err() {
            if !self.descr.manage_deleted {
                self.update_entry(lmgr, &e.item.id, &e.fresh);
            }
            self.ack(AS_ERROR, &e.item.attrs, e.item.targeted);
            return;
        }
        e.prev = e.fresh.clone();
        if nsched == 0 {
            let rc = self.policy_action(&mut e, method);
            self.action_fini(rc, lmgr, e);
            return;
        }
        e.curr_sched = 0;
        if let Some((e, rc)) = self.sched_push(0, e) {
            self.run_sched_cb(e, rc);
        }
    }

    /// sched_push: None when the scheduler took the entry, else the entry
    /// back with the status to give it
    fn sched_push(&self, i: usize, e: Box<Ectx>) -> Option<(Box<Ectx>, i32)> {
        let s = &self.rs().sched[i];
        if s.terminate.load(Ordering::SeqCst) {
            return Some((e, SCHED_SKIP_ENTRY));
        }
        let mut q = lock(&s.queue);
        if q.is_empty() {
            let rc = s.schedule(self, &e.fresh);
            if rc == SCHED_OK {
                drop(q);
                self.run_sched_cb(e, SCHED_OK);
                return None;
            }
            if rc != SCHED_DELAY {
                return Some((e, rc));
            }
        }
        logs::display(&self.env.log, LVL_DEBUG, "sched_push", b"Entry waiting to be submitted to the scheduler");
        q.push_back(e);
        s.cv.notify_one();
        None
    }

    /// sched_flush: 0 or an error
    fn sched_flush(&self, i: usize) -> i32 {
        let s = &self.rs().sched[i];
        s.terminate.store(true, Ordering::SeqCst);
        loop {
            let e = lock(&s.queue).pop_front();
            let Some(e) = e else { break };
            self.run_sched_cb(e, SCHED_SKIP_ENTRY);
        }
        s.reset();
        0
    }

    /// enqueue_thr: the scheduler's delayed entries
    pub(crate) fn sched_enqueue_thr(self: &Arc<Self>, i: usize) {
        let s = &self.rs().sched[i];
        loop {
            let e = {
                let mut q = lock(&s.queue);
                loop {
                    if let Some(e) = q.pop_front() {
                        break e;
                    }
                    q = s.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            };
            let mut e = Some(e);
            loop {
                logs::display(&self.env.log, LVL_DEBUG, "enqueue_thr", b"Submitting entry to scheduler");
                let rc = s.schedule(self, &e.as_ref().expect("an entry").fresh);
                match rc {
                    SCHED_OK | SCHED_SKIP_ENTRY => self.run_sched_cb(e.take().expect("an entry"), rc),
                    SCHED_DELAY => {
                        let d = lock(&self.config).reschedule_delay_ms;
                        if d > 0 {
                            logs::display(&self.env.log, LVL_DEBUG, "enqueue_thr", format!("Waiting {d} ms before \
                                submitting new entries").as_bytes());
                            std::thread::sleep(std::time::Duration::from_millis(d as u64));
                        }
                        continue;
                    }
                    SCHED_STOP_RUN | SCHED_KILL_RUN => {
                        s.terminate.store(true, Ordering::SeqCst);
                        self.run_sched_cb(e.take().expect("an entry"), rc);
                        loop {
                            let n = lock(&s.queue).pop_front();
                            let Some(n) = n else { break };
                            self.run_sched_cb(n, rc);
                        }
                        logs::display(&self.env.log, LVL_VERB, "enqueue_thr", b"Stop submitting entries for current \
                            policy run");
                    }
                    _ => {
                        logs::display(&self.env.log, LVL_VERB, "enqueue_thr", format!("Unexpected error {rc}").as_bytes());
                        self.run_sched_cb(e.take().expect("an entry"), rc);
                    }
                }
                break;
            }
        }
    }

    /// run_sched_cb: a scheduler's decision about an entry
    fn run_sched_cb(&self, mut e: Box<Ectx>, st: i32) {
        self.display(LVL_DEBUG, format!("Received callback from scheduler {}, status = {st}", e.curr_sched).as_bytes());
        SCHED_DB.with(|c| {
            let mut c = c.borrow_mut();
            if c.is_none() {
                match Lmgr::init_access(self.env.lmgr_cfg, &self.env.log) {
                    Ok(l) => {
                        logs::display(&self.env.log, LVL_FULL, "init_sched_thread_conn", format!("Initialized DB \
                            connection for thread {:x}", unsafe { libc::pthread_self() } as u64).as_bytes());
                        *c = Some(l);
                    }
                    Err(rc) => logs::display(&self.env.log, LVL_CRIT, "init_sched_thread_conn",
                        format!("Could not connect to database (error {rc}).").as_bytes()),
                }
            }
        });
        let nsched = self.rs().sched.len();
        let post = lock(&self.config).post_sched_match;
        let mut rc = st;
        if rc == SCHED_OK {
            e.curr_sched += 1;
            if e.curr_sched == nsched {
                SCHED_DB.with(|c| {
                    let mut c = c.borrow_mut();
                    let Some(lmgr) = c.as_mut() else { return };
                    let r = self.refresh_and_match(lmgr, &mut e, post);
                    if r != AS_OK {
                        self.ack(r, &e.fresh, e.item.targeted);
                        return;
                    }
                    let mut e = e;
                    let r = self.policy_action(&mut e, post);
                    self.action_fini(r, lmgr, e);
                });
                return;
            }
            match self.sched_push(e.curr_sched, e) {
                None => return,
                Some((back, r)) => {
                    e = back;
                    rc = r;
                }
            }
        }
        let mut last_stop: i64 = -1;
        match rc {
            SCHED_OK => return,
            SCHED_SKIP_ENTRY => {}
            SCHED_STOP_RUN => {
                self.rs().stopping.store(true, Ordering::SeqCst);
                last_stop = e.curr_sched as i64 - 1;
            }
            SCHED_KILL_RUN => {
                self.rs().stopping.store(true, Ordering::SeqCst);
                last_stop = nsched as i64 - 1;
            }
            SCHED_DELAY => panic!("Scheduling layer is not supposed to return DELAY"),
            _ => {}
        }
        SCHED_DB.with(|c| {
            if let Some(lmgr) = c.borrow_mut().as_mut() {
                if !self.descr.manage_deleted {
                    self.update_entry(lmgr, &e.item.id, &e.fresh);
                }
            }
        });
        self.ack(AS_NOT_SCHEDULED, &e.item.attrs, e.item.targeted);
        drop(e);
        if last_stop < 0 {
            return;
        }
        self.display(LVL_DEBUG, format!("Flushing schedulers up to #{last_stop}\n").as_bytes());
        for i in 0..=last_stop as usize {
            let r = self.sched_flush(i);
            if r != 0 {
                self.display(LVL_MAJOR, format!("Failed to flush queues of scheduler #{i} (error {r})").as_bytes());
            }
        }
    }

    /// thr_policy_run: a worker thread
    pub(crate) fn worker(self: &Arc<Self>, mut lmgr: Lmgr) -> ! {
        loop {
            let item = self.rs().queue.get();
            self.process_entry(&mut lmgr, item);
        }
    }
}

/// pol_attrindex2name
fn attr_name(p: &PolicyInfo, index: u32) -> String {
    if index == LRU_ATTR_NONE {
        return "none".to_string();
    }
    let reg = p.env.schema.reg;
    if index & ATTR_INDEX_FLG_STATUS != 0 {
        return String::from_utf8_lossy(&reg.smi(index & !ATTR_INDEX_FLG_STATUS).db_field).into_owned();
    }
    if index & ATTR_INDEX_FLG_SMINFO != 0 {
        return reg.attrs.get((index & !ATTR_INDEX_FLG_SMINFO) as usize)
            .map_or("?".to_string(), |a| String::from_utf8_lossy(&a.user_attr_name).into_owned());
    }
    lamplighter_listmgr::schema::FIELD_INFOS.get(index as usize).map_or("?".to_string(), |f| f.name.to_string())
}

/// lstat: Err(errno)
fn lstat(path: &[u8]) -> Result<libc::stat, i32> {
    let c = CString::new(lamplighter_config::cstr(path)).map_err(|_| libc::EINVAL)?;
    // SAFETY: a C string and our buffer
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::lstat(c.as_ptr(), &mut st) != 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        Ok(st)
    }
}
