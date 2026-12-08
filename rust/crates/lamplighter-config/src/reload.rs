// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/cfg_parsing/rbh_cfg.c (rbh_cfg_reload,
// rbh_cfg_read_set) and the modules' reload rules: global_cfg_set
// (src/common/global_config.c), log_cfg_reload (src/common/rbh_logs.c),
// reload_update_params (src/common/update_params.c), lmgr_cfg_reload
// (src/list_mgr/listmgr_config.c), entry_proc_cfg_reload
// (src/entry_processor/entry_proc_tools.c), fs_scan_cfg_reload and
// update_ignore (src/fs_scan/fs_scan_main.c), reload_policies
// (src/policies/policy_loader.c), smi_cfg_set (src/policies/status_manager.c)
// and modeguard_cfg_set (src/modules/modeguard.c)
// (Copyright (C) CEA/DAM, CeCILL-C).

//! rbh_cfg_reload(): read the configuration file again and change only
//! what can change on the fly. Each module is read as at start-up; a
//! module that fails to read is reported and skipped, and the others go
//! on. Then each module's reload rule compares the new values with the
//! current ones: a parameter that can change is updated (with a message),
//! one that cannot is reported as "changed in config file, but cannot be
//! modified dynamically" and keeps its value.
//!
//! The current values are the `Current` the caller holds (the C code's
//! globals). The log state is shared with every thread (logs::LogState),
//! so a new debug level applies at once, to the rest of the reload too,
//! as in C.

use crate::access::Config;
use crate::cat;
use crate::cvt::format_duration_float;
use crate::helpers::CfgError;
use crate::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_MAJOR, LVL_VERB};
use crate::modules::{self, GlobalConfig, LmgrConfig, LogConfig, UpdtItem, UpdtParams};
use crate::modules::{UPDT_ALWAYS, UPDT_NEVER, UPDT_ON_EVENT, UPDT_ON_EVENT_PERIODIC, UPDT_PERIODIC};
use crate::policies::{self, Policies};
use crate::scancfg::{self, EntryProcConfig, FsScanConfig};
use crate::smcfg::SmConfig;
use crate::smi::Registry;

/// rbh_cfg.c's RELOAD_TAG
const RELOAD_TAG: &str = "ReloadCfg";

/// The configuration a running program holds (the C code's module
/// globals), which a reload updates.
#[derive(Clone)]
pub struct Current {
    pub global: GlobalConfig,
    pub log: LogConfig,
    pub updt: UpdtParams,
    pub lmgr: LmgrConfig,
    pub entryproc: Option<EntryProcConfig>,
    pub fsscan: Option<FsScanConfig>,
    pub policies: Policies,
    pub smi: Vec<SmConfig>,
    /// the status manager instances: a reload reads the policies into a
    /// copy (see `reload`)
    pub registry: Registry,
    /// log_config.force_debug_level (a command-line level)
    pub forced_level: bool,
    /// log_config.force_log_file (a command-line log file)
    pub forced_log_file: bool,
}

