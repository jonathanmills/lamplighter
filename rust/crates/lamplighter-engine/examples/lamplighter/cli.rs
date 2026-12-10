// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_daemon.c (option_tab[],
// rh_read_parameters) and src/robinhood/cmd_helpers.c (parse_diff_mask)
// (Copyright (C) CEA/DAM, CeCILL-C).

//! The daemon's command line, parsed by glibc's getopt_long with C's own
//! option table: abbreviations, bundled short options, argument
//! permutation and getopt's messages are C's.

use std::ffi::{CStr, CString};
use std::io::Write;

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_engine::policy;

/// action_mask
pub const ACTION_MASK_SCAN: u32 = 0x1;
pub const ACTION_MASK_HANDLE_EVENTS: u32 = 0x2;
pub const ACTION_MASK_RUN_POLICIES: u32 = 0x4;

// the long-only options' values (rbh_daemon.c's enum)
const PARTIAL_SCAN: i32 = 260;
const SHOW_DIFF: i32 = 261;
const TEST_SYNTAX: i32 = 262;
const RUN_POLICIES: i32 = 263;
const DRY_RUN: i32 = 264;
const NO_LIMIT: i32 = 265;
const NO_GC: i32 = 266;
const ALTER_DB: i32 = 267;
const FORCE_ALL: i32 = 268;
const TGT_USAGE: i32 = 269;
const DEPRECATED_WM: i32 = 270;
const FORCE_OST_PURGE: i32 = 271;
const FORCE_FS_PURGE: i32 = 272;
const FORCE_CLASS_PURGE: i32 = 273;
const FORCE_OST_MIGR: i32 = 274;
const FORCE_USER_MIGR: i32 = 275;
const FORCE_GROUP_MIGR: i32 = 276;
const FORCE_CLASS_MIGR: i32 = 277;
const MIGR_ONE_FILE: i32 = 278;

// getopt's state (glibc's globals, which the libc crate does not declare)
extern "C" {
    #[link_name = "optarg"]
    static mut OPTARG: *mut libc::c_char;
    #[link_name = "optind"]
    static mut OPTIND: libc::c_int;
}

const NO_ARG: i32 = 0;
const REQ_ARG: i32 = 1;
const OPT_ARG: i32 = 2;

/// option_tab[]
fn option_tab() -> Vec<(&'static str, i32, i32)> {
    let c = |ch: char| ch as i32;
    let mut t = vec![("scan", OPT_ARG, c('S')), ("diff", REQ_ARG, SHOW_DIFF)];
    if cfg!(feature = "changelogs") {
        // (HAVE_DNE: every changelog build)
        t.extend([("readlog", OPT_ARG, c('r')), ("read-log", OPT_ARG, c('r'))]);
    }
    t.extend([
        ("run", OPT_ARG, RUN_POLICIES), ("check-thresholds", OPT_ARG, c('C')),
        ("target", REQ_ARG, c('t')), ("target-usage", REQ_ARG, TGT_USAGE),
        ("ignore-conditions", NO_ARG, c('I')), ("force", NO_ARG, c('F')),
        ("dry-run", NO_ARG, DRY_RUN), ("one-shot", NO_ARG, c('O')), ("once", NO_ARG, c('O')),
        ("detach", NO_ARG, c('d')), ("no-limit", NO_ARG, NO_LIMIT), ("no-gc", NO_ARG, NO_GC),
        ("alter-db", NO_ARG, ALTER_DB), ("alterdb", NO_ARG, ALTER_DB),
        ("force-all", NO_ARG, FORCE_ALL), ("forceall", NO_ARG, FORCE_ALL),
        ("config-file", REQ_ARG, c('f')), ("template", OPT_ARG, c('T')), ("defaults", NO_ARG, c('D')),
        ("test-syntax", NO_ARG, TEST_SYNTAX),
        ("log-file", REQ_ARG, c('L')), ("log-level", REQ_ARG, c('l')),
        ("help", NO_ARG, c('h')), ("version", NO_ARG, c('V')), ("pid-file", REQ_ARG, c('p')),
        ("partial-scan", REQ_ARG, PARTIAL_SCAN),
        ("purge", NO_ARG, c('P')), ("release", NO_ARG, c('P')), ("check-watermarks", NO_ARG, DEPRECATED_WM),
        ("migrate", NO_ARG, c('M')), ("archive", NO_ARG, c('M')), ("sync", NO_ARG, c('s')),
        ("hsm-remove", NO_ARG, c('R')), ("hsm-rm", NO_ARG, c('R')), ("rmdir", NO_ARG, c('R')),
        ("purge-ost", REQ_ARG, FORCE_OST_PURGE), ("release-ost", REQ_ARG, FORCE_OST_PURGE),
        ("purge-fs", REQ_ARG, FORCE_FS_PURGE), ("release-fs", REQ_ARG, FORCE_FS_PURGE),
        ("purge-class", REQ_ARG, FORCE_CLASS_PURGE), ("release-class", REQ_ARG, FORCE_CLASS_PURGE),
        ("migrate-ost", REQ_ARG, FORCE_OST_MIGR), ("archive-ost", REQ_ARG, FORCE_OST_MIGR),
        ("migrate-user", REQ_ARG, FORCE_USER_MIGR), ("archive-user", REQ_ARG, FORCE_USER_MIGR),
        ("migrate-group", REQ_ARG, FORCE_GROUP_MIGR), ("archive-group", REQ_ARG, FORCE_GROUP_MIGR),
        ("migrate-class", REQ_ARG, FORCE_CLASS_MIGR), ("archive-class", REQ_ARG, FORCE_CLASS_MIGR),
        ("migrate-file", REQ_ARG, MIGR_ONE_FILE), ("archive-file", REQ_ARG, MIGR_ONE_FILE),
    ]);
    t
}

