// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/policies/policy_triggers.c (the trigger
// checks, policy_module_start/stop/wait/dump_stats) and
// src/policies/policy_run.c (start_worker_threads) (Copyright (C) CEA/DAM,
// CeCILL-C).

//! The policy module (stage 6b, doc/RUST-POLICY-RUNS.md): a policy's
//! start-up (its worker threads and its trigger thread), the trigger
//! checks (periodic triggers; the usage of the filesystem, of its OSTs and
//! pools, statfs and llapi; of its users and groups, from the database's
//! accounting), as `--check-thresholds` (-C) runs them, once or as a
//! daemon, and the policy's statistics.
//!
//! A check never acts: with -C, C ran the policy's real actions for a
//! targeted run (`--target`) without a usage level (C bug fixed below).
//! The runs themselves are in run.rs (6c: dry runs; the daemon refuses
//! runs that act until their actions are translated).

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use lamplighter_config::attrs::{ATTR_INDEX_BLOCKS, ATTR_INDEX_FLG_COUNT, ATTR_INDEX_GID, ATTR_INDEX_UID};
use lamplighter_config::cat;
use lamplighter_config::cvt::format_file_size;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::{GlobalConfig, LmgrConfig, UpdtParams};
use lamplighter_config::policies::{Policies, PolicyDescr};
use lamplighter_config::runcfg::{RunConfig, Target, Threshold, TrigType, Trigger};
use lamplighter_config::smcfg::SmConfig;
use lamplighter_listmgr::matching::TimeMod;

use crate::run::{RunParam, RunState, Summary};
use lamplighter_listmgr::filter::{Cmp, FValue, Filter, FILTER_FLAG_BEGIN, FILTER_FLAG_END, FILTER_FLAG_OR};
use lamplighter_listmgr::fsinfo::FsInfo;
use lamplighter_listmgr::lmgr::Lmgr;
use lamplighter_listmgr::report::{self, Field, ReportType, Sort, Value};
use lamplighter_listmgr::schema::Schema;

/// The triggers' messages
const TAG: &str = "Triggers";
/// USAGE_MAX_VAR
const USAGE_MAX_VAR: &str = "MaxUsage";
/// DEV_BSIZE
const DEV_BSIZE: u64 = 512;

/// The run flags (RUNFLG_*)
pub const RUNFLG_ONCE: u32 = 1 << 0;
pub const RUNFLG_NO_LIMIT: u32 = 1 << 1;
pub const RUNFLG_DRY_RUN: u32 = 1 << 2;
pub const RUNFLG_IGNORE_POL: u32 = 1 << 3;
pub const RUNFLG_FORCE_RUN: u32 = 1 << 4;
pub const RUNFLG_NO_GC: u32 = 1 << 5;
pub const RUNFLG_CHECK_ONLY: u32 = 1 << 6;

/// policy_target_t, with its argument (optarg_u), for a targeted run
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunTarget {
    /// TGT_NONE: the triggers decide
    None,
    /// TGT_FS ("all")
    Fs,
    Ost(u32),
    Pool(Vec<u8>),
    Projid(u32),
    User(Vec<u8>),
    Group(Vec<u8>),
    File(Vec<u8>),
    Class(Vec<u8>),
}

impl RunTarget {
    /// param2targetstr
    pub fn describe(&self) -> Vec<u8> {
        match self {
            RunTarget::None | RunTarget::Fs => b"all".to_vec(),
            RunTarget::Ost(i) => format!("OST#{i}").into_bytes(),
            RunTarget::Pool(n) => cat!(b"pool ", n),
            RunTarget::Projid(i) => format!("projid#{i}").into_bytes(),
            RunTarget::User(n) => cat!(b"user ", n),
            RunTarget::Group(n) => cat!(b"group ", n),
            RunTarget::File(n) => cat!(b"entry '", n, b"'"),
            RunTarget::Class(n) => cat!(b"fileclass ", n),
        }
    }
}

/// policy_opt_t: a policy run's options from the command line
#[derive(Clone, Debug)]
pub struct PolicyOpt {
    pub flags: u32,
    pub target: RunTarget,
    /// --target-usage (-1.0: not set)
    pub usage_pct: f64,
    pub max_action_nbr: u32,
    pub max_action_vol: u64,
}

impl Default for PolicyOpt {
    fn default() -> PolicyOpt {
        PolicyOpt { flags: 0, target: RunTarget::None, usage_pct: -1.0, max_action_nbr: 0, max_action_vol: 0 }
    }
}

/// counters_t
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub count: u64,
    pub vol: u64,
    pub blocks: u64,
    pub targeted: u64,
}

impl Counters {
    /// counter_is_set
    pub fn is_set(&self) -> bool {
        self.count != 0 || self.vol != 0 || self.blocks != 0 || self.targeted != 0
    }
}

/// trigger_status_t
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrigStatus {
    NotChecked,
    BeingChecked,
    Running,
    Ok,
    NoList,
    NotEnough,
    CheckError,
    Aborted,
    Unsupported,
}

/// trigger_info_t
#[derive(Clone, Copy, Debug)]
pub struct TriggerInfo {
    pub last_check: i64,
    pub last_ctr: Counters,
    pub total_ctr: Counters,
    pub status: TrigStatus,
    /// the usage (%) the last check found, the highest of its targets
    pub last_usage: f64,
}

impl Default for TriggerInfo {
    fn default() -> TriggerInfo {
        TriggerInfo { last_check: 0, last_ctr: Counters::default(), total_ctr: Counters::default(),
                      status: TrigStatus::NotChecked, last_usage: 0.0 }
    }
}

/// What every policy run shares: the configuration it reads, and the
/// filesystem (ResetFS updates it after a remount)
pub struct RunEnv {
    pub log: LogState,
    pub g: &'static GlobalConfig,
    pub lmgr_cfg: &'static LmgrConfig,
    pub schema: &'static Schema<'static>,
    pub fs: Mutex<FsInfo>,
    pub pols: &'static Policies,
    pub updt: &'static UpdtParams,
    /// the status managers' configurations, as loaded
    pub sm_cfgs: Vec<SmConfig>,
    /// the configuration file ({cfg})
    pub cfg_path: Vec<u8>,
}

/// policy_info_t
pub struct PolicyInfo {
    pub descr: &'static PolicyDescr,
    /// the policy's run configuration (a reload updates it in place)
    pub config: Arc<Mutex<RunConfig>>,
    pub flags: u32,
    pub opt: PolicyOpt,
    pub env: &'static RunEnv,
    fs_dev: Mutex<u64>,
    pub trigger_info: Mutex<Vec<TriggerInfo>>,
    pub aborted: AtomicBool,
    pub gcd_interval: AtomicI64,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    waiting: AtomicBool,
    /// the run's state: the workers' queue, the progress, the schedulers
    pub(crate) run: RunState,
}

fn gcd(a: i64, b: i64) -> i64 {
    let (mut a, mut b) = (a, b);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// %.2f as glibc's printf prints it (nan, inf)
pub(crate) fn f2(v: f64) -> String {
    if v.is_nan() {
        if v.is_sign_negative() { "-nan".into() } else { "nan".into() }
    } else if v.is_infinite() {
        if v < 0.0 { "-inf".into() } else { "inf".into() }
    } else {
        format!("{v:.2}")
    }
}

fn fsize(v: u64) -> String {
    String::from_utf8_lossy(&format_file_size(v)).into_owned()
}

/// FSInfo2Blocs512: a number of blocks as 512-byte blocks (rounded up)
fn blocks512(nb_blocks: u64, sz_blocks: u64) -> u64 {
    if sz_blocks == DEV_BSIZE {
        return nb_blocks;
    }
    let total = nb_blocks.wrapping_mul(sz_blocks);
    total / DEV_BSIZE + u64::from(total % DEV_BSIZE != 0)
}

/// statfs on a path, as the usage the triggers read
fn statfs(path: &[u8]) -> Result<lamplighter_listmgr_usage::Usage, i32> {
    let p = std::ffi::CString::new(lamplighter_config::cstr(path)).map_err(|_| libc::EINVAL)?;
    // SAFETY: valid path and buffer.
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(p.as_ptr(), &mut st) != 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
        }
        Ok(lamplighter_listmgr_usage::Usage {
            bsize: st.f_bsize as u64, blocks: st.f_blocks as u64, bfree: st.f_bfree as u64,
            bavail: st.f_bavail as u64, files: st.f_files as u64, ffree: st.f_ffree as u64,
        })
    }
}

