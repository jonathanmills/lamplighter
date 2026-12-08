// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/cfg_parsing/rbh_cfg.c (rbh_cfg_reload,
// rbh_cfg_read_set) and the modules' reload rules: global_cfg_set
// (src/common/global_config.c), log_cfg_reload (src/common/rbh_logs.c),
// reload_update_params (src/common/update_params.c), lmgr_cfg_reload
// (src/list_mgr/listmgr_config.c), entry_proc_cfg_reload
// (src/entry_processor/entry_proc_tools.c), fs_scan_cfg_reload and
// update_ignore (src/fs_scan/fs_scan_main.c), cl_reader_reload_cfg
// (src/chglog_reader/chglog_reader_config.c), reload_policies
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
use crate::chglogcfg::ChglogConfig;
use crate::boolexpr::{criteria2str, op2str, type2str, Crit, Node, Triplet, Value};
use crate::cvt::{format_duration_float, format_file_size};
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
    /// cl_reader_config: the changelog readers' configuration, shared
    /// with them (they set the LU-543 and LU-1331 options when the
    /// records show them), and the file's values as last read
    pub chglog: Option<Arc<std::sync::Mutex<ChglogConfig>>>,
    pub chglog_file: Option<ChglogConfig>,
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
            "chglog" => crate::chglogcfg::read_chglog(&cfg, log).map(|c| chglog_reload(c, cur, log)),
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

/// cl_reader_reload_cfg: the scalars change (the readers read them each
/// time), the MDT definitions cannot.
///
/// C compared the file's `mds_has_lu543` and `mds_has_lu1331` with the
/// running values, which its readers set to true on the first records
/// that show the fixes: from then on, every reload reported both as
/// "changed in config file" though the file had not changed. They are
/// compared with the file's previous values here.
fn chglog_reload(c: ChglogConfig, cur: &mut Current, log: &LogState) {
    const TAG: &str = "ChgLogCfg";
    const BLK: &str = "ChangeLog";
    let Some(shared) = cur.chglog.clone() else { return };
    let mut r = shared.lock().unwrap_or_else(|e| e.into_inner());
    let upd = |name: &str, old: String, new: String| {
        logs::display(log, LVL_EVENT, TAG, format!("{BLK}::{name} updated: {old}->{new}").as_bytes());
    };
    if c.force_polling != r.force_polling {
        upd("force_polling", bool2str(r.force_polling).into(), bool2str(c.force_polling).into());
        r.force_polling = c.force_polling;
    }
    macro_rules! scalar {
        ($($f:ident),*) => {$(
            if c.$f != r.$f {
                upd(stringify!($f), r.$f.to_string(), c.$f.to_string());
                r.$f = c.$f;
            }
        )*};
    }
    // (C's order)
    scalar!(polling_interval, batch_ack_count, queue_max_size, queue_max_age, queue_check_interval,
            commit_update_max_delta, commit_update_max_delay);
    let file = cur.chglog_file.get_or_insert_with(|| c.clone());
    let no_updt = |name: &str| logs::display(log, LVL_MAJOR, TAG,
        format!("{name} changed in config file, but cannot be modified dynamically").as_bytes());
    if c.mds_has_lu543 != file.mds_has_lu543 {
        no_updt(&format!("{BLK}::mds_has_lu543"));
    }
    if c.mds_has_lu1331 != file.mds_has_lu1331 {
        no_updt(&format!("{BLK}::mds_has_lu1331"));
    }
    if c.mdt_def.len() != r.mdt_def.len() {
        no_updt(&format!("{BLK}::MDT count"));
    } else {
        for (n, o) in c.mdt_def.iter().zip(r.mdt_def.iter()) {
            if n.mdt_name != o.mdt_name {
                no_updt(&format!("{BLK}::MDT::mdt_name"));
            }
            if n.reader_id != o.reader_id {
                no_updt(&format!("{BLK}::MDT::reader_id"));
            }
        }
    }
    *file = c;
}

/// compare_cmd: whether two commands differ
fn cmd_differs(a: &Option<Vec<Vec<u8>>>, b: &Option<Vec<Vec<u8>>>) -> bool {
    a.as_deref().unwrap_or(&[]) != b.as_deref().unwrap_or(&[])
}

/// fs_scan_cfg_reload
fn fsscan_reload(c: FsScanConfig, cur: &mut Current, log: &LogState) {
    const TAG: &str = "FS_Scan_Config";
    let numbers = cur.global.uid_gid_as_numbers;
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
    update_ignore(&mut f.ignore, &c.ignore, "FS_Scan", numbers, log);
}

