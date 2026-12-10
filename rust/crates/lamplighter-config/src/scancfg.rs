// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/fs_scan/fs_scan_main.c (the FS_Scan
// configuration) and src/entry_processor/entry_proc_tools.c (the
// EntryProcessor configuration and the pipeline's thread limits)
// (Copyright (C) CEA/DAM, CeCILL-C).

//! The configuration of the scanner (FS_Scan) and of the entry pipeline
//! (EntryProcessor), stage 5b. The daemon loads them; the tools do not.

use crate::access::{self, Config, Kind};
use crate::tree::Item;
use crate::attrs::AttrMask;
use crate::boolexpr::{self, Node};
use crate::helpers::{self as h, optional, CfgError, ENOENT};
use crate::logs::{self, LogState, LVL_CRIT, LVL_MAJOR};
use crate::smi::Registry;

const MINUTE: i64 = 60;
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

const FSSCAN: &[u8] = b"FS_Scan";
const ENTRYPROC: &[u8] = b"EntryProcessor";

/// An Ignore block (whitelist_item_t)
#[derive(Clone, Debug)]
pub struct IgnoreItem {
    pub expr: Node,
    pub mask: AttrMask,
}

/// fs_scan_config_t
#[derive(Clone, Debug)]
pub struct FsScanConfig {
    pub nb_threads_scan: u32,
    pub min_scan_interval: i64,
    pub max_scan_interval: i64,
    pub scan_retry_delay: i64,
    pub scan_op_timeout: i64,
    pub exit_on_timeout: bool,
    pub spooler_check_interval: i64,
    pub nb_prealloc_tasks: u32,
    pub ignore: Vec<IgnoreItem>,
    /// scan_only directories
    pub dir_list: Vec<Vec<u8>>,
    pub completion_command: Option<Vec<Vec<u8>>>,
}

impl Default for FsScanConfig {
    /// fs_scan_cfg_set_default
    fn default() -> FsScanConfig {
        let (min, max) = if cfg!(feature = "changelogs") { (7 * DAY, 30 * DAY) } else { (DAY, 7 * DAY) };
        FsScanConfig {
            nb_threads_scan: 2,
            min_scan_interval: min,
            max_scan_interval: max,
            scan_retry_delay: HOUR,
            scan_op_timeout: 0,
            exit_on_timeout: false,
            spooler_check_interval: MINUTE,
            nb_prealloc_tasks: 256,
            ignore: Vec::new(),
            dir_list: Vec::new(),
            completion_command: None,
        }
    }
}

/// fs_scan_cfg_read
pub fn read_fs_scan(cfg: &Config, reg: &Registry, log: &LogState, uid_gid_as_numbers: bool)
    -> Result<FsScanConfig, CfgError> {
    let mut c = FsScanConfig::default();
    let allowed = ["scan_interval", "min_scan_interval", "max_scan_interval", "scan_retry_delay", "nb_threads_scan",
                   "scan_op_timeout", "exit_on_timeout", "spooler_check_interval", "nb_prealloc_tasks",
                   "completion_command", "scan_only", "Ignore"];
    let b = match h::get_block(cfg, FSSCAN) {
        Ok(b) => b,
        Err(e) if e.rc == ENOENT => return Ok(c),
        Err(e) => return Err(e),
    };
    // read_scalar_params, in the table's order
    let pn = h::POSITIVE | h::NOT_NULL;
    if let Some(v) = optional(h::get_int(cfg, b, FSSCAN, b"nb_threads_scan", pn, false), pn)? {
        c.nb_threads_scan = v as u32;
    }
    if let Some(v) = optional(h::get_duration(cfg, b, FSSCAN, b"scan_retry_delay", pn, false), pn)? {
        c.scan_retry_delay = v;
    }
    if let Some(v) = optional(h::get_duration(cfg, b, FSSCAN, b"scan_op_timeout", h::POSITIVE, false), h::POSITIVE)? {
        c.scan_op_timeout = v;
    }
    if let Some(v) = optional(h::get_bool(cfg, b, FSSCAN, b"exit_on_timeout", 0, false), 0)? {
        c.exit_on_timeout = v;
    }
    if let Some(v) = optional(h::get_duration(cfg, b, FSSCAN, b"spooler_check_interval", pn, false), pn)? {
        c.spooler_check_interval = v;
    }
    if let Some(v) = optional(h::get_int(cfg, b, FSSCAN, b"nb_prealloc_tasks", pn, false), pn)? {
        c.nb_prealloc_tasks = v as u32;
    }
    if let Some(v) = optional(h::get_command(cfg, b, FSSCAN, b"completion_command", 0), 0)? {
        c.completion_command = v;
    }
    // the scan intervals
    let mut intl_set = false;
    if let Some(v) = optional(h::get_duration(cfg, b, FSSCAN, b"min_scan_interval", pn, false), pn)? {
        c.min_scan_interval = v;
        intl_set = true;
    }
    if let Some(v) = optional(h::get_duration(cfg, b, FSSCAN, b"max_scan_interval", pn, false), pn)? {
        c.max_scan_interval = v;
        intl_set = true;
    }
    if let Some(v) = optional(h::get_duration(cfg, b, FSSCAN, b"scan_interval", pn, false), pn)? {
        if intl_set {
            return Err(CfgError::inval(b"scan_interval parameter cannot be used with min/max_scan_interval".to_vec()));
        }
        c.min_scan_interval = v;
        c.max_scan_interval = v;
    }
    // Ignore blocks and scan_only directives
    let ctx = boolexpr::Ctx { reg, log, uid_gid_as_numbers, smi: None, lenient: false };
    for item in access::content(b) {
        match access::kind(item) {
            Kind::Var => {
                let Some((name, val, _)) = access::key_value(item) else {
                    return Err(CfgError::inval(Vec::new()));
                };
                if crate::cvt::eq_nocase(name, b"scan_only") {
                    c.dir_list.push(crate::lexer::cstr(val).to_vec());
                }
            }
            Kind::Block => {
                let name = access::name(item).unwrap_or(b"");
                if crate::cvt::eq_nocase(name, b"Ignore") {
                    let (expr, mask) = boolexpr::get_bool_expr(&ctx, item, name)?;
                    c.ignore.push(IgnoreItem { expr, mask });
                }
            }
            _ => {}
        }
    }
    for w in h::unknown_parameters(cfg, b, FSSCAN, &allowed) {
        logs::display(log, LVL_CRIT, "Config Check", &w);
    }
    Ok(c)
}