/// The usage structure (in the Lustre bindings for Lustre builds)
mod lamplighter_listmgr_usage {
    #[cfg(feature = "lustre")]
    pub use lamplighter_listmgr::lustre::Usage;
    #[cfg(not(feature = "lustre"))]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Usage {
        pub bsize: u64,
        pub blocks: u64,
        pub bfree: u64,
        pub bavail: u64,
        pub files: u64,
        pub ffree: u64,
    }
}
use lamplighter_listmgr_usage::Usage;

fn strerror(e: i32) -> String {
    lamplighter_tools::strerror(e)
}

/// The value of a user or group in a filter (set_uid_val, set_gid_val):
/// its name, or with uid_gid_as_numbers its number. An unknown name
/// fails (C used an uninitialised id: doc/RUST-PLAN.md).
pub(crate) fn owner_value(log: &LogState, numbers: bool, name: &[u8], group: bool) -> Result<FValue, ()> {
    if !numbers {
        return Ok(FValue::Str(Some(name.to_vec())));
    }
    let (func, what, id) = if group { ("set_gid_val", "group", "GID") } else { ("set_uid_val", "user", "UID") };
    let crit = |m: Vec<u8>| logs::display(log, LVL_CRIT, func, &m);
    if name.iter().any(|c| b"*?[]{}".contains(c)) {
        crit(format!("ERROR: Wilcards not allowed in {what} name").into_bytes());
        return Err(());
    }
    let c = std::ffi::CString::new(lamplighter_config::cstr(name)).map_err(|_| ())?;
    let mut end: *mut libc::c_char = std::ptr::null_mut();
    // SAFETY: strtol on a C string; errno read right after.
    let (v, err, used) = unsafe {
        *libc::__errno_location() = 0;
        let v = libc::strtol(c.as_ptr(), &mut end, 0);
        (v, *libc::__errno_location(), end.offset_from(c.as_ptr()))
    };
    if (err == libc::ERANGE && (v == libc::c_long::MAX || v == libc::c_long::MIN)) || (err != 0 && v == 0) || used == 0 {
        let mut buf = vec![0 as libc::c_char; 4096];
        // SAFETY: valid buffers; the result points into buf.
        let found = unsafe {
            if group {
                let mut gr: libc::group = std::mem::zeroed();
                let mut res: *mut libc::group = std::ptr::null_mut();
                (libc::getgrnam_r(c.as_ptr(), &mut gr, buf.as_mut_ptr(), buf.len(), &mut res) == 0 && !res.is_null())
                    .then_some(gr.gr_gid)
            } else {
                let mut pw: libc::passwd = std::mem::zeroed();
                let mut res: *mut libc::passwd = std::ptr::null_mut();
                (libc::getpwnam_r(c.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut res) == 0 && !res.is_null())
                    .then_some(pw.pw_uid)
            }
        };
        return match found {
            Some(id) => Ok(FValue::Int(id as i32 as i64)),
            None => {
                crit(cat!(format!("couldn't resolve {} for {what} '", if group { "gid" } else { "uid" }), name, b"'"));
                Err(())
            }
        };
    }
    if v < 0 {
        crit(format!("ERROR: Given {id} is negative ({v})").into_bytes());
        return Err(());
    }
    if v > u32::MAX as libc::c_long {
        crit(format!("ERROR: Given {id} is too big ({v})").into_bytes());
        return Err(());
    }
    Ok(FValue::Int(v as i32 as i64))
}

/// A report value as text (id_as_str)
fn value_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Text(t) => String::from_utf8_lossy(t).into_owned(),
        Value::Int(i) => i.to_string(),
        Value::Uint(u) => u.to_string(),
    }
}

fn value_u64(v: &Value) -> u64 {
    match v {
        Value::Uint(u) => *u,
        Value::Int(i) => *i as u64,
        Value::Text(t) => String::from_utf8_lossy(t).parse().unwrap_or(0),
        Value::Null => 0,
    }
}

fn is_count_trigger(t: &Trigger) -> bool {
    matches!(t.hw, Threshold::Count(_) | Threshold::CntPct(_))
}

impl RunEnv {
    pub(crate) fn display(&self, level: i32, tag: &str, msg: &[u8]) {
        logs::display(&self.log, level, tag, msg);
    }

    /// statfs2usage: (used volume, used %, blocks available to users)
    fn usage_of(&self, u: &Usage, descr: &str) -> Result<(u64, f64, u64), i32> {
        // used = total - free; used + available <= 0: something is wrong
        let total = u.blocks.wrapping_add(u.bavail).wrapping_sub(u.bfree);
        if total == 0 {
            self.display(LVL_CRIT, TAG, format!("ERROR: statfs on {descr} returned inconsistent values!!!").as_bytes());
            self.display(LVL_CRIT, TAG, format!("Detail: blks={} avail={} free={}", u.blocks, u.bavail, u.bfree)
                .as_bytes());
            return Err(-libc::EIO);
        }
        let pct = 100.0 * (u.blocks as f64 - u.bfree as f64) / total as f64;
        let vol = u.blocks.wrapping_sub(u.bfree).wrapping_mul(u.bsize);
        Ok((vol, pct, total))
    }

    /// RaiseAlert, or the log line C writes without alert_high
    fn alert(&self, title: &[u8], body: &[u8]) {
        logs::alert(&self.log, title, &cat!(title, b"\n", body));
    }

    /// check_blocks_thresholds: the blocks (x512) to process to reach the
    /// low threshold (0: none), and the usage (%)
    fn check_blocks(&self, t: &Trigger, descr: &str, u: &Usage, used_pct: &mut f64) -> Result<u64, i32> {
        let (used_vol, pct, total) = self.usage_of(u, descr)?;
        *used_pct = pct;
        let used_blocks = u.blocks.wrapping_sub(u.bfree);
        let fs_path = String::from_utf8_lossy(&self.g.fs_path).into_owned();
        match t.hw {
            Threshold::Vol(hw) => {
                self.display(LVL_VERB, TAG, format!("{descr} usage: {} / high threshold: {}", fsize(used_vol),
                    fsize(hw)).as_bytes());
                if used_vol < hw {
                    self.display(LVL_DEBUG, TAG, format!("{descr} usage is under high threshold: nothing to do.")
                        .as_bytes());
                    return Ok(0);
                } else if t.alert_hw {
                    self.alert(format!("High threshold reached on {descr}").as_bytes(), format!("spaced used: {} \
                        ({}%), high threshold: {}", fsize(used_vol), f2(pct), fsize(hw)).as_bytes());
                } else {
                    self.display(LVL_MAJOR, TAG, format!("High threshold reached on {descr} ({fs_path}): spaced \
                        used: {} ({}%), high threshold: {}", fsize(used_vol), f2(pct), fsize(hw)).as_bytes());
                }
            }
            Threshold::Pct(hw) => {
                let used_hw = (hw * total as f64 / 100.0) as u64;
                self.display(LVL_VERB, TAG, format!("{descr} usage: {}% ({used_blocks} blocks) / high threshold: \
                    {}% ({used_hw} blocks)", f2(pct), f2(hw)).as_bytes());
                if pct < hw {
                    self.display(LVL_DEBUG, TAG, format!("{descr} usage is under high threshold: nothing to do.")
                        .as_bytes());
                    return Ok(0);
                } else if t.alert_hw {
                    self.alert(format!("High threshold reached on {descr}").as_bytes(), format!("spaced used: {} \
                        ({}%), high threshold: {}%", fsize(used_vol), f2(pct), f2(hw)).as_bytes());
                } else {
                    self.display(LVL_MAJOR, TAG, format!("High threshold reached on {descr} ({fs_path}): spaced \
                        used: {} ({}%), high threshold: {}%", fsize(used_vol), f2(pct), f2(hw)).as_bytes());
                }
            }
            _ => {}
        }
        // the high threshold is exceeded: the amount of data that reaches
        // the low threshold
        let target = match t.lw {
            Threshold::Vol(lw) => {
                let b = lw / u.bsize.max(1) + u64::from(lw % u.bsize.max(1) != 0);
                self.display(LVL_VERB, TAG, format!("Target usage volume: {} ({b} blocks)", fsize(lw)).as_bytes());
                b
            }
            Threshold::Pct(lw) => {
                let b = (lw * total as f64 / 100.0) as u64;
                self.display(LVL_VERB, TAG, format!("Target usage percentage: {}% ({b} blocks)", f2(lw)).as_bytes());
                b
            }
            other => {
                self.display(LVL_CRIT, TAG, format!("Unexpected Low Threshold type {}. Trigger skipped.",
                    threshold_type(&other)).as_bytes());
                return Err(-libc::EINVAL);
            }
        };
        if used_blocks <= target {
            self.display(LVL_EVENT, TAG, b"Usage is already under low threshold. Do nothing.");
            return Ok(0);
        }
        let n = blocks512(used_blocks - target, u.bsize);
        self.display(LVL_EVENT, TAG, format!("{n} blocks (x{DEV_BSIZE}) must be processed on {descr} \
            (used={used_blocks}, target={target}, block size={})", u.bsize).as_bytes());
        Ok(n)
    }

