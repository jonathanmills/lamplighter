// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_daemon.c (main, and
// create_pid_file) (Copyright (C) CEA/DAM, CeCILL-C).

//! The daemon (see main.rs), POSIX or Lustre: the scan and the changelog
//! readers, one-shot (--once) or as a daemon, which runs until a signal
//! ends it. Policy runs are not translated yet. What lives as long as the
//! daemon (the configuration, the schema, the entry processor and the
//! scanner) is 'static, for the daemon's detached threads.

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
    eprintln!("usage: lamplighter [--scan[=DIR] [--no-gc]] [--readlog[=MDT_INDEX]] [--once] [-d] [-p PIDFILE] \
        [-L LOGFILE] -f FILE");
    std::process::exit(2);
}

/// create_pid_file
fn create_pid_file(log: &logs::LogState, path: &[u8]) {
    use std::os::unix::ffi::OsStrExt;
    let p = std::path::Path::new(std::ffi::OsStr::from_bytes(path));
    let mut opts = std::fs::OpenOptions::new();
    std::os::unix::fs::OpenOptionsExt::mode(opts.create(true).truncate(true).write(true), 0o644);
    match opts.open(p) {
        Err(e) => logs::display(log, LVL_CRIT, MAIN_TAG, &cat!(b"WARNING: Could not open pid file ", path, b": ",
            lamplighter_tools::strerror(e.raw_os_error().unwrap_or(0)).as_bytes())),
        Ok(mut f) => {
            // SAFETY: getpid
            if let Err(e) = writeln!(f, "{}", unsafe { libc::getpid() }) {
                logs::display(log, LVL_CRIT, MAIN_TAG, &cat!(b"ERROR writing pid file ", path, b": ",
                    lamplighter_tools::strerror(e.raw_os_error().unwrap_or(0)).as_bytes()));
            }
        }
    }
}

