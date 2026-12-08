// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_daemon.c (main, for
// --scan --once) (Copyright (C) CEA/DAM, CeCILL-C).

//! The one-shot scan (see main.rs), POSIX or Lustre. What lives as long
//! as the daemon (the configuration, the schema, the entry processor and
//! the scanner) is 'static, for the daemon's detached threads.

use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use lamplighter_config::cat;
use lamplighter_config::load::load;
use lamplighter_config::logs::{self, LVL_CRIT, LVL_MAJOR, LVL_VERB};
use lamplighter_config::reload::Current;
use lamplighter_engine::entryproc::EntryProcessor;
use lamplighter_engine::pipeline::Ctx;
use lamplighter_engine::scan::Scanner;
use lamplighter_listmgr::fsinfo::FsInfo;
use lamplighter_listmgr::lmgr::check_last_fs;
use lamplighter_listmgr::schema::Schema;
use lamplighter_tools::lmgr_err2str;

use crate::daemon::{self, Daemon, MODULE_MASK_ENTRY_PROCESSOR, MODULE_MASK_FS_SCAN};

const MAIN_TAG: &str = "Main";

fn usage() -> ! {
    eprintln!("usage: lamplighter --scan[=DIR] --once [--no-gc] [-L LOGFILE] -f FILE");
    std::process::exit(2);
}