    /// check_count_thresholds and check_inode_count: the entries to
    /// process to reach the low threshold (0: none)
    fn check_count(&self, t: &Trigger, descr: &str, u: &Usage) -> Result<u64, i32> {
        // df consistency: free < total
        if u.ffree > u.files {
            self.display(LVL_CRIT, TAG, format!("ERROR: statfs on {descr} returned inconsistent values!!!").as_bytes());
            self.display(LVL_CRIT, TAG, format!("Detail: total={}, free={}", u.files, u.ffree).as_bytes());
            return Err(-libc::EIO);
        }
        let (lw, hw) = match (t.lw, t.hw) {
            (Threshold::Count(lw), Threshold::Count(hw)) => (lw, hw),
            (Threshold::CntPct(lw), Threshold::CntPct(hw)) => {
                ((lw * u.files as f64 / 100.0) as u64, (hw * u.files as f64 / 100.0) as u64)
            }
            (other, _) => {
                self.display(LVL_CRIT, TAG, format!("Unexpected threshold type l={}. Trigger skipped.",
                    threshold_type(&other)).as_bytes());
                return Err(-libc::EINVAL);
            }
        };
        let used = u.files - u.ffree;
        let used_pct = 100.0 * used as f64 / u.files as f64;
        let hw_pct = 100.0 * hw as f64 / u.files as f64;
        self.display(LVL_EVENT, TAG, format!("{descr} entry count: {used} ({}%) / high threshold: {hw} ({}%)",
            f2(used_pct), f2(hw_pct)).as_bytes());
        if used < hw {
            self.display(LVL_VERB, TAG, format!("{descr} inode count is under high threshold: nothing to do.")
                .as_bytes());
            return Ok(0);
        }
        if t.alert_hw {
            self.alert(format!("High threshold reached on {descr}").as_bytes(), format!("entry count: {used} ({}%), \
                high threshold: {hw} ({}%)", f2(used_pct), f2(hw_pct)).as_bytes());
        }
        self.display(LVL_VERB, TAG, format!("Target entry count: {lw}").as_bytes());
        if used <= lw {
            self.display(LVL_EVENT, TAG, b"Inode count is already under low threshold. Doing nothing.");
            return Ok(0);
        }
        let n = used - lw;
        self.display(LVL_EVENT, TAG, format!("{n} entries must be processed in {descr} (used={used} ({}%), \
            target={lw})", f2(used_pct)).as_bytes());
        Ok(n)
    }

    /// check_statfs_thresholds: the trigger's limits for this target; the
    /// target's usage raises `usage` (the highest of the check)
    fn check_statfs(&self, t: &Trigger, descr: &str, u: &Usage, limit: &mut Counters, usage: &mut f64)
        -> Result<(), i32> {
        if is_count_trigger(t) {
            limit.count = self.check_count(t, descr, u)?;
            return Ok(());
        }
        let mut pct = 0.0;
        let r = self.check_blocks(t, descr, u, &mut pct);
        // (C recorded the usage of the last OST or pool checked, not the
        // highest: fixed, see doc/RUST-PLAN.md)
        if pct > *usage {
            *usage = pct;
        }
        let n = r?;
        if t.target == Target::Fs {
            limit.blocks = n;
        } else {
            limit.targeted = n;
        }
        Ok(())
    }

    /// total_blocks: the blocks available to users, and their size
    fn total_blocks(&self) -> Result<(u64, u64, u64), i32> {
        let path = cat!(self.g.fs_path, b"/.");
        if path.len() >= 4096 {
            self.display(LVL_MAJOR, TAG, &cat!(b"Path too long: ", self.g.fs_path, b"/."));
            return Err(libc::ENAMETOOLONG);
        }
        let u = statfs(&path).map_err(|e| {
            self.display(LVL_CRIT, TAG, &cat!(b"Could not make a 'df' on ", self.g.fs_path,
                format!(": error {e}: {}", strerror(e)).as_bytes()));
            e
        })?;
        let total = u.blocks.wrapping_add(u.bavail).wrapping_sub(u.bfree);
        if total == 0 {
            self.display(LVL_CRIT, TAG, &cat!(b"ERROR: statfs on ", self.g.fs_path,
                b" returned inconsistent values!!!"));
            self.display(LVL_CRIT, TAG, format!("Detail: blks={} avail={} free={}", u.blocks, u.bavail, u.bfree)
                .as_bytes());
            return Err(libc::EIO);
        }
        Ok((total, u.bsize, u.files))
    }
}

fn threshold_type(t: &Threshold) -> i32 {
    match t {
        Threshold::Pct(_) => 0,
        Threshold::Vol(_) => 1,
        Threshold::Count(_) => 2,
        Threshold::CntPct(_) => 3,
    }
}

/// The targets of a trigger check (target_iterator_t)
enum Targets {
    /// a periodic trigger, the filesystem: checked once
    Once(bool),
    /// the OSTs already checked (the next is the fullest of the others)
    Osts(Vec<u32>),
    /// the next pool of the trigger's list
    Pools(usize),
    /// the users or groups over the high threshold, from the database
    Owners { report: report::Report, low: u64, high: u64, lmgr_numbers: bool },
}

/// target_u: what a target is
#[derive(Clone, Debug)]
pub enum TargetName {
    None,
    Index(u32),
    Name(Vec<u8>),
}

impl PolicyInfo {
    fn tag(&self) -> String {
        String::from_utf8_lossy(&self.descr.name).into_owned()
    }

