// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/policies/policy_run_cfg.c and the
// schedulers' configuration handlers in src/modules/common_sched.c,
// src/modules/sched_ratelimit.c and src/modules/test_sched.c
// (Copyright (C) CEA/DAM, CeCILL-C).

//! The "policy run" module (stage 6a, doc/RUST-POLICY-RUNS.md): for each
//! policy, its `<policy>_parameters` block (how its runs go: threads,
//! limits, sort order, timeouts, schedulers, the action and its
//! parameters) and its `<policy>_trigger` blocks (when it runs: periodic,
//! or on a usage threshold). Read after the policies, with C's defaults,
//! checks, messages and order of checks; reloaded with C's rules.

use crate::access::{self, Config, Kind};
use crate::attrs::{AttrMask, ATTR_INDEX_SIZE};
use crate::boolexpr::{self, LRU_ATTR_INVAL, LRU_ATTR_NONE};
use crate::cat;
use crate::cvt::eq_nocase;
use crate::helpers::{self as h, optional, CfgError, EEXIST, EINVAL, ENOENT};
use crate::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_MAJOR};
use crate::policies::{self, Action, Params, Policies, PolicyDescr, SORT_ASC, SORT_DESC};
use crate::smi::Registry;
use crate::tree::Item;

const TAG: &str = "PolicyRunCfg";
const PARAM_SUFFIX: &[u8] = b"_parameters";
const TRIGGER_SUFFIX: &[u8] = b"_trigger";

/// sort_order_t's SORT_NONE
pub const SORT_NONE: i32 = 0;

/// trigger_type_t
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrigType {
    /// TRIG_ALWAYS: at each check interval ("periodic", "scheduled")
    Always = 0,
    /// TRIG_CONDITION: a usage condition, checked at each interval
    Condition = 1,
}

/// policy_target_t (the values a trigger can have)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Fs,
    Ost,
    Pool,
    User,
    Group,
}

impl Target {
    /// the C enum's value (Lustre builds have TGT_OST, TGT_POOL and
    /// TGT_PROJID before TGT_USER)
    pub fn value(self) -> i32 {
        let lustre = cfg!(feature = "lustre");
        match self {
            Target::Fs => 1,
            Target::Ost => 2,
            Target::Pool => 3,
            Target::User => if lustre { 5 } else { 2 },
            Target::Group => if lustre { 6 } else { 3 },
        }
    }
}

/// trigger_value_type_t, with its value (threshold_u)
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Threshold {
    /// PCT_THRESHOLD: a percentage of the space
    Pct(f64),
    /// VOL_THRESHOLD: a used volume, in bytes
    Vol(u64),
    /// COUNT_THRESHOLD: a number of entries
    Count(u64),
    /// CNTPCT_THRESHOLD: a percentage of the inodes
    CntPct(f64),
}

impl Threshold {
    fn type_value(&self) -> i32 {
        match self {
            Threshold::Pct(_) => 0,
            Threshold::Vol(_) => 1,
            Threshold::Count(_) => 2,
            Threshold::CntPct(_) => 3,
        }
    }
}

/// trigger_item_t
#[derive(Clone, Debug)]
pub struct Trigger {
    pub trigger_type: TrigType,
    pub target: Target,
    /// the users, groups or pools named in `trigger_on` (empty: all)
    pub list: Vec<Vec<u8>>,
    pub check_interval: i64,
    pub max_action_nbr: u32,
    pub max_action_vol: u64,
    /// the thresholds (a periodic trigger has none: C left them zeroed,
    /// a percentage of 0)
    pub hw: Threshold,
    pub lw: Threshold,
    pub post_trigger_wait: i64,
    pub alert_hw: bool,
    pub alert_lw: bool,
    pub action_params: Params,
    pub params_mask: AttrMask,
}

impl Trigger {
    /// trigger2str
    pub fn name(&self) -> &'static str {
        if self.trigger_type == TrigType::Always {
            return "scheduled";
        }
        match self.target {
            Target::Fs => "global_usage",
            Target::Ost => "ost_usage",
            Target::Pool => "pool_usage",
            Target::User => "user_usage",
            Target::Group => "group_usage",
        }
    }
}

/// An action scheduler's configuration
#[derive(Clone, Debug, PartialEq)]
pub enum SchedConfig {
    /// common.max_per_run (sched_mpr_config_t)
    MaxPerRun { max_count: u64, max_vol: u64 },
    /// common.rate_limit (sched_tbf_config_t)
    RateLimit { count_capacity: i32, size_capacity: i64, refill_period: i32, max_wait_counts: i32 },
    /// test.sleeper (sched_sleep_config_t)
    Sleeper { sleep_time: i64 },
}

/// match_source_t
pub const MS_NONE: i32 = 0;
pub const MS_CACHE_ONLY: i32 = 1;
pub const MS_AUTO_ATTRS: i32 = 2;
pub const MS_AUTO_ALL: i32 = 3;
pub const MS_FORCE_UPDT: i32 = 4;