/// update_ignore: the same number of rules, each with the same structure,
/// or nothing changes; then each rule's values are updated
fn update_ignore(old: &mut [scancfg::IgnoreItem], new: &[scancfg::IgnoreItem], block: &str, numbers: bool,
                 log: &LogState) {
    const TAG: &str = "FS_Scan_Config";
    if old.len() != new.len() {
        logs::display(log, LVL_MAJOR, TAG, format!("Ignore rules count changed in block '{block}' but cannot be \
            modified dynamically: ignore update cancelled").as_bytes());
        return;
    }
    // compare ignore boolean expression structure
    for (i, (o, n)) in old.iter().zip(new).enumerate() {
        if o.mask != n.mask || boolexpr_changed(&o.expr, &n.expr) {
            logs::display(log, LVL_MAJOR, TAG, format!("Ignore expression #{i} changed in block '{block}'. Only \
                numerical values can be modified dynamically. Skipping parameter update.").as_bytes());
            return;
        }
    }
    // if they are all the same, update/check their values
    for (i, (o, n)) in old.iter_mut().zip(new).enumerate() {
        if update_boolexpr(&mut o.expr, &n.expr, numbers, log) {
            // BoolExpr2str into a 2048-byte buffer
            let mut text = crate::boolexpr::to_str(&o.expr, numbers).unwrap_or_default();
            text.truncate(2047);
            logs::display(log, LVL_EVENT, TAG, &cat!(format!("Ignore expression #{i} in block '{block}' has been \
                updated and is now: "), text));
        }
    }
    // (the attribute masks are unchanged: the structures are the same)
}

/// compare_boolexpr: whether the structure of an expression changed (node
/// types, boolean operators, criteria, and comparison operators but for
/// xattrs); values may differ
fn boolexpr_changed(a: &Node, b: &Node) -> bool {
    match (a, b) {
        (Node::Unary(o1, x1), Node::Unary(o2, x2)) => o1 != o2 || boolexpr_changed(x1, x2),
        (Node::Binary(o1, a1, b1), Node::Binary(o2, a2, b2)) => {
            o1 != o2 || boolexpr_changed(a1, a2) || boolexpr_changed(b1, b2)
        }
        (Node::Condition(t1), Node::Condition(t2)) => t1.crit != t2.crit || (t1.crit != Crit::Xattr && t1.op != t2.op),
        (Node::Constant(_), Node::Constant(_)) => false,
        _ => true,
    }
}

/// update_boolexpr: the numerical values of `src` into `tgt` (same
/// structure). True if a value changed.
fn update_boolexpr(tgt: &mut Node, src: &Node, numbers: bool, log: &LogState) -> bool {
    const TAG: &str = "ReloadExpr";
    match (tgt, src) {
        (Node::Constant(t), Node::Constant(s)) => {
            if t != s {
                // (C prints the new value first: fixed, old -> new)
                logs::display(log, LVL_EVENT, TAG, format!("Value updated: {} -> {}", bool2str(*t), bool2str(*s))
                    .as_bytes());
                *t = *s;
                true
            } else {
                false
            }
        }
        (Node::Unary(_, a), Node::Unary(_, b)) => update_boolexpr(a, b, numbers, log),
        (Node::Binary(_, a1, b1), Node::Binary(_, a2, b2)) => {
            let rc = update_boolexpr(a1, a2, numbers, log);
            update_boolexpr(b1, b2, numbers, log) || rc
        }
        (Node::Condition(t1), Node::Condition(t2)) => update_condition(t1, t2, numbers, log),
        // compare_boolexpr returned 0: does not happen
        _ => false,
    }
}