    pub(crate) fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.env.log, level, &self.tag(), msg);
    }

    fn check_only(&self) -> bool {
        self.flags & RUNFLG_CHECK_ONLY != 0
    }

    fn one_shot(&self) -> bool {
        self.flags & RUNFLG_ONCE != 0
    }

    fn set_status(&self, i: usize, s: TrigStatus) {
        let mut ti = lock(&self.trigger_info);
        if let Some(t) = ti.get_mut(i) {
            t.status = s;
            if s == TrigStatus::BeingChecked {
                t.last_check = crate::now();
            }
        }
    }

    /// CheckFSDevice: whether the filesystem is still there (after a
    /// remount, it must be the same one, or the process exits)
    fn check_fs_device(&self) -> bool {
        let env = self.env;
        let p = std::ffi::CString::new(lamplighter_config::cstr(&env.g.fs_path)).unwrap_or_default();
        // SAFETY: valid path and buffer.
        let st = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::stat(p.as_ptr(), &mut st) == -1 {
                let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                self.display(LVL_CRIT, &cat!(b"Stat on '", env.g.fs_path, format!("' failed! Error {e}: {}",
                    strerror(e)).as_bytes()));
                return false;
            }
            st
        };
        let mut dev = lock(&self.fs_dev);
        if st.st_dev != *dev {
            // a dev id change after umount/mount
            self.display(LVL_MAJOR, format!("WARNING: Filesystem device id changed (old={}, new={}): checking if it \
                has been remounted", *dev, st.st_dev).as_bytes());
            let mut fs = lock(&env.fs);
            if fs.reset(&env.log, env.g) != 0 {
                self.display(LVL_CRIT, b"Filesystem was unmounted!!! EXITING!");
                logs::flush_all();
                std::process::exit(1);
            }
            *dev = fs.dev_id;
        }
        true
    }

    /// get_fs_usage
    fn fs_usage(&self) -> Result<Usage, i32> {
        let path = cat!(self.env.g.fs_path, b"/.");
        if path.len() >= 4096 {
            self.display(LVL_MAJOR, &cat!(b"Path too long: ", self.env.g.fs_path, b"/."));
            return Err(libc::ENAMETOOLONG);
        }
        if !self.check_fs_device() {
            return Err(libc::ENODEV);
        }
        statfs(&path).map_err(|e| {
            self.display(LVL_CRIT, &cat!(b"Could not make a 'df' on ", self.env.g.fs_path,
                format!(": error {e}: {}", strerror(e)).as_bytes()));
            e
        })
    }

    /// trig_target_it
    fn targets(&self, t: &Trigger, lmgr: &mut Lmgr) -> Result<Targets, i32> {
        if t.trigger_type == TrigType::Always {
            return Ok(Targets::Once(false));
        }
        match t.target {
            Target::Fs => Ok(Targets::Once(false)),
            Target::Ost => Ok(Targets::Osts(Vec::new())),
            Target::Pool => Ok(Targets::Pools(0)),
            Target::User | Target::Group => self.owner_targets(t, lmgr),
        }
    }

    /// The users or groups over the high threshold (compute_user_blocks,
    /// build_user_report_descr, build_user_report_filter), the largest
    /// first
    fn owner_targets(&self, t: &Trigger, lmgr: &mut Lmgr) -> Result<Targets, i32> {
        let env = self.env;
        let group = t.target == Target::Group;
        let numbers = env.g.uid_gid_as_numbers;
        // the filesystem's blocks, for the percentages
        let pct = matches!(t.hw, Threshold::Pct(_) | Threshold::CntPct(_))
            || matches!(t.lw, Threshold::Pct(_) | Threshold::CntPct(_));
        let (tb, bs, files) = if pct { env.total_blocks()? } else { (0, 0, 0) };
        let to512 = |th: &Threshold| match th {
            Threshold::Vol(v) => v / DEV_BSIZE,
            Threshold::Pct(p) => blocks512((p * tb as f64 / 100.0) as u64, bs),
            // a percentage of the filesystem's inodes (C read the
            // percentage's bits as a count: fixed, doc/RUST-PLAN.md)
            Threshold::CntPct(p) => (p * files as f64 / 100.0) as u64,
            Threshold::Count(c) => *c,
        };
        let (high, low) = (to512(&t.hw), to512(&t.lw));
        let attr = if group { ATTR_INDEX_GID } else { ATTR_INDEX_UID };
        let owner = Field::new(attr, ReportType::GroupBy, Sort::None);
        let mut amount = if is_count_trigger(t) {
            Field::new(ATTR_INDEX_FLG_COUNT, ReportType::Count, Sort::Desc)
        } else {
            Field::new(ATTR_INDEX_BLOCKS, ReportType::Sum, Sort::Desc)
        };
        amount.filter = Some((Cmp::MoreThanStrict, FValue::Int(high as i64)));
        // the listed users or groups: "AND (owner LIKE ... OR owner LIKE ...)"
        let mut filter = Filter::default();
        let n = t.list.len();
        for (i, name) in t.list.iter().enumerate() {
            let Ok(v) = owner_value(&env.log, numbers, name, group) else { return Err(-libc::EINVAL) };
            let mut flags = 0;
            if n > 1 {
                if i == 0 {
                    flags |= FILTER_FLAG_BEGIN;
                } else if i == n - 1 {
                    flags |= FILTER_FLAG_END;
                }
                if i > 0 {
                    flags |= FILTER_FLAG_OR;
                }
            }
            let _ = filter.add(&env.log, attr, if numbers { Cmp::Equal } else { Cmp::Like }, v, flags);
        }
        let rep = report::report(lmgr, env.schema, &[owner, amount], Some(&mut filter), false, numbers)
            .map_err(|_| -1)?;
        Ok(Targets::Owners { report: rep, low, high, lmgr_numbers: numbers })
    }

    /// trig_target_next: Ok(the next target over its high threshold, with
    /// the limits to reach the low one), Err(ENOENT) at the end, or an
    /// error
    fn next_target(&self, t: &Trigger, it: &mut Targets, lmgr: &mut Lmgr, limit: &mut Counters, usage: &mut f64)
        -> Result<TargetName, i32> {
        *limit = Counters::default();
        let env = self.env;
        if t.trigger_type == TrigType::Always {
            let Targets::Once(done) = it else { return Err(-1) };
            if *done {
                return Err(libc::ENOENT);
            }
            // no limit from a usage level
            *done = true;
            return Ok(TargetName::None);
        }
        match it {
            Targets::Once(done) => {
                if *done {
                    return Err(libc::ENOENT);
                }
                let u = self.fs_usage()?;
                env.check_statfs(t, "Filesystem", &u, limit, usage)?;
                *done = true;
                if limit.is_set() { Ok(TargetName::None) } else { Err(libc::ENOENT) }
            }
            Targets::Osts(excluded) => self.next_ost(t, excluded, limit, usage),
            Targets::Pools(next) => {
                while *next < t.list.len() {
                    let pool = t.list[*next].clone();
                    *next += 1;
                    let u = match self.pool_usage(&pool) {
                        Ok(u) => u,
                        Err(rc) => {
                            env.display(LVL_CRIT, TAG, &cat!(b"Could not retrieve usage info for pool '", pool,
                                b"': ", strerror(rc.abs()).as_bytes()));
                            continue;
                        }
                    };
                    let name = format!("pool '{}'", String::from_utf8_lossy(&pool));
                    env.check_statfs(t, &name, &u, limit, usage)?;
                    if limit.is_set() {
                        return Ok(TargetName::Name(pool));
                    }
                }
                Err(libc::ENOENT)
            }
            Targets::Owners { report, low, high, lmgr_numbers } => {
                loop {
                    let row = match report.next(lmgr, *lmgr_numbers) {
                        Ok(Some(r)) => r,
                        Ok(None) => return Err(libc::ENOENT),
                        Err(_) => return Err(libc::ENOENT),
                    };
                    if row.len() != 2 {
                        env.display(LVL_MAJOR, TAG, format!("Invalid DB result size {} (2 values expected)",
                            row.len()).as_bytes());
                        return Err(libc::EINVAL);
                    }
                    self.check_owner(t, &row, limit, *low, *high);
                    if limit.is_set() {
                        return Ok(TargetName::Name(value_str(&row[0]).into_bytes()));
                    }
                }
            }
        }
    }

    /// check_report_thresholds: a user or group over the high threshold
    fn check_owner(&self, t: &Trigger, row: &[Value], limit: &mut Counters, low: u64, high: u64) {
        let env = self.env;
        let what = if t.target == Target::User { "user" } else { "group" };
        let who = value_str(&row[0]);
        let used = value_u64(&row[1]);
        let fs_path = String::from_utf8_lossy(&env.g.fs_path).into_owned();
        let hw_str = match t.hw {
            Threshold::Count(c) => fsize(c),
            Threshold::Vol(v) => fsize(v),
            Threshold::Pct(p) | Threshold::CntPct(p) => format!("{}%", f2(p)),
        };
        // (a low threshold over the usage: nothing to do. C subtracted
        // anyway, and the counter wrapped: fixed, doc/RUST-PLAN.md)
        if is_count_trigger(t) {
            env.display(LVL_EVENT, TAG, format!("{what} '{who}' exceeds high threshold: used: {used} inodes / high \
                threshold: {high} inodes.").as_bytes());
            limit.count = used.saturating_sub(low);
            env.display(LVL_EVENT, TAG, format!("{} files to be processed for {what} '{who}' (used={used}, \
                target={low})", limit.count).as_bytes());
            if t.alert_hw {
                env.alert(format!("Inode quota exceeded for {what} '{who}' (in {fs_path})").as_bytes(),
                    format!("{what}:       {who}\nquota:      {hw_str} inodes\nusage:      {used} inodes").as_bytes());
            }
        } else {
            env.display(LVL_EVENT, TAG, format!("{what} '{who}' exceeds high threshold: used: {used} blocks / high \
                threshold: {high} blocks (x{DEV_BSIZE}).").as_bytes());
            limit.blocks = used.saturating_sub(low);
            env.display(LVL_EVENT, TAG, format!("{} blocks (x{DEV_BSIZE}) must be processed for {what} '{who}' \
                (used={used}, target={low})", limit.blocks).as_bytes());
            if t.alert_hw {
                env.alert(format!("Volume quota exceeded for {what} '{who}' (in {fs_path})").as_bytes(),
                    format!("{what}:       {who}\nquota:      {hw_str}\nspace used: {}",
                        fsize(used.wrapping_mul(512))).as_bytes());
            }
        }
    }

    /// The next OST over its threshold, the fullest first (get_ost_max)
    #[cfg(feature = "lustre")]
    fn next_ost(&self, t: &Trigger, excluded: &mut Vec<u32>, limit: &mut Counters, usage: &mut f64)
        -> Result<TargetName, i32> {
        use lamplighter_listmgr::lustre::ost_usage;
        let env = self.env;
        loop {
            // the fullest OST not checked yet
            let mut best: Option<(u32, Usage)> = None;
            let (mut max_pct, mut max_vol, mut max_cnt) = (0.0f64, 0u64, 0u64);
            for index in 0u32.. {
                if excluded.contains(&index) {
                    continue;
                }
                let u = match ost_usage(&env.log, &env.g.fs_path, index) {
                    Err(libc::ENODEV) => break,
                    Err(_) => continue,
                    Ok(u) => u,
                };
                let Ok((vol, pct, _)) = env.usage_of(&u, &format!("OST #{index}")) else { continue };
                let inodes = u.files.wrapping_sub(u.ffree);
                let better = match t.hw {
                    Threshold::Vol(_) => vol > max_vol && { max_vol = vol; true },
                    Threshold::Pct(_) => pct > max_pct && { max_pct = pct; true },
                    Threshold::Count(_) => inodes > max_cnt && { max_cnt = inodes; true },
                    Threshold::CntPct(_) => {
                        let p = 100.0 * inodes as f64 / u.files as f64;
                        p > max_pct && { max_pct = p; true }
                    }
                };
                if better {
                    best = Some((index, u));
                }
            }
            let Some((index, u)) = best else { return Err(libc::ENOENT) };
            env.check_statfs(t, &format!("OST #{index}"), &u, limit, usage)?;
            if !limit.is_set() {
                env.display(LVL_DEBUG, TAG, b"Top OSTs are all under high threshold: skipping check of other OSTs");
                return Err(libc::ENOENT);
            }
            // excluded from the next loops
            excluded.push(index);
            return Ok(TargetName::Index(index));
        }
    }

    #[cfg(not(feature = "lustre"))]
    fn next_ost(&self, _: &Trigger, _: &mut Vec<u32>, _: &mut Counters, _: &mut f64) -> Result<TargetName, i32> {
        Err(libc::ENOENT)
    }

    /// Get_pool_usage
    #[cfg(feature = "lustre")]
    fn pool_usage(&self, pool: &[u8]) -> Result<Usage, i32> {
        let fs = lock(&self.env.fs);
        lamplighter_listmgr::lustre::pool_usage(&self.env.log, &fs.fsname, &fs.mount_point, pool)
    }

    #[cfg(not(feature = "lustre"))]
    fn pool_usage(&self, _: &[u8]) -> Result<Usage, i32> {
        Err(libc::ENOTSUP)
    }

    /// check_trigger
    fn check_trigger(&self, i: usize, lmgr: &mut Lmgr) -> i32 {
        if !self.check_fs_device() {
            return libc::ENODEV;
        }
        let t = lock(&self.config).triggers[i].clone();
        self.set_status(i, TrigStatus::BeingChecked);
        let mut it = match self.targets(&t, lmgr) {
            Ok(it) => it,
            Err(rc) => {
                self.set_status(i, TrigStatus::CheckError);
                return rc;
            }
        };
        let mut usage = 0.0;
        let mut limit = Counters::default();
        let mut rc;
        loop {
            if self.aborted.load(Ordering::SeqCst) {
                rc = 0;
                break;
            }
            let name = match self.next_target(&t, &mut it, lmgr, &mut limit, &mut usage) {
                Ok(n) => n,
                Err(e) => {
                    rc = e;
                    break;
                }
            };
            rc = 0;
            // (recheck: finding the next target can be long)
            if self.aborted.load(Ordering::SeqCst) {
                break;
            }
            // the check is done and logged; a check never acts
            if self.check_only() {
                continue;
            }
            let target = match (t.target, name) {
                (Target::Ost, TargetName::Index(i)) => RunTarget::Ost(i),
                (Target::Pool, TargetName::Name(n)) => RunTarget::Pool(n),
                (Target::User, TargetName::Name(n)) if t.trigger_type == TrigType::Condition => RunTarget::User(n),
                (Target::Group, TargetName::Name(n)) if t.trigger_type == TrigType::Condition => RunTarget::Group(n),
                _ => RunTarget::Fs,
            };
            let mut param = RunParam { target, target_ctr: limit, time_mod: None,
                                       action_params: Some(t.action_params.clone()) };
            // the policy's and the trigger's limits
            self.set_limits(Some(&t), &mut param.target_ctr);
            param.time_mod = self.check_maintenance_mode(lmgr);
            let buff = param.target.describe();
            self.display(LVL_EVENT, &cat!(b"Checking policy rules for ", buff));
            self.set_status(i, TrigStatus::Running);
            // for lux-report --activity
            let mode = if self.one_shot() { "one-shot command" } else { "daemon" };
            self.store_start_stats(lmgr, crate::now(), &cat!(format!("trigger: {} ({mode}), target: ", t.name())
                .as_bytes(), buff));
            self.run.first_eligible.store(0, Ordering::SeqCst);
            let (r, summary) = self.run_policy(&param, lmgr);
            rc = r;
            self.report_policy_run(&param, &summary, lmgr, Some(i), rc);
            if !self.aborted.load(Ordering::SeqCst) && summary.action_ctr.is_set() && t.post_trigger_wait > 0 {
                self.display(LVL_EVENT, format!("Waiting {}s before checking other trigger targets.",
                    t.post_trigger_wait).as_bytes());
                crate::rh_sleep(t.post_trigger_wait);
            }
        }
        // the usage this check found (C kept the highest usage ever
        // seen for a filesystem trigger, and the last OST's or pool's:
        // fixed, doc/RUST-PLAN.md)
        if matches!(t.target, Target::Fs | Target::Ost | Target::Pool) && t.trigger_type == TrigType::Condition
            && !is_count_trigger(&t) {
            lock(&self.trigger_info)[i].last_usage = usage;
        }
        if self.aborted.load(Ordering::SeqCst) {
            self.set_status(i, TrigStatus::Aborted);
        } else if rc != libc::ENOENT && rc != 0 {
            self.set_status(i, TrigStatus::CheckError);
        } else {
            self.set_status(i, TrigStatus::Ok);
            rc = 0;
        }
        rc
    }

    /// trigger_check_thr
    fn trigger_check_thr(&self) {
        let env = self.env;
        let mut lmgr = match Lmgr::init_access(env.lmgr_cfg, &env.log) {
            Ok(l) => l,
            Err(rc) => {
                self.display(LVL_CRIT, format!("Could not connect to database (error {rc}). Trigger checking cannot be \
                    started.").as_bytes());
                return;
            }
        };
        // C never moved its last_action_check: once the first interval was
        // over, it checked the outstanding actions at every trigger pass
        let mut last_action_check = crate::now();
        let on_startup = {
            let mut c = lock(&self.config);
            if c.check_action_status_on_startup && self.descr.status_current.is_none() {
                self.display(LVL_MAJOR, b"'check_action_on_startup' is enabled, but no 'status_current' is defined \
                    for this policy: skipping action check (check_action_on_startup=no).");
                c.check_action_status_on_startup = false;
            }
            c.check_action_status_on_startup
        };
        if on_startup {
            self.check_outstanding(&mut lmgr);
        }
        loop {
            let mut max_usage = 0.0f64;
            // check every trigger
            let count = lock(&self.config).triggers.len();
            for i in 0..count {
                let (tname, interval) = {
                    let c = lock(&self.config);
                    (c.triggers[i].name(), c.triggers[i].check_interval)
                };
                if self.aborted.load(Ordering::SeqCst) {
                    self.display(LVL_MAJOR, b"Stop requested: aborting trigger check");
                    break;
                }
                let last = lock(&self.trigger_info)[i].last_check;
                let now = crate::now();
                if now - last >= interval {
                    if last != 0 {
                        self.display(LVL_DEBUG, format!("Checking trigger #{i} ({tname}), last check {}s ago",
                            now - last).as_bytes());
                    } else {
                        self.display(LVL_DEBUG, format!("Checking trigger #{i} ({tname}), never checked").as_bytes());
                    }
                    let rc = self.check_trigger(i, &mut lmgr);
                    // last_check is not updated when the check failed
                    if rc != 0 {
                        if rc == libc::ECANCELED {
                            self.display(LVL_CRIT, format!("Trigger #{i} ({tname}): aborted.").as_bytes());
                        } else {
                            self.display(LVL_CRIT, format!("Trigger #{i} ({tname}): returned error {rc}... Will retry \
                                later").as_bytes());
                        }
                    } else {
                        lock(&self.trigger_info)[i].last_check = crate::now();
                    }
                }
                // in any case, the max usage
                let u = lock(&self.trigger_info)[i].last_usage;
                if u > max_usage {
                    max_usage = u;
                }
            }
            // the max usage, in the persistent stats
            if max_usage > 0.0 {
                let v = format!("{max_usage:.2}");
                if lmgr.set_var(USAGE_MAX_VAR, v.as_bytes()).is_err() {
                    self.display(LVL_CRIT, format!("Error updating value of {USAGE_MAX_VAR} variable (value = {v})")
                        .as_bytes());
                }
                self.display(LVL_EVENT, format!("Current usage max is {}%", f2(max_usage)).as_bytes());
            }
            if self.one_shot() || self.aborted.load(Ordering::SeqCst) {
                break;
            }
            // rh_intr_sleep: up to the interval, or until a stop. The
            // interval is read again each second: a reload that shortens
            // the triggers' check intervals ends a longer wait (C slept
            // the old one out, doc/RUST-PLAN.md)
            let start = crate::now();
            while crate::now() - start < self.gcd_interval.load(Ordering::SeqCst).max(1)
                && !self.aborted.load(Ordering::SeqCst) {
                crate::rh_sleep(1);
            }
            if self.aborted.load(Ordering::SeqCst) {
                break;
            }
            // check the outstanding actions
            let due = {
                let mut c = lock(&self.config);
                let delay = c.check_action_status_delay;
                if delay != 0 && crate::now() - last_action_check >= delay && self.descr.status_current.is_none() {
                    self.display(LVL_MAJOR, b"'check_actions_interval' is enabled but no 'status_current' is defined \
                        for this policy: disabling action check (check_actions_interval=0).");
                    c.check_action_status_delay = 0;
                }
                c.check_action_status_delay != 0 && crate::now() - last_action_check >= c.check_action_status_delay
            };
            if due {
                self.check_outstanding(&mut lmgr);
                last_action_check = crate::now();
            }
        }
        // (ListMgr_CloseAccess)
        drop(lmgr);
    }

    /// targeted_run: the policy on one target (--target), after a check
    /// of its usage against the level given (--target-usage). With
    /// --check-thresholds, only that check: never a run.
    ///
    /// C checked the level, but without one (or for a user, group, file or
    /// fileclass target) it went on to run the policy, and acted on the
    /// entries (C bug fixed, doc/RUST-PLAN.md): a check checks.
    fn targeted_run(&self) -> i32 {
        let env = self.env;
        let mut lmgr = match Lmgr::init_access(env.lmgr_cfg, &env.log) {
            Ok(l) => l,
            Err(rc) => {
                self.display(LVL_CRIT, format!("Could not connect to database (error {rc}). Trigger checking cannot be \
                    started.").as_bytes());
                return rc;
            }
        };
        if !self.check_fs_device() {
            return libc::ENODEV;
        }
        let opt = &self.opt;
        let mut limit = Counters { count: opt.max_action_nbr as u64, vol: opt.max_action_vol, ..Default::default() };
        let usage_target = matches!(opt.target, RunTarget::Fs | RunTarget::Ost(_) | RunTarget::Pool(_));
        let check_only = self.check_only();
        let rc = if usage_target && opt.usage_pct != -1.0 {
            // a trigger made of the level: high = low = the target usage
            let target = match opt.target {
                RunTarget::Ost(_) => Target::Ost,
                RunTarget::Pool(_) => Target::Pool,
                _ => Target::Fs,
            };
            let trig = Trigger {
                trigger_type: TrigType::Condition, target, list: Vec::new(), check_interval: 0, max_action_nbr: 0,
                max_action_vol: 0, hw: Threshold::Pct(opt.usage_pct), lw: Threshold::Pct(opt.usage_pct),
                post_trigger_wait: 0, alert_hw: false, alert_lw: false, action_params: Default::default(),
                params_mask: Default::default(),
            };
            let (name, u) = match &opt.target {
                RunTarget::Fs => ("filesystem".to_string(), self.fs_usage()),
                #[cfg(feature = "lustre")]
                RunTarget::Ost(i) => (format!("OST #{i}"),
                    lamplighter_listmgr::lustre::ost_usage(&env.log, &env.g.fs_path, *i)),
                RunTarget::Pool(p) => (format!("pool '{}'", String::from_utf8_lossy(p)), self.pool_usage(p)),
                _ => ("".to_string(), Err(libc::ENOTSUP)),
            };
            match u {
                Err(rc) => {
                    self.display(LVL_CRIT, format!("Cannot retrieve usage for {name}: {}", strerror(rc.abs()))
                        .as_bytes());
                    rc
                }
                Ok(u) => {
                    let mut usage = 0.0;
                    match env.check_statfs(&trig, &name, &u, &mut limit, &mut usage) {
                        Ok(()) if check_only => 0,
                        Ok(()) if !limit.is_set() => {
                            self.display(LVL_CRIT, format!("{name} is already under the given threshold").as_bytes());
                            0
                        }
                        Ok(()) => return self.manual_run(&mut lmgr, limit),
                        Err(rc) => rc,
                    }
                }
            }
        } else if check_only {
            self.display(LVL_MAJOR, &cat!(b"No usage level to check for ", opt.target.describe(),
                b" (--check-thresholds never runs actions): nothing to do."));
            0
        } else {
            return self.manual_run(&mut lmgr, limit);
        };
        drop(lmgr);
        rc
    }

    /// targeted_run's run: the target with these limits
    fn manual_run(&self, lmgr: &mut Lmgr, limit: Counters) -> i32 {
        if self.aborted.load(Ordering::SeqCst) {
            return 0;
        }
        let mut param = RunParam { target: self.opt.target.clone(), target_ctr: limit, time_mod: None,
                                   action_params: None };
        self.set_limits(None, &mut param.target_ctr);
        param.time_mod = self.check_maintenance_mode(lmgr);
        let buff = param.target.describe();
        self.display(LVL_EVENT, &cat!(b"Checking policy rules for ", buff));
        self.store_start_stats(lmgr, crate::now(), &cat!(b"manual run, target: ", buff));
        self.run.first_eligible.store(0, Ordering::SeqCst);
        let (rc, summary) = self.run_policy(&param, lmgr);
        self.report_policy_run(&param, &summary, lmgr, None, rc);
        rc
    }

    /// set_limits: the trigger's and the policy's limits, where lower
    fn set_limits(&self, t: Option<&Trigger>, limit: &mut Counters) {
        let c = lock(&self.config);
        let min = |cur: u64, v: u64| if cur == 0 { v } else { cur.min(v) };
        if let Some(t) = t.filter(|t| t.max_action_nbr != 0) {
            limit.count = min(limit.count, t.max_action_nbr as u64);
        }
        if c.max_action_nbr != 0 {
            limit.count = min(limit.count, c.max_action_nbr as u64);
        }
        if let Some(t) = t.filter(|t| t.max_action_vol != 0) {
            limit.vol = min(limit.vol, t.max_action_vol);
        }
        if c.max_action_vol != 0 {
            limit.vol = min(limit.vol, c.max_action_vol);
        }
    }

    /// check_maintenance_mode: the time modifier before a maintenance
    fn check_maintenance_mode(&self, lmgr: &mut Lmgr) -> Option<TimeMod> {
        let (window, min_delay) = {
            let c = lock(&self.config);
            (c.pre_maintenance_window, c.maint_min_apply_delay)
        };
        if window == 0 {
            return None;
        }
        let v = lmgr.get_var("NextMaintenance").ok().filter(|v| !v.is_empty())?;
        let next = lamplighter_config::cvt::scan_int(&v).1 as i64;
        if next <= 0 {
            return None;
        }
        let date = strftime(next);
        let now = crate::now();
        if next < now {
            logs::display(&self.env.log, LVL_DEBUG, TAG, &cat!(b"Maintenance time is in the past (", date,
                b"): no time modifier"));
            None
        } else if now < next - window {
            logs::display(&self.env.log, LVL_VERB, TAG, &cat!(b"Maintenance time is set (", date,
                b"): maintenance window will start in ", lamplighter_config::cvt::format_duration(next - window - now)));
            None
        } else {
            let m = TimeMod { time_factor: (next - now) as f64 / window as f64, time_min: min_delay };
            logs::display(&self.env.log, LVL_MAJOR, TAG, &cat!(b"Currently in maintenance mode (maintenance is in ",
                lamplighter_config::cvt::format_duration(next - now), format!("): time modifier = {}%",
                f2(100.0 * m.time_factor)).as_bytes()));
            Some(m)
        }
    }

    /// store_policy_start_stats
    fn store_start_stats(&self, lmgr: &mut Lmgr, start: i64, trigger: &[u8]) {
        let tag = self.tag();
        let _ = lmgr.set_var(&format!("{tag}_start_current"), (start as u64).to_string().as_bytes());
        let _ = lmgr.set_var(&format!("{tag}_trigger_current"), trigger);
    }

    /// store_policy_run_stats
    fn store_run_stats(&self, lmgr: &mut Lmgr, start: i64, end: i64, trigger: &[u8], status: &[u8]) {
        let tag = self.tag();
        let _ = lmgr.del_var(&format!("{tag}_start_current"));
        let _ = lmgr.del_var(&format!("{tag}_trigger_current"));
        let _ = lmgr.set_var(&format!("{tag}_start"), (start as u64).to_string().as_bytes());
        let _ = lmgr.set_var(&format!("{tag}_end"), (end as u64).to_string().as_bytes());
        let _ = lmgr.set_var(&format!("{tag}_trigger"), trigger);
        let _ = lmgr.set_var(&format!("{tag}_status"), status);
    }

    /// report_policy_run (`trigger`: None for a manual run)
    fn report_policy_run(&self, param: &RunParam, summary: &Summary, lmgr: &mut Lmgr, trigger: Option<usize>, rc: i32) {
        let end = crate::now();
        let tgt = match &param.target {
            RunTarget::Ost(_) => Target::Ost,
            RunTarget::Pool(_) => Target::Pool,
            _ => Target::Fs,
        };
        self.display(LVL_DEBUG, print_ctr("target", &param.target_ctr, tgt).as_bytes());
        self.display(LVL_DEBUG, print_ctr("done", &summary.action_ctr, tgt).as_bytes());
        let tstr = param.target.describe();
        let trig = trigger.map(|i| lock(&self.config).triggers[i].clone());
        let trigger_buff = match (&trig, trigger) {
            (Some(t), Some(i)) => {
                {
                    let mut ti = lock(&self.trigger_info);
                    ti[i].last_ctr = summary.action_ctr;
                    let tc = &mut ti[i].total_ctr;
                    tc.count += summary.action_ctr.count;
                    tc.vol += summary.action_ctr.vol;
                    tc.blocks += summary.action_ctr.blocks;
                    tc.targeted += summary.action_ctr.targeted;
                }
                cat!(format!("trigger: {} ({}), target: ", t.name(),
                    if self.one_shot() { "one-shot command" } else { "daemon" }).as_bytes(), tstr)
            }
            _ => cat!(b"manual run, target: ", tstr),
        };
        let spent = ((end - summary.policy_start) as u32).max(1);
        let time_buff = lamplighter_config::cvt::format_duration(spent as i64);
        let vol = fsize(summary.action_ctr.vol);
        let bw = fsize(summary.action_ctr.vol / spent as u64);
        let rate = f2((summary.action_ctr.count as f32 / spent as f32) as f64);
        let set = |s: TrigStatus| if let Some(i) = trigger { self.set_status(i, s) };
        let status_buff: Vec<u8>;
        if rc == 0 {
            self.display(LVL_MAJOR, &cat!(b"Policy run summary: time=", time_buff, b"; target=", tstr,
                format!("; {} successful actions ({rate}/sec); volume: {vol} ({bw}/sec); {} entries skipped; {} errors.",
                summary.action_ctr.count, summary.skipped, summary.errors).as_bytes()));
            status_buff = format!("{} successful actions, volume: {vol}; {} entries skipped; {} errors",
                summary.action_ctr.count, summary.skipped, summary.errors).into_bytes();
            if crate::run::not_reached(&summary.action_ctr, &param.target_ctr) {
                let buff = done_vs_target(&summary.action_ctr, &param.target_ctr);
                match (&trig, trigger) {
                    (Some(t), Some(i)) => {
                        self.display(LVL_CRIT, format!("Warning: could not reach the specified policy target for trigger #{i} ({}): {buff}", t.name()).as_bytes());
                        if t.alert_lw {
                            let title = cat!(format!("{} on ", self.tag()).as_bytes(), self.env.g.fs_path,
                                b": could not reach policy target");
                            let body = format!("Could not reach the specified target for policy '{}', trigger #{i} \
                                ({})\n{buff}\nTargeted: {}\nDone: {}", self.tag(), t.name(),
                                sprint_ctr(&param.target_ctr, tgt), sprint_ctr(&summary.action_ctr, tgt));
                            logs::alert(&self.env.log, &title, body.as_bytes());
                        }
                    }
                    _ => self.display(LVL_CRIT, format!("Warning: could not reach the specified policy target: {buff}")
                        .as_bytes()),
                }
                set(TrigStatus::NotEnough);
            } else {
                set(TrigStatus::Ok);
            }
        } else if rc == libc::ENOENT {
            set(TrigStatus::NoList);
            self.display(LVL_EVENT, &cat!(b"Could not run policy on ", tstr, b": no list is available."));
            status_buff = b"Could not run policy: no list is available".to_vec();
        } else if rc == libc::ECANCELED {
            set(TrigStatus::Aborted);
            self.display(LVL_CRIT, &cat!(b"Policy run aborted after ", time_buff, b"; target=", tstr,
                format!("; {} successful actions ({rate}/sec); volume: {vol} ({bw}/sec); {} entries skipped; {} errors.",
                summary.action_ctr.count, summary.skipped, summary.errors).as_bytes()));
            status_buff = format!("Policy run aborted after {} successful actions, volume: {vol}; {} entries skipped; {} errors", summary.action_ctr.count, summary.skipped, summary.errors).into_bytes();
        } else {
            set(TrigStatus::CheckError);
            self.display(LVL_CRIT, &cat!(b"Error running policy on ", tstr, format!(". {} successful actions; volume: {vol}; {} entries skipped; {} errors.", summary.action_ctr.count, summary.skipped,
                summary.errors).as_bytes()));
            status_buff = format!("Fatal error running policy after {} successful actions, volume: {vol}; {} entries skipped; {} errors", summary.action_ctr.count, summary.skipped, summary.errors).into_bytes();
        }
        self.store_run_stats(lmgr, summary.policy_start, end, &trigger_buff, &status_buff);
        logs::flush_all();
    }

    /// policy_module_stop
    pub fn stop(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }

    /// policy_module_wait: until the trigger (or targeted run) thread ends
    pub fn wait(&self) -> i32 {
        if !self.waiting.swap(true, Ordering::SeqCst) {
            if let Some(h) = lock(&self.thread).take() {
                let _ = h.join();
            }
            self.waiting.store(false, Ordering::SeqCst);
        } else {
            // the second thread that waits polls the flag
            while self.waiting.load(Ordering::SeqCst) {
                crate::rh_sleep(1);
            }
        }
        0
    }

    /// policy_module_dump_stats
    pub fn dump_stats(&self) {
        let s = |m: String| logs::display(&self.env.log, LVL_MAJOR, "STATS", m.as_bytes());
        let tag = self.tag();
        s(format!("======= {tag} policy: trigger stats ======"));
        let c = lock(&self.config).clone();
        let infos = lock(&self.trigger_info).clone();
        for (i, (t, info)) in c.triggers.iter().zip(infos.iter()).enumerate() {
            let trig = format!("Trigger #{i} ({})", t.name());
            let when = String::from_utf8_lossy(&strftime(info.last_check)).into_owned();
            s(match info.status {
                TrigStatus::NotChecked => format!("{trig:<30}: not checked yet."),
                TrigStatus::BeingChecked => format!("{trig:<30}: being checked."),
                TrigStatus::Running => format!("{trig:<30}: running."),
                TrigStatus::Ok => format!("{trig:<30}: OK (last check: {when})."),
                TrigStatus::NoList => format!("{trig:<30}: no list available (last check: {when})."),
                TrigStatus::NotEnough => {
                    format!("{trig:<30}: last run ({when}) was incomplete: not enough candidate entries.")
                }
                TrigStatus::CheckError => format!("{trig:<30}: last check failed ({when})."),
                TrigStatus::Aborted => format!("{trig:<30}: last run aborted ({when})"),
                TrigStatus::Unsupported => format!("{trig:<30}: not supported."),
            });
            s(print_ctr("    last run", &info.last_ctr, t.target));
            if !self.one_shot() {
                s(print_ctr("    total   ", &info.total_ctr, t.target));
            }
        }
        use crate::run::*;
        let q = self.run.queue.stats();
        let now = crate::now();
        s(format!("======= {tag} policy: action stats ======"));
        s(format!("idle threads       = {}", q.nb_thr_waiting));
        s(format!("queued entries     = {}", q.nb_items));
        s("action status:".to_string());
        // (AS_OK always, the others when they occurred)
        for (i, n) in q.status.iter().enumerate() {
            if *n > 0 || i == AS_OK {
                s(format!("    {:<30} = {n}", ACTION_STATUS_DESCR[i]));
            }
        }
        let fb = &q.feedback;
        if fb[AF_TARGETED_OK] > 0 {
            s(format!("{} actions successful/{}, {} ({} blocks, {} in target devices)", fb[AF_NBR_OK],
                fb[AF_NBR_OK] + fb[AF_NBR_NOK], fsize(fb[AF_VOL_OK]), fb[AF_BLOCKS_OK], fb[AF_TARGETED_OK]));
        } else {
            s(format!("{} actions successful/{}, {} ({} blocks)", fb[AF_NBR_OK], fb[AF_NBR_OK] + fb[AF_NBR_NOK],
                fsize(fb[AF_VOL_OK]), fb[AF_BLOCKS_OK]));
        }
        if q.last_submitted != 0 {
            s(format!("last action queued    {:2} s ago", (now - q.last_submitted) as i32));
        }
        if q.last_unqueued != 0 {
            s(format!("last action started   {:2} s ago", (now - q.last_unqueued) as i32));
        }
        if q.last_ack != 0 {
            s(format!("last action completed {:2} s ago", (now - q.last_ack) as i32));
        }
    }
}