/// policy_run_config_t
#[derive(Clone, Debug)]
pub struct RunConfig {
    pub nb_threads: u32,
    pub queue_size: u32,
    pub db_request_limit: u32,
    pub max_action_nbr: u32,
    pub max_action_vol: u64,
    pub triggers: Vec<Trigger>,
    pub check_action_status_delay: i64,
    pub action_timeout: i64,
    pub report_interval: i64,
    pub pre_maintenance_window: i64,
    pub maint_min_apply_delay: i64,
    pub suspend_error_pct: f64,
    pub suspend_error_min: u32,
    pub lru_sort_attr: u32,
    pub lru_sort_order: i32,
    pub action: Action,
    pub action_params: Params,
    pub run_attr_mask: AttrMask,
    pub check_action_status_on_startup: bool,
    pub recheck_ignored_entries: bool,
    pub report_actions: bool,
    pub reschedule_delay_ms: u32,
    /// the schedulers, in the order named, with their configurations
    pub schedulers: Vec<(Vec<u8>, SchedConfig)>,
    pub pre_sched_match: i32,
    pub post_sched_match: i32,
    pub pre_run_command: Option<Vec<Vec<u8>>>,
    pub post_run_command: Option<Vec<Vec<u8>>>,
}

impl RunConfig {
    /// polrun_set_default
    pub fn new(pol: &PolicyDescr) -> RunConfig {
        RunConfig {
            nb_threads: 4,
            queue_size: 4096,
            db_request_limit: 100_000,
            max_action_nbr: 0,
            max_action_vol: 0,
            triggers: Vec::new(),
            check_action_status_delay: 0,
            action_timeout: 2 * 3600,
            report_interval: 10 * 60,
            pre_maintenance_window: 0,
            maint_min_apply_delay: 30 * 60,
            suspend_error_pct: 0.0,
            suspend_error_min: 0,
            lru_sort_attr: pol.default_lru_sort_attr,
            lru_sort_order: pol.default_lru_sort_order,
            action: pol.default_action.clone(),
            action_params: Params::new(),
            run_attr_mask: AttrMask::NULL,
            check_action_status_on_startup: false,
            recheck_ignored_entries: false,
            report_actions: true,
            reschedule_delay_ms: 100,
            schedulers: Vec::new(),
            pre_sched_match: MS_CACHE_ONLY,
            post_sched_match: MS_AUTO_ATTRS,
            pre_run_command: None,
            post_run_command: None,
        }
    }
}

struct TrigDef {
    name: &'static str,
    trigger_type: TrigType,
    target: Target,
    allow_args: bool,
}

/// target_defs (periodic and scheduled are synonyms)
const TARGET_DEFS: &[TrigDef] = &[
    TrigDef { name: "periodic", trigger_type: TrigType::Always, target: Target::Fs, allow_args: false },
    TrigDef { name: "scheduled", trigger_type: TrigType::Always, target: Target::Fs, allow_args: false },
    TrigDef { name: "global_usage", trigger_type: TrigType::Condition, target: Target::Fs, allow_args: false },
    TrigDef { name: "user_usage", trigger_type: TrigType::Condition, target: Target::User, allow_args: true },
    TrigDef { name: "group_usage", trigger_type: TrigType::Condition, target: Target::Group, allow_args: true },
    TrigDef { name: "ost_usage", trigger_type: TrigType::Condition, target: Target::Ost, allow_args: false },
    TrigDef { name: "pool_usage", trigger_type: TrigType::Condition, target: Target::Pool, allow_args: true },
];

/// str2trigger_def (ost_usage and pool_usage exist in Lustre builds)
fn str2trigger_def(s: &[u8]) -> Option<&'static TrigDef> {
    TARGET_DEFS.iter().filter(|d| cfg!(feature = "lustre") || !matches!(d.target, Target::Ost | Target::Pool))
        .find(|d| eq_nocase(d.name.as_bytes(), s))
}

/// read_threshold_params: the threshold of a trigger ("high" or "low"),
/// None for a periodic trigger
fn read_threshold(cfg: &Config, blk: &Item, block_name: &[u8], prefix: &str, always: bool)
    -> Result<Option<Threshold>, CfgError> {
    let name = |suffix: &str| format!("{prefix}_threshold_{suffix}");
    let pct_flags = h::POSITIVE | h::ALLOW_PCT_SIGN;
    let mut found: Vec<Threshold> = Vec::new();
    if let Some(v) = optional(h::get_float(cfg, blk, block_name, name("pct").as_bytes(), pct_flags, false), 0)? {
        found.push(Threshold::Pct(v));
    }
    if let Some(v) = optional(h::get_size(cfg, blk, block_name, name("vol").as_bytes(), h::POSITIVE, false), 0)? {
        found.push(Threshold::Vol(v));
    }
    if let Some(v) = optional(h::get_float(cfg, blk, block_name, name("cntpct").as_bytes(), pct_flags, false), 0)? {
        found.push(Threshold::CntPct(v));
    }
    if let Some(v) = optional(h::get_int64(cfg, blk, block_name, name("cnt").as_bytes(), h::POSITIVE, false), 0)? {
        found.push(Threshold::Count(v));
    }
    if always {
        if !found.is_empty() {
            return Err(CfgError::inval(b"No high/low threshold expected for 'periodic' trigger".to_vec()));
        }
        return Ok(None);
    }
    match found.len() {
        0 => Err(CfgError::new(ENOENT, format!("No {prefix}_threshold found in trigger (mandatory):  \
            '{prefix}_threshold_pct', '{prefix}_threshold_vol', '{prefix}_threshold_cntpctor '{prefix}_threshold_cnt' \
            expected").into_bytes())),
        1 => Ok(Some(found[0])),
        _ => Err(CfgError::inval(format!("Multiple {prefix}_threshold parameters in trigger").into_bytes())),
    }
}