/// SHORT_OPT_STRING SHORT_OPT_DEPRECATED
const SHORT_OPTS: &[u8] = b"SrCt:IOdf:T:DL:l:hVp:FPMRi\0";

/// struct rbh_options
#[derive(Default)]
pub struct Opts {
    pub action_mask: u32,
    pub flags: u32,
    pub detach: bool,
    pub config_file: Vec<u8>,
    pub template_file: Vec<u8>,
    pub write_template: bool,
    pub write_defaults: bool,
    pub pid_file: Option<Vec<u8>>,
    pub test_syntax: bool,
    pub partial_scan: Option<Vec<u8>>,
    pub policy_string: Vec<u8>,
    pub target_string: Vec<u8>,
    /// TGT_NOT_SET: -1
    pub usage_target: f64,
    pub mdtidx: i32,
    pub alter_db: bool,
    pub diff_mask: AttrMask,
    pub forced_log: Option<Vec<u8>>,
    pub forced_level: Option<i32>,
}

fn err(msg: &[u8]) {
    let _ = std::io::stderr().write_all(msg);
}

/// diffattrs[]: (name, mask, negate)
fn diffattrs() -> Vec<(&'static str, AttrMask, bool)> {
    let m = |i: u32| 1u32 << i;
    let posix = lamplighter_listmgr::schema::POSIX_ATTR_MASK;
    let path = m(ATTR_INDEX_FULLPATH) | m(ATTR_INDEX_PARENT_ID) | m(ATTR_INDEX_NAME);
    let stripe = m(ATTR_INDEX_STRIPE_INFO) | m(ATTR_INDEX_STRIPE_ITEMS);
    let mut all = AttrMask::std(path | posix | m(ATTR_INDEX_LINK) | m(ATTR_INDEX_CREATION_TIME)
        | if cfg!(feature = "lustre") { stripe } else { 0 });
    // (status bit 0 and info bit 0 stand for all statuses and all policies' info)
    all.status = 1;
    all.sm_info = 1;
    let mut status = AttrMask::NULL;
    status.status = 1;
    let mut v = vec![("path", AttrMask::std(path), false), ("posix", AttrMask::std(posix | m(ATTR_INDEX_LINK)), false)];
    if cfg!(feature = "lustre") {
        v.push(("stripe", AttrMask::std(stripe), false));
    }
    v.extend([("all", all, false), ("status", status, false),
        ("notimes", AttrMask::std(m(ATTR_INDEX_LAST_MOD) | m(ATTR_INDEX_LAST_ACCESS) | m(ATTR_INDEX_CREATION_TIME)), true),
        ("noatime", AttrMask::std(m(ATTR_INDEX_LAST_ACCESS)), true)]);
    v
}