/// print_ctr
fn print_ctr(header: &str, c: &Counters, target: Target) -> String {
    if !c.is_set() {
        return format!("{header}: none");
    }
    if cfg!(feature = "lustre") && matches!(target, Target::Ost | Target::Pool) {
        format!("{header}: {} entries, total volume {} ({} blocks, {} in target devices)", c.count, fsize(c.vol),
            c.blocks, c.targeted)
    } else {
        format!("{header}: {} entries, total volume {} ({} blocks)", c.count, fsize(c.vol), c.blocks)
    }
}

/// sprint_ctr: a counter's description ("none" when not set)
fn sprint_ctr(c: &Counters, target: Target) -> String {
    let s = print_ctr("", c, target);
    s[2..].to_string()
}

/// print_done_vs_target: what was not reached. (For the blocks on the
/// target devices, C printed the blocks done and targeted instead:
/// fixed, doc/RUST-PLAN.md.)
fn done_vs_target(done: &Counters, target: &Counters) -> String {
    let mut parts = Vec::new();
    if target.count != 0 && done.count < target.count {
        parts.push(format!("{} entries/{} targeted", done.count, target.count));
    }
    if target.vol != 0 && done.vol < target.vol {
        parts.push(format!("{} bytes/{} targeted", done.vol, target.vol));
    }
    if target.blocks != 0 && done.blocks < target.blocks {
        parts.push(format!("{} blocks/{} targeted", done.blocks, target.blocks));
    }
    if target.targeted != 0 && done.targeted < target.targeted {
        parts.push(format!("{} blocks in target device/{} targeted", done.targeted, target.targeted));
    }
    parts.join(", ")
}