/// The `action_params` sub-block of a block, if any
fn action_params_block<'a>(cfg: &Config, blk: &'a Item, block_name: &[u8]) -> Result<Option<&'a Item>, CfgError> {
    let mut unique = true;
    let Some(pb) = cfg.get_item_by_name(blk, b"action_params", &mut unique) else { return Ok(None) };
    if !unique {
        return Err(CfgError::new(EEXIST, cat!(b"Found duplicate block 'action_params' in '", block_name, b"' line ",
            access::line(pb).to_string(), b".")));
    }
    if access::kind(pb) != Kind::Block {
        return Err(CfgError::inval(cat!(b"A block is expected for configuration item '", block_name,
            b"::action_params', line ", access::line(pb).to_string(), b".")));
    }
    Ok(Some(pb))
}

/// parse_trigger_block
fn parse_trigger(cfg: &Config, blk: &Item, block_name: &[u8], log: &LogState) -> Result<Trigger, CfgError> {
    let on = h::get_string(cfg, blk, block_name, b"trigger_on", h::MANDATORY | h::NO_WILDCARDS, 1024, true)?;
    let Some(def) = str2trigger_def(&on.value) else {
        return Err(CfgError::inval(cat!(b"Unexpected value for 'trigger_on' parameter: ", on.value, b".")));
    };
    // set_trigger_target: an alert by default if the low threshold cannot
    // be reached (no thresholds for periodic triggers)
    let always = def.trigger_type == TrigType::Always;
    if !on.extra.is_empty() && !def.allow_args {
        return Err(CfgError::inval(format!("No extra argument expected for trigger type '{}': {} argument(s) found.",
            def.name, on.extra.len()).into_bytes()));
    }
    let hw = read_threshold(cfg, blk, block_name, "high", always)?;
    let lw = read_threshold(cfg, blk, block_name, "low", always)?;
    if let (Some(a), Some(b)) = (hw, lw) {
        if a.type_value() != b.type_value() {
            return Err(CfgError::inval(b"Incompatible high/low threshold types".to_vec()));
        }
    }
    let mut t = Trigger {
        trigger_type: def.trigger_type, target: def.target, list: on.extra, check_interval: 0, max_action_nbr: 0,
        max_action_vol: 0, hw: hw.unwrap_or(Threshold::Pct(0.0)), lw: lw.unwrap_or(Threshold::Pct(0.0)),
        post_trigger_wait: 0, alert_hw: false, alert_lw: !always, action_params: Params::new(),
        params_mask: AttrMask::NULL,
    };
    // read_scalar_params, in the table's order
    if let Some(v) = optional(h::get_int(cfg, blk, block_name, b"max_action_count", h::POSITIVE, false), 0)? {
        t.max_action_nbr = v as u32;
    }
    if let Some(v) = optional(h::get_size(cfg, blk, block_name, b"max_action_volume", h::POSITIVE, false), 0)? {
        t.max_action_vol = v;
    }
    let ci = h::POSITIVE | h::NOT_NULL | h::MANDATORY;
    if let Some(v) = optional(h::get_duration(cfg, blk, block_name, b"check_interval", ci, false), ci)? {
        t.check_interval = v;
    }
    if let Some(v) = optional(h::get_bool(cfg, blk, block_name, b"alert_high", 0, false), 0)? {
        t.alert_hw = v;
    }
    if let Some(v) = optional(h::get_bool(cfg, blk, block_name, b"alert_low", 0, false), 0)? {
        t.alert_lw = v;
    }
    if let Some(v) = optional(h::get_duration(cfg, blk, block_name, b"post_trigger_wait", 0, false), 0)? {
        t.post_trigger_wait = v;
    }
    if let Some(pb) = action_params_block(cfg, blk, block_name)? {
        policies::read_action_params(log, pb, &mut t.action_params, &mut t.params_mask)?;
    }
    let expect = ["trigger_on", "check_interval", "high_threshold_pct", "low_threshold_pct", "high_threshold_vol",
                  "low_threshold_vol", "high_threshold_cnt", "low_threshold_cnt", "high_threshold_cntpct",
                  "low_threshold_cntpct", "alert_high", "alert_low", "post_trigger_wait", "action_params",
                  "max_action_count", "max_action_volume"];
    for w in h::unknown_parameters(cfg, blk, block_name, &expect) {
        logs::display(log, LVL_CRIT, "Config Check", &w);
    }
    Ok(t)
}