fn bool2str(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// rbh_cfg_reload(curr_module_mask): `wanted` are the modules the program
/// loaded (in load::MODULES' order). Returns 0, or the error of the last
/// module that failed (EINVAL when the file does not parse).
pub fn reload(path: &[u8], wanted: &[&str], cur: &mut Current, log: &LogState) -> i32 {
    let parsed = crate::parse_file(path);
    for w in &parsed.warnings {
        use std::io::Write;
        let _ = std::io::stderr().write_all(w);
    }
    let items = match parsed.result {
        Ok(items) => items,
        // the message goes to a buffer nobody prints
        Err(crate::ParseError::Syntax(_)) => return libc::EINVAL,
        Err(crate::ParseError::Fatal(m)) => {
            eprintln!("{m}");
            std::process::exit(2);
        }
    };
    let cfg = Config::new(items);
    let mut rc_final = 0;
    // the policies are read into a copy of the instances: a policy added
    // to the file creates no status manager in the running program (in C
    // it would, with no column for it in the database)
    let mut reg = cur.registry.clone();
    for (key, cname) in crate::load::MODULES {
        if !wanted.contains(key) || *key == "defs" {
            continue;
        }
        logs::display(log, LVL_DEBUG, "CfgLoader", format!("Loading {cname} config").as_bytes());
        let r: Result<(), CfgError> = match *key {
            "global" => modules::read_global(&cfg, log).map(|c| global_reload(&c, cur, log)),
            "log" => modules::read_log(&cfg, log).map(|c| log_reload(&c, cur, log)),
            "updt" => modules::read_updt(&cfg, log).map(|c| updt_reload(&c, cur, log)),
            "lmgr" => modules::read_lmgr(&cfg, log).map(|c| lmgr_reload(&c, cur, log)),
            "entryproc" => {
                let parallel = !cur.lmgr.acct;
                scancfg::read_entry_proc(&cfg, log, parallel).map(|c| entryproc_reload(&c, cur, log))
            }
            "fsscan" => scancfg::read_fs_scan(&cfg, &reg, log, cur.global.uid_gid_as_numbers)
                .map(|c| fsscan_reload(c, cur, log)),
            "policies" => {
                let env = policies::Env { log, uid_gid_as_numbers: cur.global.uid_gid_as_numbers, lenient: false };
                policies::read_policies(&cfg, &mut reg, &env).map(|p| policies_reload(&p, cur, log))
            }
            "smi" => crate::smcfg::read_all(&cfg, &mut reg, log).map(|c| smi_reload(c, cur)),
            _ => unreachable!(),
        };
        if let Err(e) = r {
            rc_final = e.rc;
            logs::display(log, LVL_CRIT, RELOAD_TAG,
                &cat!(format!("Error {} reading {} configuration:\n", e.rc, cname), e.msg));
        }
    }
    rc_final
}

/// global_cfg_set(reload)
fn global_reload(c: &GlobalConfig, cur: &mut Current, log: &LogState) {
    const TAG: &str = "GlobalConfig";
    let g = &mut cur.global;
    if c.fs_path != g.fs_path {
        logs::display(log, LVL_MAJOR, TAG, b"General::fs_path changed in config file, but cannot be modified dynamically");
    }
    if c.fs_type != g.fs_type {
        logs::display(log, LVL_MAJOR, TAG, b"General::fs_type changed in config file, but cannot be modified dynamically");
    }
    for (name, old, new) in [("stay_in_fs", &mut g.stay_in_fs, c.stay_in_fs),
                             ("check_mounted", &mut g.check_mounted, c.check_mounted),
                             ("last_access_only_atime", &mut g.last_access_only_atime, c.last_access_only_atime)] {
        if *old != new {
            logs::display(log, LVL_EVENT, TAG,
                format!("General::{name} updated: {}->{}", bool2str(*old), bool2str(new)).as_bytes());
            *old = new;
        }
    }
    if g.uid_gid_as_numbers != c.uid_gid_as_numbers {
        logs::display(log, LVL_MAJOR, TAG,
            b"General::uid_gid_as_numbers changed in config file, but cannot be modified dynamically");
    }
    if g.uid_gid_as_numbers {
        logs::display(log, LVL_VERB, TAG, b"UID and GID stored as numbers");
    }
    if cfg!(all(feature = "lustre", feature = "mds_stat")) && c.direct_mds_stat != g.direct_mds_stat {
        logs::display(log, LVL_EVENT, "FS_Scan_Config", format!("General::direct_mds_stat updated: {}->{}",
            g.direct_mds_stat as u32, c.direct_mds_stat as u32).as_bytes());
        g.direct_mds_stat = c.direct_mds_stat;
    }
    if cfg!(feature = "lustre") && c.lustre_projid != g.lustre_projid {
        logs::display(log, LVL_EVENT, "FS_Scan_Config", format!("General::lustre_projid updated: {}->{}",
            g.lustre_projid as u32, c.lustre_projid as u32).as_bytes());
        g.lustre_projid = c.lustre_projid;
    }
}

/// log_cfg_reload
fn log_reload(c: &LogConfig, cur: &mut Current, log: &LogState) {
    const TAG: &str = "LogConfig";
    let l = &mut cur.log;
    if c.debug_level != l.debug_level {
        if !cur.forced_level {
            logs::display(log, LVL_MAJOR, TAG,
                format!("Log::debug_level modified: '{}'->'{}'", l.debug_level, c.debug_level).as_bytes());
            l.debug_level = c.debug_level;
            log.set_debug_level(c.debug_level);
        } else {
            logs::display(log, LVL_EVENT, TAG, b"Log level is forced by command line. Not taking configuration \
                parameter Log::debug_level into account.");
        }
    }
    // a log file can change: as if it was renamed
    if c.log_file != l.log_file {
        if !cur.forced_log_file {
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Log::log_file modified: '", l.log_file, b"'->'", c.log_file, b"'"));
            l.log_file = c.log_file.clone();
            logs::set_file_name(logs::Which::Log, &c.log_file);
        } else {
            logs::display(log, LVL_EVENT, TAG, b"Log file is forced by command line. Not taking configuration \
                parameter Log::log_file into account.");
        }
    }
    if c.report_file != l.report_file {
        logs::display(log, LVL_MAJOR, TAG,
            &cat!(b"Log::report_file modified: '", l.report_file, b"'->'", c.report_file, b"'"));
        l.report_file = c.report_file.clone();
        logs::set_file_name(logs::Which::Report, &c.report_file);
    }
    if c.alert_file != l.alert_file {
        logs::display(log, LVL_MAJOR, TAG,
            &cat!(b"Log::alert_file modified: '", l.alert_file, b"'->'", c.alert_file, b"'"));
        l.alert_file = c.alert_file.clone();
        logs::set_file_name(logs::Which::Alert, &c.alert_file);
    }
    if c.alert_mail != l.alert_mail {
        logs::display(log, LVL_MAJOR, TAG, b"Log::alert_mail changed in config file, but cannot be modified dynamically");
    }
    if cfg!(feature = "changelogs") && c.changelogs_file != l.changelogs_file {
        logs::display(log, LVL_MAJOR, TAG,
            &cat!(b"Log::changelogs_file modified: '", l.changelogs_file, b"'->'", c.changelogs_file, b"'"));
        l.changelogs_file = c.changelogs_file.clone();
        logs::set_file_name(logs::Which::Changelogs, &c.changelogs_file);
    }
    if c.stats_interval != l.stats_interval {
        // PRI_TT: printed unsigned
        logs::display(log, LVL_MAJOR, TAG, format!("Log::stats_interval modified: '{}'->'{}'",
            l.stats_interval as u64, c.stats_interval as u64).as_bytes());
        l.stats_interval = c.stats_interval;
    }
    if c.batch_alert_max != l.batch_alert_max {
        logs::display(log, LVL_MAJOR, TAG, format!("Log::batch_alert_max modified: '{}'->'{}'",
            l.batch_alert_max as u32, c.batch_alert_max as u32).as_bytes());
        // (no alerts are batched in a scan)
        l.batch_alert_max = c.batch_alert_max;
    }
    if c.log_process != l.log_process {
        logs::display(log, LVL_MAJOR, TAG, format!("Log::log_procname modified: '{}'->'{}'",
            bool2str(l.log_process), bool2str(c.log_process)).as_bytes());
        l.log_process = c.log_process;
        log.set_log_process(c.log_process);
    }
    if c.log_host != l.log_host {
        logs::display(log, LVL_MAJOR, TAG, format!("Log::log_hostname modified: '{}'->'{}'",
            bool2str(l.log_host), bool2str(c.log_host)).as_bytes());
        l.log_host = c.log_host;
        log.set_log_host(c.log_host);
    }
}

/// update_param2str
fn updt2str(p: &UpdtItem) -> String {
    match p.when {
        UPDT_NEVER => "never".into(),
        UPDT_ALWAYS => "always".into(),
        UPDT_ON_EVENT => "on_event".into(),
        UPDT_ON_EVENT_PERIODIC => format!("on_event_periodic({},{})",
            String::from_utf8_lossy(&format_duration_float(p.period_min as i64)),
            String::from_utf8_lossy(&format_duration_float(p.period_max as i64))),
        UPDT_PERIODIC => format!("periodic({})", String::from_utf8_lossy(&format_duration_float(p.period_max as i64))),
        _ => "???".into(),
    }
}

/// reload_update_params
fn updt_reload(c: &UpdtParams, cur: &mut Current, log: &LogState) {
    let u = &mut cur.updt;
    let mut items = vec![("md_update", &mut u.md, &c.md)];
    if cfg!(feature = "fid") {
        items.push(("path_update", &mut u.path, &c.path));
    }
    items.push(("fileclass_update", &mut u.fileclass, &c.fileclass));
    for (name, old, new) in items {
        if old.when != new.when || old.period_min != new.period_min || old.period_max != new.period_max {
            logs::display(log, LVL_EVENT, "UpdtParams",
                format!("db_update_params::{name} updated: {}->{}", updt2str(old), updt2str(new)).as_bytes());
            *old = *new;
        }
    }
}

/// lmgr_cfg_reload
fn lmgr_reload(c: &LmgrConfig, cur: &mut Current, log: &LogState) {
    const TAG: &str = "LmgrConfig";
    let m = &mut cur.lmgr;
    let cannot = |what: &str| {
        logs::display(log, LVL_MAJOR, TAG,
            format!("{what} changed in config file, but cannot be modified dynamically").as_bytes());
    };
    if c.commit_behavior != m.commit_behavior {
        cannot("ListManager::commit_behavior");
    }
    if c.acct != m.acct {
        cannot("ListManager::accounting");
    }
    if c.connect_retry_min != m.connect_retry_min {
        logs::display(log, LVL_EVENT, TAG, format!("ListManager::connect_retry_interval_min updated: {}->{}",
            m.connect_retry_min, c.connect_retry_min).as_bytes());
        m.connect_retry_min = c.connect_retry_min;
    }
    if c.connect_retry_max != m.connect_retry_max {
        logs::display(log, LVL_EVENT, TAG, format!("ListManager::connect_retry_interval_max updated: {}->{}",
            m.connect_retry_max, c.connect_retry_max).as_bytes());
        m.connect_retry_max = c.connect_retry_max;
    }
    if c.server != m.server {
        cannot("MySQL::server");
    }
    if c.db != m.db {
        cannot("MySQL::db");
    }
    if c.user != m.user {
        cannot("MySQL::user");
    }
    if c.password != m.password {
        cannot("MySQL::password");
    }
}

/// entry_proc_cfg_reload
fn entryproc_reload(c: &EntryProcConfig, cur: &mut Current, log: &LogState) {
    const TAG: &str = "EntryProc_Config";
    let fileset_count = cur.policies.filesets.len();
    let Some(e) = cur.entryproc.as_mut() else { return };
    if c.nb_thread != e.nb_thread {
        logs::display(log, LVL_MAJOR, TAG,
            b"EntryProcessor::nb_threads changed in config file, but cannot be modified dynamically");
    }
    if c.max_pending_operations != e.max_pending_operations {
        logs::display(log, LVL_MAJOR, TAG,
            b"EntryProcessor::max_pending_operations changed in config file, but cannot be modified dynamically");
    }
    if c.max_batch_size != e.max_batch_size {
        logs::display(log, LVL_MAJOR, TAG, format!("EntryProcessor::max_batch_size updated: '{}'->'{}'",
            e.max_batch_size, c.max_batch_size).as_bytes());
        e.max_batch_size = c.max_batch_size;
    }
    if c.match_classes != e.match_classes {
        logs::display(log, LVL_MAJOR, TAG, format!("EntryProcessor::match_classes updated: '{}'->'{}'",
            bool2str(e.match_classes), bool2str(c.match_classes)).as_bytes());
        e.match_classes = c.match_classes;
    }
    if c.detect_fake_mtime != e.detect_fake_mtime {
        logs::display(log, LVL_MAJOR, TAG, format!("EntryProcessor::detect_fake_mtime updated: '{}'->'{}'",
            bool2str(e.detect_fake_mtime), bool2str(c.detect_fake_mtime)).as_bytes());
        e.detect_fake_mtime = c.detect_fake_mtime;
    }
    if e.match_classes && fileset_count == 0 {
        logs::display(log, LVL_EVENT, TAG, b"No fileclass defined in configuration, disabling fileclass matching.");
        e.match_classes = false;
    }
}

/// compare_cmd: whether two commands differ
fn cmd_differs(a: &Option<Vec<Vec<u8>>>, b: &Option<Vec<Vec<u8>>>) -> bool {
    a.as_deref().unwrap_or(&[]) != b.as_deref().unwrap_or(&[])
}

/// fs_scan_cfg_reload
fn fsscan_reload(c: FsScanConfig, cur: &mut Current, log: &LogState) {
    const TAG: &str = "FS_Scan_Config";
    let Some(f) = cur.fsscan.as_mut() else { return };
    // parameters that can be modified dynamically
    for (name, sep, old, new) in [("min_scan_interval", "->", &mut f.min_scan_interval, c.min_scan_interval),
                                  ("max_scan_interval", "->", &mut f.max_scan_interval, c.max_scan_interval),
                                  // (C's message has no '-' here)
                                  ("scan_retry_delay", ">", &mut f.scan_retry_delay, c.scan_retry_delay),
                                  ("scan_op_timeout", "->", &mut f.scan_op_timeout, c.scan_op_timeout)] {
        if *old != new {
            logs::display(log, LVL_EVENT, TAG, format!("FS_Scan::{name} updated: {old}{sep}{new}").as_bytes());
            *old = new;
        }
    }
    if c.exit_on_timeout != f.exit_on_timeout {
        logs::display(log, LVL_EVENT, TAG, format!("FS_Scan::exit_on_timeout updated: {}->{}",
            bool2str(f.exit_on_timeout), bool2str(c.exit_on_timeout)).as_bytes());
        f.exit_on_timeout = c.exit_on_timeout;
    }
    if c.spooler_check_interval != f.spooler_check_interval {
        logs::display(log, LVL_EVENT, TAG, format!("FS_Scan::spooler_check_interval updated: {}->{}",
            f.spooler_check_interval, c.spooler_check_interval).as_bytes());
        f.spooler_check_interval = c.spooler_check_interval;
    }
    if cmd_differs(&c.completion_command, &f.completion_command) {
        logs::display(log, LVL_MAJOR, TAG,
            b"FS_Scan::completion_command changed in config file, but cannot be modified dynamically");
    }
    // parameters that cannot be modified dynamically
    if c.nb_threads_scan != f.nb_threads_scan {
        logs::display(log, LVL_MAJOR, TAG,
            b"FS_Scan::nb_threads_scan changed in config file, but cannot be modified dynamically");
    }
    if c.nb_prealloc_tasks != f.nb_prealloc_tasks {
        logs::display(log, LVL_MAJOR, TAG,
            b"FS_Scan::nb_prealloc_tasks changed in config file, but cannot be modified dynamically");
    }
    // update_ignore
    if c.ignore.len() != f.ignore.len() {
        logs::display(log, LVL_MAJOR, TAG, b"Ignore rules count changed in block 'FS_Scan' but cannot be modified \
            dynamically: ignore update cancelled");
    }
    // TODO (stage 5b, reload step 4): the same number of rules: compare
    // their structure, then update their numbers
}

/// reload_policies
fn policies_reload(p: &Policies, cur: &mut Current, log: &LogState) {
    if p.policy_list.len() != cur.policies.policy_list.len() {
        logs::display(log, LVL_MAJOR, "PolicyReload", format!("Policy count changed {}->{}: program restart required \
            (skipping policy rules update).", cur.policies.policy_list.len(), p.policy_list.len()).as_bytes());
    }
}

/// smi_cfg_set(reload): each status manager's set_config; modeguard's
/// takes the new masks whole
fn smi_reload(new: Vec<SmConfig>, cur: &mut Current) {
    for (i, c) in new.into_iter().enumerate() {
        if let (Some(old), SmConfig::Modeguard { .. }) = (cur.smi.get_mut(i), &c) {
            *old = c;
        }
    }
}

// --- the values the running threads read ----------------------------------------

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering::Relaxed};
use std::sync::OnceLock;

