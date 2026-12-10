// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_diff.c (Copyright (C)
// CEA/DAM, CeCILL-C).

//! lamplighter-diff (stage 7): scan the filesystem (or a subdirectory) and
//! print how it differs from the database; with --apply, write the
//! filesystem's state to the database, or (--apply=fs) set the filesystem
//! back as the database knows it. Lines on stdout, after a header:
//! "-<id> <attrs>" / "+<id> <attrs>" for a change, "++" for an entry only
//! the side after has, "--" for one only the side before has.

use std::ffi::{CStr, CString};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::OnceLock;

use lamplighter_config::attrs::AttrMask;
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_MAJOR, LVL_VERB};
use lamplighter_engine::diffpipe::{parse_diff_mask, translate_all_status_mask, Apply, DiffArg};
use lamplighter_engine::entryproc::EntryProcessor;
use lamplighter_engine::pipeline::Ctx;
use lamplighter_engine::scan::Scanner;
use lamplighter_listmgr::filter::{Cmp, FValue, Filter};
use lamplighter_listmgr::fsinfo::FsInfo;
use lamplighter_listmgr::lmgr::{check_last_fs, Lmgr};
use lamplighter_listmgr::schema::Schema;
use lamplighter_listmgr::tags;
use lamplighter_tools::lmgr_err2str;

const DIFF_TAG: &str = "diff";
const SIGHDL_TAG: &str = "SigHdlr";
const HELP_HEAD: &str = "\x1b[1mUsage:\x1b[m %s [options]\n\n\x1b[1mOptions:\x1b[m\n    \x1b[1m-s\x1b[m \x1b[4mdir\x1b[0m, \x1b[1m--scan\x1b[m=\x1b[4mdir\x1b[0m\n        Only scan the specified subdir.\n    \x1b[1m-d\x1b[m \x1b[4mattrset\x1b[0m, \x1b[1m--diff\x1b[m=\x1b[4mattrset\x1b[0m :\n        Display changes for the given set of attributes.\n        \x1b[4mattrset\x1b[0m is a list of options in: path,posix,stripe,all,status,notimes,noatime.\n    \x1b[1m-a\x1b[m {fs|db}, \x1b[1m--apply\x1b[m[={fs|db}]\n        \x1b[1mdb\x1b[m (default): apply changes to the database using the filesystem as the reference.\n        \x1b[1mfs\x1b[m: revert changes in the filesystem using the database as the reference.\n    \x1b[1m--dry-run\x1b[m\n        If --apply=fs, display operations on filesystem without performing them.\n";
const HELP_BACKEND: &str = "    \x1b[1m-b\x1b[m, \x1b[1m--from-backend\x1b[m\n        When applying changes to the filesystem (--apply=fs), recover objects from the backend storage\n        (otherwise, recover orphaned objects on OSTs).\n";
const HELP_TAIL: &str = "\n\x1b[1mConfig file options:\x1b[m\n    \x1b[1m-f\x1b[m \x1b[4mfile\x1b[0m, \x1b[1m--config-file=\x1b[m\x1b[4mconfigfile\x1b[0m\n        Path to configuration file (or short name).\n\n\x1b[1mMiscellaneous options:\x1b[m\n    \x1b[1m-l\x1b[m \x1b[4mlevel\x1b[0m, \x1b[1m--log-level=\x1b[m\x1b[4mloglevel\x1b[0m\n        Force the log verbosity level (overrides configuration value).\n        Allowed values: CRIT, MAJOR, EVENT, VERB, DEBUG, FULL.\n\x1b[1m    \x1b[1m-h\x1b[m, \x1b[1m--help\x1b[m\n        Display a short help about command line options.\n    \x1b[1m-V\x1b[m, \x1b[1m--version\x1b[m\n        Display version info\n";

extern "C" {
    #[link_name = "optarg"]
    static mut OPTARG: *mut libc::c_char;
    #[link_name = "optind"]
    static mut OPTIND: libc::c_int;
}

static TERMINATE: AtomicI32 = AtomicI32::new(0);
static DUMP: AtomicBool = AtomicBool::new(false);

extern "C" fn terminate_handler(sig: libc::c_int) {
    TERMINATE.store(sig, Ordering::SeqCst);
}

extern "C" fn usr_handler(_: libc::c_int) {
    DUMP.store(true, Ordering::SeqCst);
}