pub fn main() {
    let args: Vec<Vec<u8>> = std::env::args_os().map(|a| a.as_bytes().to_vec()).collect();
    let (mut scan, mut once, mut nogc) = (false, false, false);
    let mut partial: Option<Vec<u8>> = None;
    let mut config: Option<Vec<u8>> = None;
    // -L, --log-file: force_log_file
    let mut forced_log: Option<Vec<u8>> = None;
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if a == b"--scan" || a == b"-S" {
            scan = true;
        } else if let Some(p) = a.strip_prefix(b"--scan=").or_else(|| {
            a.strip_prefix(b"--partial-scan=").map(|p| {
                eprintln!("Warning: --partial-scan is deprecated. Use '--scan=<dir>' instead.");
                p
            })
        }) {
            scan = true;
            once = true;
            let mut p = p.to_vec();
            p.truncate(4095);
            // clean the final slash
            if p.len() > 1 && p.last() == Some(&b'/') {
                p.pop();
            }
            partial = Some(p);
        } else if a == b"--once" || a == b"-O" {
            once = true;
        } else if a == b"--no-gc" {
            nogc = true;
        } else if a == b"-f" {
            i += 1;
            config = Some(args.get(i).cloned().unwrap_or_else(|| usage()));
        } else if let Some(f) = a.strip_prefix(b"--config-file=") {
            config = Some(f.to_vec());
        } else if a == b"-L" || a == b"--log-file" {
            i += 1;
            forced_log = Some(args.get(i).cloned().unwrap_or_else(|| usage()));
        } else if let Some(f) = a.strip_prefix(b"--log-file=") {
            forced_log = Some(f.to_vec());
        } else {
            usage();
        }
        i += 1;
    }
    let (Some(config), true, true) = (config, scan, once) else { usage() };
    let boot_time = lamplighter_engine::now();

    // the modules a scan loads (action2parsing_mask)
    const WANTED: &[&str] = &["global", "log", "updt", "lmgr", "entryproc", "fsscan", "policies", "smi"];
    let wanted = WANTED;
    let loaded: &'static _ = match load(&config, wanted) {
        Ok(l) => Box::leak(Box::new(l)),
        Err(e) => {
            let _ = std::io::stderr().write_all(&cat!(b"Error reading configuration file '", config, b"': ", e.0, b"\n"));
            std::process::exit(1);
        }
    };
    let mut log = loaded.log_state.clone();
    // log_config as the daemon has it: a log file given on the command line
    // stays (log_cfg_set keeps it), and a daemon that runs in a terminal
    // logs to stderr
    let mut logcfg = loaded.log.clone().expect("Log");
    let mut forced_log_file = false;
    if let Some(f) = forced_log {
        logcfg.log_file = f;
        forced_log_file = true;
    }
    // SAFETY: isatty on a descriptor number.
    if !forced_log_file && unsafe { libc::isatty(2) } == 1 {
        logcfg.log_file = b"stderr".to_vec();
        forced_log_file = true;
    }
    log.initialize(b"lamplighter", &logcfg);
    let g = loaded.global.as_ref().expect("General");
    let lmgr_cfg = loaded.lmgr.as_ref().expect("ListManager");
    let ep = loaded.entryproc.as_ref().expect("EntryProcessor");
    let fsscan = loaded.fsscan.as_ref().expect("FS_Scan");
    let pols = loaded.policies.as_ref().expect("policies");
    let updt = loaded.updt.as_ref().expect("db_update_params");

    // not translated yet: refuse rather than scan differently
    for smi in &loaded.registry.instances {
        if matches!(smi.sm.name, "backup" | "lhsm" | "shook") {
            eprintln!("lamplighter (Rust, test-only): the '{}' status manager's scan-time code waits for a Lustre \
                filesystem (stage 3L)", smi.sm.name);
            std::process::exit(95);
        }
    }

    let fs = match FsInfo::init(&log, g) {
        Ok(f) => f,
        Err(rc) => std::process::exit(rc),
    };
    let d: &'static Daemon = Box::leak(Box::new(Daemon {
        log: log.clone(), lmgr_cfg, config_path: config.clone(),
        stats_interval: loaded.log.as_ref().map(|l| l.stats_interval).unwrap_or(900),
        boot_time: String::from_utf8_lossy(&daemon::strftime(boot_time)).into_owned(),
        running_mask: Default::default(), scanner: OnceLock::new(), entryproc: OnceLock::new(),
        cur: Mutex::new(Current {
            global: g.clone(), log: logcfg.clone(), updt: updt.clone(), lmgr: lmgr_cfg.clone(),
            entryproc: Some(ep.clone()), fsscan: Some(fsscan.clone()), policies: pols.clone(),
            smi: loaded.smi.clone().unwrap_or_default(), registry: loaded.registry.clone(),
            forced_level: false, forced_log_file,
        }),
        wanted: WANTED,
    }));
    // (smi_init_all: no status manager here has an init function)
    d.start_signal_thread();
    let schema = Box::leak(Box::new(Schema::new(&loaded.registry, g.uid_gid_as_numbers, g.lustre_projid)));
    schema.fs_path = g.fs_path.clone();
    schema.root_id = fs.root_id;
    let rc = lamplighter_listmgr::init::init_report_only(lmgr_cfg, schema, &log);
    if rc != 0 {
        logs::display(&log, LVL_CRIT, MAIN_TAG, format!("Error initializing list manager: {} ({rc})", lmgr_err2str(rc)).as_bytes());
        std::process::exit(rc);
    }
    logs::display(&log, LVL_VERB, MAIN_TAG, b"ListManager successfully initialized");
    if check_last_fs(lmgr_cfg, g, &fs, &log) != 0 {
        std::process::exit(1);
    }
    // used for dumping stats in one-shot mode
    d.start_stats_thread();
    let schema: &'static Schema = schema;
    // EntryProcessor_Init (its workers connect to the database)
    let mut ctx = Ctx::new(log.clone(), schema, pols, updt, ep, lmgr_cfg, g.fs_path.clone(), fs.root_id,
        g.uid_gid_as_numbers);
    ctx.sm_cfgs = loaded.smi.clone().unwrap_or_default();
    ctx.fs = fs.clone();
    ctx.is_lustre = g.fs_type == b"lustre";
    ctx.lustre_projid = g.lustre_projid;
    let entryproc: &'static EntryProcessor = Box::leak(Box::new(EntryProcessor::new(ctx)));
    let _ = d.entryproc.set(entryproc);
    // the settings the threads read, which a reload changes (fileclass
    // matching is off when there is no fileclass, as EntryProcessor_Init
    // decided)
    {
        let mut cur = d.cur.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = cur.entryproc.as_mut() {
            e.match_classes = e.match_classes && !pols.filesets.is_empty();
        }
        lamplighter_config::reload::Live::init(&cur);
    }
    logs::display(&log, LVL_VERB, MAIN_TAG, b"EntryProcessor successfully initialized");

    // FSScan_Start
    if let Some(p) = &partial {
        if !p.starts_with(&g.fs_path) {
            logs::display(&log, LVL_CRIT, lamplighter_engine::FSSCAN_TAG,
                &cat!(b"ERROR scan root ", p, b" is not under fs root ", g.fs_path));
            logs::display(&log, LVL_CRIT, MAIN_TAG, format!("Error {} initializing FS Scan module", libc::EINVAL).as_bytes());
            std::process::exit(libc::EINVAL);
        }
    }
    let mut scanner = Scanner::new(log.clone(), g, fsscan, lmgr_cfg, fs.fs_key, fs.dev_id, partial, nogc);
    scanner.reg = Some(&loaded.registry);
    scanner.fsname = fs.fsname.clone();
    scanner.cfg_path = config.clone();
    scanner.fs = fs.clone();
    scanner.is_lustre = g.fs_type == b"lustre";
    let scanner: &'static Scanner = Box::leak(Box::new(scanner));
    let _ = d.scanner.set(scanner);
    logs::display(&log, LVL_VERB, MAIN_TAG, b"FS Scan module successfully initialized");
    std::thread::scope(|s| {
        entryproc.start(s);
        d.running_mask.store(MODULE_MASK_FS_SCAN | MODULE_MASK_ENTRY_PROCESSOR, Ordering::SeqCst);
        // FSScan_Start, FSScan_Wait
        scanner.run(entryproc, s);
        logs::display(&log, LVL_MAJOR, MAIN_TAG, b"FS Scan finished");
        // finished because of a termination signal: the shutdown ends
        // the process
        if daemon::terminate_sig() != 0 {
            daemon::wait_shutdown();
        }
        // the pipeline must be flushed
        entryproc.terminate(true);
        d.running_mask.store(0, Ordering::SeqCst);
    });
    logs::display(&log, LVL_MAJOR, MAIN_TAG, b"All tasks done! Exiting.");
    std::process::exit(0);
}