pub fn main() {
    let args: Vec<Vec<u8>> = std::env::args_os().map(|a| a.as_bytes().to_vec()).collect();
    let (mut scan, mut once, mut nogc) = (false, false, false);
    // --readlog[=mdt_index] (-1: all MDTs)
    let mut readlog = false;
    let mut mdtidx = -1i32;
    let mut partial: Option<Vec<u8>> = None;
    let mut config: Option<Vec<u8>> = None;
    // -L, --log-file: force_log_file
    let mut forced_log: Option<Vec<u8>> = None;
    // -d, --detach; -p, --pid-file
    let mut detach = false;
    let mut pid_file: Option<Vec<u8>> = None;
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
        } else if a == b"--readlog" || a == b"-r" || a.starts_with(b"--readlog=") {
            if !cfg!(feature = "changelogs") {
                eprintln!("-r | --read-log option is only supported in Lustre v2.x versions.");
                std::process::exit(libc::ENOTSUP);
            }
            readlog = true;
            if let Some(v) = a.strip_prefix(b"--readlog=") {
                // str2int: a non-negative decimal number
                mdtidx = std::str::from_utf8(v).ok().filter(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()))
                    .and_then(|v| v.parse().ok()).unwrap_or(-1);
                if mdtidx == -1 {
                    eprintln!("Invalid argument to --read-log: expected numerical value for <mdt_index>.");
                    std::process::exit(libc::EINVAL);
                }
            }
        } else if a == b"--once" || a == b"-O" {
            once = true;
        } else if a == b"--no-gc" {
            nogc = true;
        } else if a == b"-d" || a == b"--detach" {
            detach = true;
        } else if a == b"-p" || a == b"--pid-file" {
            i += 1;
            pid_file = Some(args.get(i).cloned().unwrap_or_else(|| usage()));
        } else if let Some(f) = a.strip_prefix(b"--pid-file=") {
            pid_file = Some(f.to_vec());
        } else if a.starts_with(b"--run") || a == b"-C" || a.starts_with(b"--check-thresholds") {
            eprintln!("lamplighter (Rust, test-only): policy runs are not translated yet");
            std::process::exit(95);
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
    let (Some(config), true) = (config, scan || readlog) else { usage() };
    let boot_time = lamplighter_engine::now();

    // the modules a scan loads (action2parsing_mask)
    const WANTED: &[&str] = &["global", "log", "updt", "lmgr", "entryproc", "fsscan", "policies", "smi"];
    const WANTED_CL: &[&str] = &["global", "log", "updt", "lmgr", "entryproc", "chglog", "policies", "smi"];
    const WANTED_BOTH: &[&str] = &["global", "log", "updt", "lmgr", "entryproc", "fsscan", "chglog", "policies", "smi"];
    let wanted = match (scan, readlog) {
        (true, true) => WANTED_BOTH,
        (false, true) => WANTED_CL,
        _ => WANTED,
    };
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
    // a changelog-capable filesystem scanned as a daemon
    let is_lustre = loaded.global.as_ref().is_some_and(|g| g.fs_type == b"lustre");
    if cfg!(feature = "changelogs") && scan && !once && !readlog && is_lustre {
        eprintln!("ADVICE: this filesystem is changelog-capable, you should use changelogs instead of scanning.");
    }
    // SAFETY: isatty on a descriptor number.
    if !forced_log_file && unsafe { libc::isatty(2) } == 1 && !detach {
        logcfg.log_file = b"stderr".to_vec();
        forced_log_file = true;
    }
    log.initialize(b"lamplighter", &logcfg);
    // daemonize the program
    // SAFETY: daemon(3), before any thread is started
    if detach && unsafe { libc::daemon(0, 0) } != 0 {
        let e = lamplighter_tools::strerror(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        logs::display(&log, LVL_CRIT, MAIN_TAG, format!("Error detaching process from parent: {e}").as_bytes());
        eprintln!("Error detaching process from parent: {e}");
        std::process::exit(1);
    }
    if let Some(f) = &pid_file {
        create_pid_file(&log, f);
    }
    let g = loaded.global.as_ref().expect("General");
    let lmgr_cfg = loaded.lmgr.as_ref().expect("ListManager");
    let ep = loaded.entryproc.as_ref().expect("EntryProcessor");
    let fsscan = loaded.fsscan.as_ref();
    let pols = loaded.policies.as_ref().expect("policies");
    let updt = loaded.updt.as_ref().expect("db_update_params");

    // not translated yet: refuse rather than scan differently
    for smi in &loaded.registry.instances {
        if smi.sm.name == "shook" || (smi.sm.name == "lhsm" && !cfg!(feature = "lhsm")) {
            eprintln!("lamplighter (Rust, test-only): the '{}' status manager's scan-time code is not translated \
                yet (stage 5c)", smi.sm.name);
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
            entryproc: Some(ep.clone()), fsscan: fsscan.cloned(), policies: pols.clone(),
            smi: loaded.smi.clone().unwrap_or_default(), registry: loaded.registry.clone(),
            forced_level: false, forced_log_file, chglog: None, chglog_file: None, runcfg: None,
        }),
        wanted,
        #[cfg(feature = "changelogs")]
        readers: OnceLock::new(),
        #[cfg(feature = "changelogs")]
        fsname: fs.fsname.clone(),
        #[cfg(feature = "changelogs")]
        cl_ended: Mutex::new((0, Vec::new())),
        #[cfg(feature = "changelogs")]
        cl_cv: std::sync::Condvar::new(),
    }));
    let rc = lamplighter_engine::status::smi_init_all(&log, &loaded.registry,
        &loaded.smi.clone().unwrap_or_default());
    if rc != 0 {
        std::process::exit(rc);
    }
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
    if once {
        d.start_stats_thread();
    }
    let schema: &'static Schema = schema;
    // EntryProcessor_Init (its workers connect to the database)
    let mut ctx = Ctx::new(log.clone(), schema, pols, updt, ep, lmgr_cfg, g.fs_path.clone(), fs.root_id,
        g.uid_gid_as_numbers);
    ctx.sm_cfgs = loaded.smi.clone().unwrap_or_default();
    ctx.fs = fs.clone();
    ctx.is_lustre = g.fs_type == b"lustre";
    ctx.lustre_projid = g.lustre_projid;
    ctx.last_access_only_atime = g.last_access_only_atime;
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
    // only for Lustre filesystems
    let mut readlog = readlog;
    if readlog && g.fs_type != b"lustre" {
        logs::display(&log, LVL_MAJOR, MAIN_TAG, b"Disabling ChangeLogs for this non-lustre filesystem");
        readlog = false;
    }
    // in one-shot mode, the scan, then the changelogs
    std::thread::scope(|s| {
        entryproc.start(s);
        let mask = |m: i32| if once {
            d.running_mask.store(m, Ordering::SeqCst);
        } else {
            d.running_mask.fetch_or(m, Ordering::SeqCst);
        };
        if daemon::terminate_sig() == 0 && scan {
            let fsscan = fsscan.expect("FS_Scan");
            // FSScan_Start
            if let Some(p) = &partial {
                if !p.starts_with(&g.fs_path) {
                    logs::display(&log, LVL_CRIT, lamplighter_engine::FSSCAN_TAG,
                        &cat!(b"ERROR scan root ", p, b" is not under fs root ", g.fs_path));
                    logs::display(&log, LVL_CRIT, MAIN_TAG, format!("Error {} initializing FS Scan module",
                        libc::EINVAL).as_bytes());
                    std::process::exit(libc::EINVAL);
                }
            }
            let mut scanner = Scanner::new(log.clone(), g, fsscan, lmgr_cfg, fs.fs_key, fs.dev_id, partial.clone(), nogc);
            scanner.reg = Some(&loaded.registry);
            scanner.fsname = fs.fsname.clone();
            scanner.cfg_path = config.clone();
            scanner.fs = fs.clone();
            scanner.is_lustre = g.fs_type == b"lustre";
            let scanner: &'static Scanner = Box::leak(Box::new(scanner));
            let _ = d.scanner.set(scanner);
            if once {
                logs::display(&log, LVL_VERB, MAIN_TAG, b"FS Scan module successfully initialized");
                logs::flush_all();
                mask(MODULE_MASK_FS_SCAN | MODULE_MASK_ENTRY_PROCESSOR);
                // FSScan_Start, FSScan_Wait
                scanner.run(entryproc, s);
                logs::display(&log, LVL_MAJOR, MAIN_TAG, b"FS Scan finished");
                // finished because of a termination signal: the shutdown
                // ends the process
                if daemon::terminate_sig() != 0 {
                    daemon::wait_shutdown();
                }
            } else {
                scanner.run_daemon(entryproc, s);
                logs::display(&log, LVL_VERB, MAIN_TAG, b"FS Scan module successfully initialized");
                logs::flush_all();
                mask(MODULE_MASK_FS_SCAN | MODULE_MASK_ENTRY_PROCESSOR);
            }
        }
        #[cfg(feature = "changelogs")]
        if daemon::terminate_sig() == 0 && readlog {
            use daemon::MODULE_MASK_EVENT_HDLR;
            use lamplighter_engine::chglog;
            let cfg = loaded.chglog.clone().expect("ChangeLog");
            let (shared, threads) = match chglog::start(&log, cfg, once, mdtidx, &fs.fsname, lmgr_cfg, true) {
                Ok(r) => r,
                Err(rc) => {
                    logs::display(&log, LVL_CRIT, MAIN_TAG, format!("Error {rc} initializing ChangeLog Reader")
                        .as_bytes());
                    std::process::exit(rc);
                }
            };
            // a configuration reload updates the readers' configuration
            {
                let mut cur = d.cur.lock().unwrap_or_else(|e| e.into_inner());
                cur.chglog = Some(shared.cfg.clone());
                cur.chglog_file = loaded.chglog.clone();
            }
            let _ = d.readers.set(threads.iter().map(|t| t.reader.clone()).collect());
            d.cl_ended.lock().unwrap_or_else(|e| e.into_inner()).0 = threads.len();
            logs::display(&log, LVL_VERB, MAIN_TAG, b"ChangeLog Reader successfully initialized");
            logs::flush_all();
            mask(MODULE_MASK_EVENT_HDLR | MODULE_MASK_ENTRY_PROCESSOR);
            for t in threads {
                s.spawn(move || d.reader_ended(t.run(entryproc)));
            }
            if once {
                d.cl_reader_wait();
                logs::display(&log, LVL_MAJOR, MAIN_TAG, b"Event Processing finished");
                if daemon::terminate_sig() != 0 {
                    daemon::wait_shutdown();
                }
            }
        }
        #[cfg(not(feature = "changelogs"))]
        let _ = (mdtidx, readlog);
        if once {
            // the pipeline must be flushed
            entryproc.terminate(true);
            // acknowledge the last changelog records
            #[cfg(feature = "changelogs")]
            if readlog {
                d.cl_reader_done();
            }
            d.running_mask.store(0, Ordering::SeqCst);
            logs::display(&log, LVL_MAJOR, MAIN_TAG, b"All tasks done! Exiting.");
            logs::flush_all();
            std::process::exit(0);
        }
        if d.running_mask.load(Ordering::SeqCst) == 0 {
            logs::display(&log, LVL_MAJOR, MAIN_TAG, b"Nothing started.");
            logs::flush_all();
            std::process::exit(1);
        }
        logs::display(&log, LVL_MAJOR, MAIN_TAG, format!("Daemon started (running modules: {})",
            d.running_mask2str()).as_bytes());
        logs::flush_all();
        // dump stats periodically (until a signal ends the process)
        d.stats_thr();
        daemon::wait_shutdown();
    });
}