/// update_boolexpr on one condition
fn update_condition(t1: &mut Triplet, t2: &Triplet, numbers: bool, log: &LogState) -> bool {
    const TAG: &str = "ReloadExpr";
    let lustre = cfg!(feature = "lustre");
    let crit = criteria2str(t1.crit);
    let updated = |old: Vec<u8>, new: Vec<u8>| {
        logs::display(log, LVL_EVENT, TAG, &cat!(b"Criteria value updated: (", crit, b" ", op2str(t1.op), b" ", old,
            b") -> (", crit, b" ", op2str(t2.op), b" ", new, b")"));
    };
    match t1.crit {
        Crit::Size => {
            let (Value::Size(a), Value::Size(b)) = (&t1.val, &t2.val) else { return false };
            if a == b {
                return false;
            }
            updated(format_file_size(*a), format_file_size(*b));
        }
        // integer conditions (nlink and projid: C does not handle them,
        // and aborts the daemon; fixed)
        Crit::Depth | Crit::Dircount | Crit::Nlink => {}
        Crit::Ost | Crit::Projid if lustre => {}
        // duration conditions (rm_time: C aborts; fixed)
        Crit::LastAccess | Crit::LastMod | Crit::LastMdchange | Crit::Creation | Crit::RmTime => {
            let (Value::Duration(a), Value::Duration(b)) = (&t1.val, &t2.val) else { return false };
            if a == b {
                return false;
            }
            updated(format_duration_float(*a), format_duration_float(*b));
        }
        Crit::Type => {
            let (Value::Type(a), Value::Type(b)) = (&t1.val, &t2.val) else { return false };
            if a == b {
                return false;
            }
            updated(type2str(*a).as_bytes().to_vec(), type2str(*b).as_bytes().to_vec());
        }
        // unmodifiable conditions
        Crit::Tree | Crit::Path | Crit::Name | Crit::Iname | Crit::Fileclass | Crit::Owner | Crit::Group => {
            if t1.val != t2.val {
                logs::display(log, LVL_MAJOR, TAG, format!("Condition changed on attribute '{crit}' but this cannot \
                    be modified dynamically").as_bytes());
            }
            let _ = numbers;
            return false;
        }
        Crit::Pool if lustre => {
            if t1.val != t2.val {
                logs::display(log, LVL_MAJOR, TAG, format!("Condition changed on attribute '{crit}' but this cannot \
                    be modified dynamically").as_bytes());
            }
            return false;
        }
        Crit::Xattr => {
            if t1.val != t2.val || t1.attr_name != t2.attr_name {
                logs::display(log, LVL_MAJOR, TAG, b"xattr condition changed, but it cannot be modified dynamically");
            }
            return false;
        }
        // a status or a status manager attribute: C logs "Unsupported
        // attribute", then RBH_BUG aborts the daemon, at any reload (fixed:
        // reported like the other conditions that cannot change)
        _ => {
            if t1.val != t2.val || t1.attr_name != t2.attr_name {
                let what = if t1.crit == Crit::SmInfo { String::from_utf8_lossy(&t1.attr_name).into_owned() }
                           else { crit.to_string() };
                logs::display(log, LVL_MAJOR, TAG, format!("Condition changed on attribute '{what}' but this cannot \
                    be modified dynamically").as_bytes());
            }
            return false;
        }
    }
    if matches!(t1.crit, Crit::Depth | Crit::Dircount | Crit::Nlink | Crit::Ost | Crit::Projid) {
        let (Value::Int(a), Value::Int(b)) = (&t1.val, &t2.val) else { return false };
        if a == b {
            return false;
        }
        logs::display(log, LVL_EVENT, TAG, format!("Criteria value updated: ({crit} {} {}) -> ({crit} {} {})",
            op2str(t1.op), *a as i32, op2str(t2.op), *b as i32).as_bytes());
    }
    t1.val = t2.val.clone();
    true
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
use std::sync::{Arc, OnceLock, RwLock};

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
    scan_retry_delay: AtomicI64,
    scan_op_timeout: AtomicI64,
    exit_on_timeout: AtomicBool,
    spooler_check_interval: AtomicI64,
    stats_interval: AtomicI64,
    /// fs_scan_config.ignore_list: values a reload updated in place
    ignore: RwLock<Arc<Vec<scancfg::IgnoreItem>>>,
    /// the status managers' configurations (modeguard's masks)
    smi: RwLock<Arc<Vec<SmConfig>>>,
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
            scan_retry_delay: AtomicI64::new(0),
            scan_op_timeout: AtomicI64::new(0),
            exit_on_timeout: AtomicBool::new(false),
            spooler_check_interval: AtomicI64::new(0),
            stats_interval: AtomicI64::new(0),
            ignore: RwLock::new(Arc::new(Vec::new())),
            smi: RwLock::new(Arc::new(Vec::new())),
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
            self.scan_retry_delay.store(f.scan_retry_delay, Relaxed);
            self.scan_op_timeout.store(f.scan_op_timeout, Relaxed);
            self.exit_on_timeout.store(f.exit_on_timeout, Relaxed);
            self.spooler_check_interval.store(f.spooler_check_interval, Relaxed);
            *self.ignore.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(f.ignore.clone());
        }
        self.stats_interval.store(cur.log.stats_interval, Relaxed);
        *self.smi.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(cur.smi.clone());
    }
}

/// The ignore rules as a reload left them (None: no daemon set them)
pub fn ignore_rules() -> Option<Arc<Vec<scancfg::IgnoreItem>>> {
    live().map(|l| l.ignore.read().unwrap_or_else(|e| e.into_inner()).clone())
}

/// The status managers' configurations as a reload left them
pub fn sm_configs() -> Option<Arc<Vec<SmConfig>>> {
    live().map(|l| l.smi.read().unwrap_or_else(|e| e.into_inner()).clone())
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
    getter!(scan_retry_delay, i64);
    getter!(scan_op_timeout, i64);
    getter!(exit_on_timeout, bool);
    getter!(spooler_check_interval, i64);
    getter!(stats_interval, i64);
}