/// strftime("%Y/%m/%d %T", localtime_r(t))
pub(crate) fn strftime(t: i64) -> Vec<u8> {
    let t = t as libc::time_t;
    // SAFETY: localtime_r and strftime with valid buffers
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let mut buf = [0u8; 256];
        let n = libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(),
            c"%Y/%m/%d %T".as_ptr(), &tm);
        buf[..n].to_vec()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The scheduler's name (sched_name: without the module's prefix)
fn sched_name(name: &[u8]) -> String {
    let short = name.iter().position(|&c| c == b'.').map_or(name, |i| &name[i + 1..]);
    String::from_utf8_lossy(short).into_owned()
}

/// policy_module_start: the policy's schedulers, worker threads and
/// trigger thread (or, for a targeted run, its check). Err(ENOENT): the
/// policy is disabled (no trigger and no target, or no rule).
pub fn module_start(env: &'static RunEnv, descr: &'static PolicyDescr, config: Arc<Mutex<RunConfig>>, opt: &PolicyOpt)
    -> Result<Arc<PolicyInfo>, i32> {
    let tag = String::from_utf8_lossy(&descr.name).into_owned();
    let display = |level: i32, msg: &[u8]| logs::display(&env.log, level, &tag, msg);
    let c = lock(&config).clone();
    // the schedulers
    let mut sched = Vec::new();
    for (name, cfg) in &c.schedulers {
        display(LVL_DEBUG, format!("Initializing scheduler '{}'", sched_name(name)).as_bytes());
        match crate::run::SchedRes::new(cfg) {
            Some(r) => sched.push(r),
            None => {
                display(LVL_CRIT, format!("Failed to initialize scheduler '{}'", sched_name(name)).as_bytes());
                return Err(libc::ENOTSUP);
            }
        }
    }
    // at least one trigger, and rules
    if opt.target == RunTarget::None && c.triggers.is_empty() {
        display(LVL_CRIT, b"No trigger defined in configuration file, and no target specified on command line. \
            Disabling action scheduling.");
        return Err(libc::ENOENT);
    } else if descr.whitelist.len() + descr.ignore_list.len() + descr.rules.len() == 0
        && opt.flags & RUNFLG_IGNORE_POL == 0 {
        display(LVL_CRIT, b"No policy rules defined in configuration file... Disabling action scheduling.");
        return Err(libc::ENOENT);
    }
    // a notice when no default rule is defined
    if !descr.rules.iter().any(|r| lamplighter_config::cvt::eq_nocase(&r.id, b"default")) {
        display(LVL_EVENT, b"Notice: no 'default' policy rule is defined. Unmatched entries will be ignored.");
    }
    let fs_dev = lock(&env.fs).dev_id;
    let pol = Arc::new(PolicyInfo {
        descr, config, flags: opt.flags, opt: opt.clone(), env, fs_dev: Mutex::new(fs_dev),
        trigger_info: Mutex::new(vec![TriggerInfo::default(); if opt.target == RunTarget::None {
            c.triggers.len()
        } else {
            0
        }]),
        aborted: AtomicBool::new(false), gcd_interval: AtomicI64::new(1), thread: Mutex::new(None),
        waiting: AtomicBool::new(false), run: RunState::new(c.queue_size, sched),
    });
    // each scheduler's thread (its delayed entries)
    for i in 0..pol.run.sched.len() {
        let p = pol.clone();
        std::thread::spawn(move || p.sched_enqueue_thr(i));
    }
    // the intervals only matter in daemon mode
    if opt.flags & RUNFLG_ONCE == 0 {
        update_check_interval(&pol);
    }
    // the worker threads, each with its database connection
    for _ in 0..c.nb_threads {
        let p = pol.clone();
        std::thread::spawn(move || {
            let lmgr = match Lmgr::init_access(p.env.lmgr_cfg, &p.env.log) {
                Ok(l) => l,
                Err(rc) => {
                    p.display(LVL_CRIT, format!("Could not connect to database (error {rc}). Exiting.").as_bytes());
                    logs::flush_all();
                    std::process::exit(rc);
                }
            };
            p.worker(lmgr)
        });
    }
    // the trigger thread, or the targeted run's
    let p = pol.clone();
    let h = if opt.target == RunTarget::None {
        std::thread::spawn(move || p.trigger_check_thr())
    } else {
        std::thread::spawn(move || {
            let rc = p.targeted_run();
            p.display(LVL_DEBUG, format!("Policy run terminated with status {rc}").as_bytes());
        })
    };
    *lock(&pol.thread) = Some(h);
    Ok(pol)
}

