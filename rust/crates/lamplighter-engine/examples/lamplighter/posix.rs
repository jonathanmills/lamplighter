// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_daemon.c (main, and
// create_pid_file) (Copyright (C) CEA/DAM, CeCILL-C).

//! The daemon (see main.rs), POSIX or Lustre: the scan and the changelog
//! readers, one-shot (--once) or as a daemon, which runs until a signal
//! ends it; and the policies' trigger checks (--check-thresholds, stage
//! 6b). Policy runs that act are not translated yet (refused). What lives
//! as long as the daemon (the configuration, the schema, the entry
//! processor and the scanner) is 'static, for the daemon's detached
//! threads.

use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use lamplighter_config::cat;
use lamplighter_config::logs::{self, LVL_CRIT, LVL_MAJOR, LVL_VERB};
use lamplighter_config::reload::Current;
use lamplighter_engine::entryproc::EntryProcessor;
use lamplighter_engine::pipeline::Ctx;
use lamplighter_engine::scan::Scanner;
use lamplighter_listmgr::fsinfo::FsInfo;
use lamplighter_listmgr::lmgr::check_last_fs;
use lamplighter_listmgr::schema::Schema;
use lamplighter_tools::lmgr_err2str;

use lamplighter_engine::policy::{self, PolicyOpt, RunEnv, RunTarget};

use crate::daemon::{self, Daemon, MODULE_MASK_ENTRY_PROCESSOR, MODULE_MASK_FS_SCAN, MODULE_MASK_POLICY_RUN};

const MAIN_TAG: &str = "Main";

fn usage() -> ! {
    eprintln!("usage: lamplighter [--scan[=DIR] [--no-gc]] [--readlog[=MDT_INDEX]] [--check-thresholds[=POLICIES]] \
        [--target=TARGET] [--target-usage=PCT] [--once] [-d] [-p PIDFILE] [-L LOGFILE] [-l LEVEL] -f FILE");
    std::process::exit(2);
}

#[cfg(feature = "lustre")]
const TGT_HELP: &str = "Allowed values: 'all', 'user:<username>', 'group:<groupname>', 'file:<path>', \
    'class:<fileclass>', 'ost:<ost_idx>', 'pool:<poolname>', 'projid:<numeric_id>'.";
#[cfg(not(feature = "lustre"))]
const TGT_HELP: &str = "Allowed values: 'all', 'user:<username>', 'group:<groupname>', 'file:<path>', \
    'class:<fileclass>'.";

/// The error output of the command line's checks (stderr, as C prints it)
fn err(msg: &[u8]) {
    let _ = std::io::stderr().write_all(msg);
}

/// sscanf("%i%s") on an index: a number (C syntax: 0x.., 0..), nothing
/// after it, not negative
fn scan_index(s: &[u8]) -> Option<u32> {
    let c = std::ffi::CString::new(lamplighter_config::cstr(s)).ok()?;
    let mut v: libc::c_int = 0;
    let mut extra = [0 as libc::c_char; 4096];
    // SAFETY: a C string and outputs large enough (the argument is shorter)
    let n = unsafe { libc::sscanf(c.as_ptr(), c"%i%4095s".as_ptr(), &mut v, extra.as_mut_ptr()) };
    (n == 1 && v >= 0).then_some(v as u32)
}