/// parse_diff_mask
pub fn parse_diff_mask(arg: &[u8]) -> Result<AttrMask, Vec<u8>> {
    let (mut pos, mut neg) = (AttrMask::NULL, AttrMask::NULL);
    let table = diffattrs();
    let arg = &arg[..arg.len().min(4095)];
    for curr in arg.split(|&c| c == b',').filter(|s| !s.is_empty()) {
        let mut found = false;
        for (name, mask, negate) in &table {
            if lamplighter_config::cvt::eq_nocase(name.as_bytes(), curr) {
                found = true;
                if *negate { neg = neg.or(mask) } else { pos = pos.or(mask) }
            }
        }
        if !found {
            return Err(cat!(b"invalid diff attr '", curr, b"'"));
        }
    }
    Ok(AttrMask { std: pos.std & !neg.std, status: pos.status & !neg.status, sm_info: pos.sm_info & !neg.sm_info })
}

/// rh_read_parameters. Err(-1): --help or --version (a normal exit),
/// Err(rc): an error, already reported.
pub fn parse(args: &[Vec<u8>], bin: &str, parse_target_usage: impl Fn(&[u8]) -> Result<f64, i32>)
    -> Result<Opts, i32> {
    let mut o = Opts { usage_target: -1.0, mdtidx: -1, ..Default::default() };
    // argv for getopt_long (which permutes it), and the option table
    let cargs: Vec<CString> = args.iter().map(|a| CString::new(lamplighter_config::cstr(a)).expect("no NUL"))
        .collect();
    let mut argv: Vec<*mut libc::c_char> = cargs.iter().map(|a| a.as_ptr() as *mut libc::c_char).collect();
    argv.push(std::ptr::null_mut());
    let tab = option_tab();
    let names: Vec<CString> = tab.iter().map(|(n, _, _)| CString::new(*n).expect("no NUL")).collect();
    let mut longopts: Vec<libc::option> = tab.iter().zip(&names).map(|((_, has_arg, val), n)| libc::option {
        name: n.as_ptr(), has_arg: *has_arg, flag: std::ptr::null_mut(), val: *val }).collect();
    longopts.push(libc::option { name: std::ptr::null(), has_arg: 0, flag: std::ptr::null_mut(), val: 0 });
    let argc = args.len() as libc::c_int;
    let mut index: libc::c_int = 0;
    let deprecated = |name: &str, hint: &str| -> i32 {
        err(format!("ERROR: option --{name} is deprecated.\nInstead, use: {hint}\n").as_bytes());
        libc::EINVAL
    };
    loop {
        // SAFETY: argv is NUL-terminated and outlives the loop; the option
        // table ends with a zeroed entry.
        let c = unsafe {
            libc::getopt_long(argc, argv.as_mut_ptr(), SHORT_OPTS.as_ptr() as *const libc::c_char,
                longopts.as_ptr(), &mut index)
        };
        if c == -1 {
            break;
        }
        // SAFETY: getopt's optarg, valid until the next call
        let optarg: Option<Vec<u8>> = unsafe {
            let p = OPTARG;
            (!p.is_null()).then(|| CStr::from_ptr(p).to_bytes().to_vec())
        };
        let lname = || tab[index as usize].0;
        match c {
            PARTIAL_SCAN | 0x53 /* S */ => {
                if c == PARTIAL_SCAN {
                    err(b"Warning: --partial-scan is deprecated. Use '--scan=<dir>' instead.\n");
                }
                o.action_mask |= ACTION_MASK_SCAN;
                if let Some(mut p) = optarg {
                    o.flags |= policy::RUNFLG_ONCE;
                    p.truncate(4095);
                    // (the final slash, if any)
                    if p.len() > 1 && p.last() == Some(&b'/') {
                        p.pop();
                    }
                    o.partial_scan = Some(p);
                }
            }
            SHOW_DIFF => match parse_diff_mask(&optarg.unwrap_or_default()) {
                Ok(m) => o.diff_mask = m,
                Err(msg) => {
                    err(&cat!(b"Invalid argument for --diff: ", msg, b"\n"));
                    return Err(libc::EINVAL);
                }
            },
            DEPRECATED_WM | 0x43 /* C */ => {
                let optarg = if c == DEPRECATED_WM {
                    err(b"Warning: '--check-watermarks' is deprecated. Use '--check-thresholds' instead.\n");
                    None
                } else {
                    optarg
                };
                o.action_mask |= ACTION_MASK_RUN_POLICIES;
                o.flags |= policy::RUNFLG_CHECK_ONLY;
                match optarg.filter(|a| !a.is_empty()) {
                    Some(a) if !o.policy_string.is_empty() => {
                        if !lamplighter_config::cvt::eq_nocase(&o.policy_string, &a) {
                            err(&cat!(b"Incompatible arguments for --run and --check-thresholds ('", o.policy_string,
                                b"' != '", a, b"').\nYou can specify:\n--check-thresholds=foo,bar\n--run=foo,bar --check-thresholds\n"));
                            return Err(libc::EINVAL);
                        }
                        // (C's line had no final newline: the log's next line
                        // was glued to it; fixed)
                        err(&cat!(b"Duplicate arguments for --run and --check-thresholds\nAssuming --check-thresholds=",
                            o.policy_string, b"\n"));
                    }
                    Some(a) => o.policy_string = a,
                    None => {}
                }
            }
            0x72 /* r */ => {
                if !cfg!(feature = "changelogs") {
                    err(b"-r | --read-log option is only supported in Lustre v2.x versions.\n");
                    return Err(libc::ENOTSUP);
                }
                o.action_mask |= ACTION_MASK_HANDLE_EVENTS;
                if let Some(a) = optarg {
                    // str2int: a non-negative decimal number
                    o.mdtidx = std::str::from_utf8(&a).ok().filter(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()))
                        .and_then(|v| v.parse().ok()).unwrap_or(-1);
                    if o.mdtidx == -1 {
                        err(b"Invalid argument to --read-log: expected numerical value for <mdt_index>.\n");
                        return Err(libc::EINVAL);
                    }
                }
            }
            RUN_POLICIES => {
                let optarg = optarg.filter(|a| !a.is_empty());
                if o.flags & policy::RUNFLG_CHECK_ONLY != 0 {
                    if let Some(a) = &optarg {
                        err(&cat!(b"ERROR: --run is redundant with --check-thresholds\nDid you mean: --check-thresholds=",
                            a, b" ?\n"));
                    } else if !o.policy_string.is_empty() {
                        err(&cat!(b"ERROR: --run is redundant with --check-thresholds\nDid you just mean: --check-thresholds=",
                            o.policy_string, b" ?\n"));
                    } else {
                        err(b"ERROR: --run is redundant with --check-thresholds\nDid you just mean: --check-thresholds ?\n");
                    }
                    return Err(libc::EINVAL);
                } else if !o.policy_string.is_empty() {
                    let Some(a) = optarg else {
                        err(b"ERROR: multiple inconsistent '--run' parameters on command line.\n");
                        return Err(libc::EINVAL);
                    };
                    o.policy_string.push(b',');
                    o.policy_string.extend_from_slice(&a);
                } else if let Some(a) = optarg {
                    if o.action_mask & ACTION_MASK_RUN_POLICIES != 0 {
                        err(b"ERROR: multiple inconsistent '--run' or '--check-thresholds' parameters on command line.\n");
                        return Err(libc::EINVAL);
                    }
                    o.policy_string = a;
                }
                o.action_mask |= ACTION_MASK_RUN_POLICIES;
            }
            0x74 /* t */ => {
                let a = optarg.unwrap_or_default();
                if !o.target_string.is_empty() {
                    err(&cat!(b"ERROR: multiple target definition on command line: '", o.target_string, b"' and '",
                        a, b"'.\n"));
                    return Err(libc::EINVAL);
                }
                o.target_string = a;
            }
            TGT_USAGE => {
                if o.usage_target != -1.0 {
                    err(b"ERROR: multiple target-usage specified on command line.\n");
                    return Err(libc::EINVAL);
                }
                o.usage_target = parse_target_usage(&optarg.unwrap_or_default())?;
            }
            0x73 /* s */ => {
                err(b"ERROR: --sync option is deprecated. Instead, use --run=<policy_name> --force-all\n");
                return Err(libc::EINVAL);
            }
            0x4f /* O */ => o.flags |= policy::RUNFLG_ONCE,
            NO_LIMIT => o.flags |= policy::RUNFLG_NO_LIMIT,
            NO_GC => o.flags |= policy::RUNFLG_NO_GC,
            DRY_RUN => o.flags |= policy::RUNFLG_DRY_RUN,
            0x49 /* I */ => o.flags |= policy::RUNFLG_IGNORE_POL,
            0x46 /* F */ => o.flags |= policy::RUNFLG_FORCE_RUN,
            FORCE_ALL => o.flags |= policy::RUNFLG_ONCE | policy::RUNFLG_NO_LIMIT | policy::RUNFLG_IGNORE_POL
                | policy::RUNFLG_FORCE_RUN,
            0x64 /* d */ => o.detach = true,
            ALTER_DB => o.alter_db = true,
            0x66 /* f */ => {
                let mut f = optarg.unwrap_or_default();
                f.truncate(1023);
                o.config_file = f;
            }
            0x54 /* T */ => {
                if let Some(mut f) = optarg {
                    f.truncate(1023);
                    o.template_file = f;
                }
                o.write_template = true;
            }
            TEST_SYNTAX => o.test_syntax = true,
            0x44 /* D */ => o.write_defaults = true,
            0x4c /* L */ => o.forced_log = optarg,
            0x6c /* l */ => {
                let a = optarg.unwrap_or_default();
                let level = lamplighter_config::modules::str2debuglevel(&a);
                if level == -1 {
                    err(&cat!(b"Unsupported log level '", a, b"'. CRIT, MAJOR, EVENT, VERB, DEBUG or FULL expected.\n"));
                    return Err(libc::EINVAL);
                }
                o.forced_level = Some(level);
            }
            0x70 /* p */ => {
                let mut f = optarg.unwrap_or_default();
                f.truncate(1023);
                o.pid_file = Some(f);
            }
            0x68 /* h */ => {
                let _ = std::io::stdout().write_all(crate::help::help(bin).as_bytes());
                return Err(-1);
            }
            0x56 /* V */ => {
                let _ = std::io::stdout().write_all(crate::help::version().as_bytes());
                return Err(-1);
            }
            0x50 | 0x52 | 0x4d /* P R M */ => {
                err(format!("ERROR: option -{} is deprecated. Instead, use: --run=<policyname>\n", c as u8 as char)
                    .as_bytes());
                return Err(libc::EINVAL);
            }
            0x69 /* i */ => {
                err(b"ERROR: option '-i' is deprecated: use '-I' instead.\n");
                return Err(libc::EINVAL);
            }
            FORCE_OST_PURGE => return Err(deprecated(lname(), "--run=<policyname> --target=ost:<idx> --target-usage=<pct>")),
            FORCE_FS_PURGE => return Err(deprecated(lname(), "--run=<policyname> --target=all --target-usage=<pct>")),
            FORCE_CLASS_PURGE | FORCE_CLASS_MIGR => return Err(deprecated(lname(), "--run=<policyname> --target=class:<name>")),
            FORCE_OST_MIGR => return Err(deprecated(lname(), "--run=<policyname> --target=ost:<name>")),
            FORCE_USER_MIGR => return Err(deprecated(lname(), "--run=<policyname> --target=user:<name>")),
            FORCE_GROUP_MIGR => return Err(deprecated(lname(), "--run=<policyname> --target=group:<name>")),
            MIGR_ONE_FILE => return Err(deprecated(lname(), "--run=<policyname> --target=file:<path>")),
            _ => {
                err(format!("Run '{bin} --help' for more details.\n").as_bytes());
                return Err(libc::EINVAL);
            }
        }
    }
    // SAFETY: getopt's optind
    let optind = unsafe { OPTIND } as usize;
    if optind != args.len() {
        // (argv as getopt permuted it)
        // SAFETY: a pointer of argv, which outlives this use
        let extra = unsafe { CStr::from_ptr(argv[optind]) }.to_bytes().to_vec();
        err(&cat!(b"Error: unexpected argument on command line: ", extra, b"\n"));
        return Err(libc::EINVAL);
    }
    if o.diff_mask != AttrMask::NULL && o.action_mask != ACTION_MASK_SCAN && o.action_mask != ACTION_MASK_HANDLE_EVENTS {
        err(b"Error: --diff option only applies to --scan and --readlog actions\n");
        return Err(libc::EINVAL);
    }
    Ok(o)
}