impl FsScanConfig {
    pub fn dump(&self) -> Vec<u8> {
        let mut o = format!("fsscan nb_threads_scan={} min_scan_interval={} max_scan_interval={} scan_retry_delay={} \
            scan_op_timeout={} exit_on_timeout={} spooler_check_interval={} nb_prealloc_tasks={}",
            self.nb_threads_scan, self.min_scan_interval, self.max_scan_interval, self.scan_retry_delay,
            self.scan_op_timeout, self.exit_on_timeout as i32, self.spooler_check_interval, self.nb_prealloc_tasks)
            .into_bytes();
        o.extend_from_slice(b" completion_command=");
        match &self.completion_command {
            None => o.extend_from_slice(b"NULL"),
            Some(words) => {
                for (i, w) in words.iter().enumerate() {
                    if i > 0 {
                        o.push(b',');
                    }
                    crate::modules::esc(&mut o, w);
                }
            }
        }
        o.extend_from_slice(format!(" scan_only={}", self.dir_list.len()).as_bytes());
        for d in &self.dir_list {
            o.push(b' ');
            crate::modules::esc(&mut o, d);
        }
        o.extend_from_slice(format!(" ignore={}", self.ignore.len()).as_bytes());
        for i in &self.ignore {
            o.extend_from_slice(format!(" mask={:x}/{:x}/{:x} ", i.mask.std, i.mask.status, i.mask.sm_info).as_bytes());
            boolexpr::dump(&mut o, &i.expr);
        }
        o.push(b'\n');
        o
    }
}

// --- EntryProcessor --------------------------------------------------------------

pub const STAGE_FLAG_SEQUENTIAL: u32 = 0x01;
pub const STAGE_FLAG_MAX_THREADS: u32 = 0x04;
pub const STAGE_FLAG_PARALLEL: u32 = 0x08;
pub const STAGE_FLAG_SYNC: u32 = 0x10;
pub const STAGE_FLAG_ID_CONSTRAINT: u32 = 0x100;

/// A stage of the standard pipeline (pipeline_stage_t, as configured)
#[derive(Clone, Debug)]
pub struct Stage {
    pub name: &'static str,
    pub flags: u32,
    pub max_thread_count: u32,
}