/// policyopt_set_target
fn set_target(s: &[u8]) -> Result<RunTarget, i32> {
    use lamplighter_config::cvt::eq_nocase;
    if s.is_empty() {
        return Ok(RunTarget::None);
    }
    if eq_nocase(s, b"all") {
        return Ok(RunTarget::Fs);
    }
    let Some(colon) = s.iter().position(|&c| c == b':') else {
        err(&cat!(b"Invalid target '", s, b"'. ", TGT_HELP.as_bytes(), b"\n"));
        return Err(libc::EINVAL);
    };
    let (kind, next) = (&s[..colon], &s[colon + 1..]);
    if eq_nocase(kind, b"all") {
        err(b"No ':' expected after 'all' target.\n");
        Err(libc::EINVAL)
    } else if eq_nocase(kind, b"user") {
        Ok(RunTarget::User(next.to_vec()))
    } else if eq_nocase(kind, b"group") {
        Ok(RunTarget::Group(next.to_vec()))
    } else if eq_nocase(kind, b"file") {
        Ok(RunTarget::File(next.to_vec()))
    } else if eq_nocase(kind, b"class") {
        Ok(RunTarget::Class(next.to_vec()))
    } else if cfg!(feature = "lustre") && eq_nocase(kind, b"ost") {
        scan_index(next).map(RunTarget::Ost).ok_or_else(|| {
            err(b"Invalid ost target specification: index expected. E.g. --target=ost:42\n");
            libc::EINVAL
        })
    } else if cfg!(feature = "lustre") && eq_nocase(kind, b"projid") {
        scan_index(next).map(RunTarget::Projid).ok_or_else(|| {
            err(b"Invalid projid: numerical id expected. E.g. --target=projid:34\n");
            libc::EINVAL
        })
    } else if cfg!(feature = "lustre") && eq_nocase(kind, b"pool") {
        Ok(RunTarget::Pool(next.to_vec()))
    } else {
        err(&cat!(b"Invalid target type '", kind, b"'. ", TGT_HELP.as_bytes(), b"\n"));
        Err(libc::EINVAL)
    }
}

/// parse_target_usage: a float, and nothing but '%' after it
fn parse_target_usage(s: &[u8]) -> Result<f64, i32> {
    let c = std::ffi::CString::new(lamplighter_config::cstr(s)).map_err(|_| libc::EINVAL)?;
    let mut v: f64 = 0.0;
    let mut extra = [0 as libc::c_char; 4096];
    // SAFETY: a C string and outputs large enough
    let n = unsafe { libc::sscanf(c.as_ptr(), c"%lf%4095s".as_ptr(), &mut v, extra.as_mut_ptr()) };
    if n != 1 && n != 2 {
        err(&cat!(b"ERROR: invalid target-usage '", s, b"'. Float expected.\n"));
        return Err(libc::EINVAL);
    }
    // SAFETY: sscanf wrote a NUL-terminated string
    let extra = unsafe { std::ffi::CStr::from_ptr(extra.as_ptr()) }.to_bytes();
    if n == 2 && extra != b"%" {
        err(&cat!(b"ERROR: unexpected suffix '", extra, b"' in target-usage. Only '%' is allowed.\n"));
        return Err(libc::EINVAL);
    }
    Ok(v)
}

/// A policy run named on the command line (run_item_t)
struct RunItem {
    index: usize,
    opt: PolicyOpt,
}

/// parse_policy_single_arg
fn parse_policy_single_arg(opts: &mut PolicyOpt, arg: &[u8], name: &[u8], implicit: bool) -> Result<(), i32> {
    let Some(eq) = arg.iter().position(|&c| c == b'=') else {
        if !implicit {
            err(&cat!(b"Invalid '--run' argument: missing parameter name at '", arg, b"' (policy '", name, b"')\n"));
            return Err(libc::EINVAL);
        }
        // an implicit name: the policy's target
        opts.target = set_target(arg)?;
        return Ok(());
    };
    let (key, val) = (&arg[..eq], &arg[eq + 1..]);
    match key {
        b"target" => opts.target = set_target(val)?,
        b"target-usage" => opts.usage_pct = parse_target_usage(val)?,
        b"max-count" => {
            // 'KMG...' suffixes
            let v = lamplighter_config::cvt::str2size(val);
            if v == u64::MAX || v > u32::MAX as u64 {
                err(&cat!(b"ERROR: invalid value '", val, b"' for max-count: integer (32 bits) expected.\n"));
                return Err(libc::EINVAL);
            }
            opts.max_action_nbr = v as u32;
        }
        b"max-volume" | b"max-vol" => {
            let v = lamplighter_config::cvt::str2size(val);
            if v == u64::MAX {
                err(&cat!(b"ERROR: invalid value '", val, b"' for max-vol: <int>[KMGTPE] expected.\n"));
                return Err(libc::EINVAL);
            }
            opts.max_action_vol = v;
        }
        _ => {
            err(&cat!(b"ERROR: unexpected parameter name '", key, b"' in run arguments for policy '", name,
                b"'.\n\t'target', 'target-usage', 'max-count', or 'max-vol' expected.\n"));
            return Err(libc::EINVAL);
        }
    }
    Ok(())
}