/// The schedulers' sub-blocks and their parameters (read_from_block):
/// a missing sub-block keeps the defaults
fn read_sched_cfg(cfg: &Config, parent: &Item, name: &[u8], log: &LogState) -> Result<SchedConfig, CfgError> {
    let (module_name, block): (&str, &[u8]) = match name {
        b"common.max_per_run" => ("max_per_run scheduler", b"max_per_run"),
        b"common.rate_limit" => ("rate_limit scheduler", b"rate_limit"),
        _ => ("sleeper scheduler", b"sleeper"),
    };
    logs::display(log, LVL_DEBUG, "CfgLoader", format!("Loading {module_name} config").as_bytes());
    let mut c = match name {
        b"common.max_per_run" => SchedConfig::MaxPerRun { max_count: 0, max_vol: 0 },
        // (max_wait_counts: no default set, calloc's 0)
        b"common.rate_limit" => SchedConfig::RateLimit { count_capacity: 100, size_capacity: 0, refill_period: 1000,
                                                          max_wait_counts: 0 },
        _ => SchedConfig::Sleeper { sleep_time: 1 },
    };
    let b = match h::get_subblock(cfg, parent, block) {
        Ok(b) => b,
        Err(e) if e.rc == ENOENT => return Ok(c),
        Err(e) => return Err(e),
    };
    let p = h::POSITIVE;
    let allowed: &[&str] = match &mut c {
        SchedConfig::MaxPerRun { max_count, max_vol } => {
            if let Some(v) = optional(h::get_int64(cfg, b, block, b"max_count", p, false), p)? {
                *max_count = v;
            }
            if let Some(v) = optional(h::get_size(cfg, b, block, b"max_vol", p, false), p)? {
                *max_vol = v;
            }
            &["max_count", "max_vol"]
        }
        SchedConfig::RateLimit { count_capacity, size_capacity, refill_period, max_wait_counts } => {
            if let Some(v) = optional(h::get_int(cfg, b, block, b"max_count", p, false), p)? {
                *count_capacity = v;
            }
            if let Some(v) = optional(h::get_size(cfg, b, block, b"max_size", p, false), p)? {
                *size_capacity = v as i64;
            }
            let pn = h::POSITIVE | h::NOT_NULL;
            if let Some(v) = optional(h::get_int(cfg, b, block, b"period_ms", pn, false), pn)? {
                *refill_period = v;
            }
            if let Some(v) = optional(h::get_int(cfg, b, block, b"max_waits", p, false), p)? {
                *max_wait_counts = v;
            }
            &["max_count", "max_size", "period_ms", "max_waits"]
        }
        SchedConfig::Sleeper { sleep_time } => {
            if let Some(v) = optional(h::get_duration(cfg, b, block, b"sleep_time", p, false), p)? {
                *sleep_time = v;
            }
            &["sleep_time"]
        }
    };
    for w in h::unknown_parameters(cfg, b, block, allowed) {
        logs::display(log, LVL_CRIT, "Config Check", &w);
    }
    Ok(c)
}

/// parse_schedulers: the comma-separated scheduler names, each loaded
/// with its configuration.
///
/// C split the list with strtok_r and skipped the spaces before each
/// name, not after: "a , b" named a scheduler "a " that could not be
/// loaded, and a name of spaces alone ("a, ,b") ended the list there,
/// silently dropping "b". Each name is trimmed here, and empty names
/// are skipped.
fn parse_schedulers(cfg: &Config, blk: &Item, value: &[u8], conf: &mut RunConfig, reg: &mut Registry, log: &LogState)
    -> Result<(), CfgError> {
    for tok in value.split(|&c| c == b',') {
        let name = tok.trim_ascii();
        if name.is_empty() {
            continue;
        }
        logs::display(log, LVL_DEBUG, TAG, &cat!(b"Loading scheduler '", name, b"'"));
        if !reg.scheduler_exists(log, name) {
            logs::display(log, LVL_CRIT, TAG, &cat!(b"Failed to load scheduler '", name, b"'"));
            // (C returned EINVAL with no message)
            return Err(CfgError::new(EINVAL, Vec::new()));
        }
        // the attributes the scheduler needs (max_per_run and rate_limit:
        // the size)
        if name != b"test.sleeper" {
            conf.run_attr_mask = conf.run_attr_mask.or(&AttrMask { std: 1 << ATTR_INDEX_SIZE, status: 0, sm_info: 0 });
        }
        match read_sched_cfg(cfg, blk, name, log) {
            Ok(c) => conf.schedulers.push((name.to_vec(), c)),
            // (load_sched_cfg's error, the scheduler's message kept)
            Err(e) => return Err(CfgError::new(EINVAL, e.msg)),
        }
    }
    Ok(())
}

/// str2match_source
fn str2match_source(s: &[u8]) -> Option<i32> {
    if eq_nocase(s, b"none") {
        Some(MS_NONE)
    } else if eq_nocase(s, b"cache_only") {
        Some(MS_CACHE_ONLY)
    } else if eq_nocase(s, b"auto_update") || eq_nocase(s, b"auto_update_attrs") {
        Some(MS_AUTO_ATTRS)
    } else if eq_nocase(s, b"auto_update_all") {
        Some(MS_AUTO_ALL)
    } else if eq_nocase(s, b"force_update") {
        Some(MS_FORCE_UPDT)
    } else {
        None
    }
}