/// What the signal and statistics threads reach
struct Shared {
    log: LogState,
    lmgr_cfg: &'static lamplighter_config::modules::LmgrConfig,
    tag: Option<String>,
    start_time: String,
    stats_interval: i64,
    scanner: OnceLock<&'static Scanner<'static>>,
    ep: OnceLock<&'static EntryProcessor<'static>>,
}

impl Shared {
    fn clean_tag(&self) {
        if let Some(t) = &self.tag {
            if let Ok(mut l) = Lmgr::init_access(self.lmgr_cfg, &self.log) {
                eprintln!("Cleaning diff table...");
                let _ = tags::destroy_tag(&mut l, t);
            }
        }
    }

    /// dump_stats
    fn dump_stats(&self) {
        let now = String::from_utf8_lossy(&strftime(lamplighter_engine::now())).into_owned();
        let s = |m: String| logs::display(&self.log, LVL_MAJOR, "STATS", m.as_bytes());
        s(format!("==================== Dumping stats at {now} ====================="));
        s(format!("Diff start time: {}", self.start_time));
        if let Some(sc) = self.scanner.get() {
            sc.dump_stats();
        }
        if let Some(ep) = self.ep.get() {
            ep.dump_current_stages();
        }
        logs::flush_all();
    }

    /// signal_handler_thr
    fn signal_thr(&self) {
        let set = |sigs: &[i32], h: extern "C" fn(libc::c_int)| {
            // SAFETY: sigaction with a handler that only stores an atomic
            unsafe {
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = h as usize;
                sigs.iter().all(|&s| libc::sigaction(s, &act, std::ptr::null_mut()) == 0)
            }
        };
        if !set(&[libc::SIGTERM, libc::SIGINT], terminate_handler) {
            logs::display(&self.log, LVL_CRIT, SIGHDL_TAG, format!("Error while setting signal handlers for SIGTERM \
                and SIGINT: {}", lamplighter_tools::strerror(std::io::Error::last_os_error().raw_os_error().unwrap_or(0)))
                .as_bytes());
            self.clean_tag();
            std::process::exit(1);
        }
        logs::display(&self.log, LVL_VERB, SIGHDL_TAG, b"Signals SIGTERM and SIGINT (daemon shutdown) are ready to be used");
        if !set(&[libc::SIGUSR1], usr_handler) {
            logs::display(&self.log, LVL_CRIT, SIGHDL_TAG, format!("Error while setting signal handlers for SIGUSR1: {}",
                lamplighter_tools::strerror(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))).as_bytes());
            self.clean_tag();
            std::process::exit(1);
        }
        logs::display(&self.log, LVL_VERB, SIGHDL_TAG, b"Signal SIGUSR1 (stats dump) is ready to be used");
        loop {
            lamplighter_engine::rh_sleep(1);
            let sig = TERMINATE.load(Ordering::SeqCst);
            if sig != 0 {
                let name = if sig == libc::SIGTERM { "SIGTERM" } else { "SIGINT" };
                logs::display(&self.log, LVL_MAJOR, SIGHDL_TAG, format!("{name} received: performing clean daemon \
                    shutdown").as_bytes());
                logs::flush_all();
                if let Some(sc) = self.scanner.get() {
                    sc.stop();
                }
                logs::flush_all();
                if let Some(ep) = self.ep.get() {
                    ep.terminate(false);
                }
                logs::flush_all();
                logs::display(&self.log, LVL_MAJOR, SIGHDL_TAG, b"Exiting.");
                logs::flush_all();
                self.clean_tag();
                let _ = std::io::stdout().flush();
                std::process::exit(128 + sig);
            } else if DUMP.swap(false, Ordering::SeqCst) {
                logs::display(&self.log, LVL_MAJOR, SIGHDL_TAG, b"SIGUSR1 received: dumping stats");
                self.dump_stats();
            }
        }
    }

    /// stats_thr
    fn stats_thr(&self) {
        if Lmgr::init_access(self.lmgr_cfg, &self.log).is_err() {
            return;
        }
        logs::display(&self.log, LVL_VERB, DIFF_TAG, b"Statistics thread started");
        loop {
            lamplighter_engine::rh_sleep(if self.stats_interval > 0 { self.stats_interval } else { 1 });
            self.dump_stats();
        }
    }
}

fn strftime(t: i64) -> Vec<u8> {
    let t = t as libc::time_t;
    // SAFETY: localtime_r and strftime with valid buffers
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let mut buf = [0u8; 256];
        let n = libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), b"%Y/%m/%d %T\0".as_ptr()
            as *const libc::c_char, &tm);
        buf[..n].to_vec()
    }
}