/// The settings a reload changes while threads run, which C's threads
/// read from the module globals each time: set by a daemon (`Live::init`)
/// and updated after each reload (`Live::apply`). A program that never
/// sets it (the tools) uses its configuration's values.
#[derive(Debug)]
pub struct Live {
    stay_in_fs: AtomicBool,
    last_access_only_atime: AtomicBool,
    fileclass_when: AtomicI32,
    connect_retry_min: AtomicI64,
    connect_retry_max: AtomicI64,
    max_batch_size: AtomicU32,
    match_classes: AtomicBool,
    detect_fake_mtime: AtomicBool,
    min_scan_interval: AtomicI64,
    max_scan_interval: AtomicI64,
    stats_interval: AtomicI64,
}

static LIVE: OnceLock<Live> = OnceLock::new();

/// The live settings, once a daemon has set them
pub fn live() -> Option<&'static Live> {
    LIVE.get()
}

impl Live {
    /// Set the live settings from the configuration loaded at start-up
    pub fn init(cur: &Current) -> &'static Live {
        let l = LIVE.get_or_init(|| Live {
            stay_in_fs: AtomicBool::new(false),
            last_access_only_atime: AtomicBool::new(false),
            fileclass_when: AtomicI32::new(0),
            connect_retry_min: AtomicI64::new(0),
            connect_retry_max: AtomicI64::new(0),
            max_batch_size: AtomicU32::new(0),
            match_classes: AtomicBool::new(false),
            detect_fake_mtime: AtomicBool::new(false),
            min_scan_interval: AtomicI64::new(0),
            max_scan_interval: AtomicI64::new(0),
            stats_interval: AtomicI64::new(0),
        });
        l.apply(cur);
        l
    }

    /// The values after a reload (what the reload rules changed)
    pub fn apply(&self, cur: &Current) {
        self.stay_in_fs.store(cur.global.stay_in_fs, Relaxed);
        self.last_access_only_atime.store(cur.global.last_access_only_atime, Relaxed);
        self.fileclass_when.store(cur.updt.fileclass.when, Relaxed);
        self.connect_retry_min.store(cur.lmgr.connect_retry_min, Relaxed);
        self.connect_retry_max.store(cur.lmgr.connect_retry_max, Relaxed);
        if let Some(e) = &cur.entryproc {
            self.max_batch_size.store(e.max_batch_size, Relaxed);
            self.match_classes.store(e.match_classes, Relaxed);
            self.detect_fake_mtime.store(e.detect_fake_mtime, Relaxed);
        }
        if let Some(f) = &cur.fsscan {
            self.min_scan_interval.store(f.min_scan_interval, Relaxed);
            self.max_scan_interval.store(f.max_scan_interval, Relaxed);
        }
        self.stats_interval.store(cur.log.stats_interval, Relaxed);
    }
}

/// A live setting, or the configuration's value when none is set
macro_rules! getter {
    ($name:ident, $t:ty) => {
        pub fn $name(dflt: $t) -> $t {
            live().map_or(dflt, |l| l.$name.load(Relaxed))
        }
    };
}

/// global_config, updt_params, lmgr_config, entry_proc_conf,
/// fs_scan_config and log_config as the threads read them
pub mod setting {
    use super::*;
    getter!(stay_in_fs, bool);
    getter!(last_access_only_atime, bool);
    getter!(fileclass_when, i32);
    getter!(connect_retry_min, i64);
    getter!(connect_retry_max, i64);
    getter!(max_batch_size, u32);
    getter!(match_classes, bool);
    getter!(detect_fake_mtime, bool);
    getter!(min_scan_interval, i64);
    getter!(max_scan_interval, i64);
    getter!(stats_interval, i64);
}