/// polrun_read_config: the `<policy>_parameters` block
fn read_params(cfg: &Config, pol: &PolicyDescr, conf: &mut RunConfig, reg: &mut Registry, log: &LogState)
    -> Result<(), CfgError> {
    let block_name = cat!(pol.name, PARAM_SUFFIX);
    let b = match h::get_block(cfg, &block_name) {
        Ok(b) => b,
        Err(e) if e.rc == ENOENT => return Ok(()),
        Err(e) => return Err(e),
    };
    let bn = &block_name[..];
    // the deprecated name (its errors are ignored, as in C)
    if let Ok(p) = h::get_bool(cfg, b, bn, b"recheck_ignored_classes", 0, false) {
        conf.recheck_ignored_entries = p.value;
        logs::display(log, LVL_CRIT, TAG, &cat!(b"WARNING: parameter ", bn,
            b"::recheck_ignored_classes' is deprecated. Use 'recheck_ignored_entries' instead."));
    }
    // read_scalar_params, in the table's order
    let p = h::POSITIVE;
    let pn = h::POSITIVE | h::NOT_NULL;
    macro_rules! int {
        ($name:literal, $flags:expr, $field:ident) => {
            if let Some(v) = optional(h::get_int(cfg, b, bn, $name, $flags, false), $flags)? {
                conf.$field = v as u32;
            }
        };
    }
    macro_rules! duration {
        ($name:literal, $flags:expr, $field:ident) => {
            if let Some(v) = optional(h::get_duration(cfg, b, bn, $name, $flags, false), $flags)? {
                conf.$field = v;
            }
        };
    }
    macro_rules! boolean {
        ($name:literal, $field:ident) => {
            if let Some(v) = optional(h::get_bool(cfg, b, bn, $name, 0, false), 0)? {
                conf.$field = v;
            }
        };
    }
    int!(b"max_action_count", p, max_action_nbr);
    if let Some(v) = optional(h::get_size(cfg, b, bn, b"max_action_volume", p, false), p)? {
        conf.max_action_vol = v;
    }
    int!(b"nb_threads", pn, nb_threads);
    let pct = h::POSITIVE | h::ALLOW_PCT_SIGN;
    if let Some(v) = optional(h::get_float(cfg, b, bn, b"suspend_error_pct", pct, false), pct)? {
        conf.suspend_error_pct = v;
    }
    int!(b"suspend_error_min", p, suspend_error_min);
    duration!(b"report_interval", pn, report_interval);
    duration!(b"action_timeout", p, action_timeout);
    duration!(b"check_actions_interval", p, check_action_status_delay);
    boolean!(b"check_actions_on_startup", check_action_status_on_startup);
    boolean!(b"recheck_ignored_entries", recheck_ignored_entries);
    boolean!(b"report_actions", report_actions);
    duration!(b"pre_maintenance_window", p, pre_maintenance_window);
    duration!(b"maint_min_apply_delay", p, maint_min_apply_delay);
    int!(b"queue_size", pn, queue_size);
    int!(b"db_result_size_max", p, db_request_limit);
    int!(b"reschedule_delay_ms", p, reschedule_delay_ms);
    if let Some(v) = optional(h::get_command(cfg, b, bn, b"pre_run_command", 0), 0)? {
        conf.pre_run_command = v;
    }
    if let Some(v) = optional(h::get_command(cfg, b, bn, b"post_run_command", 0), 0)? {
        conf.post_run_command = v;
    }

    // 'lru_sort_attr' overrides 'default_lru_sort_attr' from 'define_policy'
    if let Some(lru) = opt_param(h::get_string(cfg, b, bn, b"lru_sort_attr", h::NO_WILDCARDS, 1024, true))? {
        let attr = boolexpr::str2lru_attr(reg, log, pol.status_mgr, &lru.value);
        if attr == LRU_ATTR_INVAL {
            return Err(CfgError::inval(cat!(b"sortable attribute expected for 'lru_sort_attr': ",
                boolexpr::ALLOWED_LRU_ATTRS_STR, b"...")));
        }
        conf.lru_sort_attr = attr;
        if lru.extra.len() > 1 {
            return Err(CfgError::inval(cat!(b"Too many parameters found for lru_sort_attr =  '", lru.value,
                b"' in block '", bn, b"': '(asc)' or '(desc)' expected")));
        }
        if let Some(x) = lru.extra.first() {
            conf.lru_sort_order = if eq_nocase(x, b"ASC") {
                SORT_ASC
            } else if eq_nocase(x, b"DESC") {
                SORT_DESC
            } else {
                return Err(CfgError::inval(cat!(b"Invalid sort order '", x, b"' in block '", bn,
                    b"': 'asc' or 'desc' expected")));
            };
        }
    }
    if conf.lru_sort_attr == LRU_ATTR_NONE {
        conf.lru_sort_order = SORT_NONE;
    }

    // 'action' overrides 'default_action' from 'define_policy'
    if let Some(a) = opt_param(h::get_string(cfg, b, bn, b"action", 0, 1024, true))? {
        conf.action = policies::parse_policy_action(reg, log, b"action", &a.value, &a.extra, &mut conf.run_attr_mask)?;
    }
    if let Some(s) = opt_param(h::get_string(cfg, b, bn, b"schedulers", h::NO_WILDCARDS, 1024, false))? {
        parse_schedulers(cfg, b, &s.value, conf, reg, log)?;
    }
    for (name, field) in [("pre_sched_match", 0), ("post_sched_match", 1)] {
        if let Some(s) = opt_param(h::get_string(cfg, b, bn, name.as_bytes(), h::NO_WILDCARDS, 1024, false))? {
            let Some(ms) = str2match_source(&s.value) else {
                return Err(CfgError::inval(format!("Wrong value for {name}. Expected: 'none', 'cache_only', \
                    'auto_update', 'force_update'.").into_bytes()));
            };
            if field == 0 {
                conf.pre_sched_match = ms;
            } else {
                conf.post_sched_match = ms;
            }
        }
    }
    if let Some(pb) = action_params_block(cfg, b, bn)? {
        policies::read_action_params(log, pb, &mut conf.action_params, &mut conf.run_attr_mask)?;
    }
    let allowed = ["lru_sort_attr", "max_action_count", "max_action_volume", "nb_threads", "suspend_error_pct",
                   "suspend_error_min", "report_interval", "action_timeout", "check_actions_interval",
                   "check_actions_on_startup", "recheck_ignored_entries", "report_actions", "pre_maintenance_window",
                   "maint_min_apply_delay", "queue_size", "db_result_size_max", "action_params", "action",
                   "schedulers", "pre_sched_match", "post_sched_match", "reschedule_delay_ms", "pre_run_command",
                   "post_run_command", "recheck_ignored_classes"];
    for w in h::unknown_parameters(cfg, b, bn, &allowed) {
        logs::display(log, LVL_CRIT, "Config Check", &w);
    }
    Ok(())
}