fn main() {
    let args: Vec<Vec<u8>> = std::env::args_os().map(|a| { use std::os::unix::ffi::OsStrExt; a.as_bytes().to_vec() })
        .collect();
    let bin = String::from_utf8_lossy(args[0].rsplit(|&c| c == b'/').next().unwrap_or(&args[0])).into_owned();
    let start = lamplighter_engine::now();
    // option_tab[]
    let mut names = vec!["scan", "apply", "diff", "dry-run"];
    let mut specs: Vec<(i32, u8)> = vec![(1, b's'), (2, b'a'), (1, b'd'), (0, b'D')];
    if cfg!(feature = "fid") {
        names.push("from-backend");
        specs.push((0, b'b'));
    }
    names.extend(["config-file", "log-level", "help", "version"]);
    specs.extend([(1, b'f'), (1, b'l'), (0, b'h'), (0, b'V')]);
    let cnames: Vec<CString> = names.iter().map(|n| CString::new(*n).expect("name")).collect();
    let mut longopts: Vec<libc::option> = cnames.iter().zip(specs).map(|(n, (has_arg, c))| libc::option {
        name: n.as_ptr(), has_arg, flag: std::ptr::null_mut(), val: c as i32 }).collect();
    longopts.push(libc::option { name: std::ptr::null(), has_arg: 0, flag: std::ptr::null_mut(), val: 0 });
    let cargs: Vec<CString> = args.iter().map(|a| CString::new(lamplighter_config::cstr(a)).expect("arg")).collect();
    let mut argv: Vec<*mut libc::c_char> = cargs.iter().map(|a| a.as_ptr() as *mut libc::c_char).collect();
    argv.push(std::ptr::null_mut());
    let (mut partial, mut mask, mut apply, mut dry_run) = (None::<Vec<u8>>, AttrMask::NULL, Apply::None, false);
    let (mut config, mut forced_level, mut from_backend) = (Vec::new(), None::<i32>, false);
    let mut index = 0;
    loop {
        // SAFETY: argv NUL-terminated, the table ends with a zeroed entry
        let c = unsafe { libc::getopt_long(argv.len() as i32 - 1, argv.as_mut_ptr(),
            b"s:a:d:f:l:hVDbo:\0".as_ptr() as *const libc::c_char, longopts.as_ptr(), &mut index) };
        if c == -1 {
            break;
        }
        // SAFETY: getopt's optarg
        let optarg: Vec<u8> = unsafe { if OPTARG.is_null() { Vec::new() } else { CStr::from_ptr(OPTARG).to_bytes().to_vec() } };
        match c as u8 {
            b's' => {
                let mut p = optarg;
                p.truncate(4095);
                if p.len() > 1 && p.last() == Some(&b'/') {
                    p.pop();
                }
                partial = Some(p);
            }
            b'd' => match parse_diff_mask(&optarg) {
                Ok(m) => mask = m,
                Err(msg) => {
                    let _ = std::io::stderr().write_all(&cat!(b"Invalid argument for --diff: ", msg, b"\n"));
                    std::process::exit(1);
                }
            },
            b'a' => {
                // SAFETY: optarg, null without an argument
                if unsafe { OPTARG.is_null() } {
                    apply = Apply::Db;
                } else if optarg.eq_ignore_ascii_case(b"fs") {
                    apply = Apply::Fs;
                } else if optarg.eq_ignore_ascii_case(b"db") {
                    apply = Apply::Db;
                } else {
                    let _ = std::io::stderr().write_all(&cat!(b"Invalid argument for --apply: '", optarg,
                        b"' (fs or db expected)\n"));
                    std::process::exit(1);
                }
            }
            b'D' => dry_run = true,
            b'b' if cfg!(feature = "fid") => from_backend = true,
            b'f' => {
                let mut f = optarg;
                f.truncate(1023);
                config = f;
            }
            // (-o, --output-dir: Lustre before 2.4 only; accepted, unused, in
            // FID builds)
            b'o' if cfg!(feature = "fid") => {}
            b'l' => {
                let level = lamplighter_config::modules::str2debuglevel(&optarg);
                if level == -1 {
                    let _ = std::io::stderr().write_all(&cat!(b"Unsupported log level '", optarg,
                        b"'. CRIT, MAJOR, EVENT, VERB, DEBUG or FULL expected.\n"));
                    std::process::exit(1);
                }
                forced_level = Some(level);
            }
            b'h' => {
                let help = if cfg!(feature = "fid") { format!("{HELP_HEAD}{HELP_BACKEND}{HELP_TAIL}") } else {
                    format!("{HELP_HEAD}{HELP_TAIL}")
                };
                print!("{}", help.replacen("%s", &bin, 1));
                std::process::exit(0);
            }
            b'V' => {
                print!("{}", lamplighter_common::build::version_banner(None));
                std::process::exit(0);
            }
            _ => {
                eprintln!("Run '{bin} --help' for more details.");
                std::process::exit(1);
            }
        }
    }
    // SAFETY: getopt's optind
    let optind = unsafe { OPTIND } as usize;
    if optind != args.len() {
        // SAFETY: argv as getopt permuted it
        let extra = unsafe { CStr::from_ptr(argv[optind]) }.to_bytes().to_vec();
        let _ = std::io::stderr().write_all(&cat!(b"Error: unexpected argument on command line: ", extra, b"\n"));
        std::process::exit(1);
    }
    let config = match lamplighter_tools::search_config(&config) {
        Ok((c, changed)) => {
            if changed {
                let _ = std::io::stderr().write_all(&cat!(b"Using config file '", c, b"'.\n"));
            }
            c
        }
        Err(bad) => {
            let _ = std::io::stderr().write_all(&cat!(b"No config file (or too many) found matching ", bad, b"\n"));
            std::process::exit(2);
        }
    };
    let wanted: &[&str] = &["global", "log", "updt", "lmgr", "entryproc", "fsscan", "policies", "smi"];
    let opts = lamplighter_config::load::LoadOptions { forced_level, ..Default::default() };
    let loaded: &'static _ = match lamplighter_config::load::load_with(&config, wanted, &opts) {
        Ok(l) => Box::leak(Box::new(l)),
        Err(e) => {
            let _ = std::io::stderr().write_all(&cat!(b"Error reading configuration file '", config, b"': ", e.0, b"\n"));
            std::process::exit(1);
        }
    };
    let mut log = loaded.log_state.clone();
    let mut logcfg = loaded.log.clone().expect("Log");
    // (as few messages as possible, on stderr)
    if forced_level.is_none() {
        logcfg.debug_level = LVL_CRIT;
        log.set_debug_level(LVL_CRIT);
    }
    logcfg.log_file = b"stderr".to_vec();
    logcfg.report_file = b"stderr".to_vec();
    logcfg.alert_file = b"stderr".to_vec();
    log.initialize(bin.as_bytes(), &logcfg);
    let g = loaded.global.as_ref().expect("General");
    let lmgr_cfg = loaded.lmgr.as_ref().expect("ListManager");
    let pols = loaded.policies.as_ref().expect("policies");
    let updt = loaded.updt.as_ref().expect("db_update_params");
    let fsscan = loaded.fsscan.as_ref().expect("FS_Scan");
    let fs = match FsInfo::init(&log, g) {
        Ok(f) => f,
        Err(rc) => std::process::exit(rc),
    };
    let sm_cfgs = loaded.smi.clone().unwrap_or_default();
    let rc = lamplighter_engine::status::smi_init_all(&log, &loaded.registry, &sm_cfgs);
    if rc != 0 {
        std::process::exit(rc);
    }
    let schema = Box::leak(Box::new(Schema::new(&loaded.registry, g.uid_gid_as_numbers, g.lustre_projid)));
    schema.fs_path = g.fs_path.clone();
    schema.root_id = fs.root_id;
    let rc = lamplighter_listmgr::init::init(lmgr_cfg, schema, &log, 0);
    if rc != 0 {
        logs::display(&log, LVL_CRIT, DIFF_TAG, format!("Error initializing list manager: {} ({rc})", lmgr_err2str(rc))
            .as_bytes());
        std::process::exit(rc);
    }
    logs::display(&log, LVL_VERB, DIFF_TAG, b"ListManager successfully initialized");
    if check_last_fs(lmgr_cfg, g, &fs, &log) != 0 {
        std::process::exit(1);
    }
    let schema: &'static Schema = schema;
    if mask == AttrMask::NULL {
        mask = match parse_diff_mask(b"all") {
            Ok(m) => m,
            Err(msg) => {
                logs::display(&log, LVL_CRIT, DIFF_TAG, &cat!(b"unexpected error parsing diff mask: ", msg));
                std::process::exit(1);
            }
        };
    }
    let mask = translate_all_status_mask(&loaded.registry, mask);
    // without writing the database, the entries the scan saw are tagged
    let mut tag = None;
    if apply != Apply::Db || dry_run {
        eprintln!("Preparing diff table...");
        let mut lmgr = match Lmgr::init_access(lmgr_cfg, &log) {
            Ok(l) => l,
            Err(_) => std::process::exit(1),
        };
        // SAFETY: getpid
        let name = format!("DIFF_{}", unsafe { libc::getpid() });
        let r = match &partial {
            Some(p) => {
                let mut f = Filter::default();
                let _ = f.add(&log, lamplighter_config::attrs::ATTR_INDEX_FULLPATH, Cmp::Like,
                    FValue::Str(Some(cat!(p.as_slice(), b"/*"))), 0);
                tags::create_tag(&mut lmgr, schema, &name, Some(&mut f), false, g.uid_gid_as_numbers)
            }
            None => tags::create_tag(&mut lmgr, schema, &name, None, false, g.uid_gid_as_numbers),
        };
        if let Err(rc) = r {
            std::process::exit(rc);
        }
        tag = Some(name);
    }
    let shared: &'static Shared = Box::leak(Box::new(Shared {
        log: log.clone(), lmgr_cfg, tag: tag.clone(),
        start_time: String::from_utf8_lossy(&strftime(start)).into_owned(),
        stats_interval: logcfg.stats_interval, scanner: OnceLock::new(), ep: OnceLock::new(),
    }));
    // the diff pipeline (its stages, not the configuration's)
    let mut epcfg = loaded.entryproc.clone().expect("EntryProcessor");
    epcfg.pipeline = lamplighter_config::scancfg::diff_pipeline();
    let epcfg: &'static _ = Box::leak(Box::new(epcfg));
    let mut ctx = Ctx::new(log.clone(), schema, pols, updt, epcfg, lmgr_cfg, g.fs_path.clone(), fs.root_id,
        g.uid_gid_as_numbers);
    ctx.sm_cfgs = sm_cfgs;
    ctx.fs = fs.clone();
    ctx.is_lustre = g.fs_type == b"lustre";
    ctx.lustre_projid = g.lustre_projid;
    ctx.last_access_only_atime = g.last_access_only_atime;
    ctx.diff = Some(std::sync::Arc::new(DiffArg { mask, apply, dry_run, db_tag: tag, pipeline: true,
        recov_from_backend: from_backend }));
    let ep: &'static EntryProcessor = Box::leak(Box::new(EntryProcessor::new(ctx)));
    let _ = shared.ep.set(ep);
    logs::display(&log, LVL_VERB, DIFF_TAG, b"EntryProcessor successfully initialized");
    eprintln!("Starting scan");
    // the header: the command, then which side is before and after
    let mut head = Vec::new();
    for (i, a) in args.iter().enumerate() {
        head.extend_from_slice(if i == 0 { b"# " } else { b" " });
        head.extend_from_slice(a);
    }
    let side_fs = match &partial {
        Some(p) => cat!(b"fs=", p.as_slice()),
        None => b"fs".to_vec(),
    };
    {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(&head);
        let _ = o.write_all(b"\n");
        if apply == Apply::Fs {
            let _ = o.write_all(&cat!(b"---", side_fs, b"\n+++db\n"));
        } else {
            let _ = o.write_all(&cat!(b"---db\n+++", side_fs, b"\n"));
        }
    }
    let mut scanner = Scanner::new(log.clone(), g, fsscan, lmgr_cfg, fs.fs_key, fs.dev_id, partial.clone(), false);
    scanner.reg = Some(&loaded.registry);
    scanner.fsname = fs.fsname.clone();
    scanner.cfg_path = config.clone();
    scanner.fs = fs.clone();
    scanner.is_lustre = g.fs_type == b"lustre";
    let scanner: &'static Scanner = Box::leak(Box::new(scanner));
    std::thread::scope(|s| {
        ep.start(s);
        logs::display(&log, LVL_VERB, DIFF_TAG, b"FS Scan module successfully initialized");
        logs::flush_all();
        let _ = shared.scanner.set(scanner);
        std::thread::spawn(move || shared.signal_thr());
        logs::display(&log, LVL_VERB, DIFF_TAG, b"Signal handler thread started successfully");
        std::thread::spawn(move || shared.stats_thr());
        scanner.run(ep, s);
        logs::display(&log, LVL_MAJOR, DIFF_TAG, b"FS Scan finished");
        ep.terminate(true);
        eprintln!("End of scan");
        logs::display(&log, LVL_MAJOR, DIFF_TAG, b"All tasks done! Exiting.");
        logs::flush_all();
        shared.clean_tag();
        let _ = std::io::stdout().flush();
        std::process::exit(0);
    });
}