/// add_policy_run
fn add_policy_run(runs: &mut Vec<RunItem>, pols: &lamplighter_config::policies::Policies, name: &[u8],
                  opt: &PolicyOpt, flags: &mut u32) -> Result<(), i32> {
    let Some(index) = pols.policy_list.iter().position(|p| lamplighter_config::cvt::eq_nocase(&p.name, name)) else {
        err(&cat!(b"ERROR: policy '", name, b"' is not declared in config file.\n"));
        return Err(libc::EINVAL);
    };
    if runs.iter().any(|r| r.index == index) {
        err(&cat!(b"ERROR: policy '", name, b"' is invoked multiple times in '--run' arguments\n"));
        return Err(libc::EINVAL);
    }
    // a targeted run makes every run one-shot
    if opt.target != RunTarget::None {
        *flags |= policy::RUNFLG_ONCE;
    }
    runs.push(RunItem { index, opt: opt.clone() });
    Ok(())
}

/// parse_policy_runs: 'policy(args),policy(args),...' (none or "all": every
/// policy, with the default options)
fn parse_policy_runs(pols: &lamplighter_config::policies::Policies, s: &[u8], default: &PolicyOpt,
                     flags: &mut u32) -> Result<Vec<RunItem>, i32> {
    let mut runs = Vec::new();
    if s.is_empty() || lamplighter_config::cvt::eq_nocase(s, b"all") {
        for index in 0..pols.policy_list.len() {
            runs.push(RunItem { index, opt: default.clone() });
        }
    } else {
        let mut cur = s;
        while !cur.is_empty() {
            // read_next_policy_run: up to the first '(' or ','
            let stop = cur.iter().position(|&c| c == b',' || c == b'(').unwrap_or(cur.len());
            let name = &cur[..stop];
            if stop == cur.len() || cur[stop] == b',' {
                add_policy_run(&mut runs, pols, name, default, flags)?;
                cur = if stop == cur.len() { &cur[stop..] } else { &cur[stop + 1..] };
                continue;
            }
            // extract_arg_list: up to the next ')', then ',' or the end
            let rest = &cur[stop..];
            let Some(end) = rest[1..].iter().position(|&c| c == b')').map(|e| e + 1) else {
                err(&cat!(b"Error in policy run specification: unmatched '(' in '", rest, b"'\n"));
                return Err(libc::EINVAL);
            };
            if end + 1 < rest.len() && rest[end + 1] != b',' {
                err(&cat!(b"Error in policy run specification: ',' or end of string expected after ')', but '",
                    &rest[end + 1..], b"' found\n"));
                return Err(libc::EINVAL);
            }
            let args = &rest[1..end];
            let mut opts = default.clone();
            // parse_policy_args: comma-separated (strtok: no empty one); the
            // first may name the target alone
            for (k, a) in args.split(|&c| c == b',').filter(|a| !a.is_empty()).enumerate() {
                parse_policy_single_arg(&mut opts, a, name, k == 0)?;
            }
            add_policy_run(&mut runs, pols, name, &opts, flags)?;
            cur = if end + 1 < rest.len() { &rest[end + 2..] } else { &rest[end + 1..] };
        }
    }
    // the general flags, for every run
    for r in runs.iter_mut() {
        r.opt.flags = *flags;
    }
    Ok(runs)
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
    // --run, --check-thresholds: the policies, the run flags, the target
    let mut run_policies = false;
    let mut flags: u32 = 0;
    let mut policy_string: Vec<u8> = Vec::new();
    let mut target_string: Option<Vec<u8>> = None;
    let mut usage_target = -1.0f64;
    let mut forced_level: Option<i32> = None;
    // a required argument: "--opt=value", or the next argument
    let value = |i: &mut usize, a: &[u8], long: &[u8]| -> Option<Vec<u8>> {
        if let Some(v) = a.strip_prefix(long).and_then(|r| r.strip_prefix(b"=")) {
            return Some(v.to_vec());
        }
        *i += 1;
        args.get(*i).cloned()
    };
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        let is = |long: &[u8]| a == long || (a.starts_with(long) && a.get(long.len()) == Some(&b'='));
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
        } else if a == b"--once" || a == b"-O" || a == b"--one-shot" {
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
        } else if a == b"-C" || is(b"--check-thresholds") || a == b"--check-watermarks" {
            let optarg: Option<Vec<u8>> = if a == b"--check-watermarks" {
                eprintln!("Warning: '--check-watermarks' is deprecated. Use '--check-thresholds' instead.");
                None
            } else {
                a.strip_prefix(b"--check-thresholds=").map(|v| v.to_vec())
            };
            run_policies = true;
            flags |= policy::RUNFLG_CHECK_ONLY;
            match optarg.filter(|o| !o.is_empty()) {
                // --run=foo,bar --check-thresholds=bah,boo: the same, or refused
                Some(o) if !policy_string.is_empty() => {
                    if !lamplighter_config::cvt::eq_nocase(&policy_string, &o) {
                        err(&cat!(b"Incompatible arguments for --run and --check-thresholds ('", policy_string,
                            b"' != '", o, b"').\nYou can specify:\n--check-thresholds=foo,bar\n--run=foo,bar \
                            --check-thresholds\n"));
                        std::process::exit(libc::EINVAL);
                    }
                    // (C's line had no final newline: the log's next line was
                    // glued to it; fixed)
                    err(&cat!(b"Duplicate arguments for --run and --check-thresholds\nAssuming --check-thresholds=",
                        policy_string, b"\n"));
                }
                Some(o) => policy_string = o,
                None => {}
            }
        } else if is(b"--run") {
            let optarg = a.strip_prefix(b"--run=").map(|v| v.to_vec()).filter(|o| !o.is_empty());
            // no conflict with --check-thresholds
            if flags & policy::RUNFLG_CHECK_ONLY != 0 {
                if let Some(o) = &optarg {
                    err(&cat!(b"ERROR: --run is redundant with --check-thresholds\nDid you mean: --check-thresholds=",
                        o, b" ?\n"));
                } else if !policy_string.is_empty() {
                    err(&cat!(b"ERROR: --run is redundant with --check-thresholds\nDid you just mean: \
                        --check-thresholds=", policy_string, b" ?\n"));
                } else {
                    err(b"ERROR: --run is redundant with --check-thresholds\nDid you just mean: --check-thresholds \
                        ?\n");
                }
                std::process::exit(libc::EINVAL);
            } else if !policy_string.is_empty() {
                // '--run' and '--run=policy1...' together are refused;
                // '--run=policy1 --run=policy2' add up
                let Some(o) = optarg else {
                    err(b"ERROR: multiple inconsistent '--run' parameters on command line.\n");
                    std::process::exit(libc::EINVAL);
                };
                policy_string.push(b',');
                policy_string.extend_from_slice(&o);
            } else if let Some(o) = optarg {
                // a previous '--run' without policies?
                if run_policies {
                    err(b"ERROR: multiple inconsistent '--run' or '--check-thresholds' parameters on command \
                        line.\n");
                    std::process::exit(libc::EINVAL);
                }
                policy_string = o;
            }
            run_policies = true;
        } else if a == b"-t" || is(b"--target") {
            let Some(v) = value(&mut i, a, b"--target") else { usage() };
            if let Some(t) = &target_string {
                err(&cat!(b"ERROR: multiple target definition on command line: '", t, b"' and '", v, b"'.\n"));
                std::process::exit(libc::EINVAL);
            }
            target_string = Some(v);
        } else if is(b"--target-usage") {
            let Some(v) = value(&mut i, a, b"--target-usage") else { usage() };
            if usage_target != -1.0 {
                err(b"ERROR: multiple target-usage specified on command line.\n");
                std::process::exit(libc::EINVAL);
            }
            usage_target = match parse_target_usage(&v) {
                Ok(u) => u,
                Err(rc) => std::process::exit(rc),
            };
        } else if a == b"-s" || a == b"--sync" {
            err(b"ERROR: --sync option is deprecated. Instead, use --run=<policy_name> --force-all\n");
            std::process::exit(libc::EINVAL);
        } else if a == b"--no-limit" {
            flags |= policy::RUNFLG_NO_LIMIT;
        } else if a == b"--dry-run" {
            flags |= policy::RUNFLG_DRY_RUN;
        } else if a == b"-I" || a == b"--ignore-conditions" {
            flags |= policy::RUNFLG_IGNORE_POL;
        } else if a == b"-F" || a == b"--force" {
            flags |= policy::RUNFLG_FORCE_RUN;
        } else if a == b"--force-all" || a == b"--forceall" {
            once = true;
            flags |= policy::RUNFLG_NO_LIMIT | policy::RUNFLG_IGNORE_POL | policy::RUNFLG_FORCE_RUN;
        } else if a == b"-l" || is(b"--log-level") {
            let Some(v) = value(&mut i, a, b"--log-level") else { usage() };
            let level = lamplighter_config::modules::str2debuglevel(&v);
            if level == -1 {
                err(&cat!(b"Unsupported log level '", v, b"'. CRIT, MAJOR, EVENT, VERB, DEBUG or FULL expected.\n"));
                std::process::exit(libc::EINVAL);
            }
            forced_level = Some(level);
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
    let (Some(config), true) = (config, scan || readlog || run_policies) else { usage() };
    if once {
        flags |= policy::RUNFLG_ONCE;
    }
    let boot_time = lamplighter_engine::now();

    // the modules the actions load (action2parsing_mask), in load::MODULES'
    // order
    let mut wanted: Vec<&'static str> = vec!["global", "log", "updt", "lmgr"];
    if scan || readlog {
        wanted.push("entryproc");
    }
    if scan {
        wanted.push("fsscan");
    }
    if readlog {
        wanted.push("chglog");
    }
    wanted.extend(["policies", "smi"]);
    if run_policies {
        wanted.push("runcfg");
    }
    let wanted: &'static [&'static str] = Box::leak(wanted.into_boxed_slice());
    let opts = lamplighter_config::load::LoadOptions { forced_level, ..Default::default() };
    let loaded: &'static _ = match lamplighter_config::load::load_with(&config, wanted, &opts) {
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
    let pols = loaded.policies.as_ref().expect("policies");
    // the policy runs: the target (the default of the runs), then --run's
    // or --check-thresholds' list
    let runs = if run_policies {
        let target = match set_target(target_string.as_deref().unwrap_or(b"")) {
            Ok(t) => t,
            Err(rc) => std::process::exit(rc),
        };
        let default = PolicyOpt { flags: 0, target, usage_pct: usage_target, ..Default::default() };
        match parse_policy_runs(pols, &policy_string, &default, &mut flags) {
            Ok(r) => r,
            Err(rc) => std::process::exit(rc),
        }
    } else {
        if target_string.is_some() {
            err(b"Warning: --target option has no effect without --run or --check-thresholds.\n");
        }
        Vec::new()
    };
    let once = once || flags & policy::RUNFLG_ONCE != 0;
    // not translated yet: the actions that copy or delete data and the
    // status managers that drive them (6e, 6f), the runs on deleted
    // entries (6f), the test module's scheduler, and the checks of
    // outstanding actions (lhsm's and backup's, 6e)
    let acting = flags & (policy::RUNFLG_CHECK_ONLY | policy::RUNFLG_DRY_RUN) == 0;
    let runcfgs = loaded.runcfg.clone().unwrap_or_default();
    for r in &runs {
        let (descr, c) = (&pols.policy_list[r.index], &runcfgs[r.index]);
        if acting {
            if let Some(si) = descr.status_mgr {
                let name = loaded.registry.instances[si as usize].sm.name;
                let implements = descr.implements.as_deref().unwrap_or(b"");
                if !lamplighter_engine::actions::sm_translated(name, implements) {
                    eprintln!("lamplighter (Rust, test-only): the '{}' actions of the '{name}' status manager are \
                        not translated yet (stage 6e or 6f)", String::from_utf8_lossy(implements));
                    std::process::exit(95);
                }
            }
            let mut actions = vec![&c.action];
            actions.extend(descr.rules.iter().map(|r| &r.action));
            for a in actions {
                if let lamplighter_config::policies::Action::Function(f) = a {
                    if !lamplighter_engine::actions::action_translated(f) {
                        eprintln!("lamplighter (Rust, test-only): the action '{}' is not translated yet (stage 6e \
                            or 6f)", String::from_utf8_lossy(f));
                        std::process::exit(95);
                    }
                }
            }
        }
        if flags & policy::RUNFLG_CHECK_ONLY == 0 && descr.manage_deleted {
            eprintln!("lamplighter (Rust, test-only): the runs of policies on deleted entries are not translated yet \
                (stage 6f)");
            std::process::exit(95);
        }
        // a run sorted by last_mdchange: C's run cannot read that value, so
        // it skipped every entry (incomplete metadata) and never acted.
        // Refused, so that such a policy does not start acting after the
        // switch to Rust (the maintainer's decision, 2026-12-08)
        if flags & policy::RUNFLG_CHECK_ONLY == 0 && c.lru_sort_attr == lamplighter_config::attrs::ATTR_INDEX_LAST_MDCHANGE {
            err(&cat!(b"ERROR: policy '", descr.name, b"' is sorted by last_mdchange (lru_sort_attr): policy runs do \
                not support this attribute (Robinhood's C engine accepted it, but its runs never acted on any \
                entry). Use last_access, last_mod, creation or size.\n"));
            std::process::exit(libc::EINVAL);
        }
        if c.schedulers.iter().any(|(_, s)| matches!(s, lamplighter_config::runcfg::SchedConfig::Sleeper { .. })) {
            eprintln!("lamplighter (Rust, test-only): the test module's scheduler (test.sleeper) is not translated");
            std::process::exit(95);
        }
        if descr.status_current.is_some() && (c.check_action_status_on_startup
            || (!once && c.check_action_status_delay != 0)) {
            eprintln!("lamplighter (Rust, test-only): the checks of outstanding actions (check_actions_on_startup, \
                check_actions_interval) are not translated yet (stage 6e)");
            std::process::exit(95);
        }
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
    let ep = loaded.entryproc.as_ref();
    let fsscan = loaded.fsscan.as_ref();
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
            entryproc: ep.cloned(), fsscan: fsscan.cloned(), policies: pols.clone(),
            smi: loaded.smi.clone().unwrap_or_default(), registry: loaded.registry.clone(),
            forced_level: forced_level.is_some(), forced_log_file, chglog: None, chglog_file: None,
            runcfg: run_policies.then(|| runcfgs.iter().map(|c| std::sync::Arc::new(Mutex::new(c.clone()))).collect()),
        }),
        wanted,
        policy_runs: Default::default(),
        policy_run_mask: Default::default(),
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
    // EntryProcessor_Init (its workers connect to the database), for a
    // scan or the changelogs
    let entryproc: Option<&'static EntryProcessor> = ep.map(|ep| {
        let mut ctx = Ctx::new(log.clone(), schema, pols, updt, ep, lmgr_cfg, g.fs_path.clone(), fs.root_id,
            g.uid_gid_as_numbers);
        ctx.sm_cfgs = loaded.smi.clone().unwrap_or_default();
        ctx.fs = fs.clone();
        ctx.is_lustre = g.fs_type == b"lustre";
        ctx.lustre_projid = g.lustre_projid;
        ctx.last_access_only_atime = g.last_access_only_atime;
        let e: &'static EntryProcessor = Box::leak(Box::new(EntryProcessor::new(ctx)));
        let _ = d.entryproc.set(e);
        e
    });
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
    if entryproc.is_some() {
        logs::display(&log, LVL_VERB, MAIN_TAG, b"EntryProcessor successfully initialized");
    }
    // only for Lustre filesystems
    let mut readlog = readlog;
    if readlog && g.fs_type != b"lustre" {
        logs::display(&log, LVL_MAJOR, MAIN_TAG, b"Disabling ChangeLogs for this non-lustre filesystem");
        readlog = false;
    }
    // in one-shot mode, the scan, then the changelogs
    std::thread::scope(|s| {
        if let Some(e) = entryproc {
            e.start(s);
        }
        let mask = |m: i32| if once {
            d.running_mask.store(m, Ordering::SeqCst);
        } else {
            d.running_mask.fetch_or(m, Ordering::SeqCst);
        };
        if daemon::terminate_sig() == 0 && scan {
            let entryproc = entryproc.expect("EntryProcessor");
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
            let entryproc = entryproc.expect("EntryProcessor");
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
        if once && (scan || readlog) {
            // the pipeline must be flushed
            if let Some(e) = entryproc {
                e.terminate(true);
            }
            // acknowledge the last changelog records
            #[cfg(feature = "changelogs")]
            if readlog {
                d.cl_reader_done();
            }
            d.running_mask.store(0, Ordering::SeqCst);
        }
        // the policy runs (in one-shot mode, policy after policy)
        if daemon::terminate_sig() == 0 && run_policies {
            let env: &'static RunEnv = Box::leak(Box::new(RunEnv {
                log: log.clone(), g, lmgr_cfg, schema, fs: Mutex::new(fs.clone()), pols, updt,
                sm_cfgs: loaded.smi.clone().unwrap_or_default(), cfg_path: config.clone(),
            }));
            let shared = d.cur.lock().unwrap_or_else(|e| e.into_inner()).runcfg.clone().unwrap_or_default();
            let mut started = Vec::new();
            for (k, r) in runs.iter().enumerate() {
                let descr: &'static _ = &pols.policy_list[r.index];
                let name = String::from_utf8_lossy(&descr.name).into_owned();
                let p = match policy::module_start(env, descr, shared[r.index].clone(), &r.opt) {
                    Err(libc::ENOENT) => {
                        logs::display(&log, LVL_CRIT, MAIN_TAG, format!("Policy {name} is disabled.").as_bytes());
                        continue;
                    }
                    Err(rc) => {
                        eprintln!("Error {rc} initializing Migration module");
                        std::process::exit(rc);
                    }
                    Ok(p) => p,
                };
                logs::display(&log, LVL_VERB, MAIN_TAG, format!("Policy {name} successfully initialized").as_bytes());
                logs::flush_all();
                started.push((k, p.clone()));
                if once {
                    d.running_mask.store(MODULE_MASK_POLICY_RUN, Ordering::SeqCst);
                    d.set_policy_runs(&started);
                    d.policy_run_mask.store(1 << k, Ordering::SeqCst);
                    let rc = p.wait();
                    d.policy_run_mask.store(0, Ordering::SeqCst);
                    d.running_mask.store(0, Ordering::SeqCst);
                    logs::display(&log, LVL_MAJOR, MAIN_TAG, format!("{name}: policy run terminated (rc = {rc}).")
                        .as_bytes());
                } else {
                    d.policy_run_mask.fetch_or(1 << k, Ordering::SeqCst);
                }
            }
            d.set_policy_runs(&started);
            if !once && d.policy_run_mask.load(Ordering::SeqCst) != 0 {
                d.running_mask.fetch_or(MODULE_MASK_POLICY_RUN, Ordering::SeqCst);
            }
        }
        if once {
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
