// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_undelete.c,
// src/robinhood/rbh_rebind.c and src/robinhood/cmd_helpers.c
// (load_single_smi, load_smi) (Copyright (C) CEA/DAM, CeCILL-C).

//! What lamplighter-undelete and lamplighter-rebind share: the command
//! line's parser (glibc's getopt_long, as C), the start-up (configuration,
//! logs on stderr, filesystem, status managers) and the choice of the
//! status manager that undeletes.

use std::ffi::{CStr, CString};
use std::io::Write;

use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT};
use lamplighter_listmgr::fsinfo::FsInfo;

extern "C" {
    #[link_name = "optarg"]
    static mut OPTARG: *mut libc::c_char;
    #[link_name = "optind"]
    static mut OPTIND: libc::c_int;
}

pub fn eprint(b: &[u8]) {
    let _ = std::io::stderr().write_all(b);
}

/// getopt_long over the arguments: each option and its argument, then
/// the operands (as getopt permuted them)
pub struct Getopt {
    _cargs: Vec<CString>,
    argv: Vec<*mut libc::c_char>,
    _names: Vec<CString>,
    longopts: Vec<libc::option>,
    short: CString,
}

impl Getopt {
    pub fn new(args: &[Vec<u8>], short: &str, long: &[(&str, i32, u8)]) -> Getopt {
        let cargs: Vec<CString> = args.iter().map(|a| CString::new(lamplighter_config::cstr(a)).expect("arg")).collect();
        let mut argv: Vec<*mut libc::c_char> = cargs.iter().map(|a| a.as_ptr() as *mut libc::c_char).collect();
        argv.push(std::ptr::null_mut());
        let names: Vec<CString> = long.iter().map(|(n, _, _)| CString::new(*n).expect("name")).collect();
        let mut longopts: Vec<libc::option> = names.iter().zip(long).map(|(n, (_, has_arg, c))| libc::option {
            name: n.as_ptr(), has_arg: *has_arg, flag: std::ptr::null_mut(), val: *c as i32 }).collect();
        longopts.push(libc::option { name: std::ptr::null(), has_arg: 0, flag: std::ptr::null_mut(), val: 0 });
        Getopt { _cargs: cargs, argv, _names: names, longopts, short: CString::new(short).expect("short") }
    }

    /// The next option and its argument (empty without one), or None
    pub fn next(&mut self) -> Option<(u8, Vec<u8>)> {
        let mut index = 0;
        // SAFETY: argv NUL-terminated, the table ends with a zeroed entry
        let c = unsafe { libc::getopt_long(self.argv.len() as i32 - 1, self.argv.as_mut_ptr(), self.short.as_ptr(),
            self.longopts.as_ptr(), &mut index) };
        if c == -1 {
            return None;
        }
        // SAFETY: getopt's optarg
        let arg = unsafe { if OPTARG.is_null() { Vec::new() } else { CStr::from_ptr(OPTARG).to_bytes().to_vec() } };
        Some((c as u8, arg))
    }

    /// The operands after the options
    pub fn operands(&self) -> Vec<Vec<u8>> {
        // SAFETY: getopt's optind; argv as getopt permuted it
        let optind = unsafe { OPTIND } as usize;
        (optind..self.argv.len() - 1).map(|i| unsafe { CStr::from_ptr(self.argv[i]) }.to_bytes().to_vec()).collect()
    }
}

/// A log level option's value, or exit with C's message
pub fn log_level(arg: &[u8]) -> i32 {
    let level = lamplighter_config::modules::str2debuglevel(arg);
    if level == -1 {
        eprint(&cat!(b"Unsupported log level '", arg, b"'. CRIT, MAJOR, EVENT, VERB, DEBUG or FULL expected.\n"));
        std::process::exit(1);
    }
    level
}

/// What the start-up gives
pub struct Started {
    pub loaded: &'static lamplighter_config::load::Loaded,
    pub log: LogState,
    pub fs: FsInfo,
    pub config: Vec<u8>,
}

/// SearchConfig, rbh_cfg_load(0), the logs on stderr (`quiet`: at MAJOR
/// unless forced), InitFS and smi_init_all; `fail`: the exit code for an
/// error after the configuration (None: the error's own)
pub fn start(bin: &str, config: &[u8], forced: Option<i32>, quiet: bool, fail: Option<i32>) -> Started {
    let config = match lamplighter_tools::search_config(config) {
        Ok((c, changed)) => {
            if changed {
                eprint(&cat!(b"Using config file '", c, b"'.\n"));
            }
            c
        }
        Err(bad) => {
            eprint(&cat!(b"No config file (or too many) found matching ", bad, b"\n"));
            std::process::exit(2);
        }
    };
    let opts = lamplighter_config::load::LoadOptions { forced_level: forced, ..Default::default() };
    let loaded: &'static _ = match lamplighter_config::load::load_with(&config, lamplighter_config::load::ALWAYS, &opts) {
        Ok(l) => Box::leak(Box::new(l)),
        Err(e) => {
            eprint(&cat!(b"Error reading configuration file '", config, b"': ", e.0, b"\n"));
            std::process::exit(1);
        }
    };
    let mut log = loaded.log_state.clone();
    let mut logcfg = loaded.log.clone().expect("Log");
    if quiet && forced.is_none() {
        logcfg.debug_level = lamplighter_config::logs::LVL_MAJOR;
        log.set_debug_level(lamplighter_config::logs::LVL_MAJOR);
    }
    logcfg.log_file = b"stderr".to_vec();
    logcfg.report_file = b"stderr".to_vec();
    logcfg.alert_file = b"stderr".to_vec();
    log.initialize(bin.as_bytes(), &logcfg);
    let g = loaded.global.as_ref().expect("General");
    let fs = match FsInfo::init(&log, g) {
        Ok(f) => f,
        Err(rc) => std::process::exit(fail.unwrap_or(rc)),
    };
    let sm_cfgs = loaded.smi.as_deref().unwrap_or(&[]);
    let rc = lamplighter_engine::status::smi_init_all(&log, &loaded.registry, sm_cfgs);
    if rc != 0 {
        std::process::exit(fail.unwrap_or(rc));
    }
    Started { loaded, log, fs, config }
}

/// load_smi (a name given) or load_single_smi: the status manager that
/// undeletes, or the error (logged)
pub fn load_smi(s: &Started, name: &[u8]) -> Result<u32, i32> {
    let reg = &s.loaded.registry;
    if !name.is_empty() {
        let (smi, _) = lamplighter_tools::check_status_args(reg, s.loaded.policies.as_ref(), name, None)?;
        if !lamplighter_engine::undelete::can_undelete(reg.smi(smi).sm.name) {
            logs::display(&s.log, LVL_CRIT, "load_smi", &cat!(b"ERROR: the specified status manager '", name,
                b"' doesn't implement 'undelete'"));
            return Err(-libc::EINVAL);
        }
        return Ok(smi);
    }
    let mut found = None;
    for i in reg.instances.iter() {
        if lamplighter_engine::undelete::can_undelete(i.sm.name) {
            if found.is_some() {
                logs::display(&s.log, LVL_CRIT, "load_single_smi",
                    b"ERROR: no status manager specified, but several of them implement 'undelete'");
                return Err(-libc::EINVAL);
            }
            found = Some(i.smi_index);
        }
    }
    found.ok_or_else(|| {
        logs::display(&s.log, LVL_CRIT, "load_single_smi", b"ERROR: no status manager implements 'undelete'");
        -libc::ENOENT
    })
}