/// diff_pipeline[] (lamplighter-diff): fixed, not configured
pub fn diff_pipeline() -> Vec<Stage> {
    let s = |name, flags, max| Stage { name, flags, max_thread_count: max };
    vec![
        s("STAGE_GET_FID", STAGE_FLAG_PARALLEL | STAGE_FLAG_SYNC, 0),
        s("STAGE_GET_INFO_DB", STAGE_FLAG_PARALLEL | STAGE_FLAG_SYNC | STAGE_FLAG_ID_CONSTRAINT, 0),
        s("STAGE_GET_INFO_FS", STAGE_FLAG_PARALLEL | STAGE_FLAG_SYNC, 0),
        s("STAGE_REPORT_DIFF", STAGE_FLAG_SEQUENTIAL | STAGE_FLAG_SYNC, 1),
        s("STAGE_APPLY", STAGE_FLAG_PARALLEL | STAGE_FLAG_SYNC, 0),
        s("STAGE_REPORT_RM", STAGE_FLAG_SEQUENTIAL | STAGE_FLAG_SYNC, 1),
    ]
}

/// std_pipeline[]: the stages and their initial flags
pub fn std_pipeline() -> Vec<Stage> {
    let s = |name, flags, max| Stage { name, flags, max_thread_count: max };
    let mut p = vec![
        s("STAGE_GET_FID", STAGE_FLAG_PARALLEL | STAGE_FLAG_SYNC, 0),
        s("STAGE_GET_INFO_DB", STAGE_FLAG_PARALLEL | STAGE_FLAG_SYNC | STAGE_FLAG_ID_CONSTRAINT, 0),
        s("STAGE_GET_INFO_FS", STAGE_FLAG_PARALLEL | STAGE_FLAG_SYNC, 0),
        s("STAGE_PRE_APPLY", STAGE_FLAG_PARALLEL | STAGE_FLAG_SYNC, 0),
        s("STAGE_DB_APPLY", STAGE_FLAG_PARALLEL | STAGE_FLAG_SYNC, 0),
    ];
    if cfg!(feature = "changelogs") {
        p.push(s("STAGE_CHGLOG_CLR", STAGE_FLAG_SEQUENTIAL | STAGE_FLAG_SYNC, 1));
    }
    p.push(s("STAGE_RM_OLD_ENTRIES", STAGE_FLAG_SEQUENTIAL | STAGE_FLAG_SYNC, 0));
    p
}

/// The DB_APPLY stage's index
pub const DB_APPLY: usize = 4;

/// entry_proc_config_t, with the pipeline it configures
#[derive(Clone, Debug)]
pub struct EntryProcConfig {
    pub nb_thread: u32,
    pub max_pending_operations: u32,
    pub max_batch_size: u32,
    pub match_classes: bool,
    pub detect_fake_mtime: bool,
    pub pipeline: Vec<Stage>,
}

impl EntryProcConfig {
    /// entry_proc_cfg_set_default (`parallel`: lmgr_parallel_batches(),
    /// no accounting)
    pub fn new(parallel: bool) -> EntryProcConfig {
        EntryProcConfig {
            nb_thread: if parallel { 16 } else { 10 },
            max_pending_operations: 100,
            max_batch_size: 100,
            match_classes: true,
            detect_fake_mtime: false,
            pipeline: std_pipeline(),
        }
    }
}

/// set_default_pipeline_config
fn set_default_pipeline(c: &mut EntryProcConfig, parallel: bool) {
    let n = c.nb_thread;
    let batch = c.max_batch_size;
    let st = &mut c.pipeline[DB_APPLY];
    if st.flags & STAGE_FLAG_PARALLEL != 0 {
        st.flags &= !STAGE_FLAG_PARALLEL;
        st.flags |= STAGE_FLAG_MAX_THREADS;
        st.max_thread_count = if parallel && batch > 1 {
            if n < 4 { 1 } else { 2 * n / 5 }
        } else if n < 4 {
            n.wrapping_sub(1).max(1)
        } else if n < 8 {
            n - 2
        } else {
            (8 * n) / 10
        };
    } else if st.flags & STAGE_FLAG_MAX_THREADS != 0 && st.max_thread_count > n.wrapping_sub(1) {
        st.max_thread_count = n.wrapping_sub(1);
    }
    // batching without parallel batches: one DB_APPLY thread
    if !parallel && batch != 1 && st.flags & STAGE_FLAG_MAX_THREADS != 0 {
        st.max_thread_count = 1;
    }
}