/// policy_module_update_check_interval: the GCD of the triggers' check
/// intervals
pub fn update_check_interval(pol: &PolicyInfo) {
    let c = lock(&pol.config);
    let mut g = 1;
    if c.triggers.len() == 1 {
        g = c.triggers[0].check_interval;
    } else if c.triggers.len() > 1 {
        g = c.triggers.iter().skip(1).fold(c.triggers[0].check_interval, |a, t| gcd(a, t.check_interval));
    }
    pol.gcd_interval.store(g, Ordering::SeqCst);
    if !c.triggers.is_empty() {
        pol.display(LVL_DEBUG, format!("GCD of trigger check intervals is {}s", g as u32).as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_as_512_byte_blocks_round_up() {
        assert_eq!(blocks512(10, 512), 10);
        assert_eq!(blocks512(10, 4096), 80);
        assert_eq!(blocks512(3, 1000), 6);
    }

    #[test]
    fn percentages_print_as_glibc_does() {
        assert_eq!(f2(94.736842), "94.74");
        assert_eq!(f2(f64::NAN), "nan");
        assert_eq!(f2(-f64::NAN), "-nan");
        assert_eq!(f2(f64::INFINITY), "inf");
    }

    #[test]
    fn check_intervals_gcd() {
        assert_eq!(gcd(300, 120), 60);
        assert_eq!(gcd(7, 0), 7);
    }

    #[test]
    fn counters_are_set_by_any_field() {
        assert!(!Counters::default().is_set());
        assert!(Counters { targeted: 1, ..Default::default() }.is_set());
    }
}