/// A parameter that may be missing (ENOENT: None)
fn opt_param<T>(r: Result<h::Param<T>, CfgError>) -> Result<Option<h::Param<T>>, CfgError> {
    match r {
        Ok(p) => Ok(Some(p)),
        Err(e) if e.rc == ENOENT => Ok(None),
        Err(e) => Err(e),
    }
}

/// polrun_read_triggers: every top-level `<policy>_trigger` block, in
/// the file's order
fn read_triggers(cfg: &Config, pol: &PolicyDescr, conf: &mut RunConfig, log: &LogState) -> Result<(), CfgError> {
    let block_name = cat!(pol.name, TRIGGER_SUFFIX);
    for item in &cfg.items {
        if access::kind(item) != Kind::Block {
            continue;
        }
        let Some(n) = access::name(item) else { continue };
        if eq_nocase(n, &block_name) {
            conf.triggers.push(parse_trigger(cfg, item, n, log)?);
        }
    }
    Ok(())
}

/// policy_run_cfg_read: the run configuration of every policy, in the
/// policies' order
pub fn read_run_configs(cfg: &Config, pols: &Policies, reg: &mut Registry, log: &LogState)
    -> Result<Vec<RunConfig>, CfgError> {
    let mut out = Vec::new();
    for pol in &pols.policy_list {
        let mut c = RunConfig::new(pol);
        read_params(cfg, pol, &mut c, reg, log)?;
        read_triggers(cfg, pol, &mut c, log)?;
        out.push(c);
    }
    Ok(out)
}

// --- reload --------------------------------------------------------------------