/// load_pipeline_config: the <stage>_threads_max parameters
fn load_pipeline(cfg: &Config, b: &Item, c: &mut EntryProcConfig, parallel: bool) -> Result<(), CfgError> {
    let (n, batch) = (c.nb_thread, c.max_batch_size);
    for i in 0..c.pipeline.len() {
        let var = format!("{}_threads_max", c.pipeline[i].name);
        let v = match h::get_int(cfg, b, ENTRYPROC, var.as_bytes(), h::POSITIVE, false) {
            Ok(p) => p.value,
            Err(e) if e.rc == ENOENT => continue,
            Err(e) => return Err(e),
        };
        if v <= 0 {
            continue; // 0: keep the default
        }
        let st = &mut c.pipeline[i];
        if st.flags & STAGE_FLAG_PARALLEL != 0 {
            st.flags &= !STAGE_FLAG_PARALLEL;
            st.flags |= STAGE_FLAG_MAX_THREADS;
            st.max_thread_count = n;
        }
        if st.flags & STAGE_FLAG_MAX_THREADS != 0 {
            if !parallel && i == DB_APPLY && batch != 1 && v > 1 {
                return Err(CfgError::inval(format!("Wrong value for '{var}': Parallelizing batched DB operations \
                    is not allowed when accounting is ON.\nRemove this tuning, disable accounting (accounting = no) \
                    or disable batching (max_batch_size=1) to parallelize this stage.").into_bytes()));
            }
            st.max_thread_count = if i == DB_APPLY && n > 1 { (n - 1).min(v as u32) } else { n.min(v as u32) };
        } else if st.flags & STAGE_FLAG_SEQUENTIAL != 0 && v != 1 {
            return Err(CfgError::inval(format!("{} is sequential. Cannot use {} threads at this stage.", st.name, v as u32)
                .into_bytes()));
        }
    }
    Ok(())
}

/// entry_proc_cfg_read (`parallel`: lmgr_parallel_batches())
pub fn read_entry_proc(cfg: &Config, log: &LogState, parallel: bool) -> Result<EntryProcConfig, CfgError> {
    let mut c = EntryProcConfig::new(parallel);
    let b = match h::get_block(cfg, ENTRYPROC) {
        Ok(b) => b,
        Err(e) if e.rc == ENOENT => {
            set_default_pipeline(&mut c, parallel);
            return Ok(c);
        }
        Err(e) => return Err(e),
    };
    let pn = h::POSITIVE | h::NOT_NULL;
    for (name, field) in [("nb_threads", &mut c.nb_thread), ("max_pending_operations", &mut c.max_pending_operations),
                          ("max_batch_size", &mut c.max_batch_size)] {
        if let Some(v) = optional(h::get_int(cfg, b, ENTRYPROC, name.as_bytes(), pn, false), pn)? {
            *field = v as u32;
        }
    }
    for (name, field) in [("match_classes", &mut c.match_classes), ("detect_fake_mtime", &mut c.detect_fake_mtime)] {
        if let Some(v) = optional(h::get_bool(cfg, b, ENTRYPROC, name.as_bytes(), 0, false), 0)? {
            *field = v;
        }
    }
    if c.nb_thread == 1 {
        logs::display(log, LVL_MAJOR, "EntryProc_Config",
            b"WARNING: EntryProcessor should have at least 2 threads to avoid pipeline step starvation!");
    }
    set_default_pipeline(&mut c, parallel);
    load_pipeline(cfg, b, &mut c, parallel)?;
    // deprecated Alert blocks
    for item in access::content(b) {
        if access::kind(item) == Kind::Block && crate::cvt::eq_nocase(access::name(item).unwrap_or(b""), b"Alert") {
            logs::display(log, LVL_MAJOR, "EntryProc_Config",
                b"WARNING: Alert blocks are deprecated. Configure an alert policy instead (include 'alerts.inc').");
        }
    }
    let mut allowed: Vec<String> = ["nb_threads", "max_pending_operations", "max_batch_size", "match_classes",
                                    "detect_fake_mtime"].iter().map(|s| s.to_string()).collect();
    allowed.extend(c.pipeline.iter().map(|s| format!("{}_threads_max", s.name)));
    let allowed: Vec<&str> = allowed.iter().map(String::as_str).collect();
    for w in h::unknown_parameters(cfg, b, ENTRYPROC, &allowed) {
        logs::display(log, LVL_CRIT, "Config Check", &w);
    }
    Ok(c)
}

impl EntryProcConfig {
    pub fn dump(&self) -> Vec<u8> {
        let mut o = format!("entryproc nb_threads={} max_pending_operations={} max_batch_size={} match_classes={} \
            detect_fake_mtime={}", self.nb_thread, self.max_pending_operations, self.max_batch_size,
            self.match_classes as i32, self.detect_fake_mtime as i32).into_bytes();
        for s in &self.pipeline {
            o.extend_from_slice(format!(" {}={:x}/{}", s.name, s.flags, s.max_thread_count).as_bytes());
        }
        o.push(b'\n');
        o
    }
}