fn bool2str(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// update_triggers: the triggers' simple parameters, when the triggers
/// are the same kinds as before (else nothing changes)
fn update_triggers(tgt: &mut [Trigger], new: &[Trigger], log: &LogState) {
    let cancelled = |what: &str| logs::display(log, LVL_MAJOR, TAG, format!("{what} changed in config file but \
        cannot be modified dynamically: trigger update cancelled").as_bytes());
    if new.len() != tgt.len() {
        cancelled("Trigger count");
        return;
    }
    for (n, t) in new.iter().zip(tgt.iter()) {
        if n.trigger_type != t.trigger_type || n.target != t.target {
            cancelled("Trigger type");
            return;
        }
        if n.trigger_type != TrigType::Always && n.hw.type_value() != t.hw.type_value() {
            cancelled("High threshold type");
            return;
        }
        if n.trigger_type != TrigType::Always && n.lw.type_value() != t.lw.type_value() {
            cancelled("Low threshold type");
            return;
        }
    }
    for (i, (n, t)) in new.iter().zip(tgt.iter_mut()).enumerate() {
        let tname = format!("#{i} ({}): ", t.name());
        let ev = |msg: String| logs::display(log, LVL_EVENT, TAG, msg.as_bytes());
        if n.check_interval != t.check_interval {
            ev(format!("check_interval updated for trigger {tname}: {}->{}", t.check_interval as u64,
                n.check_interval as u64));
            t.check_interval = n.check_interval;
        }
        if n.max_action_nbr != t.max_action_nbr {
            ev(format!("max_action_count updated for trigger {tname}: {} entries ->{} entries", t.max_action_nbr,
                n.max_action_nbr));
            t.max_action_nbr = n.max_action_nbr;
        }
        if n.max_action_vol != t.max_action_vol {
            ev(format!("max_action_volume updated for trigger {tname}: {} bytes->{} bytes", t.max_action_vol,
                n.max_action_vol));
            t.max_action_vol = n.max_action_vol;
        }
        if n.post_trigger_wait != t.post_trigger_wait {
            ev(format!("post_trigger_wait updated for trigger {tname}: {}->{}", t.post_trigger_wait as u64,
                n.post_trigger_wait as u64));
            t.post_trigger_wait = n.post_trigger_wait;
        }
        if n.alert_hw != t.alert_hw {
            ev(format!("alert_high updated for trigger {tname}: {}->{}", bool2str(t.alert_hw), bool2str(n.alert_hw)));
            t.alert_hw = n.alert_hw;
        }
        if n.alert_lw != t.alert_lw {
            ev(format!("alert_low updated for trigger {tname}: {}->{}", bool2str(t.alert_lw), bool2str(n.alert_lw)));
            t.alert_lw = n.alert_lw;
        }
        if n.trigger_type == TrigType::Always {
            continue;
        }
        for (which, nv, tv) in [("High", n.hw, &mut t.hw), ("Low", n.lw, &mut t.lw)] {
            if nv == *tv {
                continue;
            }
            let msg = match (*tv, nv) {
                (Threshold::Pct(a), Threshold::Pct(b)) | (Threshold::CntPct(a), Threshold::CntPct(b)) => {
                    format!("{which} threshold updated for trigger {tname}: {a:.2}%->{b:.2}%")
                }
                (Threshold::Vol(a), Threshold::Vol(b)) => {
                    format!("{which} threshold updated for trigger {tname}: {a} bytes->{b} bytes")
                }
                // (C's spacing differs between the high and low messages)
                (Threshold::Count(a), Threshold::Count(b)) => if which == "High" {
                    format!("{which} threshold updated for trigger {tname}: {a} entries ->{b} entries")
                } else {
                    format!("{which} threshold updated for trigger {tname}: {a} entries->{b} entries")
                },
                _ => continue,
            };
            ev(msg);
            *tv = nv;
        }
    }
}

/// polrun_reload, for each policy (policy_run_cfg_reload)
pub fn reload(cur: &mut [&mut RunConfig], new: &[RunConfig], pols: &Policies, log: &LogState) {
    if new.len() != cur.len() {
        logs::display(log, LVL_MAJOR, TAG, format!("New policy count doesn't match previous policy count ({} vs {}): \
            skipping config update.", new.len(), cur.len()).as_bytes());
        return;
    }
    for ((t, n), pol) in cur.iter_mut().zip(new).zip(&pols.policy_list) {
        let blk = String::from_utf8_lossy(&cat!(pol.name, PARAM_SUFFIX)).into_owned();
        let fixed = |name: &str| logs::display(log, LVL_MAJOR, TAG, format!("{blk}::{name} changed in config file, \
            but cannot be modified dynamically").as_bytes());
        let updt = |name: &str, a: String, b: String| logs::display(log, LVL_EVENT, TAG,
            format!("{blk}::{name} updated: {a}->{b}").as_bytes());
        if t.nb_threads != n.nb_threads {
            fixed("nb_threads");
        }
        if t.queue_size != n.queue_size {
            fixed("queue_size");
        }
        if t.lru_sort_attr != n.lru_sort_attr {
            fixed("lru_sort_attr");
        }
        macro_rules! dynamic {
            ($name:literal, $field:ident, $fmt:expr) => {
                if t.$field != n.$field {
                    updt($name, $fmt(&t.$field), $fmt(&n.$field));
                    t.$field = n.$field.clone();
                }
            };
        }
        let num = |v: &dyn std::fmt::Display| v.to_string();
        let secs = |v: &i64| (*v as u64).to_string();
        dynamic!("max_action_count", max_action_nbr, |v: &u32| num(v));
        dynamic!("max_action_volume", max_action_vol, |v: &u64| num(v));
        dynamic!("suspend_error_pct", suspend_error_pct, |v: &f64| format!("{v:.2}%"));
        dynamic!("suspend_error_min", suspend_error_min, |v: &u32| num(v));
        dynamic!("report_interval", report_interval, secs);
        dynamic!("action_timeout", action_timeout, secs);
        dynamic!("check_actions_interval", check_action_status_delay, secs);
        dynamic!("db_result_size_max", db_request_limit, |v: &u32| num(v));
        dynamic!("pre_maintenance_window", pre_maintenance_window, secs);
        dynamic!("maint_min_apply_delay", maint_min_apply_delay, secs);
        dynamic!("check_actions_on_startup", check_action_status_on_startup, |v: &bool| bool2str(*v).to_string());
        dynamic!("recheck_ignored_entries", recheck_ignored_entries, |v: &bool| bool2str(*v).to_string());
        dynamic!("report_actions", report_actions, |v: &bool| bool2str(*v).to_string());
        update_triggers(&mut t.triggers, &n.triggers, log);
        logs::display(log, LVL_DEBUG, TAG, &cat!(b"Successfully reloaded config for policy ", pol.name));
    }
}

// --- the harness's dump (rust/difftest/c/cfgload.c, "runcfg") ------------------------

fn esc(o: &mut Vec<u8>, s: &[u8]) {
    boolexpr::esc(o, s);
}

fn dump_cmd(o: &mut Vec<u8>, name: &str, c: &Option<Vec<Vec<u8>>>) {
    o.extend_from_slice(format!(" {name}=").as_bytes());
    match c {
        None => o.push(b'-'),
        Some(argv) => {
            for (i, a) in argv.iter().enumerate() {
                if i > 0 {
                    o.push(b',');
                }
                esc(o, a);
            }
        }
    }
}

fn dump_threshold(o: &mut Vec<u8>, name: &str, t: &Threshold) {
    match t {
        Threshold::Pct(v) | Threshold::CntPct(v) => {
            o.extend_from_slice(format!(" {name}={}:{v:.6}", t.type_value()).as_bytes())
        }
        Threshold::Vol(v) | Threshold::Count(v) => o.extend_from_slice(format!(" {name}={}:{v}", t.type_value()).as_bytes()),
    }
}

/// What rust/difftest/c/cfgload.c prints for the module: a line per
/// policy, then a line per trigger
pub fn dump(cfgs: &[RunConfig], pols: &Policies) -> Vec<u8> {
    let mut o = Vec::new();
    if cfgs.is_empty() {
        o.extend_from_slice(b"runcfg\n");
    }
    for (c, pol) in cfgs.iter().zip(&pols.policy_list) {
        o.extend_from_slice(b"runcfg ");
        esc(&mut o, &pol.name);
        o.extend_from_slice(format!(" nb_threads={} queue_size={} db_result_size_max={} max_action_count={} \
            max_action_volume={} check_actions_interval={} action_timeout={} report_interval={} \
            pre_maintenance_window={} maint_min_apply_delay={} suspend_error_pct={:.6} suspend_error_min={} \
            lru_sort_attr={} lru_sort_order={}", c.nb_threads, c.queue_size, c.db_request_limit, c.max_action_nbr,
            c.max_action_vol, c.check_action_status_delay, c.action_timeout, c.report_interval,
            c.pre_maintenance_window, c.maint_min_apply_delay, c.suspend_error_pct, c.suspend_error_min,
            c.lru_sort_attr, c.lru_sort_order).as_bytes());
        policies::dump_action(&mut o, &c.action);
        o.extend_from_slice(b" params=");
        policies::dump_params(&mut o, &c.action_params);
        o.extend_from_slice(format!(" run_attr_mask={} check_actions_on_startup={} recheck_ignored_entries={} \
            report_actions={} reschedule_delay_ms={} pre_sched_match={} post_sched_match={}", c.run_attr_mask.dump(),
            c.check_action_status_on_startup as i32, c.recheck_ignored_entries as i32, c.report_actions as i32,
            c.reschedule_delay_ms, c.pre_sched_match, c.post_sched_match).as_bytes());
        dump_cmd(&mut o, "pre_run_command", &c.pre_run_command);
        dump_cmd(&mut o, "post_run_command", &c.post_run_command);
        o.extend_from_slice(format!(" schedulers={}", c.schedulers.len()).as_bytes());
        for (name, s) in &c.schedulers {
            // (the scheduler's own name: C keeps no module prefix)
            o.push(b' ');
            let short = name.iter().position(|&c| c == b'.').map_or(&name[..], |i| &name[i + 1..]);
            esc(&mut o, short);
            match s {
                SchedConfig::MaxPerRun { max_count, max_vol } => {
                    o.extend_from_slice(format!(":max_count={max_count},max_vol={max_vol}").as_bytes())
                }
                SchedConfig::RateLimit { count_capacity, size_capacity, refill_period, max_wait_counts } => {
                    o.extend_from_slice(format!(":max_count={count_capacity},max_size={size_capacity},\
                        period_ms={refill_period},max_waits={max_wait_counts}").as_bytes())
                }
                SchedConfig::Sleeper { sleep_time } => o.extend_from_slice(format!(":sleep_time={sleep_time}").as_bytes()),
            }
        }
        o.extend_from_slice(format!(" triggers={}\n", c.triggers.len()).as_bytes());
        for t in &c.triggers {
            o.extend_from_slice(format!("trigger type={} target={} list={}", t.trigger_type as i32, t.target.value(),
                t.list.len()).as_bytes());
            for l in &t.list {
                o.push(b',');
                esc(&mut o, l);
            }
            o.extend_from_slice(format!(" check_interval={} max_action_count={} max_action_volume={}", t.check_interval,
                t.max_action_nbr, t.max_action_vol).as_bytes());
            dump_threshold(&mut o, "hw", &t.hw);
            dump_threshold(&mut o, "lw", &t.lw);
            o.extend_from_slice(format!(" post_trigger_wait={} alert_high={} alert_low={} params=", t.post_trigger_wait,
                t.alert_hw as i32, t.alert_lw as i32).as_bytes());
            policies::dump_params(&mut o, &t.action_params);
            o.extend_from_slice(format!(" params_mask={}\n", t.params_mask.dump()).as_bytes());
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduler_names_are_trimmed() {
        let v: Vec<&[u8]> = b"a , b, ,c".split(|&c| c == b',').map(|t| t.trim_ascii()).filter(|t| !t.is_empty())
            .collect();
        assert_eq!(v, vec![&b"a"[..], b"b", b"c"]);
    }
}
